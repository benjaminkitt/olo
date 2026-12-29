//! A drag's or the clipboard's promise: items offered that aren't on this computer yet (a
//! host's, from Armada's File Manager), made where they are dropped or pasted. This is BeOS's
//! negotiated drag (`B_SIMPLE_DATA` with a promise to make the files once the drop
//! names a folder), done over a socket of the dragging app's own.
//!
//! The dragging app offers [`MIME`]: an [`Offer`] naming its socket, a token, and the
//! items. The app the items are dropped on sends a [`claim`] with the folder they go to;
//! the dragging app says whether it takes it on ([`Promise`]'s `kept`), and once the
//! claimant, still there, has said to go on, makes them there with its own progress. A
//! claimant that gave up waiting never says so, and nothing is made behind its back. Only
//! the same account reaches the socket and it is asked only while a promise is live:
//!
//! - The socket is in a folder of its own, `olo-promise` in the runtime folder, which
//!   must be the account's and private (never `/tmp` or another shared folder): the
//!   runtime folder and `olo-promise` are checked to be the account's alone, opened
//!   without following a link, before the socket is made, and the socket is `0600`.
//! - Each connection's peer is checked to be the same account (`SO_PEERCRED`).
//! - A token is 256 random bits. A drag's or a Cut's is good for one claim, held under the
//!   promises' lock as it is checked, so two claims never both get it, and good again where
//!   nothing came of that claim. A Copy's is good till the next Cut or Copy, as copied files
//!   are pasted as often as a person likes. Its maker holds one while it moves the items
//!   itself ([`hold`]), and says when it is kept ([`Held::use_up`]). Each ends after its
//!   time ([`Of::lasts`]) or when the next of its kind replaces it, all under that lock.
//! - A claim's folder must be a full path with nothing to resolve (no `.`, `..`, empty
//!   part or NUL), or the token is spent; and a folder now, which this account can make
//!   things in, or the claim is refused and the token good again. It goes as its own bytes:
//!   a folder's name needn't be UTF-8.
//! - The socket's thread runs only while a promise is live; with none left, it ends and
//!   the socket is removed. It clears what programs that ended left there, before it takes
//!   a claim. Each claim has a thread of its own (at most [`MOST_ASKING`] at a time), so one
//!   that says nothing, or is of a folder on a disk that doesn't answer, holds up no other.
//!   The latter is one of them till the disk does, though its claimant was refused long before.

use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::{DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, mpsc};
use std::time::{Duration, Instant};

use olo_sync::Mutex;
use serde::{Deserialize, Serialize};

/// What a drag offers its promise as.
pub const MIME: &str = "application/x-olo-promise";

/// What a promise is of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Of {
    /// A drag: kept once, where it is dropped.
    Drag,
    /// Items cut: kept once, as a paste moves them.
    Cut,
    /// Items copied: kept at every paste.
    Copy,
}

impl Of {
    /// How long one is good for.
    fn lasts(self) -> Duration {
        match self {
            Of::Drag => Duration::from_secs(10 * 60),
            Of::Cut | Of::Copy => Duration::from_secs(24 * 60 * 60),
        }
    }

    /// Whether the next promise, of `next`, replaces this one: a drag's the last drag's, the
    /// clipboard's what the clipboard had.
    fn replaced_by(self, next: Of) -> bool {
        (self == Of::Drag) == (next == Of::Drag)
    }
}

/// The longest claim read: a token, and the longest path there is as a list of its bytes.
const MAX_CLAIM: u64 = 32 * 1024;
/// How long a claimant may take to say its claim, and the promiser to answer it.
const CLAIM_WAIT: Duration = Duration::from_secs(10);
/// How long a claim's folder may take to say what it is: less than its claimant waits.
const FOLDER_WAIT: Duration = Duration::from_secs(8);
/// How many claims are answered at once, or have a folder still being asked about: one more is
/// let go unanswered.
const MOST_ASKING: usize = 16;
/// What the claimant says once it has heard its claim is taken on.
const GO: &[u8] = b"go\n";

/// What a drag's [`MIME`] holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    pub v: u32,
    /// The dragging app's socket.
    pub socket: PathBuf,
    /// This promise's token: 64 hex digits.
    pub token: String,
    /// Where the items are from, as a person knows it (a host's name).
    pub from: String,
    pub items: Vec<Offered>,
}

/// An item promised.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offered {
    pub name: String,
    #[serde(default)]
    pub folder: bool,
    #[serde(default)]
    pub size: Option<u64>,
}

impl Offer {
    /// The offer in a drag's data, if it is one this build reads.
    pub fn read(bytes: &[u8]) -> Option<Offer> {
        serde_json::from_slice::<Offer>(bytes).ok().filter(|o| o.v == 1 && o.token.len() == 64 && o.token.bytes().all(|b| b.is_ascii_hexdigit()) && o.socket.is_absolute())
    }
}

#[derive(Serialize, Deserialize)]
struct ClaimLine {
    token: String,
    /// The folder's path, its own bytes.
    dest: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
struct Answer {
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// A promise claimed: the folder the items were dropped in. Its maker takes it on or
/// refuses it, and makes the items there itself. One dropped with neither is heard by the
/// claimant as gone, and its token is good again.
pub struct Claim {
    pub dest: PathBuf,
    stream: UnixStream,
    held: Held,
}

impl Claim {
    /// Taken on: `go` is called, on a thread of its own, once the claimant has heard so and
    /// said to go on. Never where it gave up waiting, or the promise has ended since. It is
    /// given the token: no other claim has one good for one till that is let go, and none
    /// after it is used up.
    pub fn take_on(self, go: impl FnOnce(Held) + Send + 'static) {
        let Claim { mut stream, held, .. } = self;
        let _ = std::thread::Builder::new().name("olo-promise-go".into()).spawn(move || {
            let mut said = [0; GO.len()];
            let heard = say(&mut stream, &Answer { ok: true, error: None }).is_ok() && stream.read_exact(&mut said).is_ok() && said == *GO;
            if heard && held.is_live() {
                go(held);
            }
        });
    }

    /// Refused, and why, in words for a person (none: it has gone).
    pub fn refuse(mut self, why: Option<String>) {
        let _ = say(&mut self.stream, &Answer { ok: false, error: why });
    }
}

fn say(to: &mut UnixStream, answer: &Answer) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(answer)?;
    line.push(b'\n');
    to.write_all(&line)
}

/// A token as one claim has it: a drag's or a Cut's is no other's meanwhile, and good again
/// once this is let go.
pub struct Held {
    token: String,
}

impl Held {
    /// Whether the promise is still there to keep.
    fn is_live(&self) -> bool {
        SERVER.lock().unwrap_or_else(|e| e.into_inner()).promises.contains_key(&self.token)
    }

    /// The claim is kept, so a token good for one is gone. Whether the promise was still
    /// there to keep.
    pub fn use_up(self) -> bool {
        let promises = &mut SERVER.lock().unwrap_or_else(|e| e.into_inner()).promises;
        match promises.get(&self.token).map(|live| live.of) {
            Some(Of::Copy) => true,
            Some(_) => promises.remove(&self.token).is_some(),
            None => false,
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(live) = SERVER.lock().unwrap_or_else(|e| e.into_inner()).promises.get_mut(&self.token) {
            live.claimed = false;
        }
    }
}

/// The promise of `token` held by its maker, which moves the items itself: no claim has it
/// meanwhile. None where a claim has it now, or it has gone.
pub fn hold(token: &str) -> Option<Held> {
    let promises = &mut SERVER.lock().unwrap_or_else(|e| e.into_inner()).promises;
    let live = promises.get_mut(token).filter(|live| live.until > Instant::now() && !live.claimed)?;
    live.claimed = live.of != Of::Copy;
    Some(Held { token: token.to_owned() })
}

type Kept = Arc<dyn Fn(Claim) + Send + Sync>;

struct Live {
    kept: Kept,
    until: Instant,
    of: Of,
    /// A claim good for one is being answered.
    claimed: bool,
}

#[derive(Default)]
struct Server {
    promises: HashMap<String, Live>,
    /// The socket while its thread runs.
    socket: Option<PathBuf>,
}

static SERVER: LazyLock<Mutex<Server>> = LazyLock::new(Mutex::default);

/// A promise made: its offer to put in a drag or on the clipboard. Dropping it doesn't end
/// the promise (the drop comes after the drag is let go).
pub struct Promise {
    pub offer: Offer,
}

/// The folder promises' sockets are in, made the account's alone where it isn't there:
/// none where the runtime folder isn't the account's and private, or the folder there
/// isn't.
fn socket_dir() -> Option<(PathBuf, std::fs::File)> {
    #[cfg(test)]
    let runtime = tests::RUNTIME.get().cloned().unwrap_or_else(olo_xdg::runtime_dir);
    #[cfg(not(test))]
    let runtime = olo_xdg::runtime_dir();
    // SAFETY: getuid can't fail.
    let uid = unsafe { libc::getuid() };
    let private = |path: &Path| {
        let dir = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path).ok()?;
        let m = dir.metadata().ok()?;
        (m.is_dir() && m.uid() == uid && m.mode() & 0o077 == 0).then_some(dir)
    };
    if !runtime.is_absolute() {
        return None;
    }
    private(&runtime)?;
    let dir = runtime.join("olo-promise");
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
    let held = private(&dir)?;
    Some((dir, held))
}

/// The sockets of programs that ended with a promise live, cleared from `dir`: each is named
/// for its program and its first token (`PID-16 hex digits.sock`). Anything else stays.
fn clear_ended(dir: &Path) {
    let of_program = |name: &str| {
        let (pid, token) = name.strip_suffix(".sock")?.split_once('-')?;
        (token.len() == 16 && token.bytes().all(|b| b.is_ascii_hexdigit())).then(|| pid.parse::<u32>().ok())?
    };
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let pid = entry.file_name().to_str().and_then(of_program).filter(|_| entry.file_type().is_ok_and(|kind| kind.is_socket()));
        if pid.is_some_and(|pid| !Path::new(&format!("/proc/{pid}")).exists()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// A promise of `items` from `from` (as a person knows it): `kept` takes each claim. None
/// where there's no private folder for its socket.
pub fn promise(of: Of, from: &str, items: Vec<Offered>, kept: impl Fn(Claim) + Send + Sync + 'static) -> Option<Promise> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).ok()?;
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let mut server = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let socket = match &server.socket {
        Some(socket) => socket.clone(),
        None => {
            let (dir, held) = socket_dir()?;
            let pid = std::process::id();
            let name = format!("{pid}-{}.sock", &token[..16]);
            let direct = dir.join(&name);
            // Linux has room for 107 bytes before the terminating NUL.
            // Keep the private folder open for a longer path. The claimant
            // needs this process's descriptor, even in an older Tracker.
            let pin = (direct.as_os_str().as_bytes().len() > 107).then_some(held);
            let socket = match &pin {
                Some(folder) => PathBuf::from(format!("/proc/{pid}/fd/{}/{name}", folder.as_raw_fd())),
                None => direct.clone(),
            };
            let _ = std::fs::remove_file(&socket);
            let listener = UnixListener::bind(&socket).ok()?;
            // (Never waited on in `accept`: a claimant gone since `poll` said it was there
            // would hold the thread past the last promise's end.)
            if listener.set_nonblocking(true).is_err() || std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).is_err() {
                let _ = std::fs::remove_file(&socket);
                return None;
            }
            let path = socket.clone();
            // (What ended programs left is cleared there, and not where the promise is made: a
            // window's own thread.)
            let serving = move || {
                let _pin = pin;
                clear_ended(&dir);
                serve(listener, path)
            };
            if std::thread::Builder::new().name("olo-promise".into()).spawn(serving).is_err() {
                let _ = std::fs::remove_file(&direct);
                return None;
            }
            server.socket = Some(socket.clone());
            socket
        }
    };
    server.promises.retain(|_, live| !live.of.replaced_by(of));
    server.promises.insert(token.clone(), Live { kept: Arc::new(kept), until: Instant::now() + of.lasts(), of, claimed: false });
    Some(Promise { offer: Offer { v: 1, socket, token, from: from.to_owned(), items } })
}

/// The socket's thread: claims taken till no promise is live, then the socket removed.
fn serve(listener: UnixListener, path: PathBuf) {
    loop {
        // (Waits for a claim or the next promise's end, nothing in between.)
        let next_end = {
            let mut server = SERVER.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            server.promises.retain(|_, live| live.until > now);
            match server.promises.values().map(|live| live.until).min() {
                Some(until) => until,
                None => {
                    server.socket = None;
                    let _ = std::fs::remove_file(&path);
                    return;
                }
            }
        };
        let wait = next_end.saturating_duration_since(Instant::now());
        let mut fds = [libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
        // SAFETY: one pollfd of ours.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 1, i32::try_from(wait.as_millis()).unwrap_or(i32::MAX).max(1)) };
        if ready <= 0 {
            continue;
        }
        let Ok((stream, _)) = listener.accept() else { continue };
        let Some(asking) = Asking::begin() else { continue };
        let _ = std::thread::Builder::new().name("olo-promise-ask".into()).spawn(move || {
            take(stream, &Arc::new(asking));
        });
    }
}

/// How many claims are being answered.
static ASKING: AtomicUsize = AtomicUsize::new(0);

/// A claim being answered, or whose folder is still being asked about, one of
/// [`MOST_ASKING`].
struct Asking;

impl Asking {
    fn begin() -> Option<Asking> {
        ASKING.try_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < MOST_ASKING).then_some(n + 1)).ok().map(|_| Asking)
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        ASKING.fetch_sub(1, Ordering::AcqRel);
    }
}

/// One claim, from a connection: the peer checked, the token taken, the folder checked. It is
/// `asking` till the last thread for it has ended.
fn take(stream: UnixStream, asking: &Arc<Asking>) {
    // SAFETY: getuid can't fail.
    let uid = unsafe { libc::getuid() };
    if peer_uid(&stream) != Some(uid) {
        return;
    }
    let _ = stream.set_read_timeout(Some(CLAIM_WAIT));
    let _ = stream.set_write_timeout(Some(CLAIM_WAIT));
    let Ok(mut answer) = stream.try_clone() else { return };
    // (With no reason: the claimant says it has gone.)
    let mut refuse_for = |error| drop(say(&mut answer, &Answer { ok: false, error }));
    let mut refuse = || refuse_for(None);
    // (The claimant says no more till it is answered: nothing it says is lost in this.)
    let mut line = Vec::new();
    if BufReader::new(&stream).take(MAX_CLAIM).read_until(b'\n', &mut line).is_err() || !line.ends_with(b"\n") {
        return refuse();
    }
    let Ok(claim) = serde_json::from_slice::<ClaimLine>(&line) else { return refuse() };
    let dest = PathBuf::from(std::ffi::OsString::from_vec(claim.dest));
    // (Held under the lock as it is checked, where it is good for one claim: one gets it.)
    let kept = {
        let promises = &mut SERVER.lock().unwrap_or_else(|e| e.into_inner()).promises;
        promises.get_mut(&claim.token).filter(|live| live.until > Instant::now() && !live.claimed).map(|live| {
            live.claimed = live.of != Of::Copy;
            live.kept.clone()
        })
    };
    let Some(kept) = kept else { return refuse() };
    let held = Held { token: claim.token };
    if !plain(&dest) {
        held.use_up();
        return refuse();
    }
    // (Asked on a thread of its own, which a disk that doesn't answer may hold for as long as
    // it likes: nothing came of the claim then, nor where the folder is gone or can't be
    // written.)
    let (tell, said) = mpsc::channel();
    let (asked, still) = (dest.clone(), asking.clone());
    let asks = std::thread::Builder::new().name("olo-promise-folder".into()).spawn(move || {
        let _still = still;
        let _ = tell.send(can_make_in(&asked));
    });
    match asks.map_err(|_| None).and_then(|_| said.recv_timeout(FOLDER_WAIT).unwrap_or(Err(None))) {
        Ok(()) => kept(Claim { dest, stream, held }),
        Err(why) => {
            drop(held);
            refuse_for(why);
        }
    }
}

/// Whether things can be made in folder `dest`: if not, why, in words for a person (none: it
/// isn't there).
fn can_make_in(dest: &Path) -> Result<(), Option<String>> {
    #[cfg(test)]
    tests::answers(dest);
    let writable = || {
        let path = std::ffi::CString::new(dest.as_os_str().as_bytes())?;
        // SAFETY: a path held through the call.
        match unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::W_OK | libc::X_OK, libc::AT_EACCESS) } {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    };
    let asked = std::fs::metadata(dest).and_then(|m| if m.is_dir() { writable() } else { Err(std::io::ErrorKind::NotADirectory.into()) });
    let name = dest.file_name().unwrap_or(dest.as_os_str()).to_string_lossy();
    asked.map_err(|e| match e.kind() {
        std::io::ErrorKind::PermissionDenied => Some(crate::tr!("You don’t have permission to change “{}”.", name)),
        std::io::ErrorKind::ReadOnlyFilesystem => Some(crate::tr!("“{}” is on a read-only disk.", name)),
        _ => None,
    })
}

/// Whether `dest` is a full path with nothing to resolve in it.
fn plain(dest: &Path) -> bool {
    dest.is_absolute()
        && !dest.as_os_str().as_bytes().contains(&0)
        && !dest.as_os_str().as_bytes().windows(2).any(|w| w == b"//")
        && dest.components().all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
        && !dest.as_os_str().as_bytes().split(|&b| b == b'/').any(|p| p == b"." || p == b"..")
}

fn peer_uid(stream: &UnixStream) -> Option<u32> {
    // SAFETY: a ucred filled by the kernel, its length said.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let got = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) };
    (got == 0).then_some(cred.uid)
}

/// Why a promise wasn't kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unkept {
    /// It has gone: its time is over, another replaced it, or its app has ended.
    Gone,
    /// The app it is from said why not, in words for a person.
    Said(String),
}

/// The items `offer` promises made in folder `dest`, as the app dropped on asks it: the
/// dragging app says it takes it on, or why not, and is told to go on. It makes them with
/// its own progress; nothing here waits for that.
pub fn claim(offer: &Offer, dest: &Path) -> Result<(), Unkept> {
    let mut stream = UnixStream::connect(&offer.socket).map_err(|_| Unkept::Gone)?;
    // SAFETY: getuid can't fail.
    if peer_uid(&stream) != Some(unsafe { libc::getuid() }) {
        return Err(Unkept::Gone);
    }
    let _ = stream.set_read_timeout(Some(CLAIM_WAIT));
    let _ = stream.set_write_timeout(Some(CLAIM_WAIT));
    let mut line = serde_json::to_vec(&ClaimLine { token: offer.token.clone(), dest: dest.as_os_str().as_bytes().to_vec() }).map_err(|_| Unkept::Gone)?;
    line.push(b'\n');
    stream.write_all(&line).map_err(|_| Unkept::Gone)?;
    let mut said = Vec::new();
    BufReader::new(&stream).take(MAX_CLAIM).read_until(b'\n', &mut said).map_err(|_| Unkept::Gone)?;
    let answer: Answer = serde_json::from_slice(&said).map_err(|_| Unkept::Gone)?;
    if !answer.ok {
        return Err(answer.error.map_or(Unkept::Gone, Unkept::Said));
    }
    stream.write_all(GO).map_err(|_| Unkept::Gone)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HANG_GUARD: Duration = Duration::from_secs(75);

    /// The runtime folder the tests' promises use: one of their own, private.
    pub(super) static RUNTIME: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

    /// A folder on a disk that doesn't answer till this is none, and how many times it has been
    /// asked.
    static STALLED: Mutex<Stalled> = Mutex::new((None, 0));
    static ANSWERS: olo_sync::Condvar = olo_sync::Condvar::new();
    type Stalled = (Option<PathBuf>, usize);

    pub(super) fn answers(dest: &Path) {
        let mut stalled = STALLED.lock().unwrap();
        if stalled.0.as_deref() == Some(dest) {
            stalled.1 += 1;
            ANSWERS.notify_all();
            drop(ANSWERS.wait_timeout_while(stalled, HANG_GUARD, |stalled| stalled.0.is_some()));
        }
    }

    /// `folder` stalls from now (none: every one that does answers).
    fn stall(folder: Option<PathBuf>) {
        *STALLED.lock().unwrap() = (folder, 0);
        ANSWERS.notify_all();
    }

    /// Once the stalled folder has been asked `times` times.
    fn asked_times(times: usize) {
        let (stalled, late) = ANSWERS.wait_timeout_while(STALLED.lock().unwrap(), HANG_GUARD, |stalled| stalled.1 < times).unwrap();
        assert!(!late.timed_out(), "the stalled folder was asked {} times", stalled.1);
    }

    fn made(of: Of, dest: std::sync::mpsc::Sender<PathBuf>) -> Promise {
        promise(of, "host", vec![Offered { name: "a".into(), folder: false, size: Some(1) }], move |claim| {
            let (dest, to) = (dest.clone(), claim.dest.clone());
            claim.take_on(move |held| {
                held.use_up();
                drop(dest.send(to));
            });
        })
        .expect("a private runtime folder takes a promise")
    }

    #[test]
    fn another_process_can_claim_a_promise_from_a_long_runtime_path() {
        let thread = std::thread::current();
        let test = thread.name().unwrap();
        let claimant = crate::test_invocation::Invocation { marker: "OLO_TEST_CLAIM", test, args: &["--exact", test, "--nocapture"] };
        if claimant.is_child() {
            let offer = Offer::read(std::env::var_os("OLO_TEST_OFFER").unwrap().as_bytes()).unwrap();
            assert_eq!(claim(&offer, &std::env::current_dir().unwrap()), Ok(()));
            return;
        }

        // The server and its runtime folder belong to this test alone.
        crate::test_language::in_language("en", || {
            let scratch = crate::test_dir::new("promise");
            let runtime = scratch.path().join("session-".repeat(14));
            std::fs::DirBuilder::new().mode(0o700).create(&runtime).unwrap();
            RUNTIME.set(runtime.clone()).unwrap();
            let (tx, kept) = mpsc::channel();
            let drag = made(Of::Drag, tx);
            let socket = drag.offer.socket.canonicalize().unwrap();
            assert_eq!(socket.parent().unwrap(), runtime.join("olo-promise").canonicalize().unwrap());
            assert_eq!(socket.metadata().unwrap().mode() & 0o777, 0o600);
            let offer = serde_json::to_string(&drag.offer).unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.env_clear().current_dir(scratch.path()).env("OLO_TEST_OFFER", offer);
            let mut child = claimant.prepare(&mut command).spawn().unwrap();
            assert!(crate::test_child::wait(&mut child, Instant::now() + HANG_GUARD).success());
            assert_eq!(kept.recv_timeout(HANG_GUARD).unwrap(), scratch.path().canonicalize().unwrap());
        });
    }

    /// A drag's promise is kept once, for its token, into a plain folder only: a wrong token
    /// leaves it be, a claim through `..` uses it up unkept, a token is never taken twice,
    /// and a runtime folder others can reach gets no socket at all. A Copy's is kept at
    /// each paste till the next Copy, and what is copied leaves a drag's be. A claimant that
    /// goes before it hears its claim is taken on has nothing made for it, and what was cut
    /// is still there to paste, in a folder whose name isn't UTF-8 too; so is one claimed into
    /// a folder that has gone, that can't be written, or whose disk doesn't answer, and neither
    /// that one nor a program that says nothing holds up another claim. As many as may be
    /// asked about at once are, and no more, for as long as the disk doesn't answer. (Faults: it
    /// was made there all the same, the Cut spent; that folder was refused; a missing one spent
    /// the Cut; one that can't be written was taken on; every other promise waited for a stalled
    /// one; each paste into it left another thread that waited.)
    #[test]
    fn a_promise_is_claimed_once_by_its_token_into_a_plain_folder() {
        // (In a program of its own: another test here changes this one's language as it runs.)
        crate::test_language::in_language("en", claimed_once);
    }

    fn claimed_once() {
        let scratch = crate::test_dir::new("promise");
        // (Its socket's path by the folder's descriptor: a socket's is 107 bytes at most,
        // and a test's own folder can be longer than the account's runtime folder is.)
        let held = std::fs::File::open(scratch.path()).unwrap();
        let runtime = PathBuf::from(format!("/proc/self/fd/{}/run", held.as_raw_fd()));
        let dest = scratch.path().join("dest");
        std::fs::DirBuilder::new().mode(0o700).create(&runtime).unwrap();
        std::fs::create_dir(&dest).unwrap();
        RUNTIME.set(runtime.clone()).unwrap();
        let (tx, kept) = std::sync::mpsc::channel();

        // (A socket of a program that has ended, whose number none has: cleared, and nothing
        // else that is there.)
        let sockets = runtime.join("olo-promise");
        std::fs::DirBuilder::new().mode(0o700).create(&sockets).unwrap();
        let [ended, named, file] = ["4294967295-0123456789abcdef.sock", "4294967295-notes.sock", "4294967295-0123456789abcde0.sock"].map(|name| sockets.join(name));
        drop((UnixListener::bind(&ended).unwrap(), UnixListener::bind(&named).unwrap()));
        std::fs::write(&file, "").unwrap();
        let first = made(Of::Drag, tx.clone());
        let offer = Offer::read(&serde_json::to_vec(&first.offer).unwrap()).expect("the offer reads back");
        assert!(offer.socket.starts_with(runtime.join("olo-promise")));
        let wrong = Offer { token: "0".repeat(64), ..offer.clone() };
        assert_eq!(claim(&wrong, &dest), Err(Unkept::Gone), "a wrong token was taken");
        // (Cleared before the first claim is answered.)
        assert_eq!((ended.exists(), named.exists(), file.exists()), (false, true, true), "an ended program’s socket stayed, or more went");
        assert!(claim(&offer, &dest.join("..").join("dest")).is_err(), "a folder through “..” was taken");
        assert!(claim(&offer, &dest).is_err(), "a used token was taken again");

        let second = made(Of::Drag, tx.clone());
        assert_eq!(claim(&second.offer, &dest), Ok(()));
        assert_eq!(kept.recv_timeout(HANG_GUARD).unwrap(), dest);
        assert!(claim(&second.offer, &dest).is_err(), "a token was taken twice");
        assert!(kept.try_recv().is_err(), "a promise was kept for a refused claim");

        let (dragged, copied) = (made(Of::Drag, tx.clone()), made(Of::Copy, tx.clone()));
        assert_eq!((claim(&copied.offer, &dest), claim(&copied.offer, &dest)), (Ok(()), Ok(())), "copied once, pasted twice");
        assert_eq!(claim(&dragged.offer, &dest), Ok(()), "a Copy ended a drag’s promise");
        for _ in 0..3 {
            kept.recv_timeout(HANG_GUARD).unwrap();
        }
        let (claimed, asked) = std::sync::mpsc::channel();
        let cut = promise(Of::Cut, "host", Vec::new(), move |claim| drop(claimed.send(claim))).unwrap();
        assert_eq!(claim(&copied.offer, &dest), Err(Unkept::Gone), "kept after the next Cut");
        let ask = |dest: &Path| {
            let mut stream = UnixStream::connect(&cut.offer.socket).unwrap();
            let line = serde_json::to_string(&ClaimLine { token: cut.offer.token.clone(), dest: dest.as_os_str().as_bytes().to_vec() }).unwrap();
            stream.write_all(format!("{line}\n").as_bytes()).unwrap();
            stream
        };
        let gave_up = ask(&dest);
        let late = asked.recv_timeout(HANG_GUARD).unwrap();
        gave_up.shutdown(std::net::Shutdown::Both).unwrap();
        let (done, over) = std::sync::mpsc::channel();
        let to = tx.clone();
        late.take_on(move |_| {
            let _: Result<(), std::sync::mpsc::SendError<()>> = done.send(());
            let _ = to.send(PathBuf::from("made for a claimant that had gone"));
        });
        assert_eq!(over.recv_timeout(HANG_GUARD), Err(std::sync::mpsc::RecvTimeoutError::Disconnected), "the claim is still being answered");
        assert!(kept.try_recv().is_err(), "made for a claimant that had gone");
        assert_eq!(claim(&cut.offer, &scratch.path().join("gone")), Err(Unkept::Gone), "claimed into a folder that isn’t there");
        let own = hold(&cut.offer.token).expect("a Cut refused for a missing folder was spent");
        assert_eq!(claim(&cut.offer, &dest), Err(Unkept::Gone), "claimed while its own app moves it");
        drop(own);
        // (Things are made only in a folder that can be both written to and gone through.)
        let locked = scratch.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        // SAFETY: geteuid can't fail.
        for mode in [0o200, 0o100].into_iter().filter(|_| unsafe { libc::geteuid() } != 0) {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode)).unwrap();
            let why = crate::tr!("You don’t have permission to change “{}”.", "locked");
            assert_eq!(claim(&cut.offer, &locked), Err(Unkept::Said(why)), "claimed into a folder of mode {mode:o}");
            assert!(hold(&cut.offer.token).is_some(), "a Cut refused for a folder of mode {mode:o} was spent");
        }
        // (Or it couldn't be removed with the rest as the test ends.)
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        let (silent, stalled) = ([(); 3].map(|()| UnixStream::connect(&cut.offer.socket).unwrap()), scratch.path().join("stalled"));
        std::fs::create_dir(&stalled).unwrap();
        stall(Some(stalled.clone()));
        let mut waiting = ask(&stalled);
        asked_times(1);
        let dragged = made(Of::Drag, tx.clone());
        assert_eq!(claim(&dragged.offer, &dest), Ok(()), "a claim waited for one that is stalled, or says nothing");
        kept.recv_timeout(HANG_GUARD).unwrap();
        waiting.set_read_timeout(Some(HANG_GUARD)).unwrap();
        let mut said = String::new();
        waiting.read_to_string(&mut said).unwrap();
        assert!(serde_json::from_str::<Answer>(&said).is_ok_and(|answer| !answer.ok), "a stalled folder was taken on: {said}");
        stall(None);
        drop(silent);
        assert!(asked.try_recv().is_err(), "the Cut was kept in a folder that can’t be written, or is stalled");
        let odd = scratch.path().join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
        std::fs::create_dir(&odd).unwrap();
        let (offer, there) = (cut.offer.clone(), odd.clone());
        let pasting = std::thread::spawn(move || claim(&offer, &there));
        let again = asked.recv_timeout(HANG_GUARD).unwrap();
        assert_eq!(again.dest, odd);
        assert_eq!(claim(&cut.offer, &dest), Err(Unkept::Gone), "two claims had one Cut");
        again.take_on(move |held| {
            held.use_up();
            drop(tx.send(odd));
        });
        assert_eq!(pasting.join().unwrap(), Ok(()), "what was cut couldn’t be pasted after a claimant gave up");
        kept.recv_timeout(HANG_GUARD).unwrap();
        assert_eq!(claim(&cut.offer, &dest), Err(Unkept::Gone), "cut once, pasted twice");

        // (One paste after another into a folder that doesn't answer: each is refused, and as
        // many still wait for the disk as may be asked about at once.)
        let none_asked = || {
            let until = Instant::now() + HANG_GUARD;
            while ASKING.load(Ordering::Acquire) > 0 {
                assert!(Instant::now() < until, "a claim never ended");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let (again, pasted) = mpsc::channel();
        let copied = made(Of::Copy, again);
        none_asked();
        stall(Some(stalled.clone()));
        let pastes: Vec<_> = (0..MOST_ASKING)
            .map(|_| {
                let (offer, stalled) = (copied.offer.clone(), stalled.clone());
                std::thread::spawn(move || claim(&offer, &stalled))
            })
            .collect();
        asked_times(MOST_ASKING);
        for paste in pastes {
            assert_eq!(paste.join().unwrap(), Err(Unkept::Gone));
        }
        assert_eq!(claim(&copied.offer, &dest), Err(Unkept::Gone), "one more was asked about");
        stall(None);
        none_asked();
        assert_eq!(claim(&copied.offer, &dest), Ok(()), "a copy can’t be pasted once the disk has answered");
        pasted.recv_timeout(HANG_GUARD).unwrap();

        // (A runtime folder another account could reach: no socket is made in it.)
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(runtime.join("olo-promise"), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(socket_dir().is_none(), "a shared runtime folder was used");
    }
}
