//! The daemon handed to its next build in place (`SIGURG`: an update), and what that
//! build takes up: each terminal (`handoff.json`, as every build has written it), each
//! running agent's sockets (`handoff-v2.json`), which its programs know by their paths and
//! which must be the same ones after, and each job's terminal (`handoff-jobs.json`,
//! ARMADA-HOST-8 B-2), named in that plan. Both are taken up only by the build this one executes:
//! it is given a token in its environment that the plan names, and the plan names the very
//! terminals file written with it. A build before v2026.12.07 leaves no such plan, nor says
//! each terminal's run and whether it is a person's: what it started is ended, by the sweep
//! ([`sweep_legacy`]).
//!
//! And the people's socket, to a build that says it takes it ([`Next`]): kept listening
//! across the exec, so that a person's ask made meanwhile waits for the next build instead
//! of being refused ([`peoples_socket`]).

use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use olo_armada_core::ArmadaEngine;
use olo_armada_core::endpoints::EndpointHandoff;
use olo_armada_core::engine::{CodexSubmissions, OpenTurns};
use olo_armada_core::jobs::AgentChildren;
use olo_armada_pty::{HandoffEntry, JobHandoff};
use serde::{Deserialize, Serialize};

/// What the runs a build takes over must be: an older build's are ended at this one's first
/// start. Raised whenever a run of an older build can't be taken up as it is (3, v2026.12.07:
/// each terminal's run and whether it is a person's said in the hand-over, each agent's own
/// sockets handed over in a plan). Kept in the state as `sandbox_version`, its name while
/// runs were sandboxes, which builds from then read; a run one of them started in its sandbox
/// is taken up as it is, and keeps that sandbox till it is started again.
pub const RUNS_VERSION: u32 = 3;
/// The token the build executed for an update is given.
const TOKEN_ENV: &str = "OLO_ARMADA_HANDOFF_TOKEN";
const PLAN_FILE: &str = "handoff-v2.json";
/// The jobs' terminals handed over: a file of its own, which a build before B-2 never reads
/// (its terminals file keeps its format).
pub const JOBS_FILE: &str = "handoff-jobs.json";

#[derive(Serialize, Deserialize)]
pub(crate) struct Plan {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account_runs: Option<serde_json::Value>,
    version: u32,
    token: String,
    endpoints: Vec<EndpointHandoff>,
    /// The terminals file written with it ([`file_id`]): a plan is taken up only with that
    /// very file. (A build of the older kind put in between, which reads only that file and
    /// leaves the plan and the token in its environment, executed this kind again: its own
    /// terminals were taken with the plan's sockets, whose numbers were its things now.)
    #[serde(default)]
    terminals_file: Option<FileId>,
    /// The people's socket, listening, open across the exec: for a build that says it takes
    /// it ([`Next::takes_peoples_socket`]), none for any other. (A build that doesn't read
    /// it would find its socket answering, its own, and end, saying another daemon was.)
    #[serde(default)]
    people_fd: Option<i32>,
    /// The lock on armadad.lock. Older versions leave it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state_fd: Option<RawFd>,
    /// The file at the daemon's socket's path as it was handed over (the socket's own): taken
    /// only where the path is that file still. (Removed and bound again by another program
    /// since, a second daemon, the path leads to it: the socket handed over would be served
    /// where nobody finds it, and the next build would never ask whether another daemon
    /// answers there.)
    #[serde(default)]
    people_file: Option<FileId>,
    /// The jobs' terminals file written with it ([`JOBS_FILE`]), where any job ran on one,
    /// for a build that says it takes them ([`Next::takes_job_terminals`]); taken up only
    /// with that very file.
    #[serde(default)]
    jobs_file: Option<FileId>,
    /// Agent jobs that write directly to their logs. Older builds omit
    /// these and end such jobs when they take over.
    #[serde(default)]
    agent_children: AgentChildren,
    /// Only this plan's terminals can continue their open turns.
    #[serde(default, skip_serializing_if = "OpenTurns::is_empty")]
    codex_turns: OpenTurns,
    #[serde(default, skip_serializing_if = "OpenTurns::is_empty")]
    agy_turns: OpenTurns,
    #[serde(default, skip_serializing_if = "OpenTurns::is_empty")]
    pi_turns: OpenTurns,
    #[serde(default, skip_serializing_if = "CodexSubmissions::is_empty")]
    codex_submissions: CodexSubmissions,
}

/// Which file it is: its device, inode and change time (a file put in its place by rename,
/// as every build writes the terminals file, is another).
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Copy, Debug)]
pub struct FileId {
    dev: u64,
    ino: u64,
    ctime_ns: i128,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ListRead {
    Missing,
    Present,
    Legacy,
}

// Check the original keys before Serde defaults hide modern fields
// such as a zero run number. An authenticated plan needs no second pass.
fn legacy_fields(bytes: &[u8]) -> bool {
    type Entry = std::collections::BTreeMap<String, serde::de::IgnoredAny>;
    serde_json::from_slice::<Vec<Entry>>(bytes).is_ok_and(|entries| {
        entries.iter().all(|entry| entry.keys().all(|key| matches!(key.as_str(), "pty_id" | "tree_id" | "handle" | "master_fd" | "pid" | "cols" | "rows" | "screen" | "input_seen")))
    })
}

/// The terminals file the build before wrote at `path`, read once, from the one file opened
/// (its identity and its entries both that file's: a file put in its place between a look
/// at which it was and the reading of it gave entries the identity didn't vouch for), and
/// gone: its entries; which file it was, where it was read whole (none: nothing vouches
/// for them), and whether it can be a legacy transfer.
pub fn take_terminals<T: serde::de::DeserializeOwned>(path: &Path, check_legacy: bool) -> (Vec<T>, Option<FileId>, ListRead) {
    use std::io::Read as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    const MAX: u64 = 16 << 20;
    let opened = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path);
    // (Its identity before it is removed: the removal changes its inode's change time, and
    // no plan was ever taken up.)
    let met = opened.as_ref().ok().map(|f| f.metadata());
    // Only ENOENT establishes absence. An unreadable path is evidence
    // of an incomplete transfer, even if its metadata is unreadable too.
    if matches!(&opened, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        return (Vec::new(), None, ListRead::Missing);
    }
    let _ = std::fs::remove_file(path);
    let (Ok(file), Some(Ok(m))) = (opened, met) else { return (Vec::new(), None, ListRead::Present) };
    if !m.is_file() {
        return (Vec::new(), None, ListRead::Present);
    }
    let id = FileId { dev: m.dev(), ino: m.ino(), ctime_ns: i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()) };
    let mut bytes = Vec::new();
    if file.take(MAX + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > MAX {
        return (Vec::new(), None, ListRead::Present);
    }
    match serde_json::from_slice::<Vec<T>>(&bytes) {
        Ok(entries) => {
            let list = if check_legacy && !entries.is_empty() && legacy_fields(&bytes) { ListRead::Legacy } else { ListRead::Present };
            (entries, Some(id), list)
        }
        Err(_) => (Vec::new(), None, ListRead::Present),
    }
}

/// [`FileId`] of the file at `path`, if one is there.
pub fn file_id(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt as _;
    let m = std::fs::symlink_metadata(path).ok()?;
    Some(FileId { dev: m.dev(), ino: m.ino(), ctime_ns: i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()) })
}

fn token() -> String {
    let mut raw = [0u8; 16];
    let _ = getrandom::fill(&mut raw);
    raw.iter().map(|b| format!("{b:02x}")).collect()
}

/// Writes what the next build takes up, with the terminals file written for it just before
/// (`terminals`), the people's socket where it is handed over (`people`, its descriptor),
/// and the jobs' terminals file where one was (`jobs`); the token it is to be given.
pub fn write(
    state_dir: &Path,
    engine: &ArmadaEngine,
    terminals: &Path,
    people: Option<(RawFd, FileId)>,
    state_fd: Option<RawFd>,
    jobs: Option<&Path>,
    account_runs: Option<serde_json::Value>,
) -> std::io::Result<String> {
    let token = token();
    let terminals_file = Some(file_id(terminals).ok_or_else(|| std::io::Error::other("the terminals file isn't there"))?);
    let jobs_file = jobs.map(|jobs| file_id(jobs).ok_or_else(|| std::io::Error::other("the jobs' terminals file isn't there"))).transpose()?;
    let (codex_turns, agy_turns, pi_turns) = engine.open_turns();
    let plan = Plan {
        account_runs,
        version: 2,
        token: token.clone(),
        endpoints: engine.endpoints.handoff(),
        terminals_file,
        people_fd: people.map(|(fd, _)| fd),
        state_fd,
        people_file: people.map(|(_, file)| file),
        jobs_file,
        agent_children: engine.jobs.agent_children(),
        codex_turns,
        agy_turns,
        pi_turns,
        codex_submissions: engine.codex_submissions(),
    };
    let path = state_dir.join(PLAN_FILE);
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec(&plan).map_err(std::io::Error::other)?)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&tmp, &path)?;
    Ok(token)
}

/// The jobs' terminals handed over (`entries`) written for the next build at `path`, the
/// account's alone, put in place whole.
/// The jobs' terminals handed over (`entries`), written at `path` ([`JOBS_FILE`]) for a build
/// that says it takes them ([`Next::takes_job_terminals`]).
pub fn write_jobs_file(path: &Path, entries: &[JobHandoff]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec(entries).map_err(std::io::Error::other)?)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&tmp, path)
}

/// The hand-over didn't happen: the sockets are this daemon's alone again.
pub fn undo(state_dir: &Path, engine: &ArmadaEngine) {
    let _ = std::fs::remove_file(state_dir.join(PLAN_FILE));
    let _ = std::fs::remove_file(state_dir.join(JOBS_FILE));
    engine.endpoints.handoff_undone();
}

/// The token for the build to be executed, by its environment's name.
pub fn token_env() -> &'static str {
    TOKEN_ENV
}

/// A leftover file cannot authorize the legacy sweep. Only a complete
/// transfer from before the authenticated plan can do that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrival {
    Cold,
    Compatible,
    Legacy,
    Unverified,
}

pub struct TakenUp {
    pub account_runs: Option<serde_json::Value>,
    pub terminals: Vec<HandoffEntry>,
    /// The jobs' terminals ([`JOBS_FILE`]).
    pub jobs: Vec<JobHandoff>,
    pub agent_children: AgentChildren,
    pub codex_turns: OpenTurns,
    pub agy_turns: OpenTurns,
    pub pi_turns: OpenTurns,
    pub codex_submissions: CodexSubmissions,
    pub endpoints: Vec<EndpointHandoff>,
    pub arrival: Arrival,
}

fn read_plan(path: &Path) -> (Option<Plan>, bool) {
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) {
        Ok(file) => file,
        Err(e) => return (None, e.kind() != std::io::ErrorKind::NotFound),
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return (None, true);
    }
    (serde_json::from_reader(std::io::BufReader::new(file)).ok(), true)
}

/// Only an in-place update can take the previous daemon's descriptors.
pub(crate) fn start_plan(state: &Path, given: Option<&str>) -> Option<Plan> {
    let given = given.filter(|token| !token.is_empty())?;
    let plan = read_plan(&state.join(PLAN_FILE)).0?;
    (plan.version == 2 && plan.token == given).then_some(plan)
}

/// A daemon keeps the same listener through an update. Check the descriptor
/// and the path before answering any requests on it.
pub(crate) fn peoples_socket(plan: Option<Plan>, sock: &Path) -> Option<Result<OwnedFd, String>> {
    let plan = plan?;
    let fd = plan.people_fd?;
    // (Standard input, output and errors are never one, nor is a number open to nothing.)
    // SAFETY: a look at a descriptor number of this process's; changes nothing.
    if fd <= 2 || unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return Some(Err(format!("the descriptor it names, {fd}, isn't one handed over")));
    }
    // SAFETY: open, and named by the plan of this very start (its token): the descriptor
    // the build before left open across its exec for this one, and nothing else's.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    olo_armada_pty::set_cloexec(fd.as_raw_fd(), true);
    Some(listening_at(&fd, sock, plan.people_file).map(|()| {
        if let Some(file) = plan.people_file {
            olo_armada_core::endpoints::wake_old_waiters(sock, (file.dev, file.ino));
        }
        fd
    }))
}

/// Lock before taking any handoff files, even when two sockets lead to
/// the same state through different paths. Use a file of our own because
/// Token Manager can hold a shared account lock on the directory itself.
/// Leave the file in place so every new start locks the same inode.
pub(crate) fn lock_state(state: &Path, plan: Option<&Plan>) -> Result<std::fs::File, String> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let problem = |e| format!("cannot lock the state folder {}: {e}", state.display());
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(state.join("armadad.lock"))
        .map_err(problem)?;
    let now = lock.metadata().map_err(problem)?;
    if !now.is_file() || now.nlink() != 1 {
        return Err(format!("invalid daemon lock in {}", state.display()));
    }
    let guard = if let Some(fd) = plan.and_then(|p| p.state_fd) {
        let mut meta = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: fstat writes to a valid buffer. Both calls inspect the
        // inherited descriptor before any threads start or take ownership.
        let handed = fd > 2 && Some(fd) != plan.and_then(|p| p.people_fd) && unsafe { libc::fcntl(fd, libc::F_GETFD) == 0 && libc::fstat(fd, meta.as_mut_ptr()) == 0 };
        if !handed {
            return Err("the daemon lock was not handed over".into());
        }
        // SAFETY: fstat succeeded on the inherited lock.
        let was = unsafe { meta.assume_init() };
        if (was.st_dev, was.st_ino) != (now.dev(), now.ino()) {
            return Err(format!("the state folder {} changed during the update", state.display()));
        }
        // SAFETY: The plan for this start names the open lock file just
        // verified. Only this build takes it over from the previous build.
        let passed = unsafe { std::fs::File::from_raw_fd(fd) };
        olo_armada_pty::set_cloexec(fd, true);
        passed
    } else {
        lock
    };
    guard.try_lock().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => format!("another olo-armadad is using the state folder {}", state.display()),
        std::fs::TryLockError::Error(e) => problem(e),
    })?;
    Ok(guard)
}

/// Whether `fd` is a Unix stream socket listening, bound at `path` itself, which is `file`
/// still (the socket's own file as it was handed over); else why not.
fn listening_at(fd: &OwnedFd, path: &Path, file: Option<FileId>) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::FileTypeExt as _;
    let raw = fd.as_raw_fd();
    let option = |name: libc::c_int| {
        let mut value: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: an integer option of a descriptor of ours, into an integer of ours.
        (unsafe { libc::getsockopt(raw, libc::SOL_SOCKET, name, (&raw mut value).cast(), &mut len) } == 0).then_some(value)
    };
    if option(libc::SO_DOMAIN) != Some(libc::AF_UNIX) || option(libc::SO_TYPE) != Some(libc::SOCK_STREAM) {
        return Err("it isn't a Unix stream socket".into());
    }
    if option(libc::SO_ACCEPTCONN) != Some(1) {
        return Err("it isn't listening".into());
    }
    // SAFETY: zeroes are a valid sockaddr_un.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    // SAFETY: the address of a descriptor of ours, into a sockaddr_un of ours, `len` its size.
    if unsafe { libc::getsockname(raw, (&raw mut addr).cast(), &mut len) } != 0 {
        return Err("its address can't be read".into());
    }
    let named = (len as usize).saturating_sub(std::mem::size_of::<libc::sa_family_t>()).min(addr.sun_path.len());
    let mut bound: Vec<u8> = addr.sun_path[..named].iter().map(|&c| c as u8).collect();
    while bound.last() == Some(&0) {
        bound.pop();
    }
    if bound != path.as_os_str().as_bytes() {
        return Err(format!("it is bound at {}", String::from_utf8_lossy(&bound)));
    }
    let Some(file) = file else { return Err("the plan names no file for it".into()) };
    match file_id(path) {
        None => Err(format!("{} is gone", path.display())),
        Some(now) if now != file || !std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket()) => {
            Err(format!("{} is another file now than the one handed over", path.display()))
        }
        Some(_) => Ok(()),
    }
}

/// The next build, as the file installed at the daemon's path is when it hands itself
/// over: opened once, its word read from that descriptor
/// ([`olo_armada_proto::handover`]), and, where it takes the people's socket, executed
/// from that same descriptor, so that the build handed the socket is the very file that
/// said it takes it (one put at the path between the look and the exec isn't run).
pub struct Next {
    file: std::fs::File,
    path: PathBuf,
    /// It says it takes the people's socket open.
    pub takes_peoples_socket: bool,
    /// It says it takes the jobs' terminals ([`JOBS_FILE`]). One that doesn't (a build before
    /// jobs had terminals) would hold each open and never read it: the job would stop once
    /// its terminal's buffer filled, its end never told.
    pub takes_job_terminals: bool,
}

impl Next {
    /// The file at `path` (no pipe or device waited on: anything but a file says nothing).
    pub fn open(path: &Path) -> Option<Next> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY).open(path).ok()?;
        let takes_peoples_socket = olo_armada_proto::handover::takes_peoples_socket(&file);
        let takes_job_terminals = olo_armada_proto::handover::takes_job_terminals(&file);
        Some(Next { file, path: path.to_owned(), takes_peoples_socket, takes_job_terminals })
    }

    pub fn takes_account_runs(&self) -> bool {
        olo_armada_proto::handover::takes_account_runs(&self.file)
    }

    pub fn takes_unsettled_runs(&self) -> bool {
        olo_armada_proto::handover::takes_unsettled_runs(&self.file)
    }

    pub fn takes_failed_terminals(&self) -> bool {
        olo_armada_proto::handover::takes_failed_terminals(&self.file)
    }

    pub fn takes_accounts(&self) -> bool {
        use olo_armada_proto::handover;
        handover::takes_accounts(&self.file, handover::ACCOUNT_DAEMON)
    }

    pub(crate) fn takes_state_lock(&self) -> bool {
        olo_armada_proto::handover::takes_state_lock(&self.file)
    }

    /// Executes it in place of this process, with this process's arguments and environment
    /// and `env` set: by its descriptor (`fexecve`) where `handing` (it takes the people's
    /// socket or the jobs' terminals, open across the exec for it), else by its path, as every
    /// build was executed.
    /// Returns only where it couldn't be.
    pub fn exec(&self, handing: bool, env: &[(&str, std::ffi::OsString)]) -> std::io::Error {
        exec_next(handing.then_some(&self.file), &self.path, env)
    }
}

/// The program at `path` executed in place of this process, with this process's arguments
/// and environment and `env` set, as every build executed its next. Returns only where it
/// couldn't be.
pub fn exec_by_path(path: &Path, env: &[(&str, std::ffi::OsString)]) -> std::io::Error {
    exec_next(None, path, env)
}

/// Keep SIGPIPE ignored through the exec. Resetting it even for the duration
/// of fexecve lets a write to a closed pipe on any thread end the daemon.
/// Command::exec resets it too and leaves it reset on failure.
fn exec_next(file: Option<&std::fs::File>, path: &Path, env: &[(&str, std::ffi::OsString)]) -> std::io::Error {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    let c = |bytes: &[u8]| CString::new(bytes).map_err(|_| std::io::Error::other("an argument or a variable of the environment holds a NUL"));
    let built = (|| -> std::io::Result<(Vec<CString>, Vec<CString>)> {
        let mut argv = vec![c(path.as_os_str().as_bytes())?];
        for arg in std::env::args_os().skip(1) {
            argv.push(c(arg.as_bytes())?);
        }
        let mut envp = Vec::new();
        let set = std::env::vars_os().filter(|(k, _)| !env.iter().any(|(name, _)| k.as_bytes() == name.as_bytes()));
        for (k, v) in set.chain(env.iter().map(|(k, v)| (std::ffi::OsString::from(k), v.clone()))) {
            envp.push(c(&[k.as_bytes(), b"=", v.as_bytes()].concat())?);
        }
        Ok((argv, envp))
    })();
    let (argv, envp) = match built {
        Ok(built) => built,
        Err(e) => return e,
    };
    let argv_ptrs: Vec<*const libc::c_char> = argv.iter().map(|a| a.as_ptr()).chain(std::iter::once(std::ptr::null())).collect();
    let envp_ptrs: Vec<*const libc::c_char> = envp.iter().map(|e| e.as_ptr()).chain(std::iter::once(std::ptr::null())).collect();
    // SAFETY: both arrays of live C strings end in a null pointer. Only the
    // calling thread changes its mask for the descriptor handoff.
    unsafe {
        let Some(file) = file else {
            libc::execve(argv_ptrs[0], argv_ptrs.as_ptr(), envp_ptrs.as_ptr());
            return std::io::Error::last_os_error();
        };
        let mut none: libc::sigset_t = std::mem::zeroed();
        let mut was: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut none);
        libc::pthread_sigmask(libc::SIG_SETMASK, &none, &mut was);
        libc::fexecve(file.as_raw_fd(), argv_ptrs.as_ptr(), envp_ptrs.as_ptr());
        let err = std::io::Error::last_os_error();
        libc::pthread_sigmask(libc::SIG_SETMASK, &was, std::ptr::null_mut());
        err
    }
}

/// The token this start was given ([`token_env`]), taken out of its environment: read once.
pub fn given_token() -> Option<String> {
    let given = std::env::var_os(TOKEN_ENV).map(|token| token.into_string().unwrap_or_default());
    // SAFETY: at the daemon's start, before any thread reads the environment.
    unsafe { std::env::remove_var(TOKEN_ENV) };
    given
}

/// Read all the transfer files together. If any of them signals a
/// modern transfer, a broken plan cannot turn it into a legacy one.
pub fn take(state_dir: &Path, transfer: (Vec<HandoffEntry>, Option<FileId>, ListRead), given: Option<String>) -> TakenUp {
    take_with(state_dir, transfer, given, inherited)
}

fn take_with(state_dir: &Path, transfer: (Vec<HandoffEntry>, Option<FileId>, ListRead), given: Option<String>, inherited: impl Fn(&HandoffEntry) -> bool) -> TakenUp {
    let (terminals, terminals_file, list) = transfer;
    let path = state_dir.join(PLAN_FILE);
    let (plan, plan_seen) = read_plan(&path);
    let _ = std::fs::remove_file(&path);
    let (jobs, jobs_file, jobs_list) = take_terminals::<JobHandoff>(&state_dir.join(JOBS_FILE), false);
    match plan {
        Some(plan) if plan.version == 2 && !plan.token.is_empty() && given.as_deref() == Some(plan.token.as_str()) && terminals_file.is_some() && plan.terminals_file == terminals_file => {
            // (Its jobs' terminals, from the very file it names: none where it names none.)
            let jobs = if plan.jobs_file.is_some() && plan.jobs_file == jobs_file { jobs } else { Vec::new() };
            let jobs = jobs.into_iter().filter(|j| j.entry.kept.is_none()).map(|j| JobHandoff { entry: confined(j.entry, state_dir), ..j }).collect();
            TakenUp {
                terminals: terminals.into_iter().map(|e| confined(e, state_dir)).collect(),
                jobs,
                agent_children: plan.agent_children,
                codex_turns: plan.codex_turns,
                agy_turns: plan.agy_turns,
                pi_turns: plan.pi_turns,
                codex_submissions: plan.codex_submissions,
                endpoints: plan.endpoints,
                account_runs: plan.account_runs,
                arrival: Arrival::Compatible,
            }
        }
        _ => {
            // Before v2026.12.07 the terminal list was the only file.
            // Each master must still belong to the session in that list.
            let count = terminals.len();
            let mut masters = std::collections::BTreeSet::new();
            let terminals: Vec<_> = terminals.into_iter().filter(|entry| inherited(entry) && masters.insert(entry.master_fd)).map(|e| confined(e, state_dir)).collect();
            let arrival = match list {
                _ if given.is_some() || plan_seen || jobs_list != ListRead::Missing => Arrival::Unverified,
                ListRead::Missing => Arrival::Cold,
                ListRead::Legacy if terminals_file.is_some() && count > 0 && terminals.len() == count => Arrival::Legacy,
                _ => Arrival::Unverified,
            };
            TakenUp {
                terminals,
                jobs: jobs.into_iter().filter(|j| inherited(&j.entry) && masters.insert(j.entry.master_fd)).map(|j| JobHandoff { entry: confined(j.entry, state_dir), ..j }).collect(),
                agent_children: AgentChildren::new(),
                codex_turns: OpenTurns::new(),
                agy_turns: OpenTurns::new(),
                pi_turns: OpenTurns::new(),
                codex_submissions: CodexSubmissions::new(),
                endpoints: Vec::new(),
                account_runs: None,
                arrival,
            }
        }
    }
}

/// Whether `entry`'s descriptor is, in this process, the master of a terminal whose session
/// is the one its process leads: as a build that executed this one held it, and as no
/// descriptor of a cold start is.
fn inherited(entry: &HandoffEntry) -> bool {
    let mut n: libc::c_uint = 0;
    let mut sid: libc::pid_t = 0;
    // SAFETY: two queries of a descriptor into integers of ours; on any descriptor that
    // isn't a terminal's master they fail and change nothing.
    // A retained shell's private snapshot belongs only to an authenticated
    // update, even if a terminal happens to match at a later start.
    entry.kept.is_none()
        && entry.master_fd > 2
        && unsafe { libc::ioctl(entry.master_fd, libc::TIOCGPTN, &mut n) } == 0
        && unsafe { libc::ioctl(entry.master_fd, libc::TIOCGSID, &mut sid) } == 0
        && sid > 1
        && sid as u32 == entry.pid
}

/// `entry` with its screen kept only where it is a file of the state folder's own.
fn confined(mut entry: HandoffEntry, state_dir: &Path) -> HandoffEntry {
    // (The very file a hand-over writes for this terminal, and no other: by any name in the
    // state folder, a damaged record had the database, or the vault's key, read as a screen
    // and removed.)
    if entry.kept.is_some() {
        entry.screen = None;
        return entry;
    }
    let own = state_dir.join(format!("handoff-{}.screen", entry.pty_id));
    if entry.screen.as_deref().is_some_and(|f| f != own || entry.pty_id.contains('/') || !std::fs::symlink_metadata(f).is_ok_and(|m| m.file_type().is_file() && m.len() <= 64 * 1024 * 1024)) {
        entry.screen = None;
    }
    entry
}

/// A service daemon recognizes its cgroup by its path, all its
/// members, the systemd invocation and the daemon's own parent.
/// A private daemon can clean up children inherited across exec.
#[derive(Clone, Default)]
struct Machine {
    cgroup: Option<String>,
    members: Option<String>,
    invocation_id: bool,
    parent_is_systemd: bool,
    me: i32,
    children: Vec<i32>,
    sessions: Vec<i32>,
}

impl Machine {
    fn this(engine: &ArmadaEngine, handed_over: bool) -> std::io::Result<Self> {
        // SAFETY: getpid and getppid have no preconditions.
        let (me, parent) = unsafe { (libc::getpid(), libc::getppid()) };
        let invocation_id = std::env::var_os("INVOCATION_ID").is_some_and(|v| !v.is_empty());
        let parent_is_systemd = invocation_id && parent > 0 && std::fs::read_to_string(format!("/proc/{parent}/comm"))?.trim_end() == "systemd";
        let mut host = Self { invocation_id, parent_is_systemd, me, ..Self::default() };
        if parent_is_systemd {
            host.cgroup = unified_group(&std::fs::read_to_string("/proc/self/cgroup")?);
            if let Some(path) = host.service() {
                host.members = Some(std::fs::read_to_string(PathBuf::from("/sys/fs/cgroup").join(path.trim_start_matches('/')).join("cgroup.procs"))?);
                return Ok(host);
            }
        }
        if handed_over {
            let children = std::fs::read_to_string(format!("/proc/{me}/task/{me}/children"))?;
            host.children = numbers(&children)?;
            host.sessions = engine.ptys.all().iter().filter(|s| s.is_alive()).map(|s| s.pid as i32).collect();
        }
        Ok(host)
    }

    // A daemon run by hand inside an agent inherits the service's
    // cgroup and can inherit INVOCATION_ID. Its parent is not systemd.
    fn service(&self) -> Option<&str> {
        self.cgroup.as_deref().filter(|path| self.invocation_id && self.parent_is_systemd && path.ends_with("/olo-armadad.service"))
    }
}

fn numbers(text: &str) -> std::io::Result<Vec<i32>> {
    text.split_ascii_whitespace().map(|s| s.parse::<i32>().ok().filter(|p| *p > 0).ok_or_else(|| std::io::Error::other("incomplete process list"))).collect()
}

fn unified_group(text: &str) -> Option<String> {
    text.lines().find_map(|line| line.strip_prefix("0::")).map(str::to_owned)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Process {
    pid: i32,
    start: u64,
    parent: i32,
    group: i32,
    session: i32,
}

trait Processes {
    type Held;
    fn list(&self) -> std::io::Result<Vec<i32>>;
    fn read(&self, pid: i32) -> std::io::Result<Option<Process>>;
    fn pin(&mut self, pid: i32) -> std::io::Result<Option<Self::Held>>;
    fn member(&self, pid: i32, service: &str) -> std::io::Result<bool>;
    fn end(&mut self, process: Self::Held) -> std::io::Result<bool>;
}

struct Kernel;

// Only a process that has gone away is safe to omit from the sweep.
fn present<T>(read: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match read {
        Err(e) if matches!(e.raw_os_error(), Some(libc::ESRCH | libc::ENOENT)) => Ok(None),
        value => value.map(Some),
    }
}

impl Processes for Kernel {
    type Held = OwnedFd;

    fn list(&self) -> std::io::Result<Vec<i32>> {
        let mut pids = Vec::new();
        for entry in std::fs::read_dir("/proc")? {
            if let Some(pid) = entry?.file_name().to_str().and_then(|name| name.parse::<i32>().ok()) {
                pids.push(pid);
            }
        }
        Ok(pids)
    }

    fn read(&self, pid: i32) -> std::io::Result<Option<Process>> {
        let Some(bytes) = present(std::fs::read(format!("/proc/{pid}/stat")))? else { return Ok(None) };
        // comm can contain spaces, ')' and non-UTF-8 bytes. The fields
        // after it are ASCII. Field 22 is the start time in clock ticks.
        let bad = || std::io::Error::other("incomplete process record");
        let split = bytes.iter().rposition(|b| *b == b')').ok_or_else(bad)?;
        let mut fields = std::str::from_utf8(&bytes[split + 1..]).map_err(|_| bad())?.split_ascii_whitespace();
        let parent = fields.nth(1).and_then(|s| s.parse().ok()).ok_or_else(bad)?;
        let group = fields.next().and_then(|s| s.parse().ok()).ok_or_else(bad)?;
        let session = fields.next().and_then(|s| s.parse().ok()).ok_or_else(bad)?;
        let start = fields.nth(15).and_then(|s| s.parse().ok()).ok_or_else(bad)?;
        Ok(Some(Process { pid, parent, group, session, start }))
    }

    fn pin(&mut self, pid: i32) -> std::io::Result<Option<OwnedFd>> {
        // SAFETY: pidfd_open creates a new descriptor or returns -1.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
        if fd < 0 {
            return present(Err(std::io::Error::last_os_error()));
        }
        // SAFETY: we are the sole owner of the new descriptor.
        Ok(Some(unsafe { OwnedFd::from_raw_fd(fd as RawFd) }))
    }

    fn member(&self, pid: i32, service: &str) -> std::io::Result<bool> {
        Ok(present(std::fs::read_to_string(format!("/proc/{pid}/cgroup")))?.is_some_and(|text| unified_group(&text).as_deref() == Some(service)))
    }

    fn end(&mut self, process: OwnedFd) -> std::io::Result<bool> {
        // SAFETY: the pidfd still names the process we checked. No
        // numeric PID or group can be retargeted by the kernel here.
        let rc = unsafe { libc::syscall(libc::SYS_pidfd_send_signal, process.as_raw_fd(), libc::SIGKILL, std::ptr::null::<libc::siginfo_t>(), 0u32) };
        if rc == 0 {
            return Ok(true);
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) { Ok(false) } else { Err(error) }
    }
}

impl Machine {
    /// Pin the candidate before checking that the same process still
    /// belongs to this service, child group or inherited terminal.
    fn end(&self, table: &mut impl Processes, candidate: Process, leader: Option<Process>) -> std::io::Result<usize> {
        let Some(held) = table.pin(candidate.pid)? else { return Ok(0) };
        let Some(now) = table.read(candidate.pid)? else { return Ok(0) };
        if now != candidate {
            return Err(std::io::Error::other("process changed during legacy cleanup"));
        }
        if let Some(path) = self.service()
            && !table.member(now.pid, path)?
        {
            return Err(std::io::Error::other("service membership changed during legacy cleanup"));
        }
        if let Some(owner) = leader
            && table.read(owner.pid)? != Some(owner)
        {
            return Err(std::io::Error::other("the inherited child changed during legacy cleanup"));
        }
        table.end(held).map(usize::from)
    }

    fn clean(&self, table: &mut impl Processes, handed_over: bool) -> std::io::Result<usize> {
        use std::collections::{BTreeMap, BTreeSet};
        let ours = |pid: i32| pid > 1 && pid != self.me;
        let mut count = 0;
        if self.service().is_some() {
            // A zero is a process hidden by a PID namespace. A private
            // daemon must never treat the visible subset as its own.
            let members = numbers(self.members.as_deref().ok_or_else(|| std::io::Error::other("unreadable service membership"))?)?;
            if !members.contains(&self.me) {
                return Err(std::io::Error::other("daemon missing from service membership"));
            }
            for pid in members.into_iter().filter(|p| ours(*p)).collect::<BTreeSet<_>>() {
                if let Some(process) = table.read(pid)? {
                    count += self.end(table, process, None)?;
                }
            }
        } else if handed_over {
            // A cold start owns none of the previous daemon's children.
            // Across exec, the child itself vouches for its group and
            // a terminal taken up with it vouches for its session.
            let mut children = BTreeMap::new();
            for &pid in &self.children {
                if ours(pid)
                    && let Some(child) = table.read(pid)?
                {
                    if child.parent != self.me {
                        return Err(std::io::Error::other("inherited child changed during legacy cleanup"));
                    }
                    children.insert(pid, child);
                }
            }
            // The children file can be incomplete as processes exit.
            // Never trust a bare session number without its direct child.
            if self.sessions.iter().any(|pid| children.get(pid).is_none_or(|c| c.session != *pid)) {
                return Err(std::io::Error::other("inherited terminal missing from child list"));
            }
            if children.values().any(|c| c.group == c.pid || self.sessions.contains(&c.pid)) {
                // End group members individually before their leaders.
                // A group number alone can refer to an unrelated group.
                for pid in table.list()? {
                    if !ours(pid) || children.contains_key(&pid) {
                        continue;
                    }
                    let Some(member) = table.read(pid)? else { continue };
                    let owner = children
                        .get(&member.group)
                        .filter(|child| child.group == child.pid)
                        .or_else(|| children.get(&member.session).filter(|child| child.session == child.pid && self.sessions.contains(&member.session)));
                    if let Some(owner) = owner {
                        count += self.end(table, member, Some(*owner))?;
                    }
                }
            }
            for child in children.into_values() {
                count += self.end(table, child, None)?;
            }
        }
        Ok(count)
    }
}

/// The first start after an incompatible build retires its old runs.
/// A compatible exec keeps its current runs even if earlier cleanup
/// failed. The next cold start or legacy handoff can retry the sweep.
pub fn sweep_legacy(engine: &ArmadaEngine, arrival: Arrival) {
    match sweep(&engine.db, arrival, || Machine::this(engine, arrival == Arrival::Legacy), &mut Kernel) {
        Ok(0) => {}
        Ok(ended) => tracing::warn!(ended, "Stopped runs from before v2026.12.07. Start those agents again."),
        Err(error) => tracing::warn!(%error, "Legacy run cleanup is incomplete. Armada will retry on the next cold start or legacy handoff."),
    }
}

fn sweep(db: &olo_armada_core::db::Db, arrival: Arrival, machine: impl FnOnce() -> std::io::Result<Machine>, table: &mut impl Processes) -> Result<usize, String> {
    let error = |e: olo_armada_core::db::DbError| e.to_string();
    if arrival == Arrival::Legacy {
        // An old executable can run on an already migrated database.
        // A crash or partial pass must not leave that marker in place.
        db.set_meta("sandbox_version", None).map_err(error)?;
    } else if arrival != Arrival::Cold {
        return Ok(0);
    } else if let Some(version) = db.get_meta("sandbox_version").map_err(error)?
        && version.parse::<u32>().map_err(|e| e.to_string())? >= RUNS_VERSION
    {
        return Ok(0);
    }
    let ended = machine().and_then(|m| m.clean(table, arrival == Arrival::Legacy)).map_err(|e| e.to_string())?;
    db.finish_legacy_runs(RUNS_VERSION).map_err(error)?;
    Ok(ended)
}

/// What an older build of Armada left on the host for its keys: the link to a forwarded
/// agent, and the file (and its `Include`) that pointed `ssh` at it. The keys come by each
/// agent's own SSH agent now. Only Armada's own file is taken out of an `Include` (one may
/// name others, which stay); a config that is a link to another file is left as it is.
pub fn remove_old_keys_link(home: &Path) {
    remove_old_keys_link_before_swap(home, || {});
}

fn remove_old_keys_link_before_swap(home: &Path, before_swap: impl FnOnce()) {
    use std::fs::{Metadata, OpenOptions};
    use std::io::{self, Read as _, Write as _};
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    fn read(path: &Path) -> io::Result<(Metadata, String)> {
        let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY).open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let text = io::read_to_string(file.take(meta.len().saturating_add(1)))?;
        if text.len() as u64 != meta.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((meta, text))
    }

    fn same(path: &Path, expected: &Metadata, text: &str) -> bool {
        read(path)
            .is_ok_and(|(m, actual)| m.dev() == expected.dev() && m.ino() == expected.ino() && m.mode() == expected.mode() && m.uid() == expected.uid() && m.gid() == expected.gid() && actual == text)
    }

    fn swap(a: &Path, b: &Path) -> io::Result<()> {
        let a = std::ffi::CString::new(a.as_os_str().as_encoded_bytes())?;
        let b = std::ffi::CString::new(b.as_os_str().as_encoded_bytes())?;
        // SAFETY: Both paths are terminated strings held until the exchange returns.
        if unsafe { libc::renameat2(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), libc::RENAME_EXCHANGE) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    let old = home.join(".ssh/olo-armada-keys.conf");
    let _ = std::fs::remove_dir_all(home.join(".local/state/olo-armada-keys"));
    let _ = std::fs::remove_file(&old);
    let config = home.join(".ssh/config");
    let Ok((meta, text)) = read(&config) else { return };
    if !text.contains("olo-armada-keys.conf") {
        return;
    }
    let kept = olo_armada_core::engine::runs::without_old_keys_include_at(&text, Some(&old));
    if kept == text {
        return;
    }
    let tmp = config.with_extension(format!("olo-armada-{}.tmp", olo_armada_proto::new_id()));
    let Ok(mut file) = OpenOptions::new().write(true).create_new(true).mode(0o000).open(&tmp) else { return };
    // The daemon's umask must not change the mode of the user's config.
    let written =
        file.write_all(kept.as_bytes()).and_then(|()| file.set_permissions(std::fs::Permissions::from_mode(meta.mode() & 0o777))).and_then(|()| file.sync_all()).and_then(|()| file.metadata());
    if let Ok(new) = written
        && same(&config, &meta, &text)
    {
        before_swap();
        // An editor can save between the check and the swap. Check the
        // file we actually displaced before discarding anything.
        if swap(&tmp, &config).is_ok() && !same(&tmp, &meta, &text) {
            let restored = same(&config, &new, &kept) && swap(&tmp, &config).is_ok() && same(&tmp, &new, &kept);
            if !restored {
                tracing::warn!(copy = %tmp.display(), "SSH config changed during cleanup. Kept both copies.");
                return;
            }
        }
    }
    let _ = std::fs::remove_file(tmp);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The next build takes the people's socket only from a plan of its own start's token,
    /// and only where it is what the plan says: a Unix stream socket, listening, bound at the
    /// daemon's socket's path, which is still the file it was as it was handed over; marked
    /// close-on-exec at once. Anything else is closed, and the start binds its own: served, a
    /// socket bound elsewhere (another program's) had its asks taken for a person's, and one
    /// whose path another program had bound again since would be served where nobody finds it.
    #[test]
    fn the_peoples_socket_is_taken_only_where_it_listens_at_the_sockets_path() {
        use std::os::fd::IntoRawFd as _;
        use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
        let dir = crate::test_dir::TestDir::new("people");
        let sock = dir.join("armadad.sock");
        // (As the build before leaves it: open across the exec, its number in the plan, and
        // the file its path was then.)
        let handed = |fd: RawFd, file: Option<FileId>| {
            olo_armada_pty::set_cloexec(fd, false);
            let plan = Plan {
                state_fd: None,
                account_runs: None,
                version: 2,
                token: "t0k".into(),
                endpoints: Vec::new(),
                terminals_file: None,
                people_fd: Some(fd),
                people_file: file,
                jobs_file: None,
                agent_children: AgentChildren::new(),
                codex_turns: OpenTurns::new(),
                agy_turns: OpenTurns::new(),
                pi_turns: OpenTurns::new(),
                codex_submissions: CodexSubmissions::new(),
            };
            std::fs::write(dir.join(PLAN_FILE), serde_json::to_vec(&plan).unwrap()).unwrap();
            fd
        };
        let refused = |fd: RawFd, why: &str| match peoples_socket(start_plan(&dir, Some("t0k")), &sock) {
            Some(Err(said)) => assert!(said.contains(why), "{said}"),
            Some(Ok(_)) => panic!("descriptor {fd} taken, which {why}"),
            None => panic!("descriptor {fd}: not looked at"),
        };
        // (A connection waiting on a socket refused ends: the socket was closed.)
        let ends = |waiting: &UnixStream| {
            waiting.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            match std::io::Read::read(&mut &*waiting, &mut [0u8; 1]) {
                Ok(0) => {}
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
                other => panic!("a socket refused was kept open: {other:?}"),
            }
        };

        let fd = handed(UnixListener::bind(&sock).unwrap().into_raw_fd(), file_id(&sock));
        assert!(peoples_socket(start_plan(&dir, Some("another")), &sock).is_none(), "taken from a plan of another start's");
        assert!(peoples_socket(start_plan(&dir, None), &sock).is_none(), "taken at a cold start");
        let taken = peoples_socket(start_plan(&dir, Some("t0k")), &sock).expect("named in the plan").expect("taken");
        assert_eq!(taken.as_raw_fd(), fd);
        // SAFETY: a look at a descriptor of ours.
        assert_ne!(unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC, 0, "taken, it would go to every program started");
        // (Its path removed, and bound again since by another program, a second daemon: the
        // path is that one's. Closed, and the start asks whether that daemon answers.)
        let waiting = UnixStream::connect(&sock).unwrap();
        let file = file_id(&sock);
        std::fs::remove_file(&sock).unwrap();
        let second = UnixListener::bind(&sock).unwrap();
        refused(handed(taken.into_raw_fd(), file), "is another file now than the one handed over");
        ends(&waiting);
        drop(second);
        // (Its path gone: closed.)
        std::fs::remove_file(&sock).unwrap();
        let listener = UnixListener::bind(&sock).unwrap();
        let waiting = UnixStream::connect(&sock).unwrap();
        let file = file_id(&sock);
        std::fs::remove_file(&sock).unwrap();
        refused(handed(listener.into_raw_fd(), file), "is gone");
        ends(&waiting);
        // (A plan that names no file for it: closed.)
        let fd = handed(UnixListener::bind(&sock).unwrap().into_raw_fd(), None);
        refused(fd, "names no file for it");
        std::fs::remove_file(&sock).unwrap();

        let elsewhere = dir.join("another.sock");
        let _ours = UnixListener::bind(&sock).unwrap();
        let listener = UnixListener::bind(&elsewhere).unwrap();
        let waiting = UnixStream::connect(&elsewhere).unwrap();
        refused(handed(listener.into_raw_fd(), file_id(&sock)), "it is bound at");
        ends(&waiting);

        let (theirs, other_end) = UnixStream::pair().unwrap();
        refused(handed(theirs.into_raw_fd(), file_id(&sock)), "it isn't listening");
        ends(&other_end);

        std::fs::remove_file(&sock).unwrap();
        refused(handed(UnixDatagram::bind(&sock).unwrap().into_raw_fd(), file_id(&sock)), "it isn't a Unix stream socket");
        let mut pipe = [0 as libc::c_int; 2];
        // SAFETY: a pipe of the test's own.
        assert_eq!(unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        refused(handed(pipe[0], file_id(&sock)), "it isn't a Unix stream socket");
        // (Standard output is never taken, nor closed.)
        let plan = Plan {
            state_fd: None,
            account_runs: None,
            version: 2,
            token: "t0k".into(),
            endpoints: Vec::new(),
            terminals_file: None,
            people_fd: Some(1),
            people_file: file_id(&sock),
            jobs_file: None,
            agent_children: AgentChildren::new(),
            codex_turns: OpenTurns::new(),
            agy_turns: OpenTurns::new(),
            pi_turns: OpenTurns::new(),
            codex_submissions: CodexSubmissions::new(),
        };
        std::fs::write(dir.join(PLAN_FILE), serde_json::to_vec(&plan).unwrap()).unwrap();
        refused(1, "isn't one handed over");
        // SAFETY: a look at standard output.
        assert!(unsafe { libc::fcntl(1, libc::F_GETFD) } >= 0, "standard output was closed");
        // SAFETY: the pipe's other end, the test's.
        unsafe { libc::close(pipe[1]) };
    }

    /// A build from before's hand-over file read at a cold start (nothing was handed over)
    /// takes up nothing: its descriptor numbers are other things of this process's now,
    /// and a file it names outside the state folder is left alone.
    #[test]
    fn a_hand_over_no_build_made_takes_nothing_up() {
        use std::os::fd::AsRawFd as _;
        let dir = crate::test_dir::TestDir::new("take");
        std::fs::create_dir_all(dir.join("state")).unwrap();
        let elsewhere = dir.join("someones-file");
        std::fs::write(&elsewhere, b"kept").unwrap();
        let open = std::fs::File::open(&elsewhere).unwrap();
        let entry = HandoffEntry {
            pty_id: "p".into(),
            tree_id: "terminals".into(),
            handle: "term-1".into(),
            master_fd: open.as_raw_fd(),
            pid: std::process::id(),
            cols: 80,
            rows: 24,
            screen: Some(elsewhere.clone()),
            input_seen: Vec::new(),
            run: 0,
            personal: false,
            started_ns: 0,
            seq: 0,
            ended: None,
            kept: None,
        };
        let taken = take(&dir.join("state"), (vec![entry], None, ListRead::Present), None);
        assert!(taken.terminals.is_empty() && taken.arrival == Arrival::Unverified, "a terminal was taken up from a file no build handed over");
        assert_eq!(std::fs::read(&elsewhere).unwrap(), b"kept");
    }

    /// A downgrade must still inherit the sockets. A subsequent upgrade
    /// has no evidence that the turn is still open.
    #[test]
    fn a_build_before_codex_turns_can_still_take_the_plan() {
        #[derive(Deserialize, Serialize)]
        struct BeforeTurns {
            version: u32,
            token: String,
            endpoints: Vec<EndpointHandoff>,
            terminals_file: Option<FileId>,
            people_fd: Option<i32>,
            people_file: Option<FileId>,
            jobs_file: Option<FileId>,
            agent_children: AgentChildren,
        }
        #[derive(Deserialize, Serialize)]
        struct CodexOnly {
            version: u32,
            token: String,
            endpoints: Vec<EndpointHandoff>,
            terminals_file: Option<FileId>,
            people_fd: Option<i32>,
            people_file: Option<FileId>,
            jobs_file: Option<FileId>,
            agent_children: AgentChildren,
            codex_turns: OpenTurns,
        }
        let dir = crate::test_dir::TestDir::new("turns");
        let file = file_id(&dir);
        let turns = serde_json::json!({"pty": {"path": "rollout.jsonl", "turn": "one", "read_to": 128, "passing": false}});
        let plan = Plan {
            state_fd: None,
            account_runs: None,
            version: 2, token: "once".into(), endpoints: Vec::new(), terminals_file: file, people_fd: Some(7), people_file: file,
            jobs_file: None, agent_children: AgentChildren::new(), codex_turns: serde_json::from_value(turns.clone()).unwrap(),
            codex_submissions: CodexSubmissions::new(),
            agy_turns: serde_json::from_value(serde_json::json!({"agy": {"path": "transcript.jsonl", "turn": "1", "read_to": 72, "passing": false}})).unwrap(),
            pi_turns: serde_json::from_value(serde_json::json!({"pi": {"path": "session.jsonl", "turn": "32", "read_to": 120, "passing": false}})).unwrap(),
        };
        let wire = serde_json::to_vec(&plan).unwrap();
        assert!(serde_json::from_slice::<serde_json::Value>(&wire).unwrap().get("account_runs").is_none());
        let mut read: Plan = serde_json::from_slice(&wire).unwrap();
        assert_eq!(read.pi_turns.len(), 1);
        read.pi_turns.clear();
        let previous = serde_json::to_value(&read).unwrap();
        assert!(previous.get("pi_turns").is_none());
        std::fs::write(dir.join(PLAN_FILE), serde_json::to_vec(&previous).unwrap()).unwrap();
        let back = take(&dir, (Vec::new(), file, ListRead::Present), Some("once".into()));
        assert!(back.arrival == Arrival::Compatible && back.pi_turns.is_empty() && back.agy_turns.len() == 1);
        assert_eq!(serde_json::to_value(back.codex_turns).unwrap(), turns);
        assert_eq!(read.agy_turns.len(), 1);
        read.agy_turns.clear();
        assert!(serde_json::to_value(read).unwrap().get("agy_turns").is_none());
        let codex: CodexOnly = serde_json::from_slice(&wire).unwrap();
        assert_eq!(serde_json::to_value(&codex.codex_turns).unwrap(), turns);
        std::fs::write(dir.join(PLAN_FILE), serde_json::to_vec(&codex).unwrap()).unwrap();
        let back = take(&dir, (Vec::new(), file, ListRead::Present), Some("once".into()));
        assert!(back.arrival == Arrival::Compatible && back.pi_turns.is_empty() && back.agy_turns.is_empty() && back.account_runs.is_none());
        assert_eq!(serde_json::to_value(back.codex_turns).unwrap(), turns);

        let older: BeforeTurns = serde_json::from_slice(&wire).unwrap();
        assert_eq!((older.version, older.token.as_str(), older.people_fd, older.terminals_file), (2, "once", Some(7), file));
        std::fs::write(dir.join(PLAN_FILE), serde_json::to_vec(&older).unwrap()).unwrap();
        let back = take(&dir, (Vec::new(), file, ListRead::Present), Some("once".into()));
        assert!(back.arrival == Arrival::Compatible && back.codex_turns.is_empty() && back.codex_submissions.is_empty() && back.pi_turns.is_empty());
    }

    /// A plan is taken up only with the terminals file written with it and the token it
    /// names. A build of the older kind put in between (an update back to the last release,
    /// and forward again) reads only the terminals file, and leaves the plan, and the token
    /// in its environment: its own terminals file, written in place of this one's, is no
    /// plan's, and the plan's sockets, whose numbers were that build's things, are no one's.
    #[test]
    fn a_plan_is_taken_up_only_with_its_own_terminals_file() {
        let dir = crate::test_dir::TestDir::new("plan");
        let terminals = dir.join("handoff.json");
        let write_terminals = || {
            std::fs::write(dir.join("handoff.tmp"), "[]").unwrap();
            std::fs::rename(dir.join("handoff.tmp"), &terminals).unwrap();
        };
        let runs = serde_json::json!({"version":1,"last":83,"programs":[]});
        let plan = |file: Option<FileId>| {
            std::fs::write(
                dir.join(PLAN_FILE),
                serde_json::to_vec(&Plan {
                    state_fd: None,
                    account_runs: Some(runs.clone()),
                    version: 2,
                    token: "t0k".into(),
                    endpoints: Vec::new(),
                    terminals_file: file,
                    people_fd: None,
                    people_file: None,
                    jobs_file: None,
                    agent_children: AgentChildren::new(),
                    codex_turns: OpenTurns::new(),
                    agy_turns: OpenTurns::new(),
                    pi_turns: OpenTurns::new(),
                    codex_submissions: CodexSubmissions::new(),
                })
                .unwrap(),
            )
            .unwrap()
        };
        write_terminals();
        let mine = file_id(&terminals);
        // (Held open, its inode isn't the next file's: the second case is a file of its own.)
        let _held = std::fs::File::open(&terminals).unwrap();
        // (Removed in a later tick of the file system's clock than it was written in, as a
        // hand-over's is, seen on a file beside it however coarse the clock: in the same
        // tick, a reader that took its identity after removing it found nothing changed,
        // and passed.)
        let changed = |f: &std::path::Path| {
            use std::os::unix::fs::MetadataExt as _;
            let m = std::fs::metadata(f).unwrap();
            (m.ctime(), m.ctime_nsec())
        };
        let written = changed(&terminals);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while {
            std::fs::write(dir.join("tick"), "").unwrap();
            changed(&dir.join("tick")) <= written
        } {
            assert!(std::time::Instant::now() < deadline, "the file system's clock didn't move in 5 s");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        plan(mine);
        let (_, read, there) = take_terminals::<HandoffEntry>(&terminals, false);
        let taken = take(&dir, (Vec::new(), read, ListRead::Present), Some("t0k".into()));
        assert_eq!(taken.account_runs.as_ref(), Some(&runs));
        assert!(there == ListRead::Present && taken.arrival == Arrival::Compatible, "the plan written with its terminals file wasn't taken up");
        plan(mine);
        write_terminals();
        let (_, read, _) = take_terminals::<HandoffEntry>(&terminals, false);
        let taken = take(&dir, (Vec::new(), read, ListRead::Present), Some("t0k".into()));
        assert_eq!(taken.account_runs.as_ref(), None);
        assert!(taken.arrival == Arrival::Unverified, "a plan was taken up with another build's terminals file");
        plan(mine);
        let taken = take(&dir, (Vec::new(), mine, ListRead::Present), Some("other".into()));
        assert_eq!(taken.account_runs.as_ref(), None);
        assert!(taken.arrival == Arrival::Unverified, "a plan was taken up with another token");
    }

    // No daemon, process table or signal is needed for these upgrades.
    fn state(name: &str, older: bool) -> (olo_armada_core::Db, crate::test_dir::TestDir) {
        let dir = crate::test_dir::TestDir::new(&format!("sweep-{name}"));
        let path = dir.join("armada.db");
        if older {
            drop(olo_armada_core::Db::open(&path).unwrap());
        }
        (olo_armada_core::Db::open(path).unwrap(), dir)
    }

    fn in_the_services_cgroup(me: i32, members: &str, children: Vec<i32>, parent_is_systemd: bool) -> Machine {
        Machine { cgroup: Some("/system.slice/olo-armadad.service".into()), members: Some(members.into()), invocation_id: true, parent_is_systemd, me, children, ..Machine::default() }
    }

    #[derive(Default)]
    struct Model {
        processes: std::collections::BTreeMap<i32, Process>,
        ended: Vec<i32>,
        reused: Option<i32>,
        refused: Option<i32>,
        moved: Option<i32>,
    }

    impl Model {
        fn with(pids: &[i32]) -> Self {
            let processes = pids.iter().map(|&pid| (pid, Process { pid, start: pid as u64, parent: 40, group: pid, session: pid })).collect();
            Self { processes, ..Self::default() }
        }
    }

    impl Processes for Model {
        type Held = Process;

        fn list(&self) -> std::io::Result<Vec<i32>> {
            Ok(self.processes.keys().copied().collect())
        }

        fn read(&self, pid: i32) -> std::io::Result<Option<Process>> {
            Ok(self.processes.get(&pid).copied())
        }

        fn pin(&mut self, pid: i32) -> std::io::Result<Option<Process>> {
            if self.reused == Some(pid) {
                self.processes.get_mut(&pid).unwrap().start += 1;
            }
            self.read(pid)
        }

        fn member(&self, pid: i32, _: &str) -> std::io::Result<bool> {
            Ok(self.moved != Some(pid))
        }

        fn end(&mut self, process: Process) -> std::io::Result<bool> {
            if self.refused == Some(process.pid) {
                return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
            }
            self.ended.push(process.pid);
            self.processes.remove(&process.pid);
            Ok(true)
        }
    }

    fn swept(db: &olo_armada_core::Db, machine: &Machine) -> (usize, Vec<i32>) {
        let mut model = Model::with(&[7, 9, 40, 41]);
        let n = sweep(db, Arrival::Cold, || Ok(machine.clone()), &mut model).unwrap();
        (n, model.ended)
    }

    /// A daemon started by hand (by a shell, a test, a tool) in the service's cgroup, as
    /// everything an agent runs is, ends nothing, on a new state or an older one, even
    /// seeing every member and given `INVOCATION_ID`: systemd isn't its parent (2026-12-07:
    /// a builder's scratch daemon, for a picture, ended its whole run and the builder).
    #[test]
    fn a_daemon_started_by_hand_in_the_services_cgroup_ends_nothing() {
        for older in [false, true] {
            let (db, _dir) = state(if older { "hand-older" } else { "hand-new" }, older);
            let said = swept(&db, &in_the_services_cgroup(40, "7\n9\n40\n", vec![41], false));
            assert_eq!(said, (0, Vec::new()), "a daemon started by hand (older state: {older}) ended processes");
        }
    }

    /// The service's own daemon on a state made a moment ago (a reset, a reinstall) ends
    /// what outlived the daemon before it in its cgroup: no state knows it, and nothing
    /// will take it up.
    #[test]
    fn the_service_on_a_new_state_ends_what_is_left_in_its_cgroup() {
        let (db, _dir) = state("service-new", false);
        assert_eq!(swept(&db, &in_the_services_cgroup(40, "7\n9\n40\n", Vec::new(), true)), (2, vec![7, 9]));
        assert_eq!(db.get_meta("sandbox_version").unwrap(), Some(RUNS_VERSION.to_string()), "its state wasn't marked swept");
    }

    /// The service's daemon on a state an older build left ends what that build started,
    /// everything in its cgroup but itself, once.
    #[test]
    fn the_service_on_an_older_state_is_swept_once() {
        let (db, _dir) = state("service-older", true);
        let machine = in_the_services_cgroup(40, "7\n9\n40\n", Vec::new(), true);
        assert_eq!(swept(&db, &machine), (2, vec![7, 9]));
        assert_eq!(swept(&db, &machine), (0, Vec::new()), "swept a second time");
    }

    /// A daemon started in a PID namespace of its own (a container's, an older build's
    /// sandbox), on a state of an older build's (one copied in), with `INVOCATION_ID` set by
    /// whoever started it and a first process of its own named systemd (a nested namespace
    /// makes one), is not the service: the cgroup's members it can't see read as 0. It ends
    /// none of them, nor, at a cold start, its own children.
    #[test]
    fn a_daemon_in_a_namespace_of_its_own_never_takes_the_service_for_its_own() {
        let (db, _dir) = state("namespaced", true);
        let machine = in_the_services_cgroup(3, "0\n0\n0\n3\n5\n", vec![5], true);
        let mut model = Model::with(&[3, 5]);
        assert!(sweep(&db, Arrival::Cold, || Ok(machine), &mut model).is_err());
        assert!(model.ended.is_empty());
        assert_eq!(db.get_meta("sandbox_version").unwrap(), None);
    }

    #[test]
    fn only_a_verified_legacy_transfer_can_repeat_a_completed_sweep() {
        let (db, dir) = state("transfer", true);
        db.set_meta("sandbox_version", Some(&RUNS_VERSION.to_string())).unwrap();
        let path = dir.join("handoff.json");
        // The old file names a terminal. The synthetic machine knows
        // that exactly one test descriptor still belongs to its session.
        let old = serde_json::json!({"pty_id":"term","tree_id":"site","handle":"one","master_fd":11,"pid":41,"cols":80,"rows":24});
        let write = |entries: &[serde_json::Value]| std::fs::write(&path, serde_json::to_vec(entries).unwrap()).unwrap();
        let arrival = |token: Option<String>| take_with(&dir, take_terminals(&path, token.is_none()), token, |e| e.master_fd == 11 && e.pid == 41).arrival;
        let check = |token| {
            let how = arrival(token);
            assert_eq!(how, Arrival::Unverified);
            let mut model = Model::with(&[7, 9, 40]);
            sweep(&db, how, || panic!("unverified transfer enumerated the service"), &mut model).unwrap();
            assert_eq!(db.get_meta("sandbox_version").unwrap(), Some(RUNS_VERSION.to_string()));
            assert!(model.ended.is_empty());
        };
        assert_eq!(arrival(None), Arrival::Cold);
        std::fs::write(&path, b"[").unwrap();
        check(None);
        std::fs::create_dir(&path).unwrap();
        check(None);
        std::fs::remove_dir(&path).unwrap();
        std::os::unix::fs::symlink("missing-list", &path).unwrap();
        check(None);
        write(&[]);
        check(None);
        check(Some("unmatched".into()));
        std::fs::write(dir.join(JOBS_FILE), b"[]").unwrap();
        check(None);
        std::fs::write(dir.join(PLAN_FILE), b"{").unwrap();
        write(std::slice::from_ref(&old));
        check(None);
        let mut other = old.clone();
        other["master_fd"] = 12.into();
        write(&[old.clone(), other]);
        check(None);
        write(&[old.clone(), old.clone()]);
        check(None);
        let mut current = old.clone();
        current["run"] = 9.into();
        write(std::slice::from_ref(&current));
        check(None);
        current["run"] = 0.into();
        current["personal"] = false.into();
        current["started_ns"] = 0.into();
        write(&[current]);
        check(None);
        write(std::slice::from_ref(&old));
        check(Some("unmatched".into()));
        write(&[old]);
        let how = arrival(None);
        assert_eq!(how, Arrival::Legacy);
        let mut model = Model::with(&[7, 9, 40]);
        let service = || Ok(in_the_services_cgroup(40, "7\n9\n40\n", Vec::new(), true));
        assert_eq!(sweep(&db, how, service, &mut model).unwrap(), 2);
        assert_eq!(model.ended, [7, 9]);
    }

    #[test]
    fn a_changed_process_or_incomplete_service_list_leaves_legacy_cleanup_pending() {
        let (db, _dir) = state("identity", false);
        let service = || Ok(in_the_services_cgroup(40, "7\n9\n40\n", Vec::new(), true));
        let mut model = Model::with(&[7, 9, 40]);
        model.reused = Some(7);
        assert!(sweep(&db, Arrival::Cold, service, &mut model).is_err());
        model.reused = None;
        model.moved = Some(7);
        assert!(sweep(&db, Arrival::Cold, service, &mut model).is_err());
        let partial = || Ok(in_the_services_cgroup(40, "7\nbad\n40\n", Vec::new(), true));
        assert!(sweep(&db, Arrival::Cold, partial, &mut model).is_err());
        assert!(model.ended.is_empty());
        assert_eq!(db.get_meta("sandbox_version").unwrap(), None);
    }

    #[test]
    fn a_partial_legacy_pass_is_retried_without_ending_compatible_runs() {
        let (db, _dir) = state("retry", true);
        // An older build ran again after this host was already upgraded.
        db.set_meta("sandbox_version", Some(&RUNS_VERSION.to_string())).unwrap();
        let service = || Ok(in_the_services_cgroup(40, "7\n9\n40\n", Vec::new(), true));
        let mut model = Model::with(&[7, 9, 40]);
        model.refused = Some(9);
        assert!(sweep(&db, Arrival::Legacy, service, &mut model).is_err());
        assert_eq!(model.ended, [7]);
        assert_eq!(db.get_meta("sandbox_version").unwrap(), None);
        model.refused = None;
        assert_eq!(sweep(&db, Arrival::Compatible, || panic!("a compatible update enumerated current runs"), &mut model).unwrap(), 0);
        assert_eq!(db.get_meta("sandbox_version").unwrap(), None);
        assert_eq!(sweep(&db, Arrival::Cold, service, &mut model).unwrap(), 1);
        assert_eq!(model.ended, [7, 9]);
        assert_eq!(db.get_meta("sandbox_version").unwrap(), Some(RUNS_VERSION.to_string()));
    }

    #[test]
    fn an_old_handoff_retires_only_its_children_their_groups_and_its_terminal_sessions() {
        let (db, _dir) = state("children", true);
        let mut model = Model::with(&[1, 40, 41, 42, 43, 44, 45]);
        // One job group, another group on the terminal, and an unrelated shell.
        model.processes.get_mut(&42).unwrap().parent = 41;
        model.processes.get_mut(&42).unwrap().group = 41;
        model.processes.get_mut(&44).unwrap().parent = 43;
        model.processes.get_mut(&44).unwrap().session = 43;
        model.processes.get_mut(&45).unwrap().parent = 1;
        let partial = || Ok(Machine { me: 40, children: vec![41], sessions: vec![43], ..Machine::default() });
        assert!(sweep(&db, Arrival::Legacy, partial, &mut model).is_err());
        assert!(model.ended.is_empty());
        assert_eq!(db.get_meta("sandbox_version").unwrap(), None);
        let old = || Ok(Machine { me: 40, children: vec![41, 43], sessions: vec![43], ..Machine::default() });
        assert_eq!(sweep(&db, Arrival::Legacy, old, &mut model).unwrap(), 4);
        model.ended.sort_unstable();
        assert_eq!(model.ended, [41, 42, 43, 44]);
    }

    #[test]
    fn the_old_keys_link_and_its_include_go_and_the_rest_stays() {
        use std::os::unix::process::CommandExt as _;
        const TEST: &str = "handoff::tests::the_old_keys_link_and_its_include_go_and_the_rest_stays";
        let invocation = crate::test_invocation::Invocation { marker: "OLO_TEST_KEYS_MIGRATION", test: TEST, args: &["--exact", TEST] };
        if invocation.is_child() {
            for mode in [0o644, 0o600] {
                migrate_config(mode);
            }
            return;
        }
        // The mask belongs to the process. Leave parallel tests' files alone.
        for mask in [0o022, 0o077] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            invocation.prepare(&mut child);
            // SAFETY: umask is async-signal-safe and runs only in the child.
            unsafe {
                child.pre_exec(move || {
                    libc::umask(mask);
                    Ok(())
                });
            }
            let out = child.output().unwrap();
            let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert!(out.status.success() && said.contains("1 passed"), "migration under umask {mask:03o}: {said}");
        }
    }

    #[test]
    fn migrating_a_mixed_include_keeps_the_editors_save_and_the_other_paths() {
        use std::os::unix::fs::MetadataExt as _;
        let home = crate::test_dir::TestDir::new("include");
        let folder = home.join(".ssh");
        std::fs::create_dir(&folder).unwrap();
        let config = folder.join("config");
        let old = folder.join("olo-armada-keys.conf");
        let paths = r#""lab  files/first#1.conf"  'other team.conf'  work\ files.conf  ../team/olo-armada-keys.conf"#;
        let original = format!(
            "\n\tINCLUDE = \"~/.ssh/olo-armada-keys.conf\" {paths}\tolo-armada-keys.conf  # two  spaces\r\n  Include \"{}\" # keep this\nInclude work.conf # olo-armada-keys.conf\nHost art\n  User sam",
            old.display()
        );
        let edited = original.replace("User sam", "User kim");
        let expected = format!("\n\tINCLUDE = {paths}  # two  spaces\r\n  # keep this\nInclude work.conf # olo-armada-keys.conf\nHost art\n  User kim");
        for replace in [false, true] {
            std::fs::write(&config, &original).unwrap();
            remove_old_keys_link_before_swap(&home, || {
                if replace {
                    let draft = folder.join("editor");
                    std::fs::write(&draft, &edited).unwrap();
                    std::fs::rename(draft, &config).unwrap();
                } else {
                    std::fs::write(&config, &edited).unwrap();
                }
            });
            assert_eq!(std::fs::read_to_string(&config).unwrap(), edited);
            remove_old_keys_link(&home);
            assert_eq!(std::fs::read_to_string(&config).unwrap(), expected);
            let saved = std::fs::metadata(&config).unwrap().ino();
            remove_old_keys_link(&home);
            assert_eq!(std::fs::metadata(&config).unwrap().ino(), saved);
            assert_eq!(std::fs::read_to_string(&config).unwrap(), expected);
            assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        }
    }

    fn migrate_config(mode: u32) {
        let home = crate::test_dir::TestDir::new("keys");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::create_dir_all(home.join(".local/state/olo-armada-keys")).unwrap();
        std::fs::write(home.join(".ssh/olo-armada-keys.conf"), "Host *\n  IdentityAgent x\n").unwrap();
        std::fs::write(home.join(".ssh/config"), "Include ~/.ssh/olo-armada-keys.conf\n\nInclude ~/.ssh/olo-rex.conf\n\nHost build\n  User sam\n  include ~/.ssh/work.conf ~/.ssh/olo-armada-keys.conf\n  # not olo-armada-keys.conf\nInclude ~/.ssh/team-olo-armada-keys.conf\n").unwrap();
        std::fs::set_permissions(home.join(".ssh/config"), std::fs::Permissions::from_mode(mode)).unwrap();
        remove_old_keys_link(&home);
        assert!(!home.join(".local/state/olo-armada-keys").exists() && !home.join(".ssh/olo-armada-keys.conf").exists());
        // (An Include naming another file as well keeps it; a comment naming it, and a file
        // whose name ends the same, stay as they were.)
        assert_eq!(
            std::fs::read_to_string(home.join(".ssh/config")).unwrap(),
            "Include ~/.ssh/olo-rex.conf\n\nHost build\n  User sam\n  include ~/.ssh/work.conf\n  # not olo-armada-keys.conf\nInclude ~/.ssh/team-olo-armada-keys.conf\n"
        );
        assert_eq!(std::fs::metadata(home.join(".ssh/config")).unwrap().permissions().mode() & 0o777, mode);
    }
}
