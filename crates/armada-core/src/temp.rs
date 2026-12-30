//! The account's temporary folder, `~/tmp`: the `TMPDIR` of everything the daemon starts.
//!
//! A host's `/tmp` is often memory (a tmpfs), so what an agent's build left there filled
//! the machine's, and its `/var/tmp` is every account's at once. So temporary files are on
//! the account's own disk, in a folder of its own (Ben, 2026-12-08, request 54):
//!
//! - **the daemon, a person's terminal and a person's job** have `~/tmp` itself;
//! - **an agent** (its jobs, its screens) has a folder of its own in it,
//!   `~/tmp/olo-armada/RUN`, for tidiness: what one left is found, and cleaned, apart.
//!
//! Nothing is enforced: there is no sandbox, and an agent can write wherever the account
//! can. What is in the folder is removed once unused for a number of days
//! ([`AccountTemp::clean`], run by the daemon at its start and as agents end, at most once
//! an hour): the agents' folders always, after [`RUNS_DAYS`]; the rest of `~/tmp`, which may
//! have been a person's before Olo Agent Armada came, only once a person chose the days
//! (Set Up's plan says what is there first, or `oa temp clean --days N`).

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::engine::runs::HeldDir;

/// The variable naming the temporary folder of a daemon that isn't the account's own (a
/// test's, the live suite's): without it, a daemon uses `~/tmp`, and a scratch daemon on the
/// account's real home would make and clean folders there.
pub const TEMP_ROOT_ENV: &str = "OLO_ARMADA_TEMP_ROOT";
/// The daemon's folder in the temporary folder, holding a folder for each agent.
pub const RUNS_FOLDER: &str = "olo-armada";
/// The variables a program asks for its temporary folder by: POSIX's; those Python, Node,
/// Ruby, Perl and others read too; and Claude Code's own (which doesn't follow `TMPDIR`:
/// without it, its files are in `/tmp/claude-UID`).
pub const TEMP_VARS: [&str; 5] = ["TMPDIR", "TMP", "TEMP", "TEMPDIR", "CLAUDE_CODE_TMPDIR"];
/// The days after which what is unused in an agent's folder goes, whatever a person chose
/// for the rest.
pub const RUNS_DAYS: u32 = 30;
/// The days Set Up offers for the rest of the folder.
pub const DEFAULT_DAYS: u32 = 30;
/// The key in the daemon's settings of the days after which what is unused in the rest of
/// the folder goes (not there: kept; 0: kept, as a person said).
pub const CLEAN_DAYS_KEY: &str = "temp_clean_days";
/// The longest path a Unix socket can be bound at (`sun_path`, less its NUL).
const SOCKET_PATH_MAX: usize = 107;
/// What a program needs left of [`SOCKET_PATH_MAX`] for a socket it makes in its temporary
/// folder (`ssh-agent`'s `ssh-XXXXXXXXXX/agent.NNNNNNN` is 29 bytes): an agent's folder whose
/// path leaves less is not given, and the agent has the account's folder itself.
const SOCKET_ROOM: usize = 40;
/// How long a walk of the folder for its size runs before it says "at least".
const USAGE_WALK: Duration = Duration::from_secs(2);
/// How long the size found is told again, rather than walked for anew.
const USAGE_KEPT: Duration = Duration::from_secs(60);
/// How often, at most, what is old is looked for as agents end.
const CLEAN_EVERY: Duration = Duration::from_secs(3600);
/// How deep a walk goes (deeper is left whole).
const DEPTH_MAX: usize = 64;
/// How many hex digits of an agent's id name its folder: its random end, short enough
/// to leave a socket its room.
const RUN_NAME_LEN: usize = 12;

/// The account's temporary folder as the daemon found it at its start.
#[derive(Debug)]
pub struct AccountTemp {
    /// Where it is: `~/tmp` (or the folder [`TEMP_ROOT_ENV`] named), else, where that
    /// couldn't be used, a folder in the daemon's state (`STATE/tmp`). Its real path.
    root: PathBuf,
    /// Why `~/tmp` wasn't used, in words.
    refused: Option<String>,
    /// Why agents' own folders can't be made (each has the folder itself), in words: from the
    /// last try, gone once one is made.
    agents_refused: Mutex<Option<String>>,
    /// The last size found, and when.
    usage: Mutex<Option<(Instant, TempUsage)>>,
    /// When what is old was last looked for (and in ms since the epoch), and what went.
    cleaned: Mutex<Option<(Instant, i64, CleanReport)>>,
    /// Held while a clean runs: one at a time.
    cleaning: Mutex<()>,
}

/// How much is in the folder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TempUsage {
    pub bytes: u64,
    pub files: u64,
    /// The walk was cut short: at least this much.
    pub at_least: bool,
}

/// What a clean removed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CleanReport {
    pub files: u64,
    pub bytes: u64,
    pub folders: u64,
    /// It stopped at its deadline, the rest left for the next.
    pub cut_short: bool,
}

impl AccountTemp {
    /// The temporary folder for a daemon of `home`'s, its state in `state`: `given` (where
    /// [`TEMP_ROOT_ENV`] named one), else `~/tmp`, made (0700) where it isn't there; else,
    /// where that is a link, not a folder, another account's or can't be made (a home that
    /// is read-only), `STATE/tmp`, with the reason kept to say.
    pub fn find(home: &Path, state: &Path, given: Option<&Path>) -> AccountTemp {
        let wanted = given.map(Path::to_path_buf).unwrap_or_else(|| home.join("tmp"));
        let (root, refused) = match usable(&wanted) {
            Ok(real) => (real, None),
            Err(why) => {
                let own = state.join("tmp");
                let _ = crate::endpoints::make_private_dir(&own);
                (std::fs::canonicalize(&own).unwrap_or(own), Some(why))
            }
        };
        AccountTemp { root, refused, agents_refused: Mutex::new(None), usage: Mutex::new(None), cleaned: Mutex::new(None), cleaning: Mutex::new(()) }
    }

    /// [`Self::find`] for the daemon of `home` and `state`: the folder its environment names
    /// ([`TEMP_ROOT_ENV`]); else, for a daemon on a state folder of its own (a test's, the
    /// live suite's, a developer's), a folder in that state; else (the account's own daemon,
    /// on its default state folder, [`crate::account_own_daemon`]: reached through a link
    /// too) `~/tmp`. A scratch daemon never makes or cleans anything in the account's `~/tmp`.
    pub fn for_daemon(home: &Path, state: &Path) -> AccountTemp {
        let given = std::env::var_os(TEMP_ROOT_ENV).filter(|v| !v.is_empty()).map(PathBuf::from);
        let scratch = (!crate::account_own_daemon(home, state)).then(|| state.join("tmp"));
        Self::find(home, state, given.or(scratch).as_deref())
    }

    /// Its real path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Why `~/tmp` wasn't used (the state's folder is used then), in words.
    pub fn refused(&self) -> Option<&str> {
        self.refused.as_deref()
    }

    /// Why agents' own folders can't be made, each agent having the folder itself, in words
    /// (`oa status`, `oa temp`): as the last try found, gone once one is made. A disk mounted
    /// at `~/tmp/olo-armada` whose root is root's, or a link or a file there, gave every agent
    /// `~/tmp` itself, unsaid, and the person believed the disk in use.
    pub fn agents_refused(&self) -> Option<String> {
        self.agents_refused.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// What the daemon, a person's terminal and a person's job are given: each of
    /// [`TEMP_VARS`], the folder itself.
    pub fn account_env(&self) -> Vec<(String, String)> {
        env_of(&self.root)
    }

    /// What agent `agent_id`'s run (its programs, jobs and screens) is given: each of
    /// [`TEMP_VARS`], its own folder, made (0700) where it isn't there, or made again where a
    /// clean or a person removed it. The account's folder itself where its own can't be
    /// made, or would leave a socket too little room.
    pub fn agent_env(&self, agent_id: &str) -> Vec<(String, String)> {
        match self.agent_folder(agent_id) {
            Some(own) if SOCKET_PATH_MAX.saturating_sub(own.as_os_str().len() + 1) >= SOCKET_ROOM => env_of(&own),
            _ => self.account_env(),
        }
    }

    /// Agent `agent_id`'s own folder, made through the folders above it, never through a
    /// link; `None` where it can't be, and why kept to say ([`Self::agents_refused`]).
    pub fn agent_folder(&self, agent_id: &str) -> Option<PathBuf> {
        let name = run_name(agent_id)?;
        let at = self.root.join(RUNS_FOLDER);
        let made = HeldDir::open(&self.root)
            .map_err(|e| said(&e))
            .and_then(|root| runs_folder(&root, true))
            .and_then(|runs| sub(&runs, &name, true).map_err(|e| said(&e)));
        let why = made.as_ref().err().map(|why| format!("Agents\u{2019} own temporary folders can\u{2019}t be made in {} ({why}): each agent has {} itself", at.display(), self.root.display()));
        let mut kept = self.agents_refused.lock().unwrap_or_else(|e| e.into_inner());
        // (In the log as it changes, never a line a start.)
        if *kept != why {
            match &why {
                Some(why) => tracing::warn!("{why}"),
                None => tracing::info!(folder = %at.display(), "agents' own temporary folders are made again"),
            }
            *kept = why;
        }
        made.ok().map(|_| at.join(name))
    }

    /// Agent `agent_id`'s own folder and everything in it, gone (with its other records, `oa
    /// prune`). Nothing in it is followed through a link. What is mounted within (an sshfs, a
    /// test's FUSE, a folder bound in from elsewhere on the same disk: with no sandbox, on the
    /// host's own mount table) is never walked into nor unmounted: it is left as it is, with
    /// the folders above it, and said, each in words with why, for prune to say.
    pub fn forget_agent(&self, agent_id: &str) -> Vec<String> {
        let Some(name) = run_name(agent_id) else { return Vec::new() };
        let Ok(root) = open_quietly(&self.root) else { return Vec::new() };
        let Ok(runs) = runs_folder(&root, false) else { return Vec::new() };
        remove_in(&runs, &name, &self.root.join(RUNS_FOLDER), true)
    }

    /// Agent `agent_id`'s own folder and what it holds ([`usage_in`]), where it is there:
    /// looked for, never made.
    pub fn agent_usage(&self, agent_id: &str, until: Instant) -> Option<(PathBuf, TempUsage)> {
        let name = run_name(agent_id)?;
        let root = open_quietly(&self.root).ok()?;
        let runs = runs_folder(&root, false).ok()?;
        let usage = usage_in(&runs, &name, until)?;
        Some((self.root.join(RUNS_FOLDER).join(name), usage))
    }

    /// How much is in the folder: walked at most once a minute, and one walk at a time (a
    /// second asker waits for the first's answer), cut at [`USAGE_WALK`].
    pub fn usage(&self) -> TempUsage {
        let mut kept = self.usage.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, usage)) = *kept
            && at.elapsed() < USAGE_KEPT
        {
            return usage;
        }
        let mut usage = TempUsage::default();
        let until = Instant::now() + USAGE_WALK;
        if let Ok(root) = open_quietly(&self.root) {
            let dev = dev_of(&root);
            count(&root, dev, 0, until, &mut usage);
        }
        *kept = Some((Instant::now(), usage));
        usage
    }

    /// When what is old was last looked for (ms since the epoch), and what went.
    pub fn last_clean(&self) -> Option<(i64, CleanReport)> {
        self.cleaned.lock().unwrap_or_else(|e| e.into_inner()).map(|(_, at, report)| (at, report))
    }

    /// Whether what is old is due to be looked for: never yet, or not within the hour.
    pub fn clean_due(&self) -> bool {
        self.cleaned.lock().unwrap_or_else(|e| e.into_inner()).is_none_or(|(at, _, _)| at.elapsed() >= CLEAN_EVERY)
    }

    /// What nothing has used (read, written or changed) for its days, gone, as systemd's
    /// tmpfiles takes it from a temporary folder: a file or a link (never followed), and a
    /// folder left empty. In the agents' folders after [`RUNS_DAYS`]; in the rest of the
    /// folder after `days` where a person chose them (`None` or 0: kept). Left: what running
    /// agents' folders hold (`running`, their ids), a folder a program holds a lock on
    /// (`flock`) and all within it, sockets, pipes and devices, whatever is mounted within (a
    /// folder of the same disk bound in too: [`mounted`]), and the folders the daemon makes. `None` where another clean is running; cut
    /// at `until`.
    pub fn clean(&self, days: Option<u32>, running: &[String], until: Instant) -> Option<CleanReport> {
        self.clean_at(days, running, until, olo_armada_proto::now_ms() / 1000)
    }

    /// [`Self::clean`] as at `now` (seconds since the epoch): a file's change time can't be
    /// set back, so a test moves the clock on instead.
    fn clean_at(&self, days: Option<u32>, running: &[String], until: Instant, now: i64) -> Option<CleanReport> {
        let _one = self.cleaning.try_lock().ok()?;
        let mut report = CleanReport::default();
        let running: std::collections::HashSet<String> = running.iter().filter_map(|id| run_name(id)).collect();
        if let Ok(root) = open_quietly(&self.root) {
            let dev = dev_of(&root);
            let walk = Walk { dev, until };
            for name in root.names() {
                if name == RUNS_FOLDER {
                    let Ok(runs) = runs_folder(&root, false) else { continue };
                    // (On its own mount, where a person mounted one there.)
                    let walk = Walk { dev: dev_of(&runs), until };
                    let before = now - i64::from(RUNS_DAYS) * 86_400;
                    for name in runs.names() {
                        if running.contains(&name) {
                            continue;
                        }
                        // (A run's folder itself goes once empty and unused: made again at its
                        // next start.)
                        walk.entry(&runs, &name, before, 1, &mut report);
                    }
                } else if let Some(days) = days.filter(|d| *d > 0) {
                    walk.entry(&root, &name, now - i64::from(days) * 86_400, 0, &mut report);
                }
            }
        }
        *self.cleaned.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), olo_armada_proto::now_ms(), report));
        Some(report)
    }
}

/// Each of [`TEMP_VARS`] naming `folder`.
fn env_of(folder: &Path) -> Vec<(String, String)> {
    let folder = folder.to_string_lossy().into_owned();
    TEMP_VARS.iter().map(|k| ((*k).to_owned(), folder.clone())).collect()
}

/// The name of agent `agent_id`'s folder: the last [`RUN_NAME_LEN`] hex digits of its id
/// (a UUID's random end); `None` for what isn't an id.
fn run_name(agent_id: &str) -> Option<String> {
    let digits: String = agent_id.chars().filter(|c| *c != '-').collect();
    (digits.len() >= RUN_NAME_LEN && digits.chars().all(|c| c.is_ascii_hexdigit())).then(|| digits[digits.len() - RUN_NAME_LEN..].to_ascii_lowercase())
}

/// `wanted`'s real path, where it is (or has been made) a folder of this account's: else
/// why not, in words.
fn usable(wanted: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
    let shown = wanted.display();
    let meta = match std::fs::symlink_metadata(wanted) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new().mode(0o700).create(wanted).map_err(|e| format!("{shown} isn’t there and can’t be made: {e}"))?;
            std::fs::symlink_metadata(wanted).map_err(|e| format!("{shown} can’t be read: {e}"))?
        }
        Err(e) => return Err(format!("{shown} can’t be read: {e}")),
    };
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    if meta.file_type().is_symlink() {
        let to = std::fs::read_link(wanted).map(|t| t.display().to_string()).unwrap_or_default();
        return Err(format!("{shown} is a link (to {to}), and no link is followed for it: make it a folder of the account’s"));
    }
    if !meta.is_dir() {
        return Err(format!("{shown} isn’t a folder"));
    }
    if meta.uid() != me {
        return Err(format!("{shown} belongs to another account"));
    }
    std::fs::canonicalize(wanted).map_err(|e| format!("{shown} can’t be read: {e}"))
}

/// `path`, held as [`HeldDir::open`] holds it, but read without moving its access time
/// ([`QUIET`]).
fn open_quietly(path: &Path) -> std::io::Result<HeldDir> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let open = |quiet: libc::c_int| std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC | quiet).open(path);
    match open(QUIET) {
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => open(0),
        other => other,
    }
    .map(|file| HeldDir(file.into()))
}

/// How a walk opens a folder: without moving its access time, as systemd's tmpfiles does.
/// On a disk that keeps read times (`relatime`, nearly every disk's default) a listing moves
/// a folder's, and the walks list every folder, hourly: a person's folders in `~/tmp` would
/// show as read by whatever reads them, and any other cleaner that goes by read times would
/// never find one old. (`O_NOATIME` is the owner's alone: a folder of another account's is
/// read as it is. Read through the held descriptor, [`HeldDir::names`], never opened again
/// by a path.)
const QUIET: libc::c_int = libc::O_NOATIME;

/// Folder `name` in `folder`, held ([`QUIET`]ly), never through a link nor into another
/// mount ([`open_within`]): made (0700) first where `make` and it isn't there.
fn sub(folder: &HeldDir, name: &str, make: bool) -> std::io::Result<HeldDir> {
    held(folder, name, make, true)
}

/// The daemon's own folder in the temporary folder ([`RUNS_FOLDER`]), held as [`sub`] holds a
/// folder but wherever a person mounted it (a bigger disk at `~/tmp/olo-armada`): the
/// daemon's, as the temporary folder itself is, and opened as it is, never through a link.
/// What is walked or removed within it stays on its mount (each walk's device is its own,
/// [`dev_of`]). Refused at the mount, as `sub` would, every agent had `~/tmp` itself, unsaid,
/// and nothing of theirs was cleaned or removed. Judged as [`usable`] judges `~/tmp`: a
/// link, not a folder, or another account's (a new disk's root, root's) is not used, and
/// why said in words.
fn runs_folder(root: &HeldDir, make: bool) -> Result<HeldDir, String> {
    let runs = held(root, RUNS_FOLDER, make, false).map_err(|e| match stat_at(root, RUNS_FOLDER).map(|st| st.st_mode & libc::S_IFMT) {
        Some(libc::S_IFLNK) => "it is a link, and no link is followed for it".to_owned(),
        Some(kind) if kind != libc::S_IFDIR => "it isn\u{2019}t a folder".to_owned(),
        _ => said(&e),
    })?;
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    match stat_of(&runs) {
        Some(st) if st.st_uid == me => Ok(runs),
        Some(_) => Err("it belongs to another account".into()),
        None => Err(said(&std::io::Error::last_os_error())),
    }
}

/// An error in its own words, without its number ("Permission denied").
fn said(e: &std::io::Error) -> String {
    let all = e.to_string();
    all.split(" (os error").next().unwrap_or(&all).to_owned()
}

/// [`sub`] and [`runs_folder`]: `within` keeps the open from crossing into another mount.
fn held(folder: &HeldDir, name: &str, make: bool, within: bool) -> std::io::Result<HeldDir> {
    use std::os::fd::AsRawFd as _;
    if make {
        let c = HeldDir::name(name)?;
        // SAFETY: a descriptor we hold, a name of ours.
        if unsafe { libc::mkdirat(folder.0.as_raw_fd(), c.as_ptr(), 0o700) } != 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(e);
            }
        }
    }
    let open = |flags| if within { open_within(folder, name, flags) } else { folder.at(name, flags, 0) };
    match open(libc::O_RDONLY | libc::O_DIRECTORY | QUIET) {
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => open(libc::O_RDONLY | libc::O_DIRECTORY),
        other => other,
    }
    .map(HeldDir)
}

/// The kernel's own words for what is asked of it here: its ABI, the same whatever the libc,
/// which may have no wrapper for either call (a static build's). `statx`'s attribute of the
/// root of a mount, the type asked for, and `openat2`'s refusal to cross into another mount.
const STATX_TYPE: libc::c_uint = 0x1;
const STATX_BTIME: libc::c_uint = 0x800;
const STATX_ATTR_MOUNT_ROOT: u64 = 0x2000;
const RESOLVE_NO_XDEV: u64 = 0x01;

/// `openat2`'s `struct open_how`.
#[repr(C)]
#[allow(dead_code, reason = "read by the kernel, not by us")]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

/// `statx`'s `struct statx`, as far as what is read here, then the rest of its 256 bytes.
#[repr(C)]
#[allow(dead_code, reason = "the kernel's layout, read here only in part")]
struct Statx {
    mask: u32,
    blksize: u32,
    attributes: u64,
    nlink: u32,
    uid: u32,
    gid: u32,
    mode: u16,
    spare: u16,
    ino: u64,
    size: u64,
    blocks: u64,
    attributes_mask: u64,
    atime: StatxTime,
    btime: StatxTime,
    rest: [u64; 20],
}

/// `statx`'s `struct statx_timestamp`.
#[repr(C)]
#[allow(dead_code, reason = "the kernel's layout, read here only in part")]
struct StatxTime {
    sec: i64,
    nsec: u32,
    reserved: i32,
}

/// When `path` was made, where its file system keeps that (`statx`'s birth time), asked of
/// the kernel itself: Rust's library reads it only through glibc's `statx`, so a static
/// (musl) build, the daemon a release carries, gets none from `Metadata::created()` on any
/// file system. `None` where the file is gone or its file system doesn't say.
pub(crate) fn made_at(path: &Path) -> Option<std::time::SystemTime> {
    use std::os::unix::ffi::OsStrExt as _;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stx = std::mem::MaybeUninit::<Statx>::zeroed();
    // SAFETY: a path of ours, a buffer of the kernel's size for it.
    let asked = unsafe { libc::syscall(libc::SYS_statx, libc::AT_FDCWD, c.as_ptr(), 0, STATX_BTIME, stx.as_mut_ptr()) };
    if asked != 0 {
        return None;
    }
    // SAFETY: zeroed, then filled by the kernel.
    let stx = unsafe { stx.assume_init() };
    if stx.mask & STATX_BTIME == 0 {
        return None;
    }
    let at = std::time::Duration::new(u64::try_from(stx.btime.sec).ok()?, stx.btime.nsec);
    std::time::UNIX_EPOCH.checked_add(at)
}

/// `name` in `folder`, opened only where that crosses into no other mount: `openat2`'s
/// `RESOLVE_NO_XDEV` (Linux 5.6), which refuses (`EXDEV`) at any mount, a folder of the same
/// file system bound in too, and in the one call, so nothing mounted between a look and the
/// open is walked into. Before 5.6 (`ENOSYS`), or under a seccomp filter that refuses a call
/// it doesn't know with `EPERM` (some container runtimes'; told from `O_NOATIME`'s own `EPERM`
/// by asking without it, as [`sub`] does next), it is opened as before, and what the callers
/// look at first ([`mounted`]) and the device of what was opened stand alone.
fn open_within(folder: &HeldDir, name: &str, flags: libc::c_int) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    let c = HeldDir::name(name)?;
    let how = OpenHow { flags: u64::try_from(flags | libc::O_NOFOLLOW | libc::O_CLOEXEC).unwrap_or(0), mode: 0, resolve: RESOLVE_NO_XDEV };
    // SAFETY: a descriptor we hold, a name of ours, a `struct open_how` of the size given; the
    // descriptor returned is ours alone.
    let fd = unsafe { libc::syscall(libc::SYS_openat2, folder.0.as_raw_fd(), c.as_ptr(), &raw const how, std::mem::size_of::<OpenHow>()) };
    if fd >= 0 {
        // SAFETY: just opened, and owned by nothing else.
        return Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(libc::c_int::try_from(fd).map_err(|_| std::io::Error::other("a descriptor past an int"))?) });
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::ENOSYS) || (e.raw_os_error() == Some(libc::EPERM) && flags & libc::O_NOATIME == 0) {
        return folder.at(name, flags, 0);
    }
    Err(e)
}

/// Whether `name` in `folder` (`st`, as [`stat_at`] found it, on a walk of file system `dev`)
/// is where something is mounted, told by the mount and not by the device alone: a folder of
/// the same file system bound in (`mount --bind ~/projects/x ~/tmp/olo-armada/RUN/x`, a
/// person's, or an agent's with sudo) is on the same device as all around it, and a walk that
/// went by the device removed the files it shows from where they really are. `statx`'s
/// mount-root attribute (Linux 5.8); before it, only a mount of another file system (another
/// device) is told here, and `openat2` ([`open_within`]) still refuses to open a folder that
/// is one.
fn mounted(folder: &HeldDir, name: &str, st: &libc::stat, dev: u64) -> bool {
    use std::os::fd::AsRawFd as _;
    if st.st_dev != dev {
        return true;
    }
    let Ok(c) = HeldDir::name(name) else { return true };
    let mut stx = std::mem::MaybeUninit::<Statx>::zeroed();
    // SAFETY: a descriptor we hold, a name of ours, a buffer of the kernel's size for it.
    let asked = unsafe { libc::syscall(libc::SYS_statx, folder.0.as_raw_fd(), c.as_ptr(), libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT, STATX_TYPE, stx.as_mut_ptr()) };
    if asked != 0 {
        return false;
    }
    // SAFETY: zeroed, then filled by the kernel.
    let stx = unsafe { stx.assume_init() };
    stx.attributes_mask & STATX_ATTR_MOUNT_ROOT != 0 && stx.attributes & STATX_ATTR_MOUNT_ROOT != 0
}

/// The device a folder is on.
fn dev_of(folder: &HeldDir) -> u64 {
    stat_of(folder).map_or(u64::MAX, |st| st.st_dev)
}

/// What the folder held is.
fn stat_of(folder: &HeldDir) -> Option<libc::stat> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: a descriptor we hold, a buffer of the size asked.
    let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
    (unsafe { libc::fstat(folder.0.as_raw_fd(), &mut st) } == 0).then_some(st)
}

/// What `name` in `folder` is, never through a link.
fn stat_at(folder: &HeldDir, name: &str) -> Option<libc::stat> {
    use std::os::fd::AsRawFd as _;
    let c = HeldDir::name(name).ok()?;
    // SAFETY: a descriptor we hold, a name of ours, a buffer of the size asked.
    let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
    (unsafe { libc::fstatat(folder.0.as_raw_fd(), c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } == 0).then_some(st)
}

/// Whether no program holds a lock on `folder` (what it keeps there is in use): the walk
/// takes one itself then, on the folder's own descriptor, until it lets the folder go.
fn unlocked(folder: &HeldDir) -> bool {
    use std::os::fd::AsRawFd as _;
    // SAFETY: a descriptor we hold.
    unsafe { libc::flock(folder.0.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

fn count(folder: &HeldDir, dev: u64, depth: usize, until: Instant, usage: &mut TempUsage) {
    if depth > DEPTH_MAX || Instant::now() > until {
        usage.at_least = true;
        return;
    }
    for name in folder.names() {
        if Instant::now() > until {
            usage.at_least = true;
            return;
        }
        // (The daemon's own folder, wherever a person mounted it: counted on its own mount.)
        if depth == 0 && name == RUNS_FOLDER {
            if let Ok(runs) = runs_folder(folder, false) {
                count(&runs, dev_of(&runs), 1, until, usage);
            }
            continue;
        }
        let Some(st) = stat_at(folder, &name) else { continue };
        if mounted(folder, &name, &st, dev) {
            continue;
        }
        if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
            if let Ok(inner) = sub(folder, &name, false) {
                count(&inner, dev, depth + 1, until, usage);
            }
        } else {
            usage.files += 1;
            usage.bytes += u64::try_from(st.st_blocks).unwrap_or(0) * 512;
        }
    }
}

/// Whether nothing has used what `st` is since `before` (seconds since the epoch). A file or
/// a link: read, written or changed (its access, modification and change times). A folder:
/// something put in it or taken out (its modification time, as it was before this walk
/// emptied it), not its access time, which says only that it was listed: every listing moves
/// that on a disk that keeps read times (a person's `ls`, an agent's `find`, any walk that
/// isn't [`QUIET`]), so a folder judged by it might never grow old and its empty folders
/// would stay for good. (Nor its change time, which this walk's own removals move.)
fn unused_since(st: &libc::stat, before: i64) -> bool {
    if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
        return st.st_mtime < before;
    }
    st.st_atime < before && st.st_mtime < before && st.st_ctime < before
}

/// One clean's walk: on file system `dev`, till `until`.
struct Walk {
    dev: u64,
    until: Instant,
}

impl Walk {
    fn entry(&self, folder: &HeldDir, name: &str, before: i64, depth: usize, report: &mut CleanReport) {
        use std::os::fd::AsRawFd as _;
        if Instant::now() > self.until {
            report.cut_short = true;
            return;
        }
        let Some(st) = stat_at(folder, name) else { return };
        if mounted(folder, name, &st, self.dev) {
            return;
        }
        let Ok(c) = HeldDir::name(name) else { return };
        match st.st_mode & libc::S_IFMT {
            libc::S_IFDIR => {
                if depth >= DEPTH_MAX {
                    return;
                }
                let Some(inner) = sub(folder, name, false).ok().filter(|f| dev_of(f) == self.dev && unlocked(f)) else { return };
                for inside in inner.names() {
                    self.entry(&inner, &inside, before, depth + 1, report);
                }
                // (Its times as they were before the walk: emptying it changed them.)
                if inner.names().is_empty()
                    && unused_since(&st, before)
                    // SAFETY: a descriptor we hold, a name of ours.
                    && unsafe { libc::unlinkat(folder.0.as_raw_fd(), c.as_ptr(), libc::AT_REMOVEDIR) } == 0
                {
                    report.folders += 1;
                }
            }
            libc::S_IFREG | libc::S_IFLNK => {
                // SAFETY: a descriptor we hold, a name of ours.
                if unused_since(&st, before) && unsafe { libc::unlinkat(folder.0.as_raw_fd(), c.as_ptr(), 0) } == 0 {
                    report.files += 1;
                    report.bytes += u64::try_from(st.st_blocks).unwrap_or(0) * 512;
                }
            }
            // (Sockets, pipes and devices: a program's, perhaps listening still.)
            _ => {}
        }
    }
}

/// What `name` in folder `parent` holds on disk ([`usage_in`]), with what each name in it
/// holds, sorted by name, where it is a folder; the whole the sum of its parts. `parent` is
/// opened as it is, no link followed at its end.
pub(crate) fn usage_by_part(parent: &Path, name: &str, until: Instant) -> Option<(TempUsage, Vec<(String, TempUsage)>)> {
    let folder = open_quietly(parent).ok()?;
    let st = stat_at(&folder, name)?;
    let dir = st.st_mode & libc::S_IFMT == libc::S_IFDIR && !mounted(&folder, name, &st, dev_of(&folder));
    let Some(inner) = dir.then(|| sub(&folder, name, false).ok()).flatten() else {
        return Some((usage_in(&folder, name, until)?, Vec::new()));
    };
    let mut names = inner.names();
    names.sort();
    let mut whole = TempUsage::default();
    let parts = names
        .into_iter()
        .filter_map(|part| {
            let usage = usage_in(&inner, &part, until)?;
            whole.bytes += usage.bytes;
            whole.files += usage.files;
            whole.at_least |= usage.at_least;
            Some((part, usage))
        })
        .collect();
    Some((whole, parts))
}

/// What `name` in `folder` holds on disk (a folder's walked as [`AccountTemp::usage`] walks it, never
/// through a link nor into another mount, till `until`); `None` where it isn't there.
fn usage_in(folder: &HeldDir, name: &str, until: Instant) -> Option<TempUsage> {
    let st = stat_at(folder, name)?;
    let mut usage = TempUsage::default();
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        usage.files = 1;
        usage.bytes = u64::try_from(st.st_blocks).unwrap_or(0) * 512;
        return Some(usage);
    }
    let dev = dev_of(folder);
    if !mounted(folder, name, &st, dev)
        && let Ok(inner) = sub(folder, name, false)
    {
        // (From one deep: the walk's look for the daemon's own folder is the temporary
        // folder's alone.)
        count(&inner, dev, 1, until, &mut usage);
    }
    Some(usage)
}

/// File `name` in folder `parent` removed, only where it is a file there: a folder, a link or
/// anything else of that name is left, and said, as is a name that is no file's name. What
/// isn't there is nothing left. `parent` is opened as it is, no link followed at its end.
pub(crate) fn remove_file_from(parent: &Path, name: &str) -> Option<String> {
    use std::os::fd::AsRawFd as _;
    let at = parent.join(name);
    let folder = match open_quietly(parent) {
        Ok(folder) => folder,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => return Some(format!("{} wasn\u{2019}t removed: {}", at.display(), said(&e))),
    };
    let Ok(c) = HeldDir::name(name) else {
        return Some(format!("{} is left: not a file\u{2019}s name in {}", at.display(), parent.display()));
    };
    // (Only "not there" is silence: one there that can't be looked at is left, and said.)
    // SAFETY: a descriptor we hold, a name of ours, a buffer of the size asked.
    let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
    if unsafe { libc::fstatat(folder.0.as_raw_fd(), c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        let e = std::io::Error::last_os_error();
        return (e.kind() != std::io::ErrorKind::NotFound).then(|| format!("{} is left: it couldn\u{2019}t be looked at: {}", at.display(), said(&e)));
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Some(format!("{} is left: not a file", at.display()));
    }
    // SAFETY: a descriptor we hold, a name of ours.
    if unsafe { libc::unlinkat(folder.0.as_raw_fd(), c.as_ptr(), 0) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::NotFound {
            return Some(format!("{} wasn\u{2019}t removed: {}", at.display(), said(&e)));
        }
    }
    None
}

/// `name` in folder `parent` and all within it, gone ([`remove_tree`]: never through a link, a
/// link there removed as a link; what is mounted within left, with the folders above it):
/// what is left, in words. `parent` is opened as it is, no link followed at its end.
pub(crate) fn remove_from(parent: &Path, name: &str) -> Vec<String> {
    match open_quietly(parent) {
        Ok(folder) => remove_in(&folder, name, parent, false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => vec![format!("{} wasn\u{2019}t removed: {}", parent.join(name).display(), said(&e))],
    }
}

/// `name` in `folder` (whose path is `at`) gone, as [`remove_from`] says.
fn remove_in(folder: &HeldDir, name: &str, at: &Path, temporary: bool) -> Vec<String> {
    let mut left = Vec::new();
    if let Err(e) = remove_tree(folder, name, dev_of(folder), at, 0, temporary, &mut left) {
        tracing::warn!("{} wasn't removed: {e}", at.join(name).display());
        return vec![format!("{} wasn\u{2019}t removed: {e}", at.join(name).display())];
    }
    left.iter()
        .map(|mount| format!("{} is left, with the folders above it: something is mounted there, which is never unmounted or walked into (unmount it, then remove them)", mount.display()))
        .collect()
}

/// `name` in `folder` (whose path is `at`) and all within it on file system `dev`, gone,
/// never through a link. What is mounted within (another file system, or a folder of the same
/// one bound in: [`mounted`], [`open_within`]) is left as it is, never walked into or
/// unmounted, and its path put in `left`; the folders above it stay, as it keeps them from
/// being empty.
fn remove_tree(folder: &HeldDir, name: &str, dev: u64, at: &Path, depth: usize, temporary: bool, left: &mut Vec<PathBuf>) -> std::io::Result<()> {
    use std::os::fd::AsRawFd as _;
    let c = HeldDir::name(name)?;
    let Some(st) = stat_at(folder, name) else { return Ok(()) };
    if mounted(folder, name, &st, dev) {
        left.push(at.join(name));
        return Ok(());
    }
    let dir = st.st_mode & libc::S_IFMT == libc::S_IFDIR;
    if dir {
        if depth > DEPTH_MAX * 4 {
            return Err(std::io::Error::other("folders within folders deeper than can be removed"));
        }
        // (A mount made over it since it was looked at: refused by the open itself, or, on a
        // kernel before 5.6, told by the device of what was opened.)
        let inner = match sub(folder, name, false) {
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                left.push(at.join(name));
                return Ok(());
            }
            other => other?,
        };
        let Some(opened) = stat_of(&inner).filter(|st| st.st_dev == dev) else {
            left.push(at.join(name));
            return Ok(());
        };
        // An agent can leave read-only test folders. Give the owner
        // write access on this open folder only while removing its contents.
        let set_mode = |mode: libc::mode_t| {
            // SAFETY: inner is the directory opened above without following a link.
            if unsafe { libc::fchmod(inner.0.as_raw_fd(), mode) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        };
        // SAFETY: geteuid has no preconditions.
        let restore = temporary && opened.st_mode & 0o200 == 0 && opened.st_uid == unsafe { libc::geteuid() };
        if restore {
            set_mode(opened.st_mode | 0o200)?;
        }
        let before = left.len();
        let result = inner.names().into_iter().try_for_each(|inside| remove_tree(&inner, &inside, dev, &at.join(name), depth + 1, temporary, left));
        if restore {
            set_mode(opened.st_mode)?;
        }
        result?;
        if left.len() > before {
            return Ok(());
        }
    }
    // SAFETY: a descriptor we hold, a name of ours.
    if unsafe { libc::unlinkat(folder.0.as_raw_fd(), c.as_ptr(), if dir { libc::AT_REMOVEDIR } else { 0 }) } != 0 {
        let e = std::io::Error::last_os_error();
        // (Busy: something mounted over it since it was looked at, a file bound over one too.)
        if e.raw_os_error() == Some(libc::EBUSY) {
            left.push(at.join(name));
            return Ok(());
        }
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of the test's own on disk (never the account's `~/tmp`).
    /// Removed as the test ends, a failing one's too.
    fn scratch(what: &str) -> crate::engine::tests::TestDir {
        crate::engine::tests::TestDir::make(&format!("olo-temp-{what}-"), "", usize::MAX, None)
    }

    /// A job's log that is there and can't be looked at (its folder can be read, not
    /// searched) is left and said, with why: only one that isn't there is passed in silence.
    #[test]
    fn a_file_that_cant_be_looked_at_is_left_and_said() {
        // (Root looks at anything: nothing to see.)
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch("unseen");
        let shut = dir.join("jobs");
        std::fs::create_dir(&shut).unwrap();
        std::fs::write(shut.join("j.log"), "built\n").unwrap();
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o600)).unwrap();
        let (left, gone) = (remove_file_from(&shut, "j.log"), remove_file_from(&shut, "none.log"));
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(left.as_deref().is_some_and(|w| w.ends_with("j.log is left: it couldn\u{2019}t be looked at: Permission denied")), "{left:?}");
        assert!(shut.join("j.log").exists());
        assert_eq!(gone, Some(format!("{} is left: it couldn\u{2019}t be looked at: Permission denied", shut.join("none.log").display())), "not searchable: whether it is there isn't known");
    }

    /// `path`'s times (read and written, not followed) set to `at` (seconds since the epoch).
    fn used_at(path: &Path, at: i64) {
        let then = libc::timespec { tv_sec: at, tv_nsec: 0 };
        let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a path of ours, two times.
        assert_eq!(unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), [then, then].as_ptr(), libc::AT_SYMLINK_NOFOLLOW) }, 0);
    }

    /// When a file was made, as the daemon a release carries reads it ([`made_at`], what
    /// follows a Codex agent's `/new` and finds its conversation): the time the kernel keeps,
    /// the library's own where it gives one (a glibc build: a musl one gives none), never the
    /// time it was read or written; none for a file that isn't there.
    #[test]
    fn a_files_making_is_the_kernels_word() {
        let dir = scratch("made");
        let file = dir.join("rollout.jsonl");
        std::fs::write(&file, "{}\n").unwrap();
        used_at(&file, 1_000_000_000);
        let made = made_at(&file);
        if let Ok(by_library) = std::fs::metadata(&file).and_then(|m| m.created()) {
            assert_eq!(made, Some(by_library), "not the library's time of making");
        }
        if let Some(made) = made {
            assert!(made > std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_001), "read as its use: {made:?}");
        }
        assert_eq!(made_at(&dir.join("gone")), None);
    }

    /// Cleaning by age (Ben, 2026-12-08: "yes clean ~/tmp by age"), as a person meets it: in
    /// an agent's folder, what is unused for 30 days goes and the rest stays; the rest of
    /// `~/tmp` is kept until a person chose its days, and then cleaned by them; what is in
    /// use (a running agent's folder, a folder a program holds a lock on, a socket) stays;
    /// a link out of the folder is removed, never followed; the folder itself stays.
    #[test]
    fn what_is_unused_goes_by_its_days_and_what_is_in_use_stays() {
        let room = SOCKET_PATH_MAX - "/tmp/olo-armada/".len() - RUN_NAME_LEN - "/sock".len();
        let home = crate::engine::tests::TestDir::make("", "olo-temp-home-", room, None);
        let outside = scratch("outside");
        let temp = AccountTemp::find(&home, &home.join("state"), None);
        assert_eq!(temp.root(), std::fs::canonicalize(home.join("tmp")).unwrap(), "~/tmp made, and used");
        let (ended, running) = ("0193b3e0-0000-7000-8000-00000000e0d1", "0193b3e0-0000-7000-8000-0000000a11fe");
        let ended_dir = temp.agent_folder(ended).unwrap();
        let running_dir = temp.agent_folder(running).unwrap();
        for (dir, name) in [(&ended_dir, "old"), (&ended_dir, "new"), (&running_dir, "old"), (&home.join("tmp"), "persons-old"), (&home.join("tmp"), "persons-new")] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        let precious = outside.join("precious");
        std::fs::write(&precious, b"keep").unwrap();
        std::os::unix::fs::symlink(&precious, ended_dir.join("link-out")).unwrap();
        let held = ended_dir.join("held");
        std::fs::create_dir(&held).unwrap();
        std::fs::write(held.join("old"), b"x").unwrap();
        let lock = std::fs::File::open(&held).unwrap();
        // SAFETY: a descriptor we hold.
        assert_eq!(unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX) }, 0);
        let socket = std::os::unix::net::UnixListener::bind(ended_dir.join("sock")).unwrap();
        // (40 days on: what is used then is new, the rest unused since today. A file's change
        // time can't be set back, so the clock is moved on.)
        let later = olo_armada_proto::now_ms() / 1000 + 40 * 86_400;
        for path in [ended_dir.join("new"), home.join("tmp/persons-new")] {
            used_at(&path, later - 60);
        }
        let far = Instant::now() + Duration::from_secs(60);

        let report = temp.clean_at(None, &[running.to_owned()], far, later).unwrap();
        assert!(!ended_dir.join("old").exists(), "an ended agent's file unused for 40 days goes");
        assert!(ended_dir.join("new").exists() && running_dir.join("old").exists(), "a new file, and a running agent's, stay");
        assert!(std::fs::symlink_metadata(ended_dir.join("link-out")).is_err() && std::fs::read(&precious).unwrap() == b"keep", "a link goes; what it named stays");
        assert!(held.join("old").exists(), "a folder a program holds a lock on is left whole");
        assert!(std::fs::symlink_metadata(ended_dir.join("sock")).is_ok(), "a socket stays");
        assert!(home.join("tmp/persons-old").exists(), "the rest of ~/tmp is kept till a person chose its days");
        assert_eq!((report.files, report.folders), (2, 0));

        temp.clean_at(Some(30), &[running.to_owned()], far, later).unwrap();
        assert!(!home.join("tmp/persons-old").exists() && home.join("tmp/persons-new").exists(), "then what is unused for its days goes, and only that");
        assert!(home.join("tmp").is_dir(), "the folder itself stays");
        drop((socket, lock));
    }

    /// `path`'s access and modification times (not followed), each set to its own where given
    /// (seconds since the epoch), else kept.
    fn set_times(path: &Path, read: Option<i64>, written: Option<i64>) {
        let time = |at: Option<i64>| at.map_or(libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT }, |at| libc::timespec { tv_sec: at, tv_nsec: 0 });
        let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a path of ours, two times.
        assert_eq!(unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), [time(read), time(written)].as_ptr(), libc::AT_SYMLINK_NOFOLLOW) }, 0);
    }

    fn read_time(path: &Path) -> i64 {
        std::os::unix::fs::MetadataExt::atime(&std::fs::symlink_metadata(path).unwrap())
    }

    /// A folder of the test's own on a file system that keeps read times as most disks do
    /// (`relatime`): the tmpfs at `/dev/shm`, where it is one not mounted `noatime`. `None`
    /// where there is none: this host's `/var/tmp` and `/home` are `noatime`, where no
    /// listing moves a time, so a walk that moves one can't be seen there.
    fn keeps_read_times(what: &str) -> Option<crate::engine::tests::TestDir> {
        let mounts = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
        let shm = mounts.lines().map(|l| l.split(' ').collect::<Vec<_>>()).find(|f| f.get(4) == Some(&"/dev/shm"))?;
        if shm.get(5).is_some_and(|o| o.split(',').any(|o| o == "noatime")) {
            return None;
        }
        let dir = PathBuf::from("/dev/shm").join(format!("olo-armada-temp-{what}-{}", olo_armada_proto::new_id()));
        std::fs::create_dir(&dir).ok()?;
        Some(crate::engine::tests::TestDir::at(dir))
    }

    /// An emptied folder goes by when something was last put in it or taken out, never by
    /// when it was listed (the lead's FIX 1 of ARMADA-HOST-15 B): on a disk that keeps read
    /// times every listing (a person's `ls`, an agent's `find`) moves a folder's, so judged by
    /// it an agent's build tree left its empty folders for good. A folder emptied by this walk
    /// but written into yesterday stays.
    #[test]
    fn an_emptied_folder_goes_by_what_was_put_in_it_never_by_its_listing() {
        let home = scratch("folders");
        let temp = AccountTemp::find(&home, &home.join("state"), None);
        let ended = temp.agent_folder("0193b3e0-0000-7000-8000-00000000e0d1").unwrap();
        std::fs::create_dir_all(ended.join("build/obj")).unwrap();
        std::fs::write(ended.join("build/obj/main.o"), b"x").unwrap();
        std::fs::create_dir(ended.join("cache")).unwrap();
        std::fs::write(ended.join("cache/old"), b"x").unwrap();
        // (40 days on: every folder listed a minute before, and `cache` written into the day
        // before; the files untouched since they were made.)
        let later = olo_armada_proto::now_ms() / 1000 + 40 * 86_400;
        for folder in ["build", "build/obj", "cache"] {
            set_times(&ended.join(folder), Some(later - 60), None);
        }
        set_times(&ended.join("cache"), None, Some(later - 86_400));

        let report = temp.clean_at(None, &[], Instant::now() + Duration::from_secs(60), later).unwrap();
        assert!(!ended.join("build").exists(), "a build's tree, emptied and unused for 40 days, goes whole, however lately it was listed");
        assert!(ended.join("cache").is_dir() && !ended.join("cache/old").exists(), "a folder written into yesterday stays, emptied");
        assert_eq!((report.files, report.folders), (2, 2));
    }

    /// No walk (`oa temp`'s size, a clean) moves a folder's access time: on a disk that keeps
    /// read times, a person's folders in `~/tmp` would show as read by the daemon, hourly, and
    /// a cleaner that goes by read times would never find one old. Seen only where the test
    /// has such a disk (a `relatime` tmpfs at `/dev/shm`); said, and passed, where it hasn't.
    #[test]
    fn no_walk_moves_a_folders_read_time() {
        let Some(base) = keeps_read_times("quiet") else {
            eprintln!("no file system that keeps read times here (/dev/shm): a walk that moves them can't be seen");
            return;
        };
        let temp = AccountTemp::find(&base, &base.join("state"), Some(&base.join("tmp")));
        let ended = temp.agent_folder("0193b3e0-0000-7000-8000-00000000e0d1").unwrap();
        std::fs::create_dir_all(ended.join("a/b")).unwrap();
        std::fs::write(ended.join("a/b/new"), b"x").unwrap();
        std::fs::create_dir(temp.root().join("persons")).unwrap();
        std::fs::write(temp.root().join("persons/new"), b"x").unwrap();
        let then = olo_armada_proto::now_ms() / 1000 - 40 * 86_400;
        let folders = [temp.root().to_path_buf(), temp.root().join(RUNS_FOLDER), ended.clone(), ended.join("a"), ended.join("a/b"), temp.root().join("persons")];
        for folder in &folders {
            set_times(folder, Some(then), Some(then));
        }
        // (A listing by path moves a read time here: what the walks did.)
        let shown = temp.root().join("persons");
        assert_eq!(std::fs::read_dir(&shown).unwrap().count(), 1);
        assert!(read_time(&shown) > then, "this file system keeps read times");
        set_times(&shown, Some(then), Some(then));

        temp.usage();
        temp.clean(Some(30), &[], Instant::now() + Duration::from_secs(60)).unwrap();
        for folder in &folders {
            assert_eq!(read_time(folder), then, "{} was read by a walk", folder.display());
        }
    }

    /// What is mounted in an agent's folder is never walked into, by the clean or by its
    /// removal (`oa prune`) (the lead's FIX 2 of ARMADA-HOST-15 B, and his reading of it: a
    /// mount told by its device alone let a folder of the same disk bound in through): with no
    /// sandbox, what an agent or a person mounts there (an sshfs, a test's FUSE, `mount
    /// --bind ~/projects/x`) is on the host's own mount table, and a walk into it deletes, from
    /// where they really are, the files it shows. Mounts are made without root in a user and
    /// mount namespace of the test's own (`unshare -rm`, this test run again in it): a tmpfs,
    /// and a folder of the scratch disk itself bound in. Where none can be had, the device
    /// check alone is shown, a device stood in for another's, and that is said.
    #[test]
    fn what_is_mounted_in_an_agents_folder_is_never_walked_into() {
        const INSIDE: &str = "OLO_ARMADA_TEMP_TEST_IN_NAMESPACE";
        const ME: &str = "temp::tests::what_is_mounted_in_an_agents_folder_is_never_walked_into";
        let id = "0193b3e0-0000-7000-8000-00000000e0d1";
        if std::env::var_os(INSIDE).is_none() {
            let can = std::process::Command::new("unshare").args(["-rm", "true"]).output().is_ok_and(|o| o.status.success());
            if can {
                let ran = std::process::Command::new("unshare").arg("-rm").arg(std::env::current_exe().unwrap()).args(["--exact", ME, "--nocapture", "--test-threads=1"]).env(INSIDE, "1").output().unwrap();
                let said = format!("{}{}", String::from_utf8_lossy(&ran.stdout), String::from_utf8_lossy(&ran.stderr));
                assert!(ran.status.success() && said.contains("1 passed"), "in a namespace of its own:\n{said}");
                return;
            }
            eprintln!("no user and mount namespace can be made here: the device check alone is shown, with a device stood in");
            let home = scratch("stood-in");
            let temp = AccountTemp::find(&home, &home.join("state"), None);
            let own = temp.agent_folder(id).unwrap();
            std::fs::write(own.join("theirs"), b"keep").unwrap();
            let runs = HeldDir::open(&temp.root().join(RUNS_FOLDER)).unwrap();
            let name = own.file_name().unwrap().to_str().unwrap().to_owned();
            let mut left = Vec::new();
            remove_tree(&runs, &name, dev_of(&runs).wrapping_add(1), &temp.root().join(RUNS_FOLDER), 0, true, &mut left).unwrap();
            assert_eq!(left, std::slice::from_ref(&own));
            assert!(own.join("theirs").exists(), "nothing on another device is walked into");
            let _ = std::fs::remove_dir_all(&home);
            return;
        }
        let home = scratch("mounted");
        let temp = AccountTemp::find(&home, &home.join("state"), None);
        let own = temp.agent_folder(id).unwrap();
        std::fs::write(own.join("mine"), b"x").unwrap();
        let mount = |at: &Path, source: Option<&Path>| {
            std::fs::create_dir_all(at).unwrap();
            let to = std::ffi::CString::new(at.as_os_str().as_encoded_bytes()).unwrap();
            let from = std::ffi::CString::new(source.map_or(&b"none"[..], |p| p.as_os_str().as_encoded_bytes())).unwrap();
            // SAFETY: folders of ours, in this namespace's own mount table.
            let made = unsafe {
                match source {
                    None => libc::mount(from.as_ptr(), to.as_ptr(), c"tmpfs".as_ptr(), 0, std::ptr::null()),
                    Some(_) => libc::mount(from.as_ptr(), to.as_ptr(), std::ptr::null(), libc::MS_BIND | libc::MS_REC, std::ptr::null()),
                }
            };
            assert_eq!(made, 0, "{}", std::io::Error::last_os_error());
            to
        };
        let remote = own.join("work/remote");
        let remote_c = mount(&remote, None);
        std::fs::write(remote.join("theirs"), b"keep").unwrap();
        let project = home.join("projects/x");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("source"), b"keep").unwrap();
        let bound = own.join("work/x");
        let bound_c = mount(&bound, Some(&project));
        assert_eq!(std::fs::read(bound.join("source")).unwrap(), b"keep", "bound in");

        // (40 days on, the agent ended: everything in its folder unused, the mounts' too.)
        let later = olo_armada_proto::now_ms() / 1000 + 40 * 86_400;
        temp.clean_at(None, &[], Instant::now() + Duration::from_secs(60), later).unwrap();
        assert!(!own.join("mine").exists(), "the folder's own old file goes");
        assert_eq!(std::fs::read(remote.join("theirs")).unwrap(), b"keep", "the clean leaves what another file system holds");
        assert_eq!(std::fs::read(project.join("source")).unwrap(), b"keep", "and what a folder of the same disk bound in shows");

        std::fs::write(own.join("mine"), b"x").unwrap();
        let left = temp.forget_agent(id);
        assert_eq!(std::fs::read(remote.join("theirs")).unwrap(), b"keep", "prune leaves what the tmpfs holds");
        assert_eq!(std::fs::read(project.join("source")).unwrap(), b"keep", "and the bound folder's source");
        assert!(!own.join("mine").exists(), "the rest of the folder goes");
        let mut named: Vec<&str> = left.iter().map(|l| l.split(" is left").next().unwrap()).collect();
        named.sort_unstable();
        assert_eq!(named, [remote.display().to_string(), bound.display().to_string()], "{left:?}");
        assert!(left.iter().all(|l| l.contains("something is mounted there")), "{left:?}");
        // SAFETY: the mounts made above.
        unsafe {
            libc::umount(bound_c.as_ptr());
            libc::umount(remote_c.as_ptr());
        }
        let _ = std::fs::remove_dir_all(&home);

        // The daemon's own folder a mount of its own (a person's bigger disk at
        // `~/tmp/olo-armada`): the daemon's still, its agents' folders made, cleaned and
        // removed in it (the lead's reading of the mends: refused at the mount, every agent
        // had `~/tmp` itself, unsaid).
        let home = scratch("runs-mounted");
        let temp = AccountTemp::find(&home, &home.join("state"), None);
        let runs = temp.root().join(RUNS_FOLDER);
        let runs_c = mount(&runs, None);
        let own = temp.agent_folder(id).expect("an agent's folder, in the mounted one");
        assert!(own.starts_with(&runs), "{}", own.display());
        std::fs::write(own.join("old"), b"x").unwrap();
        assert!(temp.usage().files >= 1, "counted, on its own mount");
        temp.clean_at(None, &[], Instant::now() + Duration::from_secs(60), olo_armada_proto::now_ms() / 1000 + 40 * 86_400).unwrap();
        assert!(!own.join("old").exists(), "cleaned on its own mount");
        temp.agent_folder(id).unwrap();
        std::fs::write(own.join("new"), b"x").unwrap();
        assert!(temp.forget_agent(id).is_empty() && !own.exists(), "removed on its own mount");
        assert!(runs.is_dir(), "the mounted folder stays");
        // SAFETY: the mount made above.
        unsafe { libc::umount(runs_c.as_ptr()) };
        let _ = std::fs::remove_dir_all(&home);

        // The daemon's folder another account's (a new disk's root, root's and 0755, mounted
        // at `~/tmp/olo-armada`; here a folder of root's bound in, root being no id of this
        // namespace, so nothing in it can be written from here): no agent's folder made in
        // it, each agent given the account's folder, and why said, until one is made again.
        use std::os::unix::fs::MetadataExt as _;
        // SAFETY: geteuid has no preconditions.
        let me = unsafe { libc::geteuid() };
        let Some(theirs) = ["/mnt", "/srv", "/media", "/usr/local/src", "/usr/src"].into_iter().map(Path::new).find(|p| p.symlink_metadata().is_ok_and(|m| m.is_dir() && m.uid() != me && m.mode() & 0o022 == 0)) else {
            eprintln!("no folder of another id's here to stand in for a disk's root: its words aren't shown");
            return;
        };
        let home = scratch("runs-theirs");
        let temp = AccountTemp::find(&home, &home.join("state"), None);
        let runs = temp.root().join(RUNS_FOLDER);
        let runs_c = mount(&runs, Some(theirs));
        // (None: its start gives it the account's folder. Its variables aren't looked at
        // here: a scratch folder's path is long enough that they'd be the account's anyway.)
        assert_eq!(temp.agent_folder(id), None);
        let why = temp.agents_refused().expect("why, said");
        assert!(why.contains(&format!("made in {} (it belongs to another account)", runs.display())) && why.ends_with(&format!("each agent has {} itself", temp.root().display())), "{why}");
        // SAFETY: the mount made above (with whatever was mounted below its source).
        assert_eq!(unsafe { libc::umount2(runs_c.as_ptr(), libc::MNT_DETACH) }, 0, "{}", std::io::Error::last_os_error());
        assert!(temp.agent_folder(id).is_some_and(|own| own.starts_with(&runs)), "made once it can be");
        assert_eq!(temp.agents_refused(), None, "and no longer said");
    }

    /// `~/tmp` a link, a file or not a folder of the account's is not used (nothing is made
    /// or cleaned through it): the daemon's own state folder is, and why is kept to say.
    #[test]
    fn a_tmp_that_is_a_link_or_a_file_is_refused_in_words() {
        let home = scratch("refused");
        let elsewhere = scratch("elsewhere");
        std::os::unix::fs::symlink(&elsewhere, home.join("tmp")).unwrap();
        let temp = AccountTemp::find(&home, &home.join("state"), None);
        assert!(temp.refused().is_some_and(|why| why.contains("is a link")), "{:?}", temp.refused());
        assert_eq!(temp.root(), std::fs::canonicalize(home.join("state/tmp")).unwrap());
        temp.agent_folder("0193b3e0-0000-7000-8000-00000000e0d1").unwrap();
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0, "nothing made through the link");
        std::fs::remove_file(home.join("tmp")).unwrap();
        std::fs::write(home.join("tmp"), b"").unwrap();
        assert!(AccountTemp::find(&home, &home.join("state"), None).refused().is_some_and(|why| why.contains("isn’t a folder")));
    }
}
