//! The state an app hands its new self across an in-place upgrade: the
//! old process writes it to a file in XDG_RUNTIME_DIR and names it in
//! `OLO_RESTORE` for the binary it re-executes as. Both kits claim the
//! file as they start ([`claim`]: read, then removed, asked for or not),
//! so a version that doesn't ask, or asks only on some paths, leaves
//! nothing behind in the runtime directory (memory, on tmpfs).

use olo_sync::{Condvar, Mutex, MutexGuard};
use std::{
    ffi::{CString, OsStr},
    io,
    os::{
        fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd},
        unix::ffi::OsStrExt as _,
    },
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicI32, AtomicPtr, Ordering},
    },
    time::{Duration, Instant},
};

/// The variable naming the file.
pub const ENV: &str = "OLO_RESTORE";
/// Set for every re-execution in place, whether or not any state is
/// carried: a program started again with the same arguments can tell
/// that it is not a fresh start ([`restarted`]).
pub const RESTARTED_ENV: &str = "OLO_RESTARTED";

static RESTARTED: OnceLock<bool> = OnceLock::new();

fn claim_restart() {
    RESTARTED.get_or_init(|| {
        let set = std::env::var_os(RESTARTED_ENV).is_some();
        // SAFETY: as in `slot`, claimed at start-up before any threads.
        unsafe { std::env::remove_var(RESTARTED_ENV) };
        set
    });
}

/// Whether this process is a re-execution of an earlier self in place
/// (an upgrade, the compositor or the GPU lost: [`hand_over`]), rather
/// than a fresh start. A copy started on another display is not one. Camera refuses a command line's capture
/// that comes back with no saved state, since it would otherwise start
/// over without the person's say.
pub fn restarted() -> bool {
    RESTARTED.get().copied().unwrap_or(false)
}

fn slot() -> &'static Mutex<Option<String>> {
    static SLOT: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    SLOT.get_or_init(|| {
        let text = std::env::var_os(ENV).and_then(|path| {
            // SAFETY: claimed at start-up (the kits' `run`, first thing),
            // before the app starts threads that read the environment.
            unsafe { std::env::remove_var(ENV) };
            let text = std::fs::read_to_string(&path).ok();
            let _ = std::fs::remove_file(&path);
            text
        });
        Mutex::new(text.filter(|t| !t.is_empty()))
    })
}

/// Takes the file the previous version left, if any, now: kept for
/// [`take`], the file gone; and waits, on a thread, for the children the
/// previous self left (see [`reap_inherited_except`]).
pub fn claim() {
    slot();
    claim_restart();
    reap_inherited_except(&[]);
}

/// A program re-executed in place (an upgrade, the compositor or the GPU
/// lost) keeps its pid, so the children its previous self started are
/// still its own, but nothing in it waits for them: Activity Monitor's
/// helper, whose input pipe closed with the exec, ended and stayed a
/// zombie, one an upgrade (eleven in a day). A program starts with none
/// of its own, so whatever children it has as it starts are those: one
/// thread waits for them all at once, whichever ends first (a few
/// microseconds; nothing when there are none, the usual start).
///
/// All at once, not one after another: waited for in turn, the first
/// (Deskbar's oldest app, an agent screen running for days) held the
/// rest, and an app that quit behind it stayed a zombie (2026-11-19).
///
/// `owned` lists children whose exit status the new image handles itself.
pub fn reap_inherited_except(owned: &[libc::pid_t]) {
    // (Each of our threads' children: after an exec there is one thread.)
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else { return };
    let mut pids: Vec<libc::pid_t> =
        tasks.flatten().filter_map(|t| std::fs::read_to_string(t.path().join("children")).ok()).flat_map(|list| list.split_whitespace().filter_map(|p| p.parse().ok()).collect::<Vec<_>>()).collect();
    pids.retain(|pid| !owned.contains(pid));
    if pids.is_empty() {
        return;
    }
    tracing::info!(?pids, "waiting for the children the previous version left");
    let _ = std::thread::Builder::new().name("reap-inherited".into()).stack_size(64 * 1024).spawn(move || reap(pids));
}

/// Waits for each of `pids` (children of ours nothing else waits for) as
/// it ends, whichever first: each a pidfd (readable once it has ended),
/// all of them polled at once, asleep until one ends. A child whose pidfd
/// can't be had (a kernel without them) is waited for by a thread of its
/// own.
fn reap(pids: Vec<libc::pid_t>) {
    let mut watched: Vec<(libc::pid_t, libc::c_int)> = Vec::new();
    for pid in pids {
        // SAFETY: pidfd_open takes a pid and flags, and returns a new fd
        // (or -1), which is ours to close.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as libc::c_int;
        if fd >= 0 {
            watched.push((pid, fd));
        } else {
            let _ = std::thread::Builder::new().name("reap-inherited".into()).stack_size(64 * 1024).spawn(move || {
                // SAFETY: waits for a child of ours that nothing else waits for.
                unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
            });
        }
    }
    while !watched.is_empty() {
        let mut fds: Vec<libc::pollfd> = watched.iter().map(|(_, fd)| libc::pollfd { fd: *fd, events: libc::POLLIN, revents: 0 }).collect();
        // SAFETY: `fds` is ours and as long as said.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        let ended: Vec<usize> = fds.iter().enumerate().filter(|(_, f)| f.revents != 0).map(|(i, _)| i).collect();
        for i in ended.into_iter().rev() {
            let (pid, fd) = watched.remove(i);
            // SAFETY: it has ended: reaped at once; the fd is ours.
            unsafe {
                libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG);
                libc::close(fd);
            }
        }
    }
}

/// What the previous version left (once; None on a normal start, or if
/// it left nothing).
pub fn take() -> Option<String> {
    slot().lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Has `cmd` (the binary re-executing as the new version) carry
/// `state`: a file named for this process (whose pid it keeps), unless
/// there is nothing to carry. Either way it is told it was restarted
/// ([`RESTARTED_ENV`]).
pub fn hand_over(cmd: &mut Command, state: Option<&str>) {
    if let Ok(Some(file)) = try_hand_over(cmd, state) {
        file.leave_for_child();
    }
}

/// A snapshot held until exec. If the move, spawn or exec fails, dropping
/// this guard removes only the file written for this attempt.
pub struct RestoreFile {
    location: Option<MarkerLocation>,
    file: std::fs::File,
}

impl RestoreFile {
    fn owns(&self, location: &MarkerLocation) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        self.file.metadata().is_ok_and(|file| location.stat().is_some_and(|st| (st.st_dev, st.st_ino) == (file.dev() as libc::dev_t, file.ino() as libc::ino_t)))
    }

    /// A separate process started and will claim the file.
    pub fn leave_for_child(mut self) {
        self.location = None;
    }
}

impl Drop for RestoreFile {
    fn drop(&mut self) {
        if let Some(location) = &self.location
            && self.owns(location)
        {
            location.unlink();
        }
    }
}

/// Prepare a restart that can be cancelled. Keep the guard through exec,
/// or call [`RestoreFile::leave_for_child`] once a copy starts. An empty
/// snapshot needs no file.
pub fn try_hand_over(cmd: &mut Command, state: Option<&str>) -> io::Result<Option<RestoreFile>> {
    use crate::files::entry::{Entry, Held, Refused, System};

    cmd.env(RESTARTED_ENV, "1");
    let Some(state) = state.filter(|s| !s.is_empty()) else { return Ok(None) };
    cmd.env_remove(ENV);
    let dir = olo_xdg::runtime_dir();
    let name = format!("olo-restore-{}.json", std::process::id());
    let path = dir.join(&name);
    let location = MarkerLocation::open_in(&path, true)?;
    let entry = Entry::leaf(&dir, OsStr::new(&name))?;
    // A reused PID can have a previous snapshot. Never write through a
    // link or open a pipe. Keep the old file until the new one is whole.
    // SAFETY: geteuid takes no arguments.
    let owner = unsafe { libc::geteuid() };
    let previous = match entry.look()? {
        Held::Nothing => None,
        Held::File(id) if location.stat().is_some_and(|st| st.st_nlink == 1 && st.st_uid == owner) => Some(id),
        _ => return Err(io::ErrorKind::AlreadyExists.into()),
    };
    let mut draft = entry.draft(0o600)?;
    draft.write(state.as_bytes())?;
    draft.seal(Some(0o600))?;
    let file = RestoreFile { location: Some(location), file: draft.file().try_clone()? };
    let put = match previous {
        Some(id) => entry.replace_private(draft, &id),
        None => entry.put_new(draft, &System),
    };
    put.map_err(|e| match e {
        Refused::Failed { error, .. } => error,
        _ => io::Error::other("the restart file changed"),
    })?;
    if !file.owns(&MarkerLocation::open_in(&path, true)?) {
        return Err(io::Error::other("the restart file moved"));
    }
    cmd.env(ENV, path);
    Ok(Some(file))
}

/// Where SIGURG lands, for [`exec_on_upgrade`].
static UPGRADE_PIPE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

extern "C" fn on_upgrade_signal(_: libc::c_int) {
    let fd = UPGRADE_PIPE.load(std::sync::atomic::Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: write(2) is async-signal-safe.
        unsafe { libc::write(fd, [1u8].as_ptr().cast(), 1) };
    }
}

/// For a program with a loop of its own (polling its input): a file
/// that becomes readable (a byte in it) when olo-session says the
/// program's file was replaced (SIGURG, ignored by default), for it to
/// become the new version ([`exec_new_version`]) when it's between
/// things. Once per program; None if it can't be had.
pub fn upgrade_signal() -> Option<std::fs::File> {
    let mut fds = [0; 2];
    // SAFETY: a pipe, and a handler that only writes to it.
    unsafe {
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return None;
        }
        UPGRADE_PIPE.store(fds[1], std::sync::atomic::Ordering::Relaxed);
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_upgrade_signal as *const () as usize;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGURG, &action, std::ptr::null_mut());
        // SAFETY: the read end, ours alone.
        Some(std::fs::File::from_raw_fd(fds[0]))
    }
}

/// While an upgrade waits for what this process has under way (its
/// `upgrade_waits_while`, or a hand-over to a new copy of itself), it says
/// so in `$XDG_RUNTIME_DIR/olo-upgrade-waits/PID`, which olo-session reads
/// (its `check_stale`, under the same name): a process still on its old
/// version then isn't stopped 90 s after the upgrade (Token Manager streaming
/// an answer for minutes).
pub fn waiting_marker(pid: u32) -> PathBuf {
    let rt = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    rt.join("olo-upgrade-waits").join(pid.to_string())
}

/// Hold the folder while inspecting or changing its PID entry. Neither
/// the folder nor the entry may redirect the operation through a link.
struct MarkerLocation {
    dir: std::fs::File,
    name: CString,
}

impl MarkerLocation {
    fn open(path: &Path) -> io::Result<Self> {
        Self::open_in(path, false)
    }

    fn open_in(path: &Path, allow_sticky: bool) -> io::Result<Self> {
        use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let name = CString::new(path.file_name().ok_or(io::ErrorKind::InvalidInput)?.as_bytes())?;
        let flags = libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        #[cfg(target_os = "linux")]
        let flags = flags | libc::O_PATH;
        let dir = std::fs::File::options().read(true).custom_flags(flags).open(parent)?;
        // Only a private snapshot may use runtime_dir()'s shared
        // temporary folder fallback. Waiting markers need an owned folder.
        let meta = dir.metadata()?;
        // SAFETY: geteuid takes no arguments.
        if meta.uid() != unsafe { libc::geteuid() } && !(allow_sticky && meta.mode() & 0o1000 != 0) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "another account owns the upgrade folder"));
        }
        Ok(Self { dir, name })
    }

    // The termination handler uses only fstatat and unlinkat here.
    fn stat(&self) -> Option<libc::stat> {
        let mut st = std::mem::MaybeUninit::uninit();
        // SAFETY: the directory and name stay alive for the call. On
        // success fstatat fills the complete output structure.
        unsafe { if libc::fstatat(self.dir.as_raw_fd(), self.name.as_ptr(), st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) == 0 { Some(st.assume_init()) } else { None } }
    }

    fn unlink(&self) -> bool {
        // SAFETY: name is a single terminated component in the held directory.
        unsafe { libc::unlinkat(self.dir.as_raw_fd(), self.name.as_ptr(), 0) == 0 }
    }
}

/// The empty file a service publishes while an upgrade waits. Drop it
/// to remove that marker, even if the folder has moved in the meantime.
pub struct UpgradeMarker {
    location: MarkerLocation,
    // Hold the inode so a replacement cannot reuse its number.
    _file: std::fs::File,
    identity: (libc::dev_t, libc::ino_t),
}

impl UpgradeMarker {
    fn valid(st: &libc::stat) -> bool {
        // Older releases wrote an empty file with the user's usual mode.
        // SAFETY: geteuid takes no arguments.
        st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_size == 0 && st.st_nlink == 1 && st.st_uid == unsafe { libc::geteuid() }
    }

    /// Publish a new wait. Never open a preexisting PID for writing.
    pub fn publish(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};

        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        if let Err(e) = std::fs::DirBuilder::new().mode(0o700).create(parent)
            && e.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(e);
        }
        let location = MarkerLocation::open(path)?;
        let create = || {
            let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
            // SAFETY: openat gets a live directory, a terminated leaf and
            // the mode required by O_CREAT. A new descriptor belongs to us.
            let fd = unsafe { libc::openat(location.dir.as_raw_fd(), location.name.as_ptr(), flags, 0o600 as libc::c_int) };
            if fd < 0 { Err(io::Error::last_os_error()) } else { Ok(unsafe { std::fs::File::from_raw_fd(fd) }) }
        };
        let file = match create() {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                // Detach a link or pipe at this PID without opening its
                // target. Leave unrelated files and directories alone.
                if let Some(st) = location.stat() {
                    let kind = st.st_mode & libc::S_IFMT;
                    let link = kind == libc::S_IFLNK || (kind == libc::S_IFREG && st.st_nlink > 1);
                    if !Self::valid(&st) && !link && kind != libc::S_IFIFO {
                        return Err(e);
                    }
                    if !location.unlink() {
                        return Err(io::Error::last_os_error());
                    }
                }
                create()?
            }
            result => result?,
        };
        let meta = file.metadata()?;
        Ok(Self { location, _file: file, identity: (meta.dev() as _, meta.ino() as _) })
    }

    /// Clear an old process's marker at startup, before this process
    /// has published its first wait.
    pub fn clear_old(path: &Path) {
        if let Ok(location) = MarkerLocation::open(path)
            && location.stat().is_some_and(|st| Self::valid(&st))
        {
            location.unlink();
        }
    }

    fn inspect(path: &Path) -> io::Result<Option<libc::stat>> {
        match MarkerLocation::open(path).and_then(|location| location.stat().ok_or_else(io::Error::last_os_error)) {
            Ok(st) => Ok(Self::valid(&st).then_some(st)),
            Err(e) if e.kind() == io::ErrorKind::InvalidData || matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// When a valid marker was written. Missing or invalid entries
    /// cannot identify a waiting program.
    pub fn modified(path: &Path) -> io::Result<Option<std::time::SystemTime>> {
        Ok(Self::inspect(path)?.and_then(|st| std::time::UNIX_EPOCH.checked_add(Duration::new(st.st_mtime.max(0) as u64, st.st_mtime_nsec as u32))))
    }

    /// Does the session still see this marker at the expected path?
    pub fn visible(&self, path: &Path) -> bool {
        Self::inspect(path).is_ok_and(|entry| entry.is_some_and(|st| self.same(&st)))
    }

    fn same(&self, st: &libc::stat) -> bool {
        (st.st_dev, st.st_ino) == self.identity
    }

    fn remove(&self) {
        if self.location.stat().is_some_and(|st| Self::valid(&st) && self.same(&st)) {
            self.location.unlink();
        }
    }
}

impl Drop for UpgradeMarker {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Says this process waits for what it has under way before it becomes
/// the new version (`on`), or no longer does.
pub fn mark_waiting(on: bool) {
    static HELD: OnceLock<Mutex<Option<UpgradeMarker>>> = OnceLock::new();
    let path = waiting_marker(std::process::id());
    let slot = HELD.get_or_init(|| {
        if !on {
            UpgradeMarker::clear_old(&path);
        }
        Mutex::default()
    });
    let mut held = slot.lock().unwrap_or_else(|e| e.into_inner());
    if on {
        if !held.as_ref().is_some_and(|m| m.visible(&path)) {
            *held = UpgradeMarker::publish(&path).ok();
        }
    } else {
        *held = None;
    }
}

/// Becomes the new version of this program, with the same arguments
/// and what's open without close-on-exec (stdin, stdout and stderr: a
/// server over them carries on); returns only if it couldn't.
pub fn exec_new_version() -> std::io::Error {
    exec_new_version_with(&[])
}

/// This program's file as installed: once an upgrade has replaced it,
/// /proc adds " (deleted)" to the name of the one running. The path stays
/// as it is where the install folder's name isn't UTF-8.
pub fn program() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    Ok(match exe.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
        Some(installed) => PathBuf::from(OsStr::from_bytes(installed)),
        None => exe,
    })
}

/// [`exec_new_version`] with `env` set for the new version: what it is
/// handed (a listening socket's descriptor, left open across the exec).
pub fn exec_new_version_with(env: &[(&str, String)]) -> std::io::Error {
    let exe = match program() {
        Ok(exe) => exe,
        Err(e) => return e,
    };
    olo_xdg::exec_self(Command::new(&exe).args(std::env::args_os().skip(1)).envs(env.iter().map(|(k, v)| (*k, v.as_str()))))
}

/// For a program with no kit loop (a session service's watcher, a
/// browser's messaging host): `then` runs, on a thread of its own, when
/// olo-session says the program's file was replaced (SIGURG, ignored by
/// default), to become the new version ([`exec_on_upgrade`]) or make
/// way for it.
pub fn on_upgrade(then: impl FnOnce() + Send + 'static) {
    let Some(mut signals) = upgrade_signal() else { return };
    let _ = std::thread::Builder::new().name("upgrade".into()).spawn(move || {
        use std::io::Read as _;
        let mut b = [0u8; 1];
        if signals.read_exact(&mut b).is_ok() {
            then();
        }
    });
}

/// [`on_upgrade`]: re-executes as the new version with the same
/// arguments. Whatever the program must carry across is to be on disk
/// already.
pub fn exec_on_upgrade() {
    on_upgrade(|| {
        let e = exec_new_version();
        eprintln!("couldn't become the new version: {e}");
    });
}

/// How long a service has to finish what it has under way once it is told
/// of a new version ([`Upgrade`]). At the limit the watcher takes over,
/// unless the store still has writes in progress or waiting.
const FINISHES_WITHIN: Duration = Duration::from_secs(5 * 60);

/// The upgrade of a session service that has a loop of its own, and things
/// under way that an exec would cut (a sync, a notification not yet sent).
///
/// A thread of its own hears olo-session's SIGURG. It writes the
/// [`waiting_marker`], so that olo-session doesn't stop the service
/// meanwhile, and wakes the loop. The loop looks at [`Upgrade::asked`]
/// between one thing and the next, takes on nothing new once it says so,
/// and once nothing is under way calls [`Upgrade::deliver`] and
/// [`Upgrade::become_new_version`].
///
/// The service and watcher share a five-minute deadline. If the store
/// is still busy then, both leave the old service running. It clears its
/// waiting marker, keeps its saves in order and can take another request.
///
/// The marker goes before the new version starts, when this is dropped (the
/// service ends by itself), and when SIGTERM or SIGINT ends the process
/// meanwhile. Those two still end it at once.
pub struct Upgrade(Arc<Shared>);

struct Shared {
    /// Held for the whole of an exec: the service's loop and the limit
    /// never start two.
    turn: Mutex<Turn>,
    changed: Condvar,
    limit: Duration,
    /// Left open for the new version, each under the name it asks for it by.
    hand: Vec<(&'static str, OwnedFd)>,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Turn {
    #[default]
    Running,
    /// A new version waits for this one to finish. The marker is there.
    Asked(Instant),
    /// The service ends by itself.
    Ended,
}

impl Upgrade {
    /// Listens for olo-session from now on. `wake` runs on the listening
    /// thread each time an upgrade is asked for, and once the limit has
    /// tried one that failed. Each descriptor of `hand` stays open for the
    /// new version, which takes it by its name ([`handed`]). They are open
    /// here until the process ends. Called once, as the service starts and
    /// before it starts any program: the children its version before left
    /// are waited for too ([`reap_inherited_except`]).
    pub fn listen(hand: Vec<(&'static str, OwnedFd)>, wake: impl Fn() + Send + 'static) -> Upgrade {
        Upgrade::listen_within(FINISHES_WITHIN, hand, wake)
    }

    fn listen_within(limit: Duration, hand: Vec<(&'static str, OwnedFd)>, wake: impl Fn() + Send + 'static) -> Upgrade {
        reap_inherited_except(&[]);
        // (Left by a program that had this pid before, and was killed.)
        mark_waiting(false);
        let shared = Arc::new(Shared { turn: Mutex::default(), changed: Condvar::new(), limit, hand });
        let upgrade = Upgrade(shared.clone());
        let Some(mut signals) = upgrade_signal() else { return upgrade };
        let _ = std::thread::Builder::new().name("upgrade".into()).spawn(move || {
            use std::io::Read as _;
            let mut byte = [0u8; 1];
            while signals.read_exact(&mut byte).is_ok() {
                let until = Instant::now() + shared.limit;
                {
                    let mut turn = shared.turn();
                    if *turn == Turn::Ended {
                        return;
                    }
                    wait_marked(true);
                    *turn = Turn::Asked(until);
                }
                wake();
                let mut turn = shared.turn();
                while *turn == Turn::Asked(until) {
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        tracing::warn!("service still busy after {} s, checking for unfinished saves before upgrading", shared.limit.as_secs());
                        shared.exec(turn);
                        wake();
                        break;
                    }
                    turn = shared.changed.wait_timeout(turn, left).unwrap_or_else(|e| e.into_inner()).0;
                }
            }
        });
        upgrade
    }

    /// Whether a new version waits for this one to finish.
    pub fn asked(&self) -> bool {
        matches!(*self.0.turn(), Turn::Asked(_))
    }

    /// Waits until everything given to `notes` is sent, and what was pressed
    /// on it has reached the service's callback: an exec loses both. A
    /// notification centre that is slow to answer is waited for until the
    /// limit. Where there is none, or it refuses, this returns at once.
    pub fn deliver(&self, notes: &crate::notify::Notifier) {
        notes.delivered(self.0.limit);
    }

    /// Becomes the requested version once the store finishes. If the
    /// deadline expires during a save or the new version can't start,
    /// [`Upgrade::asked`] goes back to false and olo-session can ask again.
    pub fn become_new_version(&self) {
        self.0.exec(self.0.turn());
    }
}

impl Drop for Upgrade {
    fn drop(&mut self) {
        let mut turn = self.0.turn();
        *turn = Turn::Ended;
        wait_marked(false);
        self.0.changed.notify_all();
    }
}

impl Shared {
    fn turn(&self) -> MutexGuard<'_, Turn> {
        self.turn.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn exec(&self, turn: MutexGuard<'_, Turn>) {
        let Turn::Asked(until) = *turn else { return };
        // Neither the watcher nor the service holds up the other while
        // waiting for disk. Only the same request can still start an exec.
        drop(turn);
        let flushed = crate::store::hold_flushed_until(until);
        let mut turn = self.turn();
        if *turn != Turn::Asked(until) {
            return;
        }
        wait_marked(false);
        if let Some(_flushed) = flushed {
            self.replace();
        } else {
            tracing::warn!("the store is still saving at the upgrade deadline, keeping the current version");
        }
        *turn = Turn::Running;
        self.changed.notify_all();
    }

    fn replace(&self) {
        tracing::info!("upgraded: becoming the new version");
        let env: Vec<(&str, String)> = self.hand.iter().map(|(name, fd)| (*name, fd.as_raw_fd().to_string())).collect();
        for (_, fd) in &self.hand {
            close_on_exec(fd.as_raw_fd(), false);
        }
        let e = exec_new_version_with(&env);
        for (_, fd) in &self.hand {
            close_on_exec(fd.as_raw_fd(), true);
        }
        tracing::warn!("couldn't become the new version ({e}): going on as this one");
    }
}

/// Sets whether `fd` is closed when this process execs. False if it isn't
/// open.
fn close_on_exec(fd: RawFd, on: bool) -> bool {
    // SAFETY: a flag set on a number; one that is no descriptor is refused.
    unsafe { libc::fcntl(fd, libc::F_SETFD, if on { libc::FD_CLOEXEC } else { 0 }) == 0 }
}

/// The descriptor the version before this one handed over as `name`
/// ([`Upgrade::listen`]); None on an ordinary start. It is closed on exec
/// again and the variable is removed, so no program started from here has
/// either. The caller checks that it is what it expects.
///
/// # Safety
///
/// Called as the program starts, while it has no other thread (the
/// environment is changed) and before it opens anything it keeps (the
/// descriptor is owned by what this returns, so nothing else here may own
/// that number). `name` is one that only [`Upgrade`] sets.
pub unsafe fn handed(name: &str) -> Option<OwnedFd> {
    let fd: RawFd = std::env::var_os(name)?.to_str().and_then(|v| v.parse().ok()).unwrap_or(-1);
    // SAFETY: as the caller promises, there is no other thread.
    unsafe { std::env::remove_var(name) };
    // SAFETY: open, as setting its flag says, and nothing else's, as the
    // caller promises.
    (fd > libc::STDERR_FILENO && close_on_exec(fd, true)).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The upgrade thread owns the boxed marker. A terminating signal may
/// borrow it only after claiming MARKING, which excludes the writer.
static MARKER: AtomicPtr<UpgradeMarker> = AtomicPtr::new(std::ptr::null_mut());

/// Zero means idle, CREATING protects publication and removal, and a
/// positive value is a signal to redeliver after unlinking the marker.
static MARKING: AtomicI32 = AtomicI32::new(0);
const CREATING: libc::c_int = -1;

extern "C" fn end_marked(signal: libc::c_int) {
    // A signal interrupting the writer must leave cleanup to that writer.
    if MARKING.swap(signal, Ordering::AcqRel) == 0 {
        // SAFETY: with MARKING held the box and its descriptors stay
        // alive. Removal uses only fstatat, geteuid and unlinkat.
        if let Some(marker) = unsafe { MARKER.load(Ordering::Acquire).as_ref() } {
            marker.remove();
        }
        redeliver(signal);
    }
}

fn take_down_marker() {
    let marker = MARKER.swap(std::ptr::null_mut(), Ordering::AcqRel);
    if !marker.is_null() {
        // SAFETY: the writer took ownership of this Box::into_raw
        // pointer with MARKING held. A handler cannot be reading it.
        drop(unsafe { Box::from_raw(marker) });
    }
}

/// The thread that caught the signal may have exited. Deliver it here
/// even if the writer inherited a mask that blocks it.
fn redeliver(signal: libc::c_int) {
    // SAFETY: these calls are async-signal-safe. The signal is SIGTERM
    // or SIGINT and we installed the handler only over the default.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        let mut mask = std::mem::zeroed();
        libc::sigemptyset(&mut mask);
        libc::sigaddset(&mut mask, signal);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut());
        libc::raise(signal);
    }
}

/// [`mark_waiting`], for [`Upgrade`]: SIGTERM and SIGINT take the marker
/// with them while it is there. (Left behind, it would speak for the next
/// program with this pid.) One that the program handles or ignores already
/// is left as it is.
fn wait_marked(on: bool) {
    // Only the upgrade thread or its service loop can change the marker,
    // under the turn lock. A signal that won the race is ending the process.
    if MARKING.compare_exchange(0, CREATING, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return;
    }
    let (ours, default) = (end_marked as *const () as usize, libc::SIG_DFL);
    let (from, to) = if on { (default, ours) } else { (ours, default) };
    if !on {
        take_down_marker();
    }
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: whole sigactions of ours, and a handler that only makes
        // async-signal-safe calls.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(signal, std::ptr::null(), &mut action) != 0 || action.sa_sigaction != from {
                continue;
            }
            action.sa_sigaction = to;
            action.sa_flags = 0;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
    if on && MARKING.load(Ordering::Acquire) == CREATING && MARKER.load(Ordering::Acquire).is_null() {
        #[cfg(test)]
        tests::interrupt_marking(false);
        if let Ok(marker) = UpgradeMarker::publish(&waiting_marker(std::process::id())) {
            MARKER.store(Box::into_raw(Box::new(marker)), Ordering::Release);
        }
        #[cfg(test)]
        tests::interrupt_marking(true);
    }
    if let Err(signal) = MARKING.compare_exchange(CREATING, 0, Ordering::AcqRel, Ordering::Acquire) {
        take_down_marker();
        redeliver(signal);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static INTERRUPT: OnceLock<(libc::c_int, String)> = OnceLock::new();

    fn mask_signal(signal: libc::c_int, how: libc::c_int) {
        // SAFETY: each thread changes only its own mask.
        unsafe {
            let mut mask = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, signal);
            assert_eq!(libc::pthread_sigmask(how, &mask, std::ptr::null_mut()), 0);
        }
    }

    pub(super) fn interrupt_marking(published: bool) {
        let Some(&(signal, ref when)) = INTERRUPT.get() else { return };
        if published && when != "twice" {
            return;
        }
        // SAFETY: only the isolated child signals itself.
        let interrupt = move || assert_eq!(unsafe { libc::raise(signal) }, 0);
        if when == "concurrent" {
            std::thread::spawn(move || {
                mask_signal(signal, libc::SIG_UNBLOCK);
                interrupt();
            })
            .join()
            .unwrap();
        } else {
            interrupt();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_waiting_marker_cannot_touch_another_file_or_block_on_a_pipe() {
        use std::{
            fs,
            os::unix::{ffi::OsStrExt as _, fs::symlink},
        };
        let test = "restore::tests::a_waiting_marker_cannot_touch_another_file_or_block_on_a_pipe";
        let child = crate::test_invocation::Invocation { marker: "OLO_KIT_TEST_WAITS", test, args: &["--exact", test, "--nocapture"] };
        if !child.is_child() {
            let mut failed = Vec::new();
            for case in ["folder", "link", "hardlink", "moved", "replaced", "pipe"] {
                let dir = crate::test_dir::new("upgrade-marker-");
                let mut cmd = Command::new(std::env::current_exe().unwrap());
                child.prepare(cmd.env_clear()).env("XDG_RUNTIME_DIR", dir.path()).env("CASE", case);
                let mut helper = cmd.spawn().unwrap();
                let status = crate::test_child::wait_until(&mut helper, Instant::now() + Duration::from_secs(5));
                if status.is_none() {
                    let _ = helper.kill();
                    helper.wait().unwrap();
                }
                if !status.is_some_and(|s| s.success()) {
                    failed.push((case, status));
                }
            }
            assert!(failed.is_empty(), "unsafe upgrade marker or blocked writer: {failed:?}");
            return;
        }
        let path = waiting_marker(std::process::id());
        let dir = path.parent().unwrap();
        let elsewhere = dir.with_file_name("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        let other = elsewhere.join(path.file_name().unwrap());
        fs::write(&other, "keep").unwrap();
        let case = std::env::var("CASE").unwrap();
        if case == "folder" {
            symlink(&elsewhere, dir).unwrap();
            mark_waiting(true);
            mark_waiting(false);
        } else {
            let pipe = |name: &Path| {
                let name = CString::new(name.as_os_str().as_bytes()).unwrap();
                // SAFETY: the test owns this directory and supplies a terminated name.
                assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            };
            if case == "pipe" {
                pipe(dir);
                mark_waiting(true);
                mark_waiting(false);
                fs::remove_file(dir).unwrap();
            }
            fs::create_dir(dir).unwrap();
            match case.as_str() {
                "link" => symlink(&other, &path).unwrap(),
                "hardlink" => fs::hard_link(&other, &path).unwrap(),
                "pipe" => pipe(&path),
                "moved" | "replaced" => {}
                _ => unreachable!(),
            }
            mark_waiting(true);
            assert!(path.symlink_metadata().unwrap().is_file());
            let moved = dir.with_file_name("previous");
            if case == "replaced" {
                fs::remove_file(&path).unwrap();
                fs::write(&path, "").unwrap();
            } else if case == "moved" {
                fs::rename(dir, &moved).unwrap();
                fs::create_dir(dir).unwrap();
                fs::write(&path, "").unwrap();
            }
            mark_waiting(false);
            assert_eq!(path.exists(), matches!(case.as_str(), "moved" | "replaced"));
            assert!(!moved.join(path.file_name().unwrap()).exists());
        }
        assert_eq!(fs::read(&other).unwrap(), b"keep");
    }

    #[test]
    fn termination_during_an_upgrade_leaves_no_waiting_marker() {
        use std::os::unix::process::ExitStatusExt as _;
        let test = "restore::tests::termination_during_an_upgrade_leaves_no_waiting_marker";
        let child = crate::test_invocation::Invocation { marker: "OLO_KIT_TEST_MARKER", test, args: &["--exact", test, "--nocapture"] };
        if child.is_child() {
            let case = std::env::var("CASE").unwrap();
            let signal = if case.contains("TERM") { libc::SIGTERM } else { libc::SIGINT };
            let ignored = if signal == libc::SIGTERM { libc::SIGINT } else { libc::SIGTERM };
            let path = waiting_marker(std::process::id());
            // SAFETY: only this child changes its own dispositions.
            unsafe {
                libc::signal(signal, libc::SIG_DFL);
                libc::signal(ignored, libc::SIG_IGN);
            }
            mask_signal(signal, libc::SIG_UNBLOCK);
            wait_marked(true);
            assert!(path.exists());
            // SAFETY: the ignored signal must remain ignored.
            assert_eq!(unsafe { libc::signal(ignored, libc::SIG_IGN) }, libc::SIG_IGN);
            wait_marked(false);
            assert!(!path.exists());
            // SAFETY: disarming restores the child's default disposition.
            assert_eq!(unsafe { libc::signal(signal, libc::SIG_DFL) }, libc::SIG_DFL);
            let (when, _) = case.split_once('-').unwrap();
            if when == "concurrent" {
                mask_signal(signal, libc::SIG_BLOCK);
            }
            if !matches!(when, "after" | "moved") {
                INTERRUPT.set((signal, when.to_owned())).unwrap();
            }
            wait_marked(true);
            if when == "moved" {
                let dir = path.parent().unwrap();
                std::fs::rename(dir, dir.with_file_name("previous")).unwrap();
                std::fs::create_dir(dir).unwrap();
                std::fs::write(&path, "").unwrap();
            }
            if matches!(when, "after" | "moved") {
                // SAFETY: signal this thread after the marker has appeared.
                unsafe { libc::raise(signal) };
            }
            panic!("the signal did not end the child");
        }
        let mut failures = Vec::new();
        for (name, signal) in [("TERM", libc::SIGTERM), ("INT", libc::SIGINT)] {
            for when in ["after", "during", "concurrent", "twice", "moved"] {
                let dir = crate::test_dir::new("upgrade-signal-");
                let mut cmd = Command::new(std::env::current_exe().unwrap());
                child.prepare(cmd.env_clear()).env("CASE", format!("{when}-{name}")).env("XDG_RUNTIME_DIR", dir.path());
                // The child's test runner must also block the signal. Only
                // the helper accepts it, and the helper exits before cleanup.
                let mut child = std::thread::spawn(move || {
                    if when == "concurrent" {
                        mask_signal(signal, libc::SIG_BLOCK);
                    }
                    cmd.spawn().unwrap()
                })
                .join()
                .unwrap();
                let path = dir.path().join("olo-upgrade-waits").join(child.id().to_string());
                #[cfg(target_os = "linux")]
                let status = crate::test_child::wait(&mut child, Instant::now() + Duration::from_secs(10));
                #[cfg(not(target_os = "linux"))]
                let status = child.wait().unwrap();
                if when == "moved" {
                    assert!(path.exists(), "the termination handler removed the replacement marker");
                }
                let path = if when == "moved" { dir.path().join("previous").join(child.id().to_string()) } else { path };
                if status.signal() != Some(signal) || path.exists() {
                    failures.push(format!("SIG{name} {when} publication ended with {status}, marker left behind = {}", path.exists()));
                }
            }
        }
        assert!(failures.is_empty(), "{failures:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_cancelled_handoff_only_removes_the_snapshot_it_wrote() {
        use std::{
            fs,
            os::unix::fs::{PermissionsExt as _, symlink},
        };

        let test = "restore::tests::a_cancelled_handoff_only_removes_the_snapshot_it_wrote";
        let child = crate::test_invocation::Invocation { marker: "OLO_KIT_TEST_HANDOVER", test, args: &["--exact", test, "--nocapture"] };
        if !child.is_child() {
            let dir = crate::test_dir::new("handover-");
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            child.prepare(cmd.env_clear()).env("XDG_RUNTIME_DIR", dir.path());
            let mut helper = cmd.spawn().unwrap();
            let status = crate::test_child::wait_until(&mut helper, Instant::now() + Duration::from_secs(10));
            if status.is_none() {
                let _ = helper.kill();
                helper.wait().unwrap();
            }
            assert!(status.is_some_and(|s| s.success()), "handover test failed or timed out");
            return;
        }
        let root = olo_xdg::runtime_dir();
        let file = root.join(format!("olo-restore-{}.json", std::process::id()));
        let other = root.join("other");
        fs::write(&other, "keep").unwrap();
        let mut cmd = Command::new("true");
        for hard in [false, true] {
            if hard {
                fs::hard_link(&other, &file).unwrap();
            } else {
                symlink(&other, &file).unwrap();
            }
            cmd.env(ENV, &other);
            assert!(try_hand_over(&mut cmd, Some("draft")).is_err());
            assert!(!cmd.get_envs().any(|(k, v)| k == ENV && v.is_some()));
            assert_eq!(fs::read(&other).unwrap(), b"keep");
            fs::remove_file(&file).unwrap();
        }
        let saved = try_hand_over(&mut cmd, Some("draft")).unwrap().unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"draft");
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        fs::rename(&file, root.join("moved")).unwrap();
        fs::write(&file, "replacement").unwrap();
        drop(saved);
        assert_eq!(fs::read(&file).unwrap(), b"replacement");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o666)).unwrap();
        let retry = try_hand_over(&mut cmd, Some("newer draft")).unwrap().unwrap();
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        drop(retry);
        assert!(!file.exists());
    }

    #[test]
    fn nothing_to_carry_writes_nothing() {
        let mut cmd = Command::new("true");
        hand_over(&mut cmd, Some(""));
        hand_over(&mut cmd, None);
        assert!(cmd.get_envs().all(|(k, _)| k != ENV));
    }

    // A zombie still has a /proc entry. Waiting on the child here would
    // collect it ourselves and hide a missing wait in the reaper.
    fn wait_for_reap(pid: u32) {
        use std::time::{Duration, Instant};
        const REAP_HANG_GUARD: Duration = Duration::from_secs(75);
        let deadline = Instant::now() + REAP_HANG_GUARD;
        let path = PathBuf::from(format!("/proc/{pid}"));
        while path.try_exists().unwrap() {
            assert!(Instant::now() < deadline, "child {pid} was never reaped");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Deskbar's oldest app once held up the wait for every later app.
    #[test]
    fn inherited_children_are_reaped_whichever_ends_first() {
        let mut long = Command::new("cat").stdin(std::process::Stdio::piped()).spawn().unwrap();
        let hold = long.stdin.take().unwrap();
        let short = Command::new("true").spawn().unwrap();
        let (long_pid, short_pid) = (long.id(), short.id());
        std::mem::forget(long);
        std::mem::forget(short);
        let reaper = std::thread::spawn(move || super::reap(vec![long_pid as libc::pid_t, short_pid as libc::pid_t]));
        wait_for_reap(short_pid);
        assert!(std::path::Path::new(&format!("/proc/{long_pid}")).try_exists().unwrap());
        drop(hold);
        wait_for_reap(long_pid);
        reaper.join().unwrap();
    }

    /// olo-session leaves alone a service that says it waits, so one that
    /// never finishes would stay the old version for good. What it holds
    /// locked stays locked: Mail's window starts syncing beside the new
    /// service if it finds that lock free.
    #[test]
    fn a_service_that_never_finishes_becomes_the_new_version_at_the_limit() {
        // The signal and the exec are the whole process's: one of its own.
        const HANDED: &str = "OLO_KIT_TEST_LOCK";
        let test = "restore::tests::a_service_that_never_finishes_becomes_the_new_version_at_the_limit";
        let invocation = crate::test_invocation::Invocation { marker: "OLO_KIT_TEST_LIMIT", test, args: &["--exact", test, "--nocapture"] };
        if !invocation.is_child() {
            let dir = crate::test_dir::new("upgrade-limit-");
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            let mut child = invocation.prepare(cmd.env_clear()).env("TMPDIR", dir.path()).env("HOME", dir.path()).env("XDG_RUNTIME_DIR", dir.path()).spawn().unwrap();
            let deadline = Instant::now() + Duration::from_secs(75);
            while child.try_wait().unwrap().is_none() {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("the service did not finish its upgrade");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(child.wait().unwrap().success());
            assert_eq!(std::fs::read(dir.path().join("saved")).unwrap(), b"new");
            return;
        }
        let old = std::env::temp_dir().join("old");
        let saved = std::env::temp_dir().join("saved");
        let me = std::process::id();
        if let Ok(before) = std::fs::read_to_string(&old) {
            assert_eq!(before, me.to_string(), "another process");
            assert!(!waiting_marker(me).exists(), "its marker stays");
            let again = std::fs::File::open(&old).unwrap().try_lock();
            assert!(matches!(again, Err(std::fs::TryLockError::WouldBlock)), "the lock was let go of");
            assert!(std::env::var_os(HANDED).is_some(), "the new version isn't told of the lock");
            assert_eq!(std::fs::read(saved).unwrap(), b"new", "the upgrade lost the newer save");
            return;
        }
        std::fs::write(&old, me.to_string()).unwrap();
        let lock = std::fs::File::open(&old).unwrap();
        lock.try_lock().unwrap();
        let (tx, woken) = std::sync::mpsc::channel();
        let upgrade = Upgrade::listen_within(Duration::ZERO, vec![(HANDED, lock.into())], move || {
            let _ = tx.send(());
        });
        // The writer has already taken its job. An empty queue alone
        // cannot tell the service that the save has finished.
        let (ready, started) = std::sync::mpsc::channel();
        let (go, held) = std::sync::mpsc::channel::<()>();
        let first = saved.clone();
        crate::store::edit(move || {
            ready.send(()).unwrap();
            let _ = held.recv_timeout(Duration::from_secs(75));
            std::fs::write(first, b"old").unwrap();
        });
        started.recv_timeout(Duration::from_secs(75)).expect("the store did not start its write");
        // SAFETY: this test child installed the upgrade signal handler.
        unsafe { libc::kill(me as libc::pid_t, libc::SIGURG) };
        woken.recv_timeout(Duration::from_secs(75)).expect("the service wasn't asked to upgrade");
        woken.recv_timeout(Duration::from_secs(5)).expect("the upgrade deadline blocked on the store");
        assert!(!upgrade.asked());
        assert!(!waiting_marker(me).exists());
        // The old service still accepts saves. The retry must see the
        // newer one, even though the first one is still in progress now.
        crate::store::save_bytes(&saved, b"new".to_vec());
        go.send(()).unwrap();
        crate::store::flush();
        // SAFETY: a signal to this process, which handles it.
        unsafe { libc::kill(me as libc::pid_t, libc::SIGURG) };
        // Told of it, and busy ever after: only the exec ends this.
        woken.recv_timeout(Duration::from_secs(75)).expect("the service isn't woken");
        let _ = woken.recv_timeout(Duration::from_secs(75));
        panic!("still the old version");
    }

    /// A child the previous self left (forgotten, as an exec forgets it)
    /// is waited for, so it doesn't stay a zombie.
    #[test]
    fn inherited_children_are_reaped() {
        // The snapshot includes every thread's children. Give it a
        // process of its own or it can take another test's exit status.
        const CHILD: &str = "OLO_KIT_TEST_REAP";
        const CASE: [&str; 3] = ["--exact", "restore::tests::inherited_children_are_reaped", "--nocapture"];
        if std::env::var_os(CHILD).is_none() || !std::env::args().skip(1).eq(CASE) {
            let out = Command::new(std::env::current_exe().unwrap()).args(CASE).env(CHILD, "1").output().unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}{}", String::from_utf8_lossy(&out.stderr));
            return;
        }
        let child = Command::new("true").spawn().expect("true runs");
        let pid = child.id();
        std::mem::forget(child);
        reap_inherited_except(&[]);
        wait_for_reap(pid);
    }
}
