//! The host's Agent Screens, as the daemon runs them.
//!
//! A screen is one of Olo's real Agent Screens: a headless Olo session of its own on the
//! host, drawn in software, that an agent runs a graphical app or a browser on and a
//! person watches and can take over. Olo's release is under the account
//! (`~/.local/share/olo/desktop`, put there from the app's Agent Screens tab), and its
//! `olo-screen` is what starts, stops, lists and types into screens. The daemon runs that
//! program and nothing of its own: it adds whose a screen is (the agent it was started
//! for: the tree's vault fills into it, and an agent has no more of them than its policy
//! allows), kept in the database by the screen's name.
//!
//! An agent drives its screen with `olo-screen` itself, which is on its PATH
//! ([`ScreenManager::bin_dir`]). The app shows a screen live through Olo's helper on the
//! host (`apps/armada/src/screens_host.rs`), not through the daemon.
//!
//! (Until 2026-12-04 this painted a grey picture with an arrow on it and called it a
//! screen: no session was ever started.)

use std::collections::HashSet;
use std::io::Write as _;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use olo_armada_proto::{RemoteScreenInfo, now_ms};
use olo_armada_pty::SuperviseAnswer;
use olo_screen_fill_wire::{Find, MAX_INPUT_BYTES, REFUSED_EXIT, Refusal, Report, Target};
use olo_sync::Mutex;

use crate::db::Db;
use crate::endpoints::Supervisor;
use crate::engine::{ArmadaEngine, activity::Actor};

/// How long a listing answers for: what asks for the screens several times in one request
/// (a vault's sync of each) runs the host's program once.
const LISTED_FOR: Duration = Duration::from_millis(800);

/// A running screen and the compositor it must replace.
pub(crate) struct ScreenReload {
    screen: RemoteScreenInfo,
    session: Option<ScreenSession>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ProgramFile {
    device: u64,
    inode: u64,
}

impl ProgramFile {
    fn at(path: impl AsRef<Path>) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        Some(Self { device: meta.dev(), inode: meta.ino() })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DisplayServer {
    pid: u32,
    program: ProgramFile,
}

struct ScreenSession {
    pid: u32,
    started: u64,
    handle: OwnedFd,
    old_server: DisplayServer,
}

impl ScreenSession {
    fn capture(screen: &RemoteScreenInfo, runtime: &Path, bin: &Path) -> Option<Self> {
        let pid = screen.pid.filter(|pid| i32::try_from(*pid).is_ok_and(|pid| pid > 0))?;
        let started = session_start(pid)?;
        // SAFETY: pidfd_open returns a new descriptor or -1 and takes no pointers.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as i32, 0u32) } as i32;
        if fd < 0 {
            return None;
        }
        // SAFETY: the successful call returned an owned descriptor.
        let handle = unsafe { OwnedFd::from_raw_fd(fd) };
        let session = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        let legacy = program_in(&session, bin, "tabula-session");
        if !legacy && !program_in(&session, bin, "olo-session") {
            return None;
        }
        let name = screen.screen_id.split_once('@').map_or(screen.screen_id.as_str(), |(name, _)| name);
        let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
        let expected_runtime = screen.runtime.as_deref().map_or(runtime, Path::new);
        let screen_env = |key: &[u8]| env.split(|b| *b == 0).find_map(|entry| entry.strip_prefix(key));
        let screen_name = if legacy { screen_env(b"TABULA_SCREEN=").or_else(|| screen_env(b"OLO_SCREEN=")) } else { screen_env(b"OLO_SCREEN=").or_else(|| screen_env(b"TABULA_SCREEN=")) };
        if !env.split(|b| *b == 0).any(|entry| entry.strip_prefix(b"XDG_RUNTIME_DIR=") == Some(expected_runtime.as_os_str().as_bytes())) || screen_name != Some(name.as_bytes()) {
            return None;
        }
        let old_server = display_server(pid, bin)?;
        (session_start(pid) == Some(started)).then_some(Self { pid, started, handle, old_server })
    }

    fn still_running(&self) -> bool {
        let mut fd = libc::pollfd { fd: self.handle.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: fd refers to our own descriptor and the timeout is nonblocking.
        (unsafe { libc::poll(&mut fd, 1, 0) }) == 0 && session_start(self.pid) == Some(self.started)
    }

    fn reload_if_replaced(&self, bin: &Path, installed: ProgramFile) {
        if self.old_server.program != installed && self.still_running() && display_server(self.pid, bin).is_some_and(|server| server.program == self.old_server.program) {
            // SAFETY: the descriptor pins the verified screen session even if its PID is reused.
            unsafe { libc::syscall(libc::SYS_pidfd_send_signal, self.handle.as_raw_fd(), libc::SIGHUP, std::ptr::null::<libc::siginfo_t>(), 0u32) };
        }
    }
}

fn session_start(pid: u32) -> Option<u64> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    session_start_from_stat(&stat)
}

fn session_start_from_stat(stat: &[u8]) -> Option<u64> {
    let end_name = stat.iter().rposition(|byte| *byte == b')')?;
    let ticks = stat[end_name + 1..].split(|byte| byte.is_ascii_whitespace()).filter(|field| !field.is_empty()).nth(19)?;
    std::str::from_utf8(ticks).ok()?.parse().ok()
}

fn program_in(exe: &Path, bin: &Path, name: &str) -> bool {
    exe.parent() == Some(bin) && exe.file_name().is_some_and(|file| file.as_bytes().strip_suffix(b" (deleted)").unwrap_or(file.as_bytes()) == name.as_bytes())
}

fn display_server(session: u32, bin: &Path) -> Option<DisplayServer> {
    let children = std::fs::read_to_string(format!("/proc/{session}/task/{session}/children")).ok()?;
    children.split_whitespace().filter_map(|s| s.parse::<u32>().ok()).find_map(|pid| {
        let exe = format!("/proc/{pid}/exe");
        let path = std::fs::read_link(&exe).ok()?;
        if !program_in(&path, bin, "olo-app-server") {
            return None;
        }
        Some(DisplayServer { pid, program: ProgramFile::at(exe)? })
    })
}

fn reload_screen_name(screen: &RemoteScreenInfo) -> String {
    let name = if screen.name == screen.screen_id { screen.name.split('@').next().unwrap_or(&screen.name) } else { &screen.name };
    olo_armada_proto::said_in_line(name, 120).unwrap_or_else(|| "screen".into())
}

impl ArmadaEngine {
    pub(crate) fn capture_running_screens(&self, captured: &mut Vec<ScreenReload>) -> Option<bool> {
        self.screens.invalidate_caches();
        let inventory = self.current_screen_inventory();
        self.capture_screen_reloads(&inventory.fresh_rows, captured);
        (inventory.fresh && inventory.view.complete).then(|| inventory.view.screens.iter().any(|screen| screen.running))
    }

    pub(crate) fn capture_screen_reloads(&self, screens: &[RemoteScreenInfo], captured: &mut Vec<ScreenReload>) {
        let bin = self.screens.prefix().join("bin");
        let bin = bin.canonicalize().unwrap_or(bin);
        for screen in screens.iter().filter(|screen| screen.running) {
            let session = ScreenSession::capture(screen, self.screens.runtime(), &bin);
            let generation = |session: &Option<ScreenSession>| session.as_ref().map(|session| (session.pid, session.started));
            if let Some(prior) = captured.iter_mut().find(|prior| prior.screen.screen_id == screen.screen_id && generation(&prior.session) == generation(&session)) {
                if let (Some(old), Some(current)) = (&mut prior.session, &session)
                    && old.old_server.program == current.old_server.program
                {
                    old.old_server = current.old_server;
                }
                continue;
            }
            captured.push(ScreenReload { screen: screen.clone(), session });
        }
    }

    pub(crate) fn finish_screens_update(&self, id: &str, actor: &Actor, release: &str, screens: Vec<ScreenReload>, stop: &AtomicBool) -> Option<usize> {
        if stop.load(Ordering::SeqCst) {
            return None;
        }
        let bin = self.screens.prefix().join("bin");
        let bin = bin.canonicalize().unwrap_or(bin);
        let Some(installed) = ProgramFile::at(bin.join("olo-app-server")) else { return Some(0) };
        let mut waiting: Vec<_> = screens.into_iter().filter_map(|screen| Some((screen.screen, screen.session?))).collect();
        if waiting.is_empty() {
            return Some(0);
        }
        // Release-installed headless sessions may not follow the install. Ask only sessions
        // still on their captured compositor and count the ones that take the installed file.
        for (_, session) in &waiting {
            if stop.load(Ordering::SeqCst) {
                return None;
            }
            session.reload_if_replaced(&bin, installed);
        }
        let end = Instant::now() + Duration::from_secs(12);
        let mut reloaded = Vec::new();
        while !waiting.is_empty() && !stop.load(Ordering::SeqCst) {
            waiting.retain(|(screen, session)| {
                if !session.still_running() || session.old_server.program == installed {
                    return false;
                }
                if display_server(session.pid, &bin).is_some_and(|server| server != session.old_server && server.program == installed) {
                    reloaded.push(screen.clone());
                    return false;
                }
                true
            });
            if waiting.is_empty() || Instant::now() >= end {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        if stop.load(Ordering::SeqCst) {
            return None;
        }
        let mut projects = std::collections::BTreeMap::<String, Vec<String>>::new();
        let mut agents = std::collections::BTreeMap::<(String, String), Vec<String>>::new();
        for screen in &reloaded {
            let Some(tree) = &screen.tree_id else { continue };
            let name = reload_screen_name(screen);
            projects.entry(tree.clone()).or_default().push(name.clone());
            if let Some(handle) = &screen.assigned_agent {
                agents.entry((tree.clone(), handle.clone())).or_default().push(name);
            }
        }
        for (tree, names) in projects {
            self.person_acted_on_project(
                &tree,
                actor,
                &format!("updated Agent Screens on this host to {release}. This project's running screens reloaded: {}.", names.join(", ")),
                serde_json::json!({ "did": "updated_agent_screens", "release": release, "names": names }),
            );
        }
        for ((tree, handle), names) in agents {
            let subject = if names.len() == 1 { "Your screen" } else { "Your screens" };
            let again = if names.len() == 1 { "it" } else { "them" };
            let text = format!("{subject} {} reloaded: Agent Screens on this host was updated to {release}. Look at {again} again before you go on.", names.join(", "));
            self.tell_screen_reload(&tree, &handle, id, &text);
        }
        Some(reloaded.len())
    }
}

/// An older helper never sees a secret pipe or a guarded command.
const GUARDED_FILL: &[u8] = olo_screen_fill_wire::CAPABILITY.as_bytes();

/// What `olo-screen` carries since commit `5fcf3ed2f` (2026-12-08) when it reads per-agent
/// screen state from `OLO_SCREENS_STATE` (`olo_xdg::screens_state_dir`): looked for before
/// putting it on an agent's PATH or listing/driving an agent's screens, since an older build
/// ignores the variable and reads and writes the account's `~/.local/state/olo/screens`.
const ISOLATES_AGENT_SCREENS: &[u8] = b"OLO_SCREENS_STATE";

/// What the host's installed `olo-screen` binary supports, read in one pass over the file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ToolCaps {
    guarded_fill: bool,
    isolates_agent_screens: bool,
}

/// Inspect `program` (`desktop/bin/olo-screen`) once for the markers we depend on.
fn inspect_program(program: &Path) -> Option<ToolCaps> {
    let bytes = std::fs::read(program).ok()?;
    let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
    Some(ToolCaps { guarded_fill: has(GUARDED_FILL), isolates_agent_screens: has(ISOLATES_AGENT_SCREENS) })
}

/// Installed `(tag, version)` metadata under `prefix/share/olo` (`release.json` + `version`).
pub fn installed_tag_and_version(prefix: &Path) -> (Option<String>, Option<String>) {
    let release = installed_release(prefix);
    (release.tag, release.version)
}

/// Keep any usable version for the downgrade check, even when the two
/// files disagree. Only an intact record can confirm a new installation.
#[derive(Default)]
pub(crate) struct InstalledRelease {
    pub tag: Option<String>,
    pub version: Option<String>,
    pub repo: Option<String>,
    pub problem: Option<&'static str>,
}

fn metadata_file(path: &Path, limit: u64) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::{ErrorKind, Read};
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        opened => opened?,
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > limit {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(Some(bytes))
}

fn installed_release(prefix: &Path) -> InstalledRelease {
    let mut release = InstalledRelease::default();
    if !prefix.join("bin/olo-screen").is_file() {
        return release;
    }
    let share = prefix.join("share/olo");
    let clean = |s: &str| (!s.trim().is_empty() && !s.trim().contains(char::is_control)).then(|| s.trim().to_owned());
    match metadata_file(&share.join("version"), 1024) {
        Ok(None) => {}
        other => {
            release.version = other.ok().flatten().and_then(|bytes| clean(std::str::from_utf8(&bytes).ok()?));
            if release.version.is_none() {
                release.problem = Some("cannot read the Agent Screens version");
            }
        }
    }
    let invalid = "cannot read the Agent Screens release.json";
    let record = match metadata_file(&share.join("release.json"), 64 * 1024) {
        Ok(None) => return release,
        other => other.ok().flatten().and_then(|bytes| serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&bytes).ok()),
    };
    let Some(record) = record else {
        release.problem = Some(invalid);
        return release;
    };
    let mut field = |key: &str| {
        let value = record.get(key)?;
        if value.is_null() {
            return None;
        }
        let text = value.as_str().and_then(clean);
        if text.is_none() {
            release.problem = Some(invalid);
        }
        text
    };
    release.tag = field("tag");
    release.repo = field("repo");
    if let Some(version) = field("version") {
        if release.version.as_ref().is_some_and(|v| *v != version) {
            release.problem = Some("the Agent Screens versions disagree in version and release.json");
        } else {
            release.version = Some(version);
        }
    }
    release
}

/// Human-readable installed release name under `prefix` (`v2026.12.07`, never a raw commit hash).
pub fn installed_release_name(prefix: &Path) -> Option<String> {
    let (tag, version) = installed_tag_and_version(prefix);
    olo_armada_proto::release::format_release_name(tag.as_deref(), version.as_deref())
}

/// One running agent's execution context as [`ScreenManager`] sees it: its run supervisor,
/// runtime folder, per-agent screens state folder, environment overrides, and handle.
pub struct AgentRunScreens<'a> {
    pub supervisor: &'a Supervisor,
    pub run: &'a Path,
    pub screens_state: &'a Path,
    pub screens_env: &'a [(String, String)],
    pub handle: &'a str,
}

/// How long a per-agent `list_for` cache entry stays valid when directory stamps are unchanged.
const LISTED_FOR_AGENT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq)]
struct DirStamp {
    entries: Vec<(std::ffi::OsString, u64)>,
}

fn dir_stamp(dir: &Path) -> DirStamp {
    let mtime = |p: &Path| std::fs::metadata(p).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos() as u64);
    let mut entries = vec![(std::ffi::OsString::new(), mtime(dir))];
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name();
            let path = e.path();
            let mut ts = mtime(&path);
            if path.is_dir() {
                ts = ts.max(mtime(&path.join("screen.json")));
            }
            entries.push((name, ts));
        }
    }
    entries.sort();
    DirStamp { entries }
}

type AgentScreenCacheEntry = (Instant, DirStamp, DirStamp, Vec<RemoteScreenInfo>);

#[derive(Default)]
struct ListedFor {
    generation: u64,
    entries: std::collections::HashMap<(PathBuf, PathBuf), AgentScreenCacheEntry>,
}

pub struct ScreenManager {
    db: Arc<Db>,
    /// Where Olo is on this host, for its screens.
    prefix: PathBuf,
    /// The runtime folder the host's screens are kept in ([`runtime_dir`]).
    runtime: PathBuf,
    listed: Mutex<ListedScreens>,
    /// Per-run `list_for` cache keyed by `(run_dir, screens_state_dir)`, validated by
    /// lightweight directory mtime stamps and cleared on mutations or inotify events.
    listed_for: Mutex<ListedFor>,
    /// What the installed `olo-screen` supports, cached by `(len, modified)`.
    tool_caps: Mutex<Option<((u64, std::time::SystemTime), ToolCaps)>>,
}

#[derive(Default)]
struct ListedScreens {
    generation: u64,
    /// Older replies cannot change the saved screens or fill the cache after this point.
    watermark: u64,
    verified: Option<(u64, Instant, Vec<RemoteScreenInfo>)>,
}

/// How many times one request asks for the list, where a change overtakes each answer.
const LIST_ATTEMPTS: usize = 3;

/// Why one asking gave no current list ([`ScreenManager::list_once`]).
enum Unlisted {
    /// `olo-screen` gave no list that can be read.
    Unavailable,
    /// It gave one, but a change came while it was asked, and no later list is verified yet.
    Overtaken,
}

impl ListedScreens {
    fn invalidate(&mut self) {
        self.generation += 1;
        self.watermark = self.generation;
    }
}

/// The runtime folder of the account the daemon runs as, for the account's screens: the
/// one it was given (`XDG_RUNTIME_DIR`: a service of the account's own has it), else, as
/// `olo-screen` itself falls back, the account's `/run/user/UID` where that is there and its
/// own, else a private one on disk. A daemon run as a system service is given none, and
/// what it starts would each have to guess: the daemon says it once, to `olo-screen`, so
/// that a screen it starts for the account is the one the account's own `olo-screen` (over
/// a person's ssh) lists and follows. (Its agents' sockets are elsewhere: [`agents_root`].)
///
/// With neither (a daemon no login ever started), `/var/tmp/olo-runtime-UID` as before, where
/// it is this account's alone; else, where another account made it first, its state folder's
/// `runtime` (`state_dir`).
pub fn runtime_dir(state_dir: &Path) -> PathBuf {
    use std::os::unix::fs::DirBuilderExt as _;
    if let Some(given) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(given);
    }
    // SAFETY: `geteuid()` has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let logins = PathBuf::from(format!("/run/user/{uid}"));
    if own_private_dir(&logins, uid) {
        return logins;
    }
    let own = PathBuf::from(format!("/var/tmp/olo-runtime-{uid}"));
    if std::fs::symlink_metadata(&own).is_err() {
        let _ = std::fs::DirBuilder::new().mode(0o700).create(&own);
    }
    if own_private_dir(&own, uid) {
        return own;
    }
    let state = state_dir.join("runtime");
    let _ = crate::endpoints::make_private_dir(&state);
    state
}

/// The variable a daemon's next build is given its agents' root in ([`agents_root`]).
pub const AGENTS_ROOT_ENV: &str = "OLO_ARMADA_AGENTS_ROOT";

/// Where logind keeps each login's runtime folder (`/run/user/UID`): removed with the
/// account's last login where it doesn't linger.
pub const LOGINS: &str = "/run/user";

/// Where new runs' sockets and runtime folders are made (`…/e/RUN`, `…/r/RUN`): a folder
/// that lasts as long as the daemon and that no other account can make first. Where the
/// build before made them (`handed`, which only its hand-over plan vouches for), for a
/// daemon's next build; else in the runtime folder the daemon was given; else in its state
/// folder. Never in a login's runtime folder or within one, the account lingering or not:
/// anything the account runs can turn its lingering off, with no password (the app's own
/// unit tests did, 2026-12-08), and the folder goes with its last login, every agent's
/// sockets with it (16:38 that day). The daemon doesn't depend on it. (Runs a build before
/// made in a login's folder stay there till they end: [`crate::endpoints::Endpoints`].)
///
/// (One in `/var/tmp` by a name known before, which another account could make first, was
/// refused, and no agent started. Whether the folder chosen is this daemon's own, and its
/// sockets' paths short enough: [`crate::endpoints::Endpoints::new`].)
pub fn agents_root(state_dir: &Path, handed: Option<&Path>) -> PathBuf {
    let given = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()).map(PathBuf::from);
    agents_root_in(state_dir, handed, given, Path::new(LOGINS))
}

/// [`agents_root`], the runtime folder given `given` and logins' folders in `logins`.
pub(crate) fn agents_root_in(state_dir: &Path, handed: Option<&Path>, given: Option<PathBuf>, logins: &Path) -> PathBuf {
    let fit = |p: &Path| !within_logins(p, logins) && crate::endpoints::private_dir(p);
    if let Some(handed) = handed.filter(|h| fit(h)) {
        return handed.to_path_buf();
    }
    match given {
        Some(given) if fit(&given) => given.join("olo-armada"),
        _ => state_dir.join("run"),
    }
}

/// Whether `path` is a login's runtime folder or within one (in `logins`, [`LOGINS`]):
/// what goes with that login. (Its links followed: a folder elsewhere that leads into one
/// goes with it as much.)
pub fn within_logins(path: &Path, logins: &Path) -> bool {
    path.starts_with(logins) || std::fs::canonicalize(path).is_ok_and(|p| p.starts_with(logins))
}

/// Whether this account lingers (logind keeps its `/run/user/UID` with nobody signed in):
/// none where nothing says (no logind's folder for it at all).
pub fn account_lingers() -> Option<bool> {
    // SAFETY: `geteuid()` has no preconditions.
    let uid = unsafe { libc::geteuid() };
    Path::new("/var/lib/systemd").exists().then(|| lingers(uid))
}

/// Whether `dir` is a folder of account `uid`'s that only it can enter (not a link).
fn own_private_dir(dir: &Path, uid: libc::uid_t) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_dir() && m.uid() == uid && (m.mode() & 0o077) == 0)
}

/// Whether account `uid` lingers: logind keeps its `/run/user/UID` with nobody signed in.
fn lingers(uid: libc::uid_t) -> bool {
    // (Its own copy of the record: `accounts` says why never `getpwuid`'s.)
    let name = crate::accounts::record(uid).map(|record| record.name);
    name.is_some_and(|name| !name.is_empty() && !name.contains('/') && Path::new("/var/lib/systemd/linger").join(name).exists())
}

/// An incomplete or malformed answer cannot establish that any screen has stopped.
fn parse_screen_list(bytes: &[u8]) -> Option<Vec<serde_json::Value>> {
    let rows: Vec<serde_json::Value> = serde_json::from_slice(bytes).ok()?;
    let mut names = HashSet::new();
    // The same name rules as screen-pane's valid_name.
    for row in &rows {
        let name = row["name"].as_str()?;
        if name.is_empty()
            || name.len() > 40
            || !name.as_bytes()[0].is_ascii_alphanumeric()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || !names.insert(name)
            || !matches!(row["state"].as_str(), Some("running" | "stopped" | "archived"))
        {
            return None;
        }
    }
    Some(rows)
}

/// A screen as `olo-screen list` tells of it (none: one archived, or not one).
fn listed_screen(s: &serde_json::Value) -> Option<RemoteScreenInfo> {
    let name = s["name"].as_str()?.to_owned();
    if s["state"].as_str() == Some("archived") {
        return None;
    }
    Some(RemoteScreenInfo {
        screen_id: name.clone(),
        name: s["title"].as_str().filter(|t| !t.is_empty()).map(str::to_owned).unwrap_or(name),
        width: s["width"].as_u64().unwrap_or(0) as u32,
        height: s["height"].as_u64().unwrap_or(0) as u32,
        scale_pct: (s["scale"].as_f64().unwrap_or(1.0) * 100.0).round() as u32,
        running: s["state"].as_str() == Some("running"),
        assigned_agent: None,
        active_app: None,
        pid: s["pid"].as_u64().map(|pid| pid as u32),
        created_at: s["started"].as_i64().map_or(0, |secs| secs.saturating_mul(1000)),
        runtime: None,
        screens_state: None,
        tree_id: None,
    })
}

/// A name the host's screens take, of what was asked for: letters, digits, '-' and '_'.
pub fn screen_name(asked: &str) -> String {
    let name: String = asked.trim().chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c.to_ascii_lowercase() } else { '-' }).collect();
    name.trim_matches('-').to_owned()
}

/// Whether a screen named `name` can be opened in a run's runtime folder `run`: each of its
/// sockets' paths within what a socket may have ([`crate::endpoints::SOCKET_PATH_MAX`]), its
/// session's (`RUN/olo-session-wayland-256.sock`) and its own bus's
/// (`RUN/olo-screens/NAME.bus`); else why not, in words that say what to set. Its agent's
/// own sockets are shorter, and it runs on: an agent is refused only where its own don't fit
/// ([`crate::endpoints::longest_socket_path`]).
pub fn sockets_fit(run: &Path, name: &str) -> Result<(), String> {
    use crate::endpoints::{LONGEST_RUN_SOCKET, SCREENS_DIR, SOCKET_PATH_MAX};
    let session = run.join(LONGEST_RUN_SOCKET);
    let bus = run.join(SCREENS_DIR).join(format!("{name}.bus"));
    let longest = if bus.as_os_str().len() > session.as_os_str().len() { bus } else { session };
    let n = longest.as_os_str().len();
    if n <= SOCKET_PATH_MAX {
        return Ok(());
    }
    Err(format!(
        "the screen `{name}` can't be opened: the longest of its sockets would be {} ({n} bytes), and a socket's path has at most {SOCKET_PATH_MAX}. Its agent runs on. Give the screen a shorter name, or give the daemon a shorter state folder (OLO_ARMADA_STATE_DIR) or a runtime folder of its own that is no login's (XDG_RUNTIME_DIR, such as a service's RuntimeDirectory) and start the agent again",
        longest.display()
    ))
}

/// A program to run and its environment, as a run's supervisor is asked to run it.
pub type RunInRun = (Vec<String>, Vec<(String, String)>);

/// Where Olo's desktop programs for hosts are, for the account of home `home`:
/// `OLO_HOST_DESKTOP` (another place, as Olo's helper for hosts reads it), else
/// `~/.local/share/olo/desktop`.
pub(crate) fn desktop_prefix(home: &Path) -> PathBuf {
    std::env::var_os("OLO_HOST_DESKTOP").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| default_desktop_prefix(home))
}

pub(crate) fn default_desktop_prefix(home: &Path) -> PathBuf {
    home.join(".local/share/olo/desktop")
}

/// Whether Agent Screens are set up on this host for the account of home `home` and new
/// enough to keep each agent's screens in its own folder ([`ScreenManager::bin_dir`]'s test,
/// with no manager).
pub fn set_up(home: &Path) -> bool {
    let program = desktop_prefix(home).join("bin/olo-screen");
    program.is_file() && inspect_program(&program).is_some_and(|caps| caps.isolates_agent_screens)
}

impl ScreenManager {
    /// Screens in `runtime` using the desktop installed under the given home.
    pub fn new(db: Arc<Db>, home_dir: &Path, runtime: PathBuf) -> Self {
        Self::with_prefix(db, default_desktop_prefix(home_dir), runtime)
    }

    pub(crate) fn with_prefix(db: Arc<Db>, prefix: PathBuf, runtime: PathBuf) -> Self {
        Self { db, prefix, runtime, listed: Mutex::new(ListedScreens::default()), listed_for: Mutex::new(ListedFor::default()), tool_caps: Mutex::new(None) }
    }

    fn program(&self) -> PathBuf {
        self.prefix.join("bin/olo-screen")
    }

    /// Prefix where Olo's Agent Screens bundle lives (`~/.local/share/olo/desktop` or `OLO_HOST_DESKTOP`).
    pub fn prefix(&self) -> &Path {
        &self.prefix
    }

    /// Whether `bin/olo-screen` exists under [`Self::prefix`].
    pub fn installed(&self) -> bool {
        self.program().is_file()
    }

    /// A missing tool is different from one that exists but cannot be inspected.
    pub(crate) fn tool_absent(&self) -> bool {
        std::fs::symlink_metadata(self.program()).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    }

    pub(crate) fn installed_meta(&self) -> InstalledRelease {
        installed_release(&self.prefix)
    }

    /// Drop cached listings and capability probes (for example after an Agent Screens update).
    pub fn invalidate_caches(&self) {
        self.invalidate_listings();
        *self.tool_caps.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Drop cached screen listings (without re-reading the `olo-screen` binary for caps).
    pub fn invalidate_listings(&self) {
        self.listed.lock().unwrap_or_else(|e| e.into_inner()).invalidate();
        let mut listed_for = self.listed_for.lock().unwrap_or_else(|e| e.into_inner());
        listed_for.generation += 1;
        listed_for.entries.clear();
    }

    /// Plain-words refusal when an installed `olo-screen` predates per-agent screen
    /// isolation, or `None` when it is absent or current.
    pub fn stale_installed(&self) -> Option<String> {
        (self.program().is_file() && !self.isolates_agent_screens()).then(|| self.stale_agent_screens_refusal())
    }

    /// Check that Agent Screens are installed and new enough to keep each agent's screens
    /// in its own folder, returning the plain-words refusal otherwise.
    pub fn require_agent_screens(&self) -> Result<(), String> {
        if !self.program().is_file() {
            return Err("Agent Screens aren’t set up on this host yet: open Olo Agent Armada’s Agent Screens tab and choose Set Up Agent Screens.".into());
        }
        if !self.isolates_agent_screens() {
            return Err(self.stale_agent_screens_refusal());
        }
        Ok(())
    }

    /// Plain-words refusal when the installed Olo on this host predates per-agent screen
    /// isolation and would read and write the account's folder instead.
    pub fn stale_agent_screens_refusal(&self) -> String {
        match installed_release_name(&self.prefix) {
            Some(ver) => format!("Olo on this host ({ver}) keeps every agent's screens in the account's folder: press Update in Olo Agent Armada (or Agent Screens \u{25b8} Update)"),
            None => "Olo on this host keeps every agent's screens in the account's folder: press Update in Olo Agent Armada (or Agent Screens \u{25b8} Update)".into(),
        }
    }

    /// Olo's programs on this host, for an agent's PATH (`olo-screen`, and what it runs
    /// on a screen: `olo-chrome`); none until Agent Screens are set up here with a build
    /// that keeps each agent's screens in its own folder.
    pub fn bin_dir(&self) -> Option<PathBuf> {
        (self.program().is_file() && self.isolates_agent_screens()).then(|| self.prefix.join("bin"))
    }

    /// The runtime folder the host's screens are kept in, for what the daemon runs (an
    /// agent's `XDG_RUNTIME_DIR`).
    pub fn runtime(&self) -> &Path {
        &self.runtime
    }

    /// The host's `olo-screen`, to be run with `args`: Olo's own programs first on its
    /// path, as Olo's helper runs it.
    fn tool(&self, args: &[&str]) -> Result<Command, String> {
        let program = self.program();
        if !program.is_file() {
            return Err("Agent Screens aren’t set up on this host yet: open Olo Agent Armada’s Agent Screens tab and choose Set Up Agent Screens.".into());
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(std::iter::once(self.prefix.join("bin")).chain(std::env::split_paths(&path))).unwrap_or(path);
        // (Nothing of the daemon's goes with it, a screen it starts living on: `fds::command`.)
        let mut tool = olo_armada_proto::fds::command(program);
        tool.args(args).env("PATH", path).env("XDG_RUNTIME_DIR", &self.runtime).env_remove("OLO_SCREENS_STATE").env_remove("OLO_SCREENS_STATE_FOR").stdin(Stdio::null());
        Ok(tool)
    }

    /// Run it, and what it answered: its output, or its own words of why not.
    fn run(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        let out = self.tool(args)?.output().map_err(|e| format!("olo-screen: {e}"))?;
        self.listed.lock().unwrap_or_else(|e| e.into_inner()).invalidate();
        if out.status.success() {
            return Ok(out.stdout);
        }
        let said = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        Err(if said.is_empty() { format!("olo-screen {} failed", args.first().copied().unwrap_or("")) } else { said })
    }

    /// The host's screens, running and stopped, each with whose it is.
    pub fn list(&self) -> Vec<RemoteScreenInfo> {
        self.list_checked(false).unwrap_or_else(|| self.listed.lock().unwrap_or_else(|e| e.into_inner()).verified.as_ref().map(|(_, _, screens)| screens.clone()).unwrap_or_default())
    }

    /// None if there is no current verified list of the account's screens. An answer that a
    /// change overtook may be from before it, so the list is asked for again. (It was taken
    /// for no answer: a run that ended while the list was asked for made the account's
    /// screens unavailable, though `olo-screen` had listed them.)
    pub(crate) fn list_checked(&self, fresh: bool) -> Option<Vec<RemoteScreenInfo>> {
        for _ in 0..LIST_ATTEMPTS {
            match self.list_once(fresh) {
                Ok(screens) => return Some(screens),
                Err(Unlisted::Unavailable) => return None,
                Err(Unlisted::Overtaken) => {}
            }
        }
        None
    }

    /// [`Self::list_checked`], `olo-screen` asked once at most.
    fn list_once(&self, fresh: bool) -> Result<Vec<RemoteScreenInfo>, Unlisted> {
        let generation = {
            let mut listed = self.listed.lock().unwrap_or_else(|e| e.into_inner());
            if !fresh
                && let Some((generation, at, screens)) = &listed.verified
                && *generation == listed.watermark
                && at.elapsed() < LISTED_FOR
            {
                return Ok(screens.clone());
            }
            listed.generation += 1;
            listed.generation
        };
        let asked = Instant::now();
        let owned = self.db.list_screens().unwrap_or_default();
        let answered = match self.tool(&["list"]).and_then(|mut tool| tool.output().map_err(|e| e.to_string())) {
            Ok(out) if out.status.success() => parse_screen_list(&out.stdout),
            _ => None,
        };
        let mut listed = self.listed.lock().unwrap_or_else(|e| e.into_inner());
        if generation < listed.watermark {
            return match &listed.verified {
                Some((verified, _, screens)) if *verified == listed.watermark => Ok(screens.clone()),
                _ if answered.is_some() => Err(Unlisted::Overtaken),
                _ => Err(Unlisted::Unavailable),
            };
        }
        listed.watermark = generation;
        let said = answered.ok_or(Unlisted::Unavailable)?;
        let mut screens: Vec<RemoteScreenInfo> = said
            .iter()
            .filter_map(|s| {
                let mut info = listed_screen(s)?;
                let kept = owned.iter().find(|o| o.screen_id == info.screen_id);
                info.assigned_agent = kept.and_then(|o| o.assigned_agent.clone());
                if let Some(kept) = kept {
                    info.created_at = kept.created_at;
                }
                Some(info)
            })
            .collect();
        screens.sort_by(|a, b| (!a.running, a.screen_id.as_str()).cmp(&(!b.running, b.screen_id.as_str())));
        // Only an accepted, successful list may forget deleted screens.
        for gone in owned.iter().filter(|o| !said.iter().any(|s| s["name"].as_str() == Some(o.screen_id.as_str()))) {
            let _ = self.db.remove_screen(&gone.screen_id);
        }
        listed.verified = Some((generation, asked, screens.clone()));
        Ok(screens)
    }

    /// `olo-screen` with `args`, run in an agent's run by its supervisor, its screens
    /// kept in the agent's runtime folder and state environment (`ctx`); given `stdin`
    /// on its input.
    fn run_for(&self, ctx: &AgentRunScreens<'_>, args: &[&str], stdin: Option<&str>) -> Result<String, String> {
        let said = self.call_for(ctx, args, stdin)?;
        if said.code == 0 {
            return Ok(said.stdout);
        }
        let why = said.stderr.trim().to_owned();
        Err(if why.is_empty() { format!("olo-screen {} failed", args.first().copied().unwrap_or("")) } else { why })
    }

    fn call_for(&self, ctx: &AgentRunScreens<'_>, args: &[&str], stdin: Option<&str>) -> Result<SuperviseAnswer, String> {
        self.require_agent_screens()?;
        let program = self.program();
        let mut argv = vec![program.to_string_lossy().into_owned()];
        argv.extend(args.iter().map(|a| (*a).to_owned()));
        let path = format!("{}:/usr/local/bin:/usr/bin:/bin", self.prefix.join("bin").display());
        let mut env = vec![("XDG_RUNTIME_DIR".to_owned(), ctx.run.to_string_lossy().into_owned()), ("PATH".to_owned(), path)];
        env.extend(ctx.screens_env.iter().cloned());
        ctx.supervisor.run(&argv, &env, stdin, Duration::from_secs(60))
    }

    /// What runs Olo's helper for hosts (`olo-rex-link-ID-ARCH`, as the app put it under
    /// the account) in an agent's run (`ctx`): `screen ARGS`, as the agent's own are there.
    pub fn helper_for(&self, ctx: &AgentRunScreens<'_>, home: &Path, helper: &str, args: &[String]) -> Result<RunInRun, String> {
        if helper.is_empty() || helper.contains("..") || !helper.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)) {
            return Err("that isn't Olo's helper".into());
        }
        if args.is_empty() || args.len() > 64 || args.iter().any(|a| a.contains('\0') || a.len() > 4096) {
            return Err("nothing to ask the helper".into());
        }
        let program = home.join(".local/share/olo/rex-link").join(format!("olo-rex-link-{helper}-{}", std::env::consts::ARCH));
        if !program.is_file() {
            return Err("Olo’s helper isn’t on the host: open the Agent Screens tab again.".into());
        }
        let mut argv = vec![program.to_string_lossy().into_owned(), "screen".to_owned()];
        argv.extend(args.iter().cloned());
        let path = format!("{}:/usr/local/bin:/usr/bin:/bin", self.prefix.join("bin").display());
        let mut env = vec![("XDG_RUNTIME_DIR".to_owned(), ctx.run.to_string_lossy().into_owned()), ("PATH".to_owned(), path)];
        env.extend(ctx.screens_env.iter().cloned());
        Ok((argv, env))
    }

    /// The screens of the agent described by `ctx`, each named `NAME@RUN` (its name, and
    /// the run's folder). Returns empty when the installed `olo-screen` predates per-agent
    /// screen isolation, so the account's screens are never listed as any agent's.
    pub fn list_for(&self, ctx: &AgentRunScreens<'_>) -> Vec<RemoteScreenInfo> {
        if !self.tool_caps().is_some_and(|caps| caps.isolates_agent_screens) {
            return Vec::new();
        }
        let key = (ctx.run.to_path_buf(), ctx.screens_state.to_path_buf());
        let rt_stamp = dir_stamp(&ctx.run.join("olo-screens"));
        let st_stamp = dir_stamp(ctx.screens_state);
        let asked = Instant::now();
        let generation = {
            let cache = self.listed_for.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, prev_rt, prev_st, cached)) = cache.entries.get(&key)
                && at.elapsed() < LISTED_FOR_AGENT
                && *prev_rt == rt_stamp
                && *prev_st == st_stamp
            {
                return cached.clone();
            }
            cache.generation
        };
        let Some(rows) = self.list_for_checked(ctx) else { return Vec::new() };
        let mut cache = self.listed_for.lock().unwrap_or_else(|e| e.into_inner());
        if generation == cache.generation && cache.entries.get(&key).is_none_or(|(at, ..)| *at <= asked) {
            if cache.entries.len() > 256 {
                cache.entries.retain(|_, (at, ..)| at.elapsed() < LISTED_FOR_AGENT);
            }
            cache.entries.insert(key, (asked, rt_stamp, st_stamp, rows.clone()));
        }
        rows
    }

    /// Fresh run evidence for inventory and agent summary publication.
    pub(crate) fn list_for_checked(&self, ctx: &AgentRunScreens<'_>) -> Option<Vec<RemoteScreenInfo>> {
        if !self.tool_caps()?.isolates_agent_screens {
            return Some(Vec::new());
        }
        let run_name = ctx.run.file_name()?.to_string_lossy();
        let out = self.run_for(ctx, &["list"], None).ok()?;
        let said = parse_screen_list(out.as_bytes())?;
        Some(
            said.iter()
                .filter_map(|s| {
                    let mut info = listed_screen(s)?;
                    info.screen_id = format!("{}@{run_name}", info.screen_id);
                    info.assigned_agent = Some(ctx.handle.to_owned());
                    info.runtime = Some(ctx.run.to_string_lossy().into_owned());
                    info.screens_state = Some(ctx.screens_state.to_string_lossy().into_owned());
                    Some(info)
                })
                .collect(),
        )
    }

    /// A screen started for an agent, in its run (`ctx`), and a program run on it if one
    /// was asked for. Its name as the agent knows it.
    pub fn create_for(&self, ctx: &AgentRunScreens<'_>, name: &str, width: u32, height: u32, initial_command: Option<Vec<String>>) -> Result<String, String> {
        let name = screen_name(name);
        if name.is_empty() {
            return Err("a screen needs a name (letters, digits, - and _)".into());
        }
        let size = format!("{}x{}", width.clamp(640, 3840), height.clamp(400, 2160));
        self.run_for(ctx, &["start", &name, "--size", &size], None)?;
        if let Some(command) = initial_command.filter(|c| !c.is_empty()) {
            let mut args = vec!["run", name.as_str()];
            args.extend(command.iter().map(String::as_str));
            self.run_for(ctx, &args, None)?;
        }
        self.invalidate_listings();
        Ok(name)
    }

    pub fn stop_for(&self, ctx: &AgentRunScreens<'_>, name: &str) -> Result<(), String> {
        let res = self.run_for(ctx, &["stop", name], None).map(|_| ());
        self.invalidate_listings();
        res
    }

    pub fn get(&self, screen_id: &str) -> Option<RemoteScreenInfo> {
        self.list_checked(false)?.into_iter().find(|s| s.screen_id == screen_id)
    }

    /// A screen of the account's started (or one that was stopped, started again), and a
    /// program run on it if one was asked for. (An agent's starts in its run:
    /// [`Self::create_for`].)
    pub fn create(&self, name: String, width: u32, height: u32, initial_command: Option<Vec<String>>) -> Result<RemoteScreenInfo, String> {
        let name = screen_name(&name);
        if name.is_empty() {
            return Err("a screen needs a name (letters, digits, - and _)".into());
        }
        let size = format!("{}x{}", width.clamp(640, 3840), height.clamp(400, 2160));
        self.run(&["start", &name, "--size", &size])?;
        if let Some(command) = initial_command.filter(|c| !c.is_empty()) {
            let mut args = vec!["run", name.as_str()];
            args.extend(command.iter().map(String::as_str));
            self.run(&args)?;
        }
        let mut info = self.get(&name).ok_or_else(|| format!("the screen `{name}` was started and isn’t listed"))?;
        info.assigned_agent = None;
        info.created_at = now_ms();
        let mut listed = self.listed.lock().unwrap_or_else(|e| e.into_inner());
        listed.invalidate();
        let _ = self.db.upsert_screen(&info);
        Ok(info)
    }

    pub fn stop(&self, screen_id: &str) -> Result<RemoteScreenInfo, String> {
        let before = self.get(screen_id).ok_or_else(|| format!("screen `{screen_id}` not found"))?;
        self.run(&["stop", screen_id])?;
        Ok(self.get(screen_id).unwrap_or(RemoteScreenInfo { running: false, pid: None, ..before }))
    }

    pub fn assign(&self, screen_id: &str, agent_handle: Option<String>) -> Result<RemoteScreenInfo, String> {
        let mut info = self.get(screen_id).ok_or_else(|| format!("screen `{screen_id}` not found"))?;
        info.assigned_agent = agent_handle;
        if info.created_at == 0 {
            info.created_at = now_ms();
        }
        let mut listed = self.listed.lock().unwrap_or_else(|e| e.into_inner());
        listed.invalidate();
        let _ = self.db.upsert_screen(&info);
        Ok(info)
    }

    /// Capabilities of the host's installed `olo-screen`, cached by `(len, modified)`.
    fn tool_caps(&self) -> Option<ToolCaps> {
        let program = self.program();
        let meta = std::fs::metadata(&program).ok()?;
        let key = (meta.len(), meta.modified().ok()?);
        let mut known = self.tool_caps.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((of, caps)) = &*known
            && *of == key
        {
            return Some(*caps);
        }
        let caps = inspect_program(&program)?;
        *known = Some((key, caps));
        Some(caps)
    }

    /// Whether the host's `olo-screen` honours `OLO_SCREENS_STATE` to keep each agent's
    /// screens in its own folder.
    pub fn isolates_agent_screens(&self) -> bool {
        self.tool_caps().is_some_and(|caps| caps.isolates_agent_screens)
    }

    pub(crate) fn fill_target(&self, ctx: Option<&AgentRunScreens<'_>>, name: &str, find: Option<&Find>, actor: Option<&str>) -> Result<Target, Report> {
        let probe = serde_json::json!({ "find": find, "actor": actor }).to_string();
        self.call_guarded_fill(ctx, &["fill-target", name, &probe], None)
    }

    pub(crate) fn fill_ready(&self, ctx: Option<&AgentRunScreens<'_>>, name: &str, guard: &str, actor: &str) -> Result<(), Report> {
        let pin = serde_json::json!({ "guard": guard, "actor": actor }).to_string();
        self.call_guarded_fill::<Report>(ctx, &["fill-ready", name, &pin], None).map(|_| ())
    }

    pub(crate) fn fill_end(&self, ctx: Option<&AgentRunScreens<'_>>, name: &str, guard: &str) {
        let _ = self.call_guarded_fill::<Report>(ctx, &["fill-end", name, guard], None);
    }

    pub(crate) fn fill_guarded(&self, ctx: Option<&AgentRunScreens<'_>>, name: &str, guard: &str, actor: &str, secret: &str) -> Report {
        if secret.is_empty() || secret.len() > MAX_INPUT_BYTES || secret.chars().any(char::is_control) {
            self.fill_end(ctx, name, guard);
            return Report::refused(Refusal::InvalidInput);
        }
        let pin = serde_json::json!({ "guard": guard, "actor": actor }).to_string();
        let mut report = match self.call_guarded_fill(ctx, &["fill-guarded", name, &pin], Some(secret)) {
            Ok(report) => report,
            Err(report) => {
                self.fill_end(ctx, name, guard);
                report
            }
        };
        // Only the probe may return a field name. After the helper has
        // read a secret, relay only the reason and the count.
        report.focused_name = None;
        report
    }

    /// Only known exit codes and typed replies cross the daemon boundary.
    /// Never relay stderr from a process that has handled a secret.
    fn call_guarded_fill<T: serde::de::DeserializeOwned>(&self, ctx: Option<&AgentRunScreens<'_>>, args: &[&str], secret: Option<&str>) -> Result<T, Report> {
        let unsupported = || Report::refused(Refusal::Unsupported);
        if !self.tool_caps().is_some_and(|caps| caps.guarded_fill) || ctx.is_some() && self.require_agent_screens().is_err() {
            return Err(unsupported());
        }
        let lost = || if secret.is_some() { Report::refused(Refusal::DeliveryUnknown) } else { unsupported() };
        let (code, stdout) = if let Some(ctx) = ctx {
            let said = self.call_for(ctx, args, secret).map_err(|_| lost())?;
            (said.code, said.stdout.into_bytes())
        } else {
            let mut cmd = self.tool(args).map_err(|_| unsupported())?;
            if secret.is_some() {
                cmd.stdin(Stdio::piped());
            }
            let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|_| unsupported())?;
            if let (Some(secret), Some(mut input)) = (secret, child.stdin.take()) {
                let _ = input.write_all(secret.as_bytes());
            }
            let said = child.wait_with_output().map_err(|_| lost())?;
            (said.status.code().unwrap_or(-1), said.stdout)
        };
        match code {
            0 => serde_json::from_slice(&stdout).map_err(|_| lost()),
            REFUSED_EXIT => Err(serde_json::from_slice::<Report>(&stdout).ok().filter(|r| r.reason.is_some()).unwrap_or_else(lost)),
            _ => Err(lost()),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn issue209_session_start_accepts_non_utf8_process_name() {
        let mut stat = b"123 (name)\xff left) S".to_vec();
        for _ in 0..18 {
            stat.extend_from_slice(b" 0");
        }
        stat.extend_from_slice(b" 123456 789");
        assert_eq!(session_start_from_stat(&stat), Some(123456));
    }

    #[test]
    fn issue209_prefix_child_accepts_relative_tmpdir() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("scratch")).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "screens::tests::issue209_test_engine_ignores_inherited_screen_prefix", "--nocapture"])
            .current_dir(root.path())
            .env("TMPDIR", "scratch")
            .env_remove("OLO_TEST_SCREEN_PREFIX_CHILD")
            .env_remove("OLO_TEST_SCREEN_PREFIX_ROOT")
            .env_remove("OLO_HOST_DESKTOP")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(child.status.success() && stdout.contains("1 passed;"), "the prefix test failed under relative TMPDIR:\n{stdout}\n{}", String::from_utf8_lossy(&child.stderr));
    }

    #[test]
    fn issue209_test_engine_ignores_inherited_screen_prefix() {
        const MARKER: &str = "OLO_TEST_SCREEN_PREFIX_CHILD";
        const ROOT: &str = "OLO_TEST_SCREEN_PREFIX_ROOT";
        const NAME: &str = "screens::tests::issue209_test_engine_ignores_inherited_screen_prefix";
        const CHECKED: &str = "private screen prefix checked";
        let args = ["--exact", NAME, "--nocapture"];
        if let Some(parent) = std::env::var_os(MARKER) {
            // SAFETY: getppid takes no arguments and only reads our parent PID.
            let parent_pid = unsafe { libc::getppid() };
            assert_eq!(parent.to_str().and_then(|pid| pid.parse::<i32>().ok()), Some(parent_pid));
            assert_eq!(std::env::args_os().skip(1).collect::<Vec<_>>(), args.map(std::ffi::OsString::from));
            let root = PathBuf::from(std::env::var_os(ROOT).unwrap()).canonicalize().unwrap();
            assert_eq!(std::env::current_dir().unwrap().canonicalize().unwrap(), root);
            assert!(root.starts_with(std::env::temp_dir().canonicalize().unwrap()));
            let inherited = root.join("inherited");
            assert_eq!(PathBuf::from(std::env::var_os("OLO_HOST_DESKTOP").unwrap()).canonicalize().unwrap(), inherited);
            assert_eq!(std::fs::read(inherited.join("bin/olo-screen")).unwrap(), b"sentinel");
            let home = root.join("home");
            let engine = ArmadaEngine::open_in(root.join("state"), root.join("daemon.sock"), home.clone(), "dana".into(), root.join("run")).unwrap();
            assert_eq!(engine.screens.prefix(), home.join(".local/share/olo/desktop"), "test engine chose the inherited screen prefix");
            stand_in_olo(&home);
            assert!(engine.screens.list_checked(true).is_some());
            assert_eq!(std::fs::read(inherited.join("bin/olo-screen")).unwrap(), b"sentinel");
            println!("{CHECKED}");
            return;
        }
        let scratch = std::env::temp_dir().canonicalize().unwrap();
        let dir = tempfile::tempdir_in(&scratch).unwrap();
        let root = dir.path().canonicalize().unwrap();
        let inherited = root.join("inherited");
        std::fs::create_dir_all(inherited.join("bin")).unwrap();
        let inherited = inherited.canonicalize().unwrap();
        std::fs::write(inherited.join("bin/olo-screen"), b"sentinel").unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(args)
            .current_dir(&root)
            .env(MARKER, std::process::id().to_string())
            .env(ROOT, &root)
            .env("TMPDIR", &scratch)
            .env("OLO_HOST_DESKTOP", &inherited)
            .output()
            .unwrap();
        assert_eq!(std::fs::read(inherited.join("bin/olo-screen")).unwrap(), b"sentinel");
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && stdout.contains("1 passed;") && stdout.contains(CHECKED),
            "the isolated prefix child did not check its fixture:\n{stdout}\n{}",
            String::from_utf8_lossy(&child.stderr)
        );
    }

    /// Retry `ETXTBSY` when spawning a freshly copied binary alongside other
    /// test threads whose `fork()` can briefly inherit the copy's write fd.
    fn spawn_copied(cmd: &mut Command) -> std::process::Child {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match cmd.spawn() {
                Ok(child) => return child,
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("spawn copied binary: {e}"),
            }
        }
    }

    #[test]
    fn issue209_stopped_compositor_wait_is_an_interrupted_update() {
        let dir = tempfile::tempdir().unwrap();
        let engine = ArmadaEngine::open_in(dir.path().join("state"), dir.path().join("armada.sock"), dir.path().join("home"), "dana".into(), dir.path().join("run")).unwrap();
        let bin = engine.screens.prefix().join("bin");
        assert_eq!(bin, dir.path().join("home/.local/share/olo/desktop/bin"));
        std::fs::create_dir_all(&bin).unwrap();
        let session = bin.join("olo-session");
        let compositor = bin.join("olo-app-server");
        let ready = dir.path().join("ready");
        let heard = dir.path().join("hup");
        std::fs::copy("/bin/sh", &session).unwrap();
        std::fs::copy("/usr/bin/sleep", &compositor).unwrap();
        let mut child = spawn_copied(
            Command::new(&session)
                .args(["-c", "\"$1\" 20 & child=$!; trap 'printf hup > \"$2\"' HUP; trap 'kill \"$child\"; wait \"$child\"; exit 0' TERM; printf ready > \"$3\"; while kill -0 \"$child\" 2>/dev/null; do wait \"$child\" || :; done", "fixture"])
                .arg(&compositor)
                .arg(&heard)
                .arg(&ready)
                .env("XDG_RUNTIME_DIR", engine.screens.runtime())
                .env("OLO_SCREEN", "qa"),
        );
        let pid = child.id();
        let bin = bin.canonicalize().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while (!ready.is_file() || display_server(pid, &bin).is_none()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let screen = RemoteScreenInfo { screen_id: "qa".into(), pid: Some(pid), running: true, ..Default::default() };
        let captured = ScreenSession::capture(&screen, engine.screens.runtime(), &bin);
        let replacement = bin.join("new-compositor");
        std::fs::copy("/usr/bin/sleep", &replacement).unwrap();
        std::fs::rename(replacement, &compositor).unwrap();
        let stop = AtomicBool::new(false);
        let (result, heard_hup) = std::thread::scope(|scope| {
            let stopper = scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !heard.is_file() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let heard_hup = heard.is_file();
                std::thread::sleep(Duration::from_millis(250));
                stop.store(true, Ordering::SeqCst);
                heard_hup
            });
            let result = engine.finish_screens_update("fixture", &Actor::default(), "v2026.12.10", vec![ScreenReload { screen, session: captured }], &stop);
            (result, stopper.join().unwrap())
        });
        // SAFETY: this is the child spawned by the fixture above.
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        let _ = child.wait();
        assert!(heard_hup, "the pinned session never received its reload signal");
        assert_eq!(result, None, "an interrupted reload was credited as completed");
        assert_eq!(engine.finish_screens_update("fixture", &Actor::default(), "v2026.12.10", Vec::new(), &stop), None);
        stop.store(false, Ordering::SeqCst);
        assert_eq!(engine.finish_screens_update("fixture", &Actor::default(), "v2026.12.10", Vec::new(), &stop), Some(0));
    }

    #[test]
    fn issue209_session_name_follows_the_legacy_executable() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let legacy = bin.join("tabula-session");
        let current = bin.join("olo-session");
        let compositor = bin.join("olo-app-server");
        std::fs::copy("/bin/sh", &legacy).unwrap();
        std::fs::copy("/bin/sh", &current).unwrap();
        std::fs::copy("/usr/bin/sleep", &compositor).unwrap();
        let capture = |program: &Path, preferred: &str, inherited: &str| {
            let mut child = spawn_copied(
                Command::new(program)
                    .args(["-c", "\"$1\" 15 & child=$!; trap 'kill \"$child\"; wait \"$child\"; exit 0' TERM; wait \"$child\"", "fixture"])
                    .arg(&compositor)
                    .env("XDG_RUNTIME_DIR", dir.path())
                    .env("TABULA_SCREEN", preferred)
                    .env("OLO_SCREEN", inherited),
            );
            let pid = child.id();
            let deadline = Instant::now() + Duration::from_secs(5);
            let bin = bin.canonicalize().unwrap();
            while display_server(pid, &bin).is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let screen = RemoteScreenInfo { screen_id: "qa".into(), pid: Some(pid), running: true, ..Default::default() };
            let found = ScreenSession::capture(&screen, dir.path(), &bin).is_some();
            // SAFETY: this is the child spawned above, still ours until it is waited for.
            unsafe { libc::kill(pid as i32, libc::SIGTERM) };
            let _ = child.wait();
            found
        };
        assert!(capture(&current, "other", "qa"));
        assert!(capture(&legacy, "qa", "other"), "the pinned legacy session was omitted");
    }

    /// No new run's sockets go in a login's runtime folder, lingering or not: not one the
    /// build before handed over, nor one the daemon was given, nor one reached by a link;
    /// those runs go in the state's own folder. A runtime folder that is no login's (a
    /// service's) is used where it is the account's alone; a folder the last build handed
    /// over there too. (The logins' folder is the test's own, in place of `/run/user`.)
    #[test]
    fn no_new_run_is_put_in_a_logins_folder() {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        let dir = crate::engine::tests::TestDir::make("olo-roots-", "", usize::MAX, None);
        let (logins, service, state) = (dir.join("user"), dir.join("service"), dir.join("state"));
        let login = logins.join("1002");
        for d in [&login.join("olo-armada"), &service.join("olo-armada"), &state] {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d).unwrap();
        }
        let into_login = dir.join("link");
        std::os::unix::fs::symlink(&login, &into_login).unwrap();
        let own = state.join("run");
        let root = |handed: Option<&Path>, given: &Path| agents_root_in(&state, handed, Some(given.to_path_buf()), &logins);

        assert_eq!(root(None, &login), own, "given a login's folder");
        assert_eq!(root(Some(&login.join("olo-armada")), &login), own, "handed one in a login's folder");
        assert_eq!(root(None, &into_login), own, "given a link into a login's folder");
        assert_eq!(root(None, &service), service.join("olo-armada"));
        assert_eq!(root(Some(&service.join("olo-armada")), &login), service.join("olo-armada"));
        // (A service's folder open to others: not the account's alone.)
        std::fs::set_permissions(&service, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(root(None, &service), own);
    }

    /// A stand-in for Olo on a host, under `home`: an `olo-screen` that keeps its screens
    /// as files beside it, answers `list` as the real one does, and writes what it is
    /// told to type, and how it was told, where a test can read it.
    pub(crate) fn stand_in_olo(home: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let bin = home.join(".local/share/olo/desktop/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let kept = home.join("screens-kept");
        std::fs::create_dir_all(&kept).unwrap();
        let script = format!(
            r#"#!/bin/sh
# (olo-screen type NAME --stdin and OLO_SCREENS_STATE: the words the daemon looks for.)
kept="${{OLO_SCREENS_STATE:-{kept}}}"
mkdir -p "$kept"
case "$1" in
  list)
    printf '['; sep=''
    for f in "$kept"/*.state; do
      [ -e "$f" ] || continue
      name=$(basename "$f" .state)
      printf '%s{{"name":"%s","state":"%s","width":1280,"height":800,"scale":1.0,"title":null}}' "$sep" "$name" "$(cat "$f")"; sep=','
    done
    printf ']\n';;
  start) echo running > "$kept/$2.state"; printf '{{"name":"%s"}}\n' "$2";;
  stop) [ -e "$kept/$2.state" ] || {{ echo "no screen $2" >&2; exit 1; }}; echo stopped > "$kept/$2.state";;
  run) shift; echo "$@" >> "$kept/ran";;
  type)
    echo "$@" >> "$kept/argv"
    [ "$3" = "--stdin" ] && cat > "$kept/$2.typed";;
  *) exit 2;;
esac
"#,
            kept = kept.display()
        );
        let program = bin.join("olo-screen");
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        kept
    }
}
