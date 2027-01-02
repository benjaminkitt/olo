//! One private run. The daemon names a generation and waits for writers.
//! Only the pool reads or writes the sign-in files.
use super::{CliKind, PoolAt, WITHIN};
use crate::{conversations::Store, skills};
use olo_armada_pty::{Inherit, PtySpawnConfig, pty::{PROVIDER_KEYS, TOKEN_POOL_ENV_VARS}, tree};
use olo_sync::Mutex;
use serde_json::json;
use std::{
    ffi::OsStr,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::{fd::{AsRawFd, FromRawFd, OwnedFd}, unix::{ffi::OsStrExt, fs::MetadataExt, net::UnixStream}},
    path::{Path, PathBuf},
    sync::{Arc, Weak, atomic::{AtomicBool, Ordering::SeqCst}, mpsc},
    thread,
    time::{Duration, Instant, SystemTime},
};
use zeroize::Zeroizing;

#[path = "managed_status.rs"]
pub(crate) mod settings;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Waiting,
    /// This process still used the account's folder when the time to wait for it was up.
    Using(Holder),
    Busy,
    Retry,
    Incomplete,
    Conflict,
    /// The pool can't save what the last run of this account left, and has given that run up.
    /// No other run gets the account until somebody has signed in to it again.
    GivenUp,
    /// The hold to show: `CheckRepair`, or `UnifiedRepair` for agy's
    /// unified file.
    Repair(olo_armada_proto::AccountReason, olo_armada_proto::CheckRepair),
    Reconciled,
    Released,
    SettingsChanged,
    Override,
    Uncertain,
    Saved,
    Cancelled,
}

use State::{Busy, Conflict, GivenUp, Incomplete, Override, Retry, Saved, Uncertain, Waiting};
type Result<T> = std::result::Result<T, State>;

/// How long a start waits for the programs that still use its account's folder. What is left
/// of a run has 10 s to end once it is asked to.
pub(crate) const PATIENCE: Duration = Duration::from_secs(15);

/// A process that uses an account's folder. Where Linux doesn't let the daemon read it,
/// `sure` is false: the run before may have left it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Holder {
    pub pid: i32,
    pub sure: bool,
    name: [u8; 16],
}

impl Holder {
    fn of(pid: i32, sure: bool) -> Self {
        let mut name = [0; 16];
        let said = tree::name_of(pid);
        for (to, from) in name.iter_mut().zip(said.bytes().filter(|b| matches!(b, b' '..=b'~') && *b != b'`')) {
            *to = from;
        }
        Self { pid, sure, name }
    }

    pub fn name(&self) -> &str {
        std::str::from_utf8(&self.name).unwrap_or_default().trim_end_matches('\0')
    }
}

#[derive(Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Version {
    pub id: String,
    pub sign_in: u64,
    pub revision: u64,
}

impl Version {
    /// The same account with the same sign-in, which may have been renewed since.
    pub fn same_sign_in(&self, other: &Self) -> bool {
        self.id == other.id && self.sign_in == other.sign_in
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Roster {
    managed: String,
    pub generation: u64,
    pub active: Option<String>,
    pub accounts: Vec<Version>,
}

impl Roster {
    pub(crate) fn active(&self) -> Result<&Version> {
        self.accounts.iter().find(|a| Some(&a.id) == self.active.as_ref()).ok_or(Incomplete)
    }
}

impl PoolAt {
    // Always ask the host that grants the writer. A desktop fallback
    // cannot vouch for the generation a worker is about to use.
    pub(crate) fn roster(&self, cli: CliKind) -> Result<Roster> {
        if !super::PROGRAMS.contains(&cli) {
            return Err(Override);
        }
        let request = json!({"do":"native_roster","provider":cli.as_str()});
        let host = Self::Named(self.host().ok_or(Retry)?);
        let answer = moment(|| {
            let answer = host.reply(&request).map_err(|_| Retry)?;
            if answer["managed"] == "ok" { Ok(answer) } else { Err(refusal(&answer)) }
        })?;
        let roster: Roster = serde_json::from_value(answer).map_err(|_| Conflict)?;
        let mut ids = std::collections::HashSet::new();
        for a in &roster.accounts {
            if !valid_id(&a.id) || !(1..=a.revision).contains(&a.sign_in) || !ids.insert(&a.id) {
                return Err(Conflict);
            }
        }
        if roster.managed != "ok" || roster.generation == 0 || roster.active.as_ref().map_or(!ids.is_empty(), |active| !ids.contains(active)) {
            return Err(Conflict);
        }
        Ok(roster)
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Directory {
    managed: String,
    revision: u32,
    provider: String,
    pub generation: u64,
    pub active: Option<String>,
    pub accounts: Vec<Entry>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub id: String,
    pub sign_in: u64,
    pub revision: u64,
    pub label: Option<String>,
    pub disabled: bool,
}

impl Entry {
    pub fn version(&self) -> Version {
        Version { id: self.id.clone(), sign_in: self.sign_in, revision: self.revision }
    }
}

impl Directory {
    pub fn eligible(&self) -> Roster {
        Roster {
            managed: self.managed.clone(),
            generation: self.generation,
            active: self.active.clone(),
            accounts: self.accounts.iter().filter(|entry| !entry.disabled).map(Entry::version).collect(),
        }
    }
}

impl PoolAt {
    // A legacy roster cannot tell us which standby accounts the operator
    // disabled on this host. Never use it as a fallback for selection.
    pub(crate) fn directory(&self, cli: CliKind) -> Result<Directory> {
        if !super::PROGRAMS.contains(&cli) {
            return Err(Override);
        }
        let request = json!({"do":"native_directory","provider":cli.as_str(),"revision":olo_armada_proto::ACCOUNT_POOL_REVISION});
        let answer = Self::Named(self.host().ok_or(Retry)?).reply(&request).map_err(|_| Retry)?;
        if answer["managed"] != "ok" {
            return Err(refusal(&answer));
        }
        let directory: Directory = serde_json::from_value(answer).map_err(|_| Conflict)?;
        if directory.revision != olo_armada_proto::ACCOUNT_POOL_REVISION || directory.provider != cli.as_str() || directory.generation == 0
            || directory.active.as_ref().map_or(!directory.accounts.is_empty(), |id| {
                !directory.accounts.iter().any(|a| &a.id == id && !a.disabled)
            })
        {
            return Err(Conflict);
        }
        let mut ids = std::collections::HashSet::new();
        for a in &directory.accounts {
            if !valid_id(&a.id) || !(1..=a.revision).contains(&a.sign_in) || !ids.insert(&a.id)
                || a.label.as_ref().is_some_and(|s| s.len() > 254 || !s.contains('@')
                    || s.chars().any(|c| c.is_control() || c.is_whitespace()))
            {
                return Err(Conflict);
            }
        }
        Ok(directory)
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The only inputs to the host request. Neither side accepts a path.
pub(crate) struct Selection<'a> {
    pub cli: CliKind,
    pub generation: u64,
    pub id: &'a str,
    pub operation: &'a str,
}

impl Selection<'_> {
    pub(crate) fn root(&self, pool: &PoolAt, home: &Path) -> Result<PathBuf> {
        if !super::PROGRAMS.contains(&self.cli) || self.generation == 0 || !valid_id(self.id) || !valid_id(self.operation) {
            return Err(Conflict);
        }
        Ok(pool.folder(home).ok_or(Retry)?.join("managed").join(self.cli.as_str()).join(format!("{}-{}", self.generation, self.id)))
    }

    pub(crate) fn open(
        &self, pool: &PoolAt, home: &Path, stop: &Cancel, until: Option<Instant>, candidates: &impl Fn() -> Result<Vec<i32>>, report: &impl Fn(State),
    ) -> Result<UnixStream> {
        let mut result = self.acquire(pool, home, stop, until, candidates, false);
        if matches!(result, Err(Conflict | Incomplete)) && self.given_up(pool, &self.root(pool, home)?) == Ok(true) {
            result = Err(GivenUp);
        }
        match result {
            Ok(_) => report(State::Reconciled),
            Err(why @ State::Repair(..)) => report(why),
            _ => {}
        }
        result.map(|lease| lease.stream)
    }

    /// Waits until no process uses the run's folder, with nothing held meanwhile.
    pub(crate) fn unused(&self, pool: &PoolAt, home: &Path, stop: &Cancel) -> Result<()> {
        wait_for_writers(&self.root(pool, home)?, self.cli, stop, &|| everyone_else(pool), &|_| {})
    }

    // A lost final reply leaves the pool as the only authority on
    // whether this generation still has a writer to finish.
    pub(crate) fn finish_pending(&self, pool: &PoolAt, home: &Path, stop: &Cancel, until: Option<Instant>) -> Result<()> {
        let candidates = || everyone_else(pool);
        let root = self.root(pool, home)?;
        let alone = || Users { root: &root, cli: self.cli, left: Left::Recorded, until }.gone(stop, &candidates, &|_| {});
        let finished = self.acquire(pool, home, stop, until, &candidates, false).and_then(|lease| {
            alone()?;
            lease.finish()
        });
        if let Err(why @ (Conflict | Incomplete)) = finished {
            alone()?;
            if !self.abandon(pool, &root)? {
                return Err(if self.given_up(pool, &root)? { GivenUp } else { why });
            }
        } else {
            finished?;
        }
        if self.active(pool)? { Ok(()) } else { Err(Conflict) }
    }

    // A run left a folder without what the pool saved last, or without a
    // sign-in that can be read. The pool tries the save once more. Then it
    // keeps copies of the files and forgets that the run is unfinished.
    // Until then nobody can sign in again, change the account or leave
    // Account Pool. True where that save went through. An earlier Token
    // Manager doesn't know the request, and nothing changes.
    fn abandon(&self, pool: &PoolAt, root: &Path) -> Result<bool> {
        if unfinished(root)?.is_none() {
            return Ok(false);
        }
        let asked = moment(|| {
            let reply = read_reply(&self.connect(pool, "abandon")?)?;
            match reply["managed"].as_str() {
                Some("ok") => Ok(reply["unsaved"] != true),
                None => Err(Conflict),
                _ => Err(refusal(&reply)),
            }
        });
        let (program, account, generation, run) = (self.cli.as_str(), self.id, self.generation, self.operation);
        match asked {
            Ok(true) => Ok(true),
            Ok(false) => {
                tracing::warn!(program, account, generation, run, "The sign-in that a run left could not be saved. Token Manager gave the run up and keeps copies of its files.");
                Ok(false)
            }
            Err(why) => {
                tracing::warn!(program, account, generation, run, ?why, "Token Manager still waits for the sign-in of a run, which could not be saved.");
                Ok(false)
            }
        }
    }

    // Whether the pool refuses this account to every run. It has none of the
    // account on record then. (An earlier Token Manager still has.)
    fn given_up(&self, pool: &PoolAt, root: &Path) -> Result<bool> {
        Ok(unfinished(root)?.is_none() && self.active(pool)?)
    }

    fn active(&self, pool: &PoolAt) -> Result<bool> {
        let roster = pool.roster(self.cli)?;
        Ok(roster.generation == self.generation && roster.active()?.id == self.id)
    }

    fn acquire(&self, pool: &PoolAt, home: &Path, stop: &Cancel, until: Option<Instant>, candidates: &impl Fn() -> Result<Vec<i32>>, check: bool) -> Result<CheckLease> {
        let ordinary = self.root(pool, home)?;
        let check_dir = |id: &str| ordinary.with_file_name(format!(".check-{}-{id}", self.generation));
        let wait = |path: &Path| {
            if path.try_exists().map_err(|_| Uncertain)? {
                Users { root: path, cli: self.cli, left: Left::Recorded, until }.gone(stop, candidates, &|_| {})?;
            }
            stop.wait(None)
        };
        for attempt in 0..2 {
            let root = check_dir(self.id);
            if check {
                wait(&ordinary)?;
                wait(&root)?;
            }
            stop.wait(None)?;
            let (stream, reply) = if check {
                let stream = self.connect(pool, "check")?;
                let reply = read_reply(&stream)?;
                (stream, reply)
            } else {
                self.manage(pool)?
            };
            let mut lease = CheckLease { stream, root, generation: self.generation, account: self.id.to_owned() };
            match reply["managed"].as_str() {
                Some("ok") => return Ok(lease),
                Some("recover") if check => {}
                Some("conflict") if reply["recover"] == true && reply["generation"] == self.generation => {
                    // A standby's unfinished check can block the active account.
                    // It gets F only, after both of its folders are idle.
                    let id = reply["id"].as_str().filter(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())).ok_or(Conflict)?;
                    lease.account = id.to_owned();
                    wait(&ordinary.with_file_name(format!("{}-{id}", self.generation)))?;
                    wait(&check_dir(id))?;
                }
                _ => return Err(refusal(&reply)),
            }
            if attempt != 0 { return Err(Conflict) }
            lease.finish()?;
        }
        Err(Conflict)
    }

    fn manage(&self, pool: &PoolAt) -> Result<(UnixStream, serde_json::Value)> {
        moment(|| {
            let stream = self.connect(pool, "manage")?;
            let reply = read_reply(&stream)?;
            match reply["managed"].as_str() {
                Some("busy" | "retry") => Err(refusal(&reply)),
                _ => Ok((stream, reply)),
            }
        })
    }

    fn connect(&self, pool: &PoolAt, action: &str) -> Result<UnixStream> {
        let request = json!({"do":action,"run":{
            "provider":self.cli.as_str(), "generation":self.generation, "id":self.id, "operation":self.operation
        }});
        let mut socket = super::connect_to(pool.host().ok_or(Retry)?).map_err(|_| Retry)?;
        socket.set_read_timeout(Some(WITHIN)).map_err(|_| Retry)?;
        socket.set_write_timeout(Some(WITHIN)).map_err(|_| Retry)?;
        writeln!(socket, "{request}").map_err(|_| Retry)?;
        Ok(socket)
    }
}

/// The run queue and the sign-in deadline can wake a worker that is
/// waiting for a personal process. Nothing is ever sent to that process.
/// A byte asks it to look again. The end of the stream cancels it.
#[derive(Clone)]
pub(crate) struct Cancel(Arc<Wakes>);

struct Wakes {
    send: UnixStream,
    hear: UnixStream,
    holder: Mutex<Option<Holder>>,
}

/// How a wait with a [`Cancel`] ended, where it wasn't canceled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Woken {
    Ended,
    Asked,
    Late,
}

impl Cancel {
    pub(crate) fn new() -> io::Result<Self> {
        UnixStream::pair().map(|(send, hear)| Self(Arc::new(Wakes { send, hear, holder: Mutex::new(None) })))
    }

    pub(crate) fn event(&self) -> &UnixStream {
        &self.0.hear
    }

    pub(crate) fn cancel(&self) {
        let _ = self.0.send.shutdown(std::net::Shutdown::Write);
    }

    /// What it waits for may have changed without ending.
    pub(crate) fn look_again(&self) {
        // SAFETY: one byte of ours to our own socket, never waiting for room in it.
        unsafe { libc::send(self.0.send.as_raw_fd(), [0u8].as_ptr().cast(), 1, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL) };
    }

    // False once it is canceled.
    fn asked_again(&self) -> bool {
        let mut asked = [0u8; 16];
        // SAFETY: what has come to our own socket, read into a buffer of ours without waiting.
        unsafe { libc::recv(self.0.hear.as_raw_fd(), asked.as_mut_ptr().cast(), asked.len(), libc::MSG_DONTWAIT) > 0 }
    }

    /// The process that a wait with this is for, while it lasts.
    pub(crate) fn holder(&self) -> Option<Holder> {
        *self.0.holder.lock().unwrap()
    }

    pub(crate) fn wait(&self, writer: Option<&OwnedFd>) -> Result<()> {
        // (With nothing to wait for, this only looks whether it was canceled.)
        let until = writer.is_none().then(Instant::now);
        while self.wait_until(writer, until)? == Woken::Asked && writer.is_some() {}
        Ok(())
    }

    /// Waits until `writer` ends, this is asked to look again, or `until` has passed.
    pub(crate) fn wait_until(&self, writer: Option<&OwnedFd>, until: Option<Instant>) -> Result<Woken> {
        let event = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        loop {
            let mut events = [event(self.0.hear.as_raw_fd()), event(writer.map_or(-1, AsRawFd::as_raw_fd))];
            // (Rounded up, so a wait of less than a millisecond isn't made over and over.)
            let left = until.map_or(-1, |at| at.saturating_duration_since(Instant::now()).as_micros().div_ceil(1000).min(i32::MAX as u128) as i32);
            // SAFETY: both descriptors live through poll. A negative fd is ignored.
            let n = unsafe { libc::poll(events.as_mut_ptr(), 2, left) };
            if n < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(Uncertain);
            }
            if events[0].revents != 0 {
                return if self.asked_again() { Ok(Woken::Asked) } else { Err(State::Cancelled) };
            }
            return match events[1].revents {
                0 => Ok(Woken::Late),
                ended if ended & (libc::POLLIN | libc::POLLHUP) != 0 => Ok(Woken::Ended),
                _ => Err(Uncertain),
            };
        }
    }
}

// A Token Manager that takes the place of another can't answer until it has
// read its store. One whose connection ends lets go of the folder a moment
// later. So what fails at once is asked again for as long as that takes.
fn moment<T>(ask: impl Fn() -> Result<T>) -> Result<T> {
    for wait in [50, 100, 200, 400, 800] {
        let asked = Instant::now();
        match ask() {
            Err(Busy | Retry) if asked.elapsed() < Duration::from_secs(1) => thread::sleep(Duration::from_millis(wait)),
            answer => return answer,
        }
    }
    ask()
}

fn read_reply(socket: &UnixStream) -> Result<serde_json::Value> {
    let mut bytes = Vec::new();
    BufReader::new(socket.take(256)).read_until(b'\n', &mut bytes).map_err(|_| Retry)?;
    if bytes.last() != Some(&b'\n') {
        return Err(Retry);
    }
    serde_json::from_slice(&bytes).map_err(|_| Retry)
}

fn refusal(reply: &serde_json::Value) -> State {
    match reply["managed"].as_str() {
        Some("incomplete") => Incomplete,
        Some("conflict" | "recover") => Conflict,
        Some("busy") => Busy,
        _ => Retry,
    }
}

// The file a conflict asks the person to restore, and the hold that names
// it. agy's unified file has a tag of its own, which an older daemon
// doesn't know: it shows a plain conflict.
fn repair(file: &serde_json::Value) -> Option<(olo_armada_proto::AccountReason, olo_armada_proto::CheckFile)> {
    use olo_armada_proto::{AccountReason, CheckFile};
    if file == "auth_unified" {
        return Some((AccountReason::UnifiedRepair, CheckFile::Auth));
    }
    serde_json::from_value(file.clone()).ok().map(|file| (AccountReason::CheckRepair, file))
}

pub(crate) struct CheckLease {
    stream: UnixStream,
    generation: u64,
    account: String,
    pub root: PathBuf,
}

impl CheckLease {
    pub fn open(selection: &Selection<'_>, pool: &PoolAt, home: &Path, stop: &Cancel, candidates: &impl Fn() -> Result<Vec<i32>>) -> Result<Self> {
        selection.acquire(pool, home, stop, None, candidates, true)
    }

    fn send(&mut self, command: u8) -> Result<()> {
        for attempt in 0..2 {
            self.stream.write_all(&[command]).map_err(|_| Retry)?;
            let reply = read_reply(&self.stream)?;
            if reply["managed"] == "ok" { return Ok(()) }
            if reply["managed"] == "conflict" && command == b'F'
                && reply["generation"] == self.generation && reply["id"] == self.account
                && let Some((reason, file)) = repair(&reply["repair"])
            {
                let account = u64::from_str_radix(&self.account, 16).map_err(|_| Conflict)?;
                return Err(State::Repair(reason, olo_armada_proto::CheckRepair { account, file }));
            }
            let reason = refusal(&reply);
            if reason != Busy || attempt != 0 { return Err(reason) }
        }
        Err(Busy)
    }

    pub fn save(&mut self) -> Result<()> {
        self.send(b'S')
    }

    pub fn finish(mut self) -> Result<()> {
        self.send(b'F')
    }
}

// A personal terminal can use the managed root without holding a file
// open between rotations. Pin the process before checking its environment.
// Never signal it. The worker wakes on exit and checks the whole set again.
pub(crate) fn process(pid: i32) -> io::Result<OwnedFd> {
    #[cfg(test)]
    if let Some(open) = pidfd_tests::PIDFD_FAILURE.take() {
        return Err(io::Error::from_raw_os_error(open()));
    }
    // SAFETY: pidfd_open takes a process number and flags, returning a new descriptor.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful syscall returned a descriptor owned by us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

enum Use {
    Nothing,
    Folder(OwnedFd),
    // Linux lets no program of this account read it: a login's own, a
    // browser's, a keyring's, or one whose permissions changed.
    Hidden(OwnedFd),
}

fn using(pid: i32, root: &Path, key: &str) -> io::Result<Use> {
    let dir = PathBuf::from(format!("/proc/{pid}"));
    let before = fs::metadata(&dir)?;
    // SAFETY: geteuid has no preconditions.
    if before.uid() != unsafe { libc::geteuid() } {
        return Ok(Use::Nothing);
    }
    let fd = match process(pid) {
        Ok(fd) => fd,
        Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOENT | libc::ESRCH)) => {
            // A reaped group leader and a live thread can both give
            // EINVAL. Recheck the process we saw. A replacement may
            // itself be a writer, so scan again if the number changed hands.
            let after = fs::metadata(&dir)?;
            if (before.dev(), before.ino()) != (after.dev(), after.ino()) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            return Err(e);
        }
        Err(e) => return Err(e),
    };
    match writes_in(&dir, root, key, fs::File::open(dir.join("environ"))) {
        Ok(true) => Ok(Use::Folder(fd)),
        Ok(false) => Ok(Use::Nothing),
        // (A process that is ending has nothing to show any more, and neither has one that ended
        // and that nobody has waited for yet. Where only its first thread has ended, the
        // descriptor tells when the last one does.)
        Err(e) if matches!(e.raw_os_error(), Some(libc::EACCES | libc::EPERM | libc::ESRCH)) => Ok(Use::Hidden(fd)),
        Err(e) => Err(e),
    }
}

fn writes_in(dir: &Path, root: &Path, key: &str, environ: io::Result<fs::File>) -> io::Result<bool> {
    let environ = match environ {
        Err(e) if e.raw_os_error() == Some(libc::EACCES) && priority_desktop(dir).unwrap_or(false) => return Ok(false),
        opened => opened?,
    };
    // Reserve the whole bounded read so reallocating cannot leave a
    // previous allocation with environment bytes in it.
    const CAP: usize = 2 << 20;
    let mut bytes = Zeroizing::new(Vec::with_capacity(CAP + 1));
    environ.take(CAP as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > CAP {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let prefix = format!("{key}=");
    for field in bytes.split(|&b| b == 0) {
        if let Some(value) = field.strip_prefix(prefix.as_bytes()) {
            let path = Path::new(std::ffi::OsStr::from_bytes(value));
            if !path.as_os_str().is_empty() && crate::same_place(&dir.join("cwd").join(path), root) {
                return Ok(true);
            }
        }
    }
    drop(bytes);
    for entry in fs::read_dir(dir.join("fd"))? {
        match fs::read_link(entry?.path()) {
            // A pool worker pins the directory itself. Only a file
            // below it can be a pending credential write.
            Ok(target) if target.starts_with(root) && target != root && !target.is_dir() => return Ok(true),
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(false)
}

// Put the Desktop First gives the local session and its compositor
// CAP_SYS_NICE. Linux can deny access to their environment and file
// descriptors. Both still identify themselves in status and cmdline.
// The login entry gives the session no arguments. After an upgrade
// the session names the seat backend, as its compositor always does.
fn priority_desktop(dir: &Path) -> io::Result<bool> {
    const CAP_SYS_NICE: u64 = 1 << 23;
    const LIMIT: usize = 64 * 1024;
    let before = fs::metadata(dir)?;
    let read = |name: &str| -> io::Result<_> {
        let mut bytes = Zeroizing::new(Vec::with_capacity(LIMIT + 1));
        fs::File::open(dir.join(name))?.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > LIMIT {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(bytes)
    };
    let status = read("status")?;
    let Ok(status) = std::str::from_utf8(&status) else { return Ok(false) };
    let field = |key: &str| status.lines().find_map(|line| line.strip_prefix(key));
    let Some(name @ ("olo-session" | "tabula-session" | "olo-app-server")) = field("Name:\t") else { return Ok(false) };
    if field("CapPrm:\t").and_then(|bits| u64::from_str_radix(bits, 16).ok()) != Some(CAP_SYS_NICE) {
        return Ok(false);
    }
    let command = read("cmdline")?;
    let Some(whole) = command.strip_suffix(&[0]) else { return Ok(false) };
    let mut args = whole.split(|&b| b == 0);
    if args.next().and_then(|path| path.rsplit(|&b| b == b'/').next()) != Some(name.as_bytes()) {
        return Ok(false);
    }
    let seat = match args.next() {
        None => name != "olo-app-server",
        Some(b"--tty-udev") => args.next().is_none(),
        _ => false,
    };
    // The PID must still name the process whose status we read.
    let after = fs::metadata(dir)?;
    Ok(seat && (before.dev(), before.ino()) == (after.dev(), after.ino()))
}

fn variable(cli: CliKind) -> &'static str {
    match cli {
        CliKind::Codex => "CODEX_HOME",
        CliKind::Claude => "CLAUDE_CONFIG_DIR",
        _ => "HOME",
    }
}

/// What the run before can have left running, where Linux doesn't let the daemon read a
/// process to see whether it uses the folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Left {
    /// Its init ended by itself, which it does only once nothing of its run is left
    /// ([`olo_armada_pty::init::left_nothing`]).
    Nothing,
    /// The daemon didn't see it end so. The pool's record of the run says whether one is
    /// unfinished, and since when.
    Recorded,
}

// The pool writes this file before a run's program starts and removes
// it with the run's last save. Without it no run is unfinished. The
// answer is the time of the start in the clock of `/proc/PID/stat`.
fn unfinished(root: &Path) -> Result<Option<u64>> {
    let written = match fs::symlink_metadata(root.with_file_name(".writer")).and_then(|m| m.modified()) {
        Ok(at) => at,
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => return Ok(None),
        Err(_) => return Err(Uncertain),
    };
    let mut up = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: a clock read into a timespec of ours, and a constant of the system's.
    let (read, ticks) = unsafe { (libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut up), libc::sysconf(libc::_SC_CLK_TCK)) };
    if read != 0 || ticks <= 0 {
        return Err(Uncertain);
    }
    // (The clock on the wall may have been set since. A minute covers a time
    // server's corrections. A record from the future, or from before the computer
    // started, tells no process from the run's by its age.)
    let up = Duration::new(up.tv_sec as u64, up.tv_nsec as u32);
    let began = SystemTime::now().duration_since(written).ok().and_then(|ago| up.checked_sub(ago + Duration::from_secs(60))).unwrap_or_default();
    Ok(Some(began.as_millis() as u64 * ticks as u64 / 1000))
}

// Whether a hidden process can be one that a run begun at `since` left.
// What a run leaves is taken in by the daemon or a process above it. It is
// younger than the run, stays in the daemon's control group and knows the
// folder from its parent's environment. So each parent on the way up must be
// hidden too. One that can be read answers for what it started, in its own
// turn of the scan. A program moved to another control group by a run whose
// init was killed isn't seen here.
fn may_be_left(pid: i32, since: u64) -> bool {
    let me = std::process::id() as i32;
    let group = |pid: i32| fs::read(format!("/proc/{pid}/cgroup")).ok();
    let own = group(me);
    let above: Vec<i32> = std::iter::successors(Some(me), |&pid| tree::parent_of(pid).filter(|&parent| parent > 0)).take(4096).collect();
    let mut at = pid;
    for _ in 0..4096 {
        if above.contains(&at) {
            return at != pid;
        }
        // (A parent that ends meanwhile leaves its children to another: look again.)
        let Some(seen) = tree::seen(at) else { return at != pid && at > 0 };
        let elsewhere = own.is_some() && group(at).is_some_and(|group| Some(&group) != own.as_ref());
        if seen.ended || seen.started < since || elsewhere || (at != pid && fs::File::open(format!("/proc/{at}/environ")).is_ok()) {
            return false;
        }
        at = seen.parent;
    }
    true
}

/// The programs that use an account's folder, all gone before its sign-in is saved for the
/// last time or lent to another run.
pub(crate) struct Users<'a> {
    pub root: &'a Path,
    pub cli: CliKind,
    pub left: Left,
    /// When to stop waiting for one and say which ([`State::Using`]).
    pub until: Option<Instant>,
}

pub(crate) fn wait_for_writers(root: &Path, cli: CliKind, stop: &Cancel, candidates: &impl Fn() -> Result<Vec<i32>>, report: &impl Fn(State)) -> Result<()> {
    Users { root, cli, left: Left::Recorded, until: None }.gone(stop, candidates, report)
}

impl Users<'_> {
    pub(crate) fn gone(&self, stop: &Cancel, candidates: &impl Fn() -> Result<Vec<i32>>, report: &impl Fn(State)) -> Result<()> {
        let result = self.wait(stop, candidates, report);
        *stop.0.holder.lock().unwrap() = None;
        result
    }

    fn wait(&self, stop: &Cancel, candidates: &impl Fn() -> Result<Vec<i32>>, report: &impl Fn(State)) -> Result<()> {
        let mut hidden = None;
        'scan: loop {
            stop.wait(None)?;
            let since = if self.left == Left::Nothing { None } else { unfinished(self.root)? };
            for pid in candidates()? {
                stop.wait(None)?;
                if pid == std::process::id() as i32 {
                    continue;
                }
                let (fd, sure) = match using(pid, self.root, variable(self.cli)) {
                    Ok(Use::Nothing) => continue,
                    Ok(Use::Folder(fd)) => (fd, true),
                    Ok(Use::Hidden(fd)) if since.is_some_and(|since| may_be_left(pid, since)) => (fd, false),
                    Ok(Use::Hidden(_)) => continue,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue 'scan,
                    Err(e) => {
                        // Procfs can hide a live task. Signal zero checks its
                        // thread number even when a pidfd cannot pin it.
                        // SAFETY: signal zero delivers no signal.
                        if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) && pid > 0
                            && unsafe { libc::syscall(libc::SYS_tkill, pid, 0) } < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                        {
                            continue;
                        }
                        tracing::warn!(pid, program = tree::name_of(pid), error = %e, "A process could not be checked before an account save.");
                        return Err(Uncertain);
                    }
                };
                let holder = Holder::of(pid, sure);
                *stop.0.holder.lock().unwrap() = Some(holder);
                report(Waiting);
                // A process the daemon has forked and not yet given its program is as
                // hidden as the daemon is. It can be read a second later.
                let soon = (!sure && hidden.replace(pid) != Some(pid)).then(|| Instant::now() + Duration::from_secs(1));
                let woken = stop.wait_until(Some(&fd), soon.into_iter().chain(self.until).min())?;
                if woken == Woken::Late && self.until.is_some_and(|at| at <= Instant::now()) {
                    return Err(State::Using(holder));
                }
                continue 'scan;
            }
            return Ok(());
        }
    }
}

fn override_key(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    TOKEN_POOL_ENV_VARS.contains(&key.as_str()) || PROVIDER_KEYS.contains(&key.as_str())
        || matches!(key.as_str(), "CODEX_HOME" | "CLAUDE_CONFIG_DIR" | "ANTHROPIC_AUTH_TOKEN" | "CLAUDE_CODE_OAUTH_TOKEN"
            | "SSL_CERT_FILE" | "SSL_CERT_DIR" | "REQUESTS_CA_BUNDLE" | "CURL_CA_BUNDLE" | "GOOGLE_APPLICATION_CREDENTIALS"
            | "CODEX_ACCESS_TOKEN" | "CODEX_API_KEY" | "OPENAI_ORG_ID" | "OPENAI_PROJECT_ID" | "DBUS_SESSION_BUS_ADDRESS")
        || key.starts_with("CLAUDE_CODE_USE_") || key.starts_with("OLO_POOL_")
}

pub(crate) fn check_settings(cli: CliKind, args: &[String], workspace: Option<&Path>) -> Result<()> {
    settings::check(cli, args, workspace)
}

fn check_flags(cli: CliKind, args: &[String], mut resume: Option<&str>) -> Result<()> {
    let mut args = args.iter().skip(1);
    while let Some(arg) = args.next() {
        let flag = arg.split('=').next().unwrap();
        if arg == if cli == CliKind::Codex { "resume" } else { "--resume" } {
            let expected = resume.take().ok_or(Override)?;
            if expected.is_empty() || args.next().map(String::as_str) != Some(expected) {
                return Err(Override);
            }
            continue;
        }
        if (cli != CliKind::Codex && flag == "-c") || (flag.starts_with("-p") && !flag.starts_with("--"))
            || matches!(flag, "resume" | "fork" | "-r" | "--fork-session" | "--resume" | "--continue" | "--remote" | "--remote-auth-token-env" | "--cloud" | "--oss"
            | "--local-provider" | "--profile" | "-p" | "--api-key" | "--auth" | "--config-dir") {
            return Err(Override);
        }
        let config = if arg == "-c" || arg == "--config" {
            Some(args.next().ok_or(Override)?.as_str())
        } else {
            arg.strip_prefix("--config=").or_else(|| arg.strip_prefix("-c").map(|s| s.trim_start_matches('=')))
        };
        if let Some(pair) = config {
            let key = pair.split('=').next().unwrap().trim().trim_matches(['"', '\'']);
            if matches!(key.split('.').next().unwrap(), "cli_auth_credentials_store" | "model_provider" | "model_providers"
                | "forced_chatgpt_workspace_id" | "forced_login_method" | "chatgpt_base_url" | "openai_base_url" | "profile") {
                return Err(Override);
            }
        }
    }
    if resume.is_some() { Err(Override) } else { Ok(()) }
}

pub(crate) fn bind(cli: CliKind, root: &Path, cfg: &mut PtySpawnConfig, personal_home: &Path, bucket: Option<&str>, resume: Option<&str>) -> Result<()> {
    if cfg.env.keys().any(|k| k.to_str().is_none_or(override_key))
        || cfg.personal
        || cfg.inherit == Inherit::Whole
        || cfg.env.get(OsStr::new("HOME")).is_none_or(|home| Path::new(home) != personal_home)
    {
        return Err(Override);
    }
    check_flags(cli, &cfg.argv, resume)?;
    if cli == CliKind::Codex {
        let at = cfg.argv.iter().position(|arg| arg == "--").unwrap_or(cfg.argv.len());
        if !cfg.argv[..at].iter().any(|arg| arg == "--no-daemon") {
            return Err(Override);
        }
        cfg.argv.splice(at..at, ["-c".into(), r#"cli_auth_credentials_store="file""#.into()]);
    }
    cfg.allow_token_pool = false;
    let mut env = cfg.environment();
    // (A name that can't be read can't be told from one of those: it isn't passed on.)
    env.retain(|k, _| k.to_str().is_some_and(|k| !override_key(k)));
    env.insert(variable(cli).into(), root.to_str().ok_or(Override)?.into());
    const BUCKET: &str = "OLO_ARMADA_QUOTA_BUCKET";
    env.remove(OsStr::new(BUCKET));
    if cli == CliKind::Antigravity {
        if let Some(name) = bucket.filter(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control)) {
            env.insert(BUCKET.into(), name.into());
        }
        for key in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME"] {
            env.remove(OsStr::new(key));
        }
        // An empty address lets the client look for a real keyring.
        env.insert("DBUS_SESSION_BUS_ADDRESS".into(), "unix:path=/dev/null".into());
    }
    cfg.inherit = Inherit::Nothing;
    cfg.env = env;
    Ok(())
}

pub(crate) fn skill_folder(cli: CliKind, root: &Path) -> PathBuf {
    if cli == CliKind::Antigravity { root.join(".agents/skills") } else { root.join("skills") }
}

fn configure(cli: CliKind, root: &Path, cfg: &mut PtySpawnConfig, store: &mut Store, carried: &[skills::Skill], bucket: Option<&str>) -> Result<()> {
    bind(cli, root, cfg, &store.home, bucket, None)?;
    if !super::PROGRAMS.contains(&cli) {
        return Err(Override);
    }
    let folder = skill_folder(cli, root);
    let parents = [folder.parent().ok_or(Override)?.to_owned(), folder.clone()];
    for path in parents.into_iter().chain(carried.iter().map(|skill| folder.join(skill.name))) {
        match fs::symlink_metadata(path) {
            Ok(m) if m.is_dir() => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => return Err(Override),
        }
    }
    skills::install_selected(&folder, carried).map_err(|_| Retry)?;
    store.managed(cli, root);
    Ok(())
}

// Asks a run's writer for a save. However often it is called before that
// save begins, it asks for one.
type Ask = dyn Fn() + Send + Sync;

// The pool's lease of a run's folder lasts as long as this connection,
// and the connection no longer than the Token Manager that serves it. An
// update or a restart of Token Manager ends it while the run goes on.
pub(crate) struct Lease {
    stream: Option<UnixStream>,
    // What to ask for again. Only a test's stand-in has none.
    run: Option<Leased>,
    ask: Option<Weak<Ask>>,
    // Dropped, it ends the watch for the connection's end.
    _watch: Option<UnixStream>,
}

struct Leased {
    cli: CliKind,
    generation: u64,
    id: String,
    operation: String,
    pool: PoolAt,
}

#[cfg(test)]
impl From<UnixStream> for Lease {
    fn from(stream: UnixStream) -> Self {
        Self { stream: Some(stream), run: None, ask: None, _watch: None }
    }
}

impl Lease {
    fn new(selection: &Selection<'_>, pool: &PoolAt, stream: Option<UnixStream>) -> Self {
        let &Selection { cli, generation, id, operation } = selection;
        Self { stream, run: Some(Leased { cli, generation, id: id.into(), operation: operation.into(), pool: pool.clone() }), ask: None, _watch: None }
    }

    fn send(&mut self, command: u8) -> Result<()> {
        for _ in 0..2 {
            if self.stream.is_none() {
                self.stream = Some(self.take_up()?);
                self.watch();
            }
            if let Some(stream) = &mut self.stream
                && stream.write_all(&[command]).is_ok()
                && let Ok(reply) = read_reply(stream)
            {
                return if reply["managed"] == "ok" { Ok(()) } else { Err(refusal(&reply)) };
            }
            // (A late answer on it would be taken for the next one's.)
            (self.stream, self._watch) = (None, None);
        }
        Err(Retry)
    }

    // The pool's record of the run (`.writer`) outlives the connection. It
    // keeps out every other run, sign-in, check and switch of this program,
    // and the pool gives the folder back only to the run it names. It then
    // compares the folder with the sign-in it saved last. If another one was
    // saved since, it answers with a conflict and writes nothing over it.
    fn take_up(&self) -> Result<UnixStream> {
        let run = self.run.as_ref().ok_or(Retry)?;
        let selection = Selection { cli: run.cli, generation: run.generation, id: &run.id, operation: &run.operation };
        let (stream, reply) = selection.manage(&run.pool)?;
        let program = run.cli.as_str();
        if reply["managed"] != "ok" {
            let why = refusal(&reply);
            tracing::warn!(program, ?why, "Token Manager did not give an account's folder back to its run.");
            return Err(why);
        }
        tracing::info!(program, "Took up an account's folder again after its connection to Token Manager ended.");
        Ok(stream)
    }

    // Until the folder is taken up again nobody can add an account. So
    // hear of the connection's end as it comes, and not at the next
    // change of a file.
    fn watch(&mut self) {
        self._watch = self.ask.clone().zip(self.stream.as_ref()).and_then(|(ask, stream)| {
            let stream = stream.try_clone().ok()?;
            let (watch, over) = UnixStream::pair().ok()?;
            thread::Builder::new().name("managed-lease".into()).spawn(move || {
                // (No event asked for: poll tells of an end all the same.)
                let end = |stream: &UnixStream| libc::pollfd { fd: stream.as_raw_fd(), events: 0, revents: 0 };
                let mut ends = [end(&stream), end(&over)];
                // SAFETY: both descriptors live through poll.
                while unsafe { libc::poll(ends.as_mut_ptr(), 2, -1) } < 0 {
                    if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                        return;
                    }
                }
                drop(stream);
                if ends[1].revents == 0 && let Some(ask) = ask.upgrade() {
                    ask();
                }
            }).ok()?;
            Some(watch)
        });
    }
}

// A parked writer keeps the original socket and its file watch until
// exec. If exec fails, dropping the copy wakes the original writer.
pub(crate) struct Parked {
    // None while Token Manager is away. The next daemon asks it for the
    // folder, as this one would have.
    stream: Option<UnixStream>,
    saved: Result<()>,
    _resume: mpsc::Sender<()>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WriterFile {
    fd: i32,
    device: u64,
    inode: u64,
    host: u32,
    uid: u32,
}

fn file_id(stream: &UnixStream) -> Result<(u64, u64)> {
    let fd = OwnedFd::from(stream.try_clone().map_err(|_| Uncertain)?);
    let meta = fs::File::from(fd).metadata().map_err(|_| Uncertain)?;
    Ok((meta.dev(), meta.ino()))
}

impl Parked {
    pub(crate) fn lend(&self) -> Result<WriterFile> {
        let Some(stream) = &self.stream else { return Ok(WriterFile { fd: -1, device: 0, inode: 0, host: 0, uid: 0 }) };
        let (device, inode) = file_id(stream)?;
        let (host, uid) = crate::endpoints::peer_cred(stream).ok_or(Uncertain)?;
        let fd = stream.as_raw_fd();
        Ok(WriterFile { fd, device, inode, host, uid })
    }

    /// Whether the folder was saved and its connection goes with it. An earlier build takes
    /// a run only with both. Where one is missing it ends, and every agent of the host with it.
    pub(crate) fn whole(&self) -> Result<()> {
        self.saved?;
        if self.stream.is_some() { Ok(()) } else { Err(Retry) }
    }

    // A parked stream is a private duplicate. Drop it if exec fails.
    pub(crate) fn inherit(&self) -> io::Result<()> {
        let Some(stream) = &self.stream else { return Ok(()) };
        let fd = stream.as_raw_fd();
        // SAFETY: the parked writer owns this descriptor until exec.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl WriterFile {
    // Check a duplicate first. A damaged handoff must never take or
    // close an unrelated descriptor in the new process.
    // SAFETY: the authenticated update must own the original descriptor,
    // which this method consumes on success.
    pub(crate) unsafe fn take(self) -> Result<UnixStream> {
        if self.fd < 3 {
            return Err(Uncertain);
        }
        // SAFETY: the kernel rejects a missing fd. Success creates one owned copy.
        let copy = unsafe { libc::fcntl(self.fd, libc::F_DUPFD_CLOEXEC, 3) };
        if copy < 0 {
            return Err(Uncertain);
        }
        // SAFETY: copy is the new descriptor above, owned only here.
        let check = unsafe { UnixStream::from_raw_fd(copy) };
        if file_id(&check)? != (self.device, self.inode) || crate::endpoints::peer_cred(&check) != Some((self.host, self.uid)) {
            return Err(Uncertain);
        }
        // SAFETY: the original and copy name the same inherited socket.
        // The daemon consumes its handoff once, before serving requests.
        unsafe { libc::close(self.fd) };
        Ok(check)
    }
}

impl Session {
    /// The writer's first event saves the folder. Where the inherited connection no longer
    /// serves, that asks the pool for the folder again, now or once the pool answers.
    ///
    /// # Safety
    /// The caller owns the writer descriptor named in the authenticated plan.
    pub(crate) unsafe fn adopt(engine: &Arc<crate::ArmadaEngine>, pool: &PoolAt, home: &Path, selection: Selection<'_>, writer: WriterFile) -> Result<Self> {
        let cli = selection.cli;
        // (Taken before anything can fail. Left open with nobody using it, it would keep
        // the pool from giving the folder to anyone.)
        // SAFETY: the caller has supplied its inherited descriptor.
        let stream = unsafe { writer.take() };
        let root = selection.root(pool, home)?;
        let lease = Lease::new(&selection, pool, stream.ok());
        let daemon = Arc::downgrade(engine);
        let pool = pool.clone();
        Session::observe(lease, cli, root, Cancel::new().map_err(|_| Retry)?, move |state| {
            if let Some(engine) = daemon.upgrade() {
                engine.writer_outcome(cli, state);
            }
        }, move || everyone_else(&pool))
    }

    pub(crate) fn park(&self) -> Result<Parked> {
        let (reply, receive) = mpsc::channel();
        self.events.try_send(Event::Park(reply)).map_err(|_| Busy)?;
        receive.recv_timeout(WITHIN).map_err(|_| Retry)
    }

    /// Token Manager may be back. Only a run without its connection asks it for the folder.
    pub(crate) fn look_again(&self) {
        if self.lost.load(SeqCst) && let Some(ask) = self.ask.upgrade() {
            ask();
        }
    }
}

enum Event {
    Files,
    Park(mpsc::Sender<Parked>),
    Finish(Left),
}

#[must_use]
pub(crate) struct Session {
    // Its callback has the one lasting hold of `ask`.
    watch: olo_watch::Watch,
    events: mpsc::SyncSender<Event>,
    worker: thread::JoinHandle<Result<()>>,
    ask: Weak<Ask>,
    lost: Arc<AtomicBool>,
    pub stop: Cancel,
}

impl Session {
    // Called on a worker after the supervised program and its children
    // have exited. Only an explicit finish may release this generation.
    // A lost session closes the socket, leaving the pool's marker intact.
    pub fn finish(self, left: Left) -> Result<()> {
        drop(self.watch);
        self.events.send(Event::Finish(left)).map_err(|_| Retry)?;
        self.worker.join().unwrap_or(Err(Uncertain))
    }
}

// The processes that can use a run's folder. Token Manager keeps the
// folder open on the run's behalf.
fn everyone_else(pool: &PoolAt) -> Result<Vec<i32>> {
    #[cfg(test)]
    { let _ = pool; Ok(Vec::new()) }
    #[cfg(not(test))]
    {
        let socket = pool.host().ok_or(Retry)?;
        let stream = moment(|| super::connect_to(&socket).map_err(|_| Retry))?;
        let (host, _) = crate::endpoints::peer_cred(&stream).ok_or(Uncertain)?;
        let mut pids = processes(&[])?;
        pids.retain(|&pid| pid != host as i32);
        Ok(pids)
    }
}

#[cfg(not(test))]
pub(crate) fn processes(roots: &[i32]) -> Result<Vec<i32>> {
    // These roots are the runs Armada started in this generation.
    // Other shells and wrappers can inherit its path as well.
    let mut pids = Vec::new();
    for &pid in roots {
        pids.push(pid);
        pids.extend(olo_armada_pty::tree::descendants(pid).into_iter().map(|(child, _)| child));
    }
    let known = pids.iter().copied().collect::<std::collections::HashSet<_>>();
    for entry in fs::read_dir("/proc").map_err(|_| Uncertain)? {
        if let Ok(pid) = entry.map_err(|_| Uncertain)?.file_name().to_string_lossy().parse::<i32>() && !known.contains(&pid) {
            pids.push(pid);
        }
    }
    Ok(pids)
}

pub(crate) struct Launch<'a> {
    pub selection: Selection<'a>,
    pub pool: &'a PoolAt,
    pub home: &'a Path,
    pub carried: &'a [skills::Skill],
    // Only the trustedWorkspaces file Armada made for this run.
    pub workspace: Option<&'a Path>,
    pub bucket: Option<&'a str>,
}

impl Launch<'_> {
    pub fn prepare(
        &self,
        engine: Arc<crate::ArmadaEngine>,
        mut cfg: PtySpawnConfig,
        mut store: Store,
        roots: Vec<i32>,
        stop: Cancel,
        report: impl Fn(State) + Send + 'static,
    ) -> io::Result<thread::JoinHandle<Result<(PtySpawnConfig, Store, Session)>>> {
        let Selection { cli, generation, id, operation } = self.selection;
        let (id, operation) = (id.to_owned(), operation.to_owned());
        let (pool, home, carried) = (self.pool.clone(), self.home.to_owned(), self.carried.to_vec());
        let workspace = self.workspace.map(Path::to_owned);
        let bucket = self.bucket.map(str::to_owned);
        thread::Builder::new().name("prepare-account".into()).spawn(move || {
            let selection = Selection { cli, generation, id: &id, operation: &operation };
            let launch = Launch { selection, pool: &pool, home: &home, carried: &carried, workspace: workspace.as_deref(), bucket: bucket.as_deref() };
            let socket = pool.host().ok_or(Retry)?;
            let install = |root: &Path, program: &Path| engine.install_status(cli, root, program);
            let daemon = Arc::downgrade(&engine);
            let outcome = move |state| {
                if let Some(daemon) = daemon.upgrade() {
                    daemon.writer_outcome(cli, state);
                }
                report(state);
            };
            let session = launch.prepare_with(&mut cfg, &mut store, stop.clone(), outcome, install, move || {
                let host = moment(|| super::connect_to(&socket).map_err(|_| Retry))?;
                let (pid, _) = crate::endpoints::peer_cred(&host).ok_or(Uncertain)?;
                #[cfg(not(test))]
                let mut pids = processes(&roots)?;
                #[cfg(test)]
                let mut pids = roots.clone();
                pids.retain(|&p| p != pid as i32);
                Ok(pids)
            })?;
            Ok((cfg, store, session))
        })
    }

    fn prepare_with(
        &self,
        cfg: &mut PtySpawnConfig,
        store: &mut Store,
        stop: Cancel,
        report: impl Fn(State) + Send + 'static,
        install: impl FnOnce(&Path, &Path) -> Result<()>,
        candidates: impl Fn() -> Result<Vec<i32>> + Send + 'static,
    ) -> Result<Session> {
        let cli = self.selection.cli;
        settings::check(cli, &cfg.argv, self.workspace)?;
        let root = self.selection.root(self.pool, self.home)?;
        let until = Some(Instant::now() + PATIENCE);
        if root.try_exists().map_err(|_| Uncertain)? {
            Users { root: &root, cli, left: Left::Recorded, until }.gone(&stop, &candidates, &report)?;
        }
        stop.wait(None)?;
        let stream = self.selection.open(self.pool, self.home, &stop, until, &candidates, &report)?;
        configure(cli, &root, cfg, store, self.carried, self.bucket)?;
        install(&root, cfg.init.as_deref().ok_or(Override)?)?;
        let lease = Lease::new(&self.selection, self.pool, Some(stream));
        Session::observe(lease, cli, root, Cancel::new().map_err(|_| Retry)?, report, candidates)
    }
}

impl Session {
    fn observe(
        mut lease: Lease,
        cli: CliKind,
        root: PathBuf,
        stop: Cancel,
        report: impl Fn(State) + Send + 'static,
        candidates: impl Fn() -> Result<Vec<i32>> + Send + 'static,
    ) -> Result<Self> {
        // agy keeps its sign-in in one of two files, and reads the unified
        // one while its marker in `.gemini` exists.
        let dirs = if cli == CliKind::Antigravity { vec![root.join(".gemini/antigravity-cli"), root.join(".gemini")] } else { vec![root.clone()] };
        // One queued read covers every change up to the start of that
        // read. Keep the other place free for the daemon's update.
        let (tx, rx) = mpsc::sync_channel(2);
        let events = tx.clone();
        let dirty = Arc::new(AtomicBool::new(false));
        let pending = dirty.clone();
        let changed: Arc<Ask> = Arc::new(move || {
            if !pending.swap(true, SeqCst) {
                let _ = tx.try_send(Event::Files);
            }
        });
        let ask = Arc::downgrade(&changed);
        let names = &["auth.json", ".credentials.json", ".claude.json", "antigravity-oauth-token", "antigravity-oauth-token-unified", "antigravity-unified-session"];
        let first = changed.clone();
        let watch = olo_watch::watch_dir_entries(dirs, names, move |_| changed()).ok_or(Uncertain)?;
        // Cover the gap before the watch was installed.
        first();
        drop(first);

        lease.ask = Some(ask.clone());
        lease.watch();
        let lost = Arc::new(AtomicBool::new(lease.stream.is_none()));
        let (gone, held) = (lost.clone(), stop.clone());
        let worker = thread::Builder::new().name("managed-writer".into()).spawn(move || {
            let left = loop {
                match rx.recv().map_err(|_| Uncertain)? {
                    Event::Files => {
                        dirty.store(false, SeqCst);
                        stop.wait(None)?;
                        report(lease.send(b'S').err().unwrap_or(Saved));
                        gone.store(lease.stream.is_none(), SeqCst);
                    }
                    Event::Park(reply) => {
                        let (resume, wake) = mpsc::channel();
                        // (What can't be saved now is still in the folder for
                        // the next daemon to save.)
                        let saved = stop.wait(None).and_then(|()| lease.send(b'S'));
                        if let Err(state) = saved {
                            report(state);
                        }
                        gone.store(lease.stream.is_none(), SeqCst);
                        let stream = lease.stream.as_ref().and_then(|stream| stream.try_clone().ok());
                        let _ = reply.send(Parked { stream, saved, _resume: resume });
                        // On exec the next daemon watches and reads again.
                        // On abort, continue with any queued file event.
                        let _ = wake.recv();
                    }
                    Event::Finish(left) => break left,
                }
            };
            let result = Users { root: &root, cli, left, until: None }.gone(&stop, &candidates, &report)
                .and_then(|()| stop.wait(None))
                .and_then(|()| lease.send(b'F'));
            report(result.err().unwrap_or(State::Released));
            result
        }).map_err(|_| Uncertain)?;
        Ok(Session { watch, events, worker, ask, lost, stop: held })
    }
}

#[cfg(test)]
mod pidfd_tests {
    use super::*;

    // Only this test thread gets the older kernel's reply, at the next open.
    thread_local! {
        pub(super) static PIDFD_FAILURE: std::cell::Cell<Option<Box<dyn FnOnce() -> i32>>> = const { std::cell::Cell::new(None) };
    }

    fn check(pid: i32) -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        wait_for_writers(dir.path(), CliKind::Codex, &Cancel::new().unwrap(), &|| Ok(vec![pid]), &|_| panic!("an unpinned writer was followed"))
    }

    #[test]
    fn a_writer_that_exits_during_pidfd_open_does_not_block_the_save() {
        let mut child = olo_armada_proto::fds::command("/bin/true").env_clear().spawn().unwrap();
        let pid = child.id() as i32;
        PIDFD_FAILURE.set(Some(Box::new(move || {
            assert!(child.wait().unwrap().success());
            libc::EINVAL
        })));
        assert_eq!(check(pid), Ok(()));
    }

    #[test]
    fn a_program_that_ended_and_was_not_waited_for_does_not_block_the_save() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("4-000000000000000a");
        fs::create_dir(&root).unwrap();
        // The run is unfinished, so every process that can be one of its own counts.
        fs::write(dir.path().join(".writer"), b"run").unwrap();
        let mut child = olo_armada_proto::fds::command("/bin/true").env_clear().spawn().unwrap();
        let pid = child.id() as i32;
        let stop = Cancel::new().unwrap();
        stop.wait(Some(&process(pid).unwrap())).unwrap();
        let result = wait_for_writers(&root, CliKind::Codex, &stop, &|| Ok(vec![pid]), &|_| panic!("it waited for a program that had ended"));
        child.wait().unwrap();
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn a_live_thread_refused_a_pidfd_still_blocks_the_save() {
        thread::spawn(|| {
            // SAFETY: gettid returns the calling thread's number.
            let tid = unsafe { libc::gettid() };
            assert_ne!(tid, std::process::id() as i32);
            for code in [libc::EINVAL, libc::ENOSYS, libc::EPERM, libc::ENOENT] {
                PIDFD_FAILURE.set(Some(Box::new(move || code)));
                assert_eq!(check(tid), Err(Uncertain), "a live thread was skipped on error {code}");
            }
        })
        .join()
        .unwrap();
    }
}

#[cfg(test)]
#[path = "managed_tests.rs"]
mod tests;

impl PoolAt {
    // The host alone creates the staging folder. A disconnected client
    // cannot publish it. A lost final reply is reconciled by reopening the
    // same operation, including both sign-in revisions.
    pub(crate) fn switch_native(
        &self, cli: CliKind, generation: u64, change: &crate::db::handoff::change::Switch,
        home: &Path, verify: impl FnOnce(&Path) -> Result<()>, publish: impl FnOnce(&mut UnixStream) -> Result<()>,
    ) -> Result<()> {
        let target = Selection { cli, generation: generation.checked_add(1).ok_or(Conflict)?, id: &change.to.id, operation: &change.operation };
        let root = target.root(self, home)?;
        if !valid_id(&change.from.id) || change.from.id == change.to.id || generation == 0 { return Err(Conflict) }
        let request = json!({"do":"native_switch", "change":{
            "provider":cli.as_str(), "generation":generation, "operation":change.operation, "from":change.from, "to":change.to
        }});
        let mut socket = super::connect_to(self.host().ok_or(Retry)?).map_err(|_| Retry)?;
        socket.set_read_timeout(Some(WITHIN)).map_err(|_| Retry)?;
        socket.set_write_timeout(Some(WITHIN)).map_err(|_| Retry)?;
        writeln!(socket, "{request}").map_err(|_| Retry)?;
        let mut answer = read_reply(&socket)?;
        if answer["managed"] == "staged" {
            verify(&root)?;
            publish(&mut socket)?;
            answer = read_reply(&socket)?;
        }
        if answer["managed"] != "ok" { return Err(refusal(&answer)) }
        let current = self.roster(cli)?;
        if current.generation != target.generation || current.active()? != &change.to { return Err(Conflict) }
        Ok(())
    }
}

// Some agy builds reopen the latest conversation without a resume flag.
// A fresh assignment must never reach an old conversation, so the folder a
// change publishes has none. (An agent that starts there again, or returns to
// its own account, finds its earlier ones. Its run is only ever recorded with
// one made since it started, `conversations::find`.)
pub(crate) fn empty_conversations(root: &Path) -> Result<()> {
    let mut base = root.to_owned();
    for name in [".gemini","antigravity-cli"] {
        base.push(name);
        match base.symlink_metadata() {
            Ok(meta) if meta.is_dir() => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            _ => return Err(Override),
        }
    }
    for name in ["brain","conversations"] {
        let path = base.join(name);
        match path.symlink_metadata() {
            Ok(meta) if meta.is_dir() && path.read_dir().map_err(|_| Override)?.next().is_none() => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => return Err(Override),
        }
    }
    Ok(())
}

pub(crate) fn can_move(m: &olo_armada_proto::AgentManifest) -> bool {
    let args = crate::harness::build_spawn_argv(m, None);
    !m.env.keys().chain(&m.env_strip).any(|k| override_key(k) || k.eq_ignore_ascii_case("HOME"))
        && check_flags(m.cli, &args, None).is_ok() && check_settings(m.cli, &args, None).is_ok()
}

// Linux hides exe for processes that disallow dumps. Only the first
// argument names the program. Its other arguments may name any client.
fn matches_client(dir: &Path, cli: CliKind, program: &fs::Metadata, executable: io::Result<fs::Metadata>) -> io::Result<bool> {
    match executable {
        Ok(exe) => Ok((program.dev(), program.ino()) == (exe.dev(), exe.ino())),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            let mut name = Vec::new();
            BufReader::new(fs::File::open(dir.join("cmdline"))?).read_until(0, &mut name)?;
            let first = name.strip_suffix(&[0]).unwrap_or(&name);
            Ok(first.rsplit(|b| *b == b'/').next() == Some(cli.as_str().as_bytes()))
        }
        Err(e) => Err(e),
    }
}

// A personal client can be between requests when the proxy is drained.
// Wait on its process descriptor even when the pool reports no traffic.
#[cfg(not(test))]
pub(crate) fn other_clients(bin: &Path, cli: CliKind, owned: &std::collections::HashSet<i32>) -> Result<Vec<i32>> {
    let mut clients = Vec::new();
    let program = fs::metadata(bin).map_err(|_| Incomplete)?;
    // SAFETY: geteuid has no preconditions.
    let user = unsafe { libc::geteuid() };
    for pid in processes(&[])? {
        if owned.contains(&pid) || pid == std::process::id() as i32 { continue }
        let dir = PathBuf::from(format!("/proc/{pid}"));
        let inspect = || -> io::Result<bool> {
            if dir.metadata()?.uid() != user { return Ok(false) }
            if fs::read_to_string(dir.join("comm"))?.trim() == cli.as_str() { return Ok(true) }
            matches_client(&dir, cli, &program, fs::metadata(dir.join("exe")))
        };
        match inspect() {
            Ok(true) => clients.push(pid),
            Ok(false) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) => {}
            Err(_) => return Err(Uncertain),
        }
    }
    Ok(clients)
}
