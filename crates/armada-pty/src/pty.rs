//! Low-level Linux PTY spawning, privilege separation, environment hygiene,
//! and `SIGURG` hot-upgrade FD handoff.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::init::SUPERVISE_FD;

#[derive(Debug, thiserror::Error)]
pub enum PtyError {
    #[error("pty syscall failed: {0}")]
    Io(#[from] io::Error),
    #[error("empty command argv")]
    EmptyArgv,
    #[error("invalid NUL byte in spawn argument")]
    InvalidString,
    /// The folder it was to run in can't be entered: nothing was started.
    #[error("can't start in the folder {}: {error}", .folder.display())]
    Folder { folder: PathBuf, error: io::Error },
    #[error("a run of it is going already (pid {0})")]
    Running(u32),
}

pub(crate) type Checked<T> = Result<T, LaunchFailure>;

#[derive(Debug)]
pub enum LaunchFailure {
    NoFork(PtyError),
    Unknown(PtyError),
}

impl LaunchFailure {
    pub(crate) fn into_error(self) -> PtyError {
        match self {
            Self::NoFork(e) | Self::Unknown(e) => e,
        }
    }
}

// Only the parent can recover proof that fork failed, from a negative PID.
pub(crate) enum ForkStage {
    NoFork,
    Unknown,
}

impl ForkStage {
    pub(crate) fn before_syscall(&mut self) {
        *self = Self::Unknown;
    }

    pub(crate) fn negative_pid(&mut self, error: io::Error) -> PtyError {
        *self = Self::NoFork;
        PtyError::Io(error)
    }
}

pub(crate) fn record_launch<T>(body: impl FnOnce(&mut ForkStage) -> Result<T, PtyError>) -> Checked<T> {
    let mut stage = ForkStage::NoFork;
    body(&mut stage).map_err(|error| match stage {
        ForkStage::NoFork => LaunchFailure::NoFork(error),
        ForkStage::Unknown => LaunchFailure::Unknown(error),
    })
}

/// Configuration for spawning one persistent agent PTY.
#[derive(Clone, Debug)]
pub struct PtySpawnConfig {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub cols: u16,
    pub rows: u16,
    /// Its own variables, put in last. (Names and values as the system has them: a private
    /// run's hold what it was let inherit, and that needn't be UTF-8.)
    pub env: BTreeMap<OsString, OsString>,
    pub env_strip: Vec<String>,
    /// False strips Token Manager & proxy overrides (e.g. for Antigravity).
    pub allow_token_pool: bool,
    /// The daemon's own program, run first as the run's init (`agent-init`: [`crate::init`]),
    /// which starts the workload and ends everything of the run with it. None runs the
    /// workload as it is: a sign-in's, and tests'.
    pub init: Option<PathBuf>,
    /// The run's end of the socket pair its supervisor talks to the daemon on (an agent's),
    /// given to its init as [`SUPERVISE_FD`].
    pub supervise: Option<std::sync::Arc<OwnedFd>>,
    /// The run of its agent's sockets it is started with (the endpoint's `spawn`): what
    /// asks on those sockets is this terminal's only while it is that run's (0: none). Two
    /// starts at once left a run's process asking for the other terminal's typist.
    pub run: u64,
    /// A person's terminal, as it was started (a shell a person opened): its SSH agent asks
    /// the desktop of whoever typed in it last. Decided at its start and kept for this run
    /// alone: a record changed since into a harness, started again, is no person's.
    pub personal: bool,
    /// What of the daemon's environment it begins with, before its own (`env`).
    pub inherit: Inherit,
    /// A job's terminal (`crate::job`): its output kept as it is read.
    pub job: Option<std::sync::Arc<crate::job::JobTerm>>,
    /// Where a job's process is held before it runs anything of its own, till the daemon has
    /// saved its number (`olo_armada_core::jobs`' gate): the reading end of a pipe, of which
    /// it reads one byte and then runs; at the pipe's end, the daemon's end closed without a
    /// word (its update went on without the start, or it went), it ends with 126, having run
    /// nothing. While it waits there it holds no other descriptor of the daemon's: another
    /// job's gate, held open here, would never close for that job, nor this one's for it.
    pub gate: Option<std::sync::Arc<OwnedFd>>,
}

/// What of the daemon's environment a program it starts on a terminal begins with, before
/// its own ([`PtySpawnConfig::env`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Inherit {
    /// The names a terminal's program is given ([`BASE_ENV_ALLOWLIST`]): an agent's run, a
    /// person's terminal.
    #[default]
    Allowlisted,
    /// All of it: a person's job, as one not on a terminal has it.
    Whole,
    /// None: an agent's job, which has its agent's environment alone.
    Nothing,
}

/// Serialized record for `SIGURG` hot-upgrade FD handoff across `exec`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HandoffEntry {
    pub pty_id: String,
    pub tree_id: String,
    pub handle: String,
    pub master_fd: RawFd,
    pub pid: u32,
    pub cols: u16,
    pub rows: u16,
    /// The terminal's screen and scrollback as they stood when its reading stopped (a
    /// `GHOSTSNP` snapshot, in a file of the state folder): the build that takes over
    /// starts from it and reads on from where this one stopped, so nothing the program
    /// wrote is lost and the screen isn't blank until the program draws again.
    #[serde(default)]
    pub screen: Option<PathBuf>,
    /// The last write taken from each client that numbers its writes
    /// (`PtySession::write_input_once`): one sent again after the hand-over is known.
    #[serde(default)]
    pub input_seen: Vec<(String, u64)>,
    /// Its run (`PtySpawnConfig::run`): 0 from a build that didn't say.
    #[serde(default)]
    pub run: u64,
    /// A person's terminal (`PtySpawnConfig::personal`): false from a build that didn't say
    /// (before v2026.12.07), whose runs the start's sweep ends (`handoff::sweep_legacy`),
    /// none of them taken up as an agent's that was a person's.
    #[serde(default)]
    pub personal: bool,
    /// When its program started, on the boot's monotonic clock (`CLOCK_MONOTONIC`, which an
    /// exec keeps), in nanoseconds: 0 from a build that didn't say.
    #[serde(default)]
    pub started_ns: u64,
    /// The number of the last change of its screen the saved screen holds
    /// ([`crate::Snapshot`]): the next build numbers on from it. 0 from a build that didn't
    /// say (its clients attach again after the update all the same).
    #[serde(default)]
    pub seq: u64,
    /// The program's exit code and how long it ran. The next build announces
    /// this exit unless `kept` says the previous build already announced it.
    /// Older builds handed over only running terminals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<HandedEnd>,
    /// A personal shell whose failed start was already announced. Only
    /// a matching handoff plan may supply the anonymous descriptor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<KeptScreen>,
}

/// No screen data goes into the manifest. The descriptor is private to
/// this exec and names a sealed snapshot of the same person's terminal.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeptScreen {
    pub agent_id: String,
    fd: RawFd,
    device: u64,
    inode: u64,
}

impl KeptScreen {
    const SEALS: libc::c_int = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
    pub(crate) const MAX: usize = 64 << 20;

    pub(crate) fn save(agent_id: &str, snapshot: &[u8]) -> io::Result<(Self, std::fs::File)> {
        use std::io::Write as _;
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        // SAFETY: a constant name. On success we own the new descriptor.
        let fd = unsafe { libc::memfd_create(c"armada-terminal".as_ptr(), libc::MFD_ALLOW_SEALING | libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the unique descriptor returned above.
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        if fd <= 2 {
            return Err(io::Error::other("no descriptor for a terminal snapshot"));
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(snapshot)?;
        // SAFETY: the file is open and this command takes an integer.
        if unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, Self::SEALS) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let m = file.metadata()?;
        Ok((Self { agent_id: agent_id.into(), fd, device: m.dev(), inode: m.ino() }, file))
    }

    /// # Safety
    /// The authenticated handoff passed this build the sole ownership
    /// of this descriptor. It must be consumed exactly once.
    pub(crate) unsafe fn take(&self) -> io::Result<Vec<u8>> {
        use std::os::unix::fs::FileExt as _;
        // A bad descriptor number must never close another file.
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: stat is writable. fstat checks the descriptor.
        if self.fd <= 2 || unsafe { libc::fstat(self.fd, stat.as_mut_ptr()) } != 0 {
            return Err(io::Error::other("missing terminal snapshot"));
        }
        // SAFETY: fstat initialized the result. The query takes no pointer.
        let (stat, uid, seals) = unsafe { (stat.assume_init(), libc::geteuid(), libc::fcntl(self.fd, libc::F_GET_SEALS)) };
        if stat.st_uid != uid || stat.st_dev != self.device || stat.st_ino != self.inode || seals < 0 || seals & Self::SEALS != Self::SEALS {
            return Err(io::Error::other("invalid terminal snapshot"));
        }
        // SAFETY: just checked the identity of this exec's sealed descriptor.
        let file = unsafe { std::fs::File::from_raw_fd(self.fd) };
        set_cloexec(self.fd, true);
        let m = file.metadata()?;
        if !m.is_file() || m.len() > Self::MAX as u64 {
            return Err(io::Error::other("invalid terminal snapshot size"));
        }
        let mut bytes = vec![0; m.len() as usize];
        file.read_exact_at(&mut bytes, 0)?;
        Ok(bytes)
    }
}

/// The end of a terminal's program across an upgrade ([`HandoffEntry::ended`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandedEnd {
    /// Its exit code: 128 and the signal, where one ended it.
    pub code: i32,
    /// How long it ran, in nanoseconds, where known.
    #[serde(default)]
    pub lived_ns: Option<u64>,
}

/// How child `pid` of this process ended, read without waiting for it (`waitid`'s
/// `WNOWAIT`): it stays as it is, its number its own, till it is waited for. Its exit code
/// (128 and the signal, where one ended it) and that signal; none where it hasn't ended, or
/// isn't a child of this process. `block`: waits till it has ended.
pub fn ended_unwaited(pid: libc::pid_t, block: bool) -> Option<(i32, Option<i32>)> {
    loop {
        // SAFETY: a zeroed siginfo of ours, for waitid to fill.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let flags = libc::WEXITED | libc::WNOWAIT | if block { 0 } else { libc::WNOHANG };
        // SAFETY: a wait for one child of this process, into a siginfo of ours.
        if unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags) } != 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        // SAFETY: as waitid filled it: a child's end, or (WNOHANG, none yet) zeroes.
        let (who, status) = unsafe { (info.si_pid(), info.si_status()) };
        if who != pid {
            return None;
        }
        return Some(if info.si_code == libc::CLD_EXITED { (status, None) } else { (128 + status, Some(status)) });
    }
}

/// Whether a terminal of run `run` is the one of an agent's sockets of run `spawn`: the same
/// run, or one handed over by a build that didn't say its run ([`HandoffEntry::run`] 0: a
/// build before v2026.12.07, the first to say it), which is its agent's by tree and handle.
/// (Taken for another run, every agent running through an update from such a build would be
/// refused on its own socket.) Today the start's sweep (`handoff::sweep_legacy`) ends such a
/// build's agents before any of them asks, for the commit that began saying a run also raised
/// the runs' version (`handoff::RUNS_VERSION`) to 3: this is what holds if that sweep goes.
pub fn same_run(run: u64, spawn: u64) -> bool {
    run == spawn || run == 0
}

/// Now, on the boot's monotonic clock, in nanoseconds ([`HandoffEntry::started_ns`]).
pub fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: clock_gettime into a timespec of ours.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64).saturating_mul(1_000_000_000).saturating_add(ts.tv_nsec as u64)
}

/// Live PTY master fd + child PID.
pub struct SpawnedPty {
    pub master: OwnedFd,
    pub pid: libc::pid_t,
    /// When its program was forked ([`monotonic_ns`]): none for one adopted whose start
    /// wasn't said.
    pub started_ns: Option<u64>,
    /// Its other end's device number (`crate::job::waits_at_its_terminal`): 0 where it
    /// couldn't be read.
    pub slave_rdev: u64,
}

pub fn set_cloexec(fd: RawFd, on: bool) {
    let _ = try_set_cloexec(fd, on);
}

pub(crate) fn try_set_cloexec(fd: RawFd, on: bool) -> io::Result<()> {
    // SAFETY: both fcntl operations take integer arguments. An unopened descriptor returns an error.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        let new_flags = if on { flags | libc::FD_CLOEXEC } else { flags & !libc::FD_CLOEXEC };
        if libc::fcntl(fd, libc::F_SETFD, new_flags) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Token Manager & proxy env vars stripped automatically whenever `allow_token_pool == false`;
/// an entry can't set one (`olo_armada_core::harness::env_name_refused`).
pub const TOKEN_POOL_ENV_VARS: &[&str] = &[
    "OLO_POOL_URL",
    "OLO_POOL_HOST",
    "OLO_POOL_PORT",
    "OLO_POOL_TOKEN",
    "ANTHROPIC_BASE_URL",
    "OPENAI_BASE_URL",
    "GOOGLE_GEMINI_BASE_URL",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "all_proxy",
    "no_proxy",
    "AGY_CA_CERT",
    "NODE_EXTRA_CA_CERTS",
];

/// Safe baseline environment keys inherited from the daemon when starting a child agent.
/// Prevents leaking unrelated daemon secrets or session variables into subagents.
const BASE_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "TZ",
    "TERM",
    "COLORTERM",
    "EDITOR",
    "VISUAL",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
    "RUSTUP_HOME",
    "CARGO_HOME",
    "GOPATH",
    "NODE_PATH",
    "SSH_AUTH_SOCK",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_BASE_URL",
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "GEMINI_API_KEY",
    "GOOGLE_GEMINI_BASE_URL",
    "OLO_POOL_URL",
    "OLO_POOL_HOST",
    "OLO_POOL_PORT",
    "OLO_POOL_TOKEN",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "no_proxy",
    "PI_CODING_AGENT_DIR",
    "PI_CODING_AGENT_SESSION_DIR",
    // (The account's temporary folder, `~/tmp`, which the daemon sets as its own as it
    // starts: a run's own folder in it is given in its configuration.)
    "TMPDIR",
    "TMP",
    "TEMP",
    "TEMPDIR",
    "CLAUDE_CODE_TMPDIR",
];

pub use olo_armada_proto::programs::PROVIDER_KEYS;

fn env_key_allowed(k: &str) -> bool {
    k.starts_with("LC_") || BASE_ENV_ALLOWLIST.contains(&k)
}

impl PtySpawnConfig {
    /// Including the manifest's final overrides. A private run can check
    /// this map and use it with Inherit::Nothing to freeze its decision.
    /// What it inherits is passed on byte for byte. (Read as UTF-8, one variable of the
    /// daemon's that isn't ended the thread that starts every run, the daemon's main one.)
    pub fn environment(&self) -> BTreeMap<OsString, OsString> {
        // Construct clean child environment from an explicit allowlist before fork (no heap allocs after fork).
        let mut merged_env: BTreeMap<OsString, OsString> = match self.inherit {
            Inherit::Allowlisted => std::env::vars_os().filter(|(k, _)| k.to_str().is_some_and(env_key_allowed)).collect(),
            Inherit::Whole => std::env::vars_os().collect(),
            Inherit::Nothing => BTreeMap::new(),
        };
        for k in &self.env_strip {
            merged_env.remove(OsStr::new(k));
        }
        if !self.allow_token_pool {
            for &k in TOKEN_POOL_ENV_VARS {
                merged_env.remove(OsStr::new(k));
            }
        }
        // Standard terminal identity for rich TUIs (Claude Code, Codex, Antigravity, Pi).
        merged_env.entry("TERM".into()).or_insert_with(|| "xterm-256color".into());
        merged_env.entry("COLORTERM".into()).or_insert_with(|| "truecolor".into());
        for (k, v) in &self.env {
            merged_env.insert(k.clone(), v.clone());
        }
        merged_env
    }
}

/// The folder a run is to start in ([`PtySpawnConfig::cwd`]), opened before the fork for the
/// child to enter: one that isn't there, isn't a folder or may not be entered refuses the
/// start, with no process made. (A failed `chdir` in the child went unseen, and the program
/// ran in the daemon's own folder.) A folder on a mount that doesn't answer holds whoever
/// opens it. So the thread that asks for the start does, never the one that forks every other,
/// and before it takes a lock other starts wait for ([`crate::PtyManager::spawn_in`]).
pub fn open_folder(folder: &Path) -> Result<OwnedFd, PtyError> {
    // (Its name byte for byte: one that is no UTF-8 is a folder all the same.)
    let path = CString::new(folder.as_os_str().as_bytes()).map_err(|_| PtyError::InvalidString)?;
    let open = |at: RawFd, path: &CStr| loop {
        // SAFETY: an open of a C string of ours, from a folder we hold or our own.
        let fd = unsafe { libc::openat(at, path.as_ptr(), libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        if fd >= 0 {
            // SAFETY: the descriptor openat just made, owned once.
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(PtyError::Folder { folder: folder.to_owned(), error });
        }
    };
    let entry = open(libc::AT_FDCWD, &path)?;
    // (`O_PATH` asks nothing of the folder itself. `.` from it asks the right to enter.)
    open(entry.as_raw_fd(), c".")
}

impl SpawnedPty {
    /// Spawn a process inside a new Linux PTY, under its init.
    pub fn spawn(cfg: &PtySpawnConfig) -> Result<Self, PtyError> {
        Self::spawn_in(cfg, open_folder(&cfg.cwd)?).map_err(LaunchFailure::into_error)
    }

    /// [`Self::spawn`] of a file the daemon holds open: `program` runs in place of
    /// `cfg.argv[0]`, with the rest of `cfg.argv` as its arguments. No other process can
    /// read `olo-armadad` (`PR_SET_DUMPABLE` 0), its own children among them, so a child
    /// can't run `/proc/DAEMON/fd/N`. The child keeps a duplicate of `program` open across
    /// its exec and runs `/proc/self/fd/N`, which is its `argv[0]` too: a script's
    /// interpreter opens that path again, in its own table. It keeps nothing else of the
    /// daemon's. A config with an init, a gate or a supervisor's channel is refused: an init
    /// runs its workload in another process, a gate closes every other descriptor, and a
    /// supervisor's channel is a second descriptor of the daemon's left open in the child.
    pub fn spawn_held(cfg: &PtySpawnConfig, program: BorrowedFd<'_>) -> Result<Self, PtyError> {
        let folder = open_folder(&cfg.cwd)?;
        record_launch(|stage| Self::spawn_inner(cfg, folder, Some(program), stage)).map_err(LaunchFailure::into_error)
    }

    /// [`Self::spawn`] in `folder`, `cfg`'s own already open ([`open_folder`]).
    pub(crate) fn spawn_in(cfg: &PtySpawnConfig, folder: OwnedFd) -> Checked<Self> {
        record_launch(|stage| Self::spawn_inner(cfg, folder, None, stage))
    }

    fn spawn_inner(cfg: &PtySpawnConfig, folder: OwnedFd, held: Option<BorrowedFd<'_>>, stage: &mut ForkStage) -> Result<Self, PtyError> {
        if cfg.argv.is_empty() {
            return Err(PtyError::EmptyArgv);
        }
        if cfg.env.keys().any(|key| key.as_bytes().contains(&b'=')) {
            return Err(PtyError::Io(io::Error::new(io::ErrorKind::InvalidInput, "an environment variable name cannot contain '='")));
        }
        if held.is_some() && (cfg.init.is_some() || cfg.gate.is_some() || cfg.supervise.is_some()) {
            return Err(PtyError::Io(io::Error::new(io::ErrorKind::InvalidInput, "a held program runs with no init, no gate and no supervisor's channel")));
        }

        let merged_env = cfg.environment();

        // (Above the numbers they are given in the child, so putting one there can't close
        // the other.)
        let high = |fd: RawFd| -> Result<OwnedFd, PtyError> {
            // SAFETY: F_DUPFD_CLOEXEC of a descriptor we hold.
            let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 10) };
            if dup < 0 {
                return Err(PtyError::Io(io::Error::last_os_error()));
            }
            Ok(unsafe { OwnedFd::from_raw_fd(dup) })
        };
        // (The held program's number is the child's too: its path is made here, before the
        // fork, where the child may allocate nothing.)
        let held_fd = held.map(|fd| high(fd.as_raw_fd())).transpose()?;
        let held_raw = held_fd.as_ref().map_or(-1, |f| f.as_raw_fd());

        // (Under its init, which runs the workload with the environment it is given.)
        let (program, argv) = match (&cfg.init, &held_fd) {
            (Some(init), _) => {
                let init = init.to_string_lossy().into_owned();
                let mut argv = vec![init.clone(), "agent-init".into()];
                if cfg.supervise.is_some() {
                    argv.extend(["--supervise".into(), SUPERVISE_FD.to_string()]);
                }
                argv.push("--".into());
                argv.extend(cfg.argv.iter().cloned());
                (init, argv)
            }
            (None, Some(_)) => {
                let path = format!("/proc/self/fd/{held_raw}");
                let mut argv = cfg.argv.clone();
                argv[0].clone_from(&path);
                (path, argv)
            }
            (None, None) => (cfg.argv[0].clone(), cfg.argv.clone()),
        };
        let env = merged_env;
        let c_program = CString::new(program).map_err(|_| PtyError::InvalidString)?;
        let c_argv: Vec<CString> = argv.iter().map(|a| CString::new(a.as_str()).map_err(|_| PtyError::InvalidString)).collect::<Result<_, _>>()?;
        let mut c_argv_ptrs: Vec<*const libc::c_char> = c_argv.iter().map(|s| s.as_ptr()).collect();
        c_argv_ptrs.push(std::ptr::null());
        let c_env: Vec<CString> = env.iter().map(|(k, v)| CString::new([k.as_bytes(), b"=", v.as_bytes()].concat()).map_err(|_| PtyError::InvalidString)).collect::<Result<_, _>>()?;
        let mut c_env_ptrs: Vec<*const libc::c_char> = c_env.iter().map(|s| s.as_ptr()).collect();
        c_env_ptrs.push(std::ptr::null());
        let supervise_fd = cfg.supervise.as_ref().map(|f| high(f.as_raw_fd())).transpose()?;
        let supervise_raw = supervise_fd.as_ref().map_or(-1, |f| f.as_raw_fd());
        let gate_fd = cfg.gate.as_ref().map(|f| high(f.as_raw_fd())).transpose()?;
        let gate_raw = gate_fd.as_ref().map_or(-1, |f| f.as_raw_fd());
        let under_init = cfg.init.is_some();
        // SAFETY: getpid has no preconditions.
        let parent = unsafe { libc::getpid() };

        let ws = libc::winsize { ws_row: cfg.rows, ws_col: cfg.cols, ws_xpixel: cfg.cols.saturating_mul(8), ws_ypixel: cfg.rows.saturating_mul(16) };
        // (Both ends close-on-exec from the moment they exist: `olo_pty::open` says why.)
        let (master, opened) = olo_pty::open(&ws).map_err(PtyError::Io)?;
        // (Its other end above the first numbers too: in a daemon with those closed it can be
        // opened as 2, where putting it on 2 makes no copy, and it closed as the program
        // started.)
        let slave = high(opened.as_raw_fd())?;
        drop(opened);

        // Enable UTF-8 input processing on the PTY.
        unsafe {
            let mut tio: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(master.as_raw_fd(), &mut tio) == 0 {
                tio.c_iflag |= libc::IUTF8;
                libc::tcsetattr(master.as_raw_fd(), libc::TCSANOW, &tio);
            }
        }

        let slave_fd = slave.as_raw_fd();
        let folder_raw = folder.as_raw_fd();

        stage.before_syscall();
        // SAFETY: fork + strictly async-signal-safe child setup (ZERO heap allocations!) + execvpe.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            let error = io::Error::last_os_error();
            return Err(stage.negative_pid(error));
        }
        if pid == 0 {
            // Child process — strictly async-signal-safe calls only!
            unsafe {
                // (Its folder first, before any descriptor is put in another's place: in a
                // daemon with its first ones closed, the folder's number is one its terminal
                // takes. The right to enter can have gone since the folder was opened: then
                // nothing of the run's own runs.)
                if libc::fchdir(folder_raw) < 0 {
                    libc::_exit(126);
                }
                libc::close(folder_raw);
                libc::setsid();
                libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0);
                libc::dup2(slave_fd, 0);
                libc::dup2(slave_fd, 1);
                libc::dup2(slave_fd, 2);
                // Reset signal dispositions inherited from daemon.
                for sig in [libc::SIGINT, libc::SIGQUIT, libc::SIGPIPE, libc::SIGTERM, libc::SIGHUP, libc::SIGCHLD] {
                    libc::signal(sig, libc::SIG_DFL);
                }
                // The supervisor's channel where it is looked for, and nothing else of the
                // daemon's: every other descriptor closes as it starts (another agent's
                // terminal, a socket of the daemon's).
                if supervise_raw >= 0 && libc::dup2(supervise_raw, SUPERVISE_FD) < 0 {
                    libc::_exit(126);
                }
                // (From the first one not given: with no supervisor, whatever had its number
                // went in, a terminal of another run's while the daemon was handing over.)
                let first_closed = if supervise_raw >= 0 { SUPERVISE_FD + 1 } else { 3 };
                if olo_armada_proto::fds::cloexec_from(first_closed as u32).is_err() {
                    libc::_exit(126);
                }
                // (Its own program's file, where the daemon holds it, stays open across the
                // exec: the one descriptor kept, after every one was marked to close.)
                if held_raw >= 0 && libc::fcntl(held_raw, libc::F_SETFD, 0) < 0 {
                    libc::_exit(126);
                }
                // (Its init ends the run if the daemon ends: as `SIGTERM` would. Asked of the
                // forking thread, which is the daemon's main one ([`crate::PtyManager::
                // fork_on_this_thread`]): the one that executes the next build at an update,
                // so the run is the next build's, not ended.)
                if under_init {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0);
                    if libc::getppid() != parent {
                        libc::_exit(126);
                    }
                }
                // (A job's gate, holding nothing else of the daemon's: `gate`'s doc says why.)
                if gate_raw >= 0 {
                    if olo_armada_proto::fds::close_from_but(first_closed as u32, gate_raw as u32).is_err() {
                        libc::_exit(126);
                    }
                    let mut word = 0u8;
                    loop {
                        match libc::read(gate_raw, (&raw mut word).cast(), 1) {
                            1 => break,
                            n if n < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) => continue,
                            _ => libc::_exit(126),
                        }
                    }
                    libc::close(gate_raw);
                }
            }

            unsafe {
                libc::execvpe(c_program.as_ptr(), c_argv_ptrs.as_ptr(), c_env_ptrs.as_ptr());
                libc::_exit(127);
            }
        }
        drop((folder, supervise_fd, gate_fd, held_fd));
        // SAFETY: a stat of a descriptor we hold into a struct of ours.
        let slave_rdev = unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(slave.as_raw_fd(), &mut st) == 0 { st.st_rdev } else { 0 }
        };
        drop(slave);
        Ok(Self { master, pid, started_ns: Some(monotonic_ns()), slave_rdev })
    }

    /// Adopt a master fd + pid inherited across a `SIGURG` hot-upgrade `exec`.
    ///
    /// # Safety
    /// `master_fd` must be a valid open PTY master file descriptor inherited from the previous daemon.
    pub unsafe fn adopt(master_fd: RawFd, pid: libc::pid_t, started_ns: Option<u64>) -> Self {
        set_cloexec(master_fd, true);
        let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
        let slave_rdev = crate::job::slave_rdev(master.as_raw_fd()).unwrap_or(0);
        Self { master, pid, started_ns, slave_rdev }
    }

    /// Update the PTY kernel window size (`TIOCSWINSZ`).
    pub fn resize(&self, cols: u16, rows: u16, cell_w: u16, cell_h: u16) -> io::Result<()> {
        let ws = libc::winsize { ws_row: rows.max(1), ws_col: cols.max(1), ws_xpixel: cols.saturating_mul(cell_w), ws_ypixel: rows.saturating_mul(cell_h) };
        // SAFETY: TIOCSWINSZ on valid master fd.
        if unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Send a POSIX signal to the PTY's foreground process group (fallback to child pid).
    pub fn signal(&self, sig: libc::c_int) {
        unsafe {
            if libc::kill(-self.pid, sig) != 0 {
                let _ = libc::kill(self.pid, sig);
            }
        }
    }

    /// Its program's end, where it has ended, read without waiting for it
    /// ([`ended_unwaited`]): its exit code.
    pub fn ended(&self) -> Option<i32> {
        self.ended_signal().map(|(code, _)| code)
    }

    /// [`Self::ended`], with the signal that ended it, where one did.
    pub fn ended_signal(&self) -> Option<(i32, Option<i32>)> {
        ended_unwaited(self.pid, false)
    }

    /// Non-blocking check whether the child has exited.
    pub fn try_wait(&self) -> Option<i32> {
        self.try_wait_signal().map(|(code, _)| code)
    }

    /// [`Self::try_wait`], with the signal that ended it, where one did (its code 128 and it).
    pub fn try_wait_signal(&self) -> Option<(i32, Option<i32>)> {
        let mut status: libc::c_int = 0;
        // SAFETY: waitpid WNOHANG on our direct child.
        let r = unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) };
        if r == self.pid {
            if libc::WIFEXITED(status) {
                Some((libc::WEXITSTATUS(status), None))
            } else if libc::WIFSIGNALED(status) {
                Some((128 + libc::WTERMSIG(status), Some(libc::WTERMSIG(status))))
            } else {
                Some((-1, None))
            }
        } else {
            None
        }
    }

    /// Keep master fd open across an imminent `exec` hot-upgrade.
    pub fn prepare_for_exec(&self) -> RawFd {
        let fd = self.master.as_raw_fd();
        set_cloexec(fd, false);
        fd
    }
}

/// Write a `SIGURG` hot-upgrade handoff manifest with `0600` permissions.
pub fn write_handoff_file(path: &Path, entries: &[HandoffEntry]) -> io::Result<()> {
    let data = serde_json::to_vec_pretty(entries).map_err(io::Error::other)?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(tmp, path)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Read as _;
    use std::os::fd::AsFd as _;
    use std::os::unix::ffi::OsStringExt as _;
    use std::time::{Duration, Instant};

    /// Ends only a test that hangs.
    const HANG_GUARD: Duration = Duration::from_secs(75);

    /// The pid of the test that started this one again, alone, with an environment of its own.
    const PARENT: &str = "OLO_PTY_ENV_PARENT";

    /// How `child`, a test's own, ended (none: it hung, and was ended here), waited for.
    pub(crate) fn ended(child: &SpawnedPty) -> Option<(i32, Option<i32>)> {
        let guard = Instant::now() + HANG_GUARD;
        let mut end = ended_unwaited(child.pid, false);
        while end.is_none() && Instant::now() < guard {
            std::thread::sleep(Duration::from_millis(5));
            end = ended_unwaited(child.pid, false);
        }
        // SAFETY: a signal to a child not yet waited for, its number its own, and its wait.
        unsafe {
            if end.is_none() {
                libc::kill(child.pid, libc::SIGKILL);
            }
            libc::waitpid(child.pid, std::ptr::null_mut(), 0);
        }
        end
    }

    /// What `cfg`'s program wrote on its terminal, run to its end: a few hundred bytes, which
    /// the terminal holds till they are read.
    fn written(cfg: &PtySpawnConfig) -> Vec<u8> {
        let child = SpawnedPty::spawn(cfg).unwrap();
        assert_eq!(ended(&child), Some((0, None)));
        let mut said = Vec::new();
        // (A terminal's other end closed reads as an error, after everything written.)
        let _ = std::fs::File::from(child.master).read_to_end(&mut said);
        said
    }

    /// Runs test `name` again alone, in a process with `vars` for its environment, where what
    /// it changes of that process is no other test's: false once it has passed there. True in
    /// that process, which is one whose parent is this test and that runs nothing else.
    fn alone(name: &str, vars: &[(OsString, OsString)]) -> bool {
        let args = ["--exact", name, "--test-threads=1", "--nocapture"];
        // SAFETY: getppid has no preconditions.
        let parent = unsafe { libc::getppid() }.to_string();
        if std::env::var(PARENT).is_ok_and(|by| by == parent) && std::env::args().skip(1).eq(args) {
            return true;
        }
        let vars = vars.iter().map(|(k, v)| (k, v));
        let out = std::process::Command::new(std::env::current_exe().unwrap()).args(args).env_clear().env(PARENT, std::process::id().to_string()).envs(vars).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && said.contains("1 passed"), "{said}{}", String::from_utf8_lossy(&out.stderr));
        false
    }

    /// `argv` run in `/`, with no init.
    fn run_of(argv: &[&str]) -> PtySpawnConfig {
        PtySpawnConfig {
            argv: argv.iter().map(|a| (*a).to_owned()).collect(),
            cwd: "/".into(),
            cols: 80,
            rows: 24,
            env: BTreeMap::new(),
            env_strip: Vec::new(),
            allow_token_pool: false,
            init: None,
            supervise: None,
            run: 0,
            personal: false,
            inherit: Inherit::Allowlisted,
            job: None,
            gate: None,
        }
    }

    #[test]
    fn a_terminal_stays_attached_when_no_more_descriptors_are_available() {
        use crate::{PtyEvent, PtyManager};
        if !alone("pty::tests::a_terminal_stays_attached_when_no_more_descriptors_are_available", &[]) {
            return;
        }
        let mut cfg = run_of(&["/bin/sh", "-c", "printf R; read line"]);
        cfg.run = 1;
        let folder = open_folder(&cfg.cwd).unwrap();
        let manager = PtyManager::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: this test runs alone in a subprocess. Only its soft limit changes.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) }, 0);
        let session = manager
            .spawn_recorded("site".into(), "lead".into(), &cfg, folder, Some(tx), |_| {
                // Standard input and the two output streams occupy all three slots.
                // A limit of zero would also make poll reject a single descriptor.
                let full = libc::rlimit { rlim_cur: 3, ..limit };
                assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &full) }, 0);
                |_| {}
            })
            .unwrap();
        let first = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
        let read = matches!(&first, PtyEvent::Output { bytes, .. } if bytes == b"R");
        session.terminate(Duration::from_millis(300));
        let end = if read { rx.recv_timeout(Duration::from_secs(10)).unwrap() } else { first };
        assert!(matches!(end, PtyEvent::Exited { .. }), "{end:?}");
        assert_reaped(session.pid);
        assert!(read, "the terminal never delivered its first byte");
        assert_eq!(session.wait_exit(), 128 + libc::SIGTERM);
    }

    /// A PTY reader must reap its own child before announcing the exit.
    pub(crate) fn assert_reaped(pid: u32) {
        let pid = pid as libc::pid_t;
        // SAFETY: wait only for a test child whose reader has announced an exit.
        let waited = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        if waited == 0 {
            // SAFETY: this child is still ours. Clean it up before failing the test.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, std::ptr::null_mut(), 0);
            }
        }
        assert_eq!(waited, -1, "the reader announced an exit without reaping the child");
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ECHILD));
    }

    /// A daemon whose standard input, output and error are closed starts its runs all the same,
    /// each with its terminal on all three. (The folder's descriptor had one of those numbers,
    /// and the terminal was put there before the folder was entered. The terminal's own was 2,
    /// which closed as the program started.)
    #[test]
    fn a_run_starts_where_the_daemons_first_descriptors_are_closed() {
        if !alone("pty::tests::a_run_starts_where_the_daemons_first_descriptors_are_closed", &[]) {
            return;
        }
        // SAFETY: this process runs this test alone. Its own three are kept above the numbers
        // the run takes and put back before anything is printed.
        let kept = [0, 1, 2].map(|fd| unsafe {
            let kept = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 10);
            libc::close(fd);
            kept
        });
        let run = run_of(&["/bin/sh", "-c", "test -t 0 || exit 10; test -t 1 || exit 11; test -t 2 || exit 12"]);
        let end = SpawnedPty::spawn(&run).map(|child| ended(&child));
        for (fd, kept) in (0..).zip(kept) {
            // SAFETY: as above.
            unsafe { libc::dup2(kept, fd) };
        }
        assert_eq!(end.unwrap(), Some((0, None)));
    }

    /// A run is given the daemon's variables byte for byte, whatever one of them holds. (One
    /// that isn't UTF-8, even one no run is given, ended the daemon as any run started.)
    #[test]
    fn a_run_is_given_variables_that_are_not_utf8_as_they_are() {
        let raw = |bytes: &[u8]| OsString::from_vec(bytes.to_vec());
        let vars = [
            ("NODE_PATH".into(), raw(b"/lib/\xff")),
            ("EDITOR".into(), raw(b"edit\xff")),
            ("OPENAI_API_KEY".into(), raw(b"key\xff")),
            ("HTTPS_PROXY".into(), raw(b"proxy\xff")),
            (raw(b"NAME\xff"), "1".into()),
        ];
        if !alone("pty::tests::a_run_is_given_variables_that_are_not_utf8_as_they_are", &vars) {
            return;
        }
        let mut cfg = run_of(&["/bin/cat", "/proc/self/environ"]);
        cfg.env.insert("EDITOR".into(), raw(b"its own\xfe"));
        cfg.env_strip.push("OPENAI_API_KEY".into());
        let given = |cfg: &PtySpawnConfig| {
            let mut vars: Vec<Vec<u8>> = written(cfg).split(|b| *b == 0).filter(|var| !var.is_empty()).map(<[u8]>::to_vec).collect();
            vars.sort();
            vars
        };
        let allowed: [&[u8]; 4] = [b"COLORTERM=truecolor", b"EDITOR=its own\xfe", b"NODE_PATH=/lib/\xff", b"TERM=xterm-256color"];
        assert_eq!(given(&cfg), allowed);

        cfg.inherit = Inherit::Whole;
        let marker = format!("{PARENT}={}", std::env::var(PARENT).unwrap());
        let mut whole = allowed.to_vec();
        whole.extend([&b"NAME\xff=1"[..], marker.as_bytes()]);
        whole.sort_unstable();
        assert_eq!(given(&cfg), whole);

        cfg.env.insert("HOLDS_A_NUL".into(), "a\0b".into());
        assert!(matches!(SpawnedPty::spawn(&cfg), Err(PtyError::InvalidString)));
    }

    #[test]
    fn a_variable_name_cannot_override_another_key_with_an_equals_sign() {
        let mut cfg = run_of(&["/bin/true"]);
        cfg.env.insert("TERM=wrong".into(), "ignored".into());
        if let Ok(child) = SpawnedPty::spawn(&cfg) {
            let _ = ended(&child);
            panic!("spawn accepted TERM=wrong as a variable name");
        }
    }

    /// A held program keeps nothing of the daemon's but its own file, and runs in the
    /// process forked for it: a config that gives it more, or runs it elsewhere, is refused
    /// before any fork.
    #[test]
    fn a_held_program_is_refused_an_init_a_gate_and_a_supervisors_channel() {
        let held = std::fs::File::open("/bin/true").unwrap();
        let (_ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let end = || std::sync::Arc::new(OwnedFd::from(theirs.try_clone().unwrap()));
        let plain = PtySpawnConfig {
            argv: vec!["held".into()],
            cwd: "/".into(),
            cols: 80,
            rows: 24,
            env: BTreeMap::new(),
            env_strip: Vec::new(),
            allow_token_pool: false,
            init: None,
            supervise: None,
            run: 0,
            personal: false,
            inherit: Inherit::Nothing,
            job: None,
            gate: None,
        };
        let cases = [
            ("an init", PtySpawnConfig { init: Some("/bin/true".into()), ..plain.clone() }),
            ("a gate", PtySpawnConfig { gate: Some(end()), ..plain.clone() }),
            ("a supervisor's channel", PtySpawnConfig { supervise: Some(end()), ..plain.clone() }),
        ];
        for (what, cfg) in cases {
            let folder = open_folder(&cfg.cwd).unwrap();
            let refused = record_launch(|stage| SpawnedPty::spawn_inner(&cfg, folder, Some(held.as_fd()), stage));
            assert!(matches!(&refused, Err(LaunchFailure::NoFork(PtyError::Io(why))) if why.kind() == io::ErrorKind::InvalidInput), "a held program was started with {what}");
        }
    }
}
