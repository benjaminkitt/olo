//! Keep every piece Olo Agent Armada puts on a host in step with a release daemon.
//!
//! When a release build of `olo-armadad` (`is_release == true`, built with `OLO_RELEASE_TAG` /
//! `OLO_RELEASE_VERSION`) starts or hot-upgrades on the account's own daemon:
//!
//! 1. **Skills** (`~/.claude/skills` and `~/.agents/skills`): refresh Olo-marked (`MARKER`)
//!    `SKILL.md` files immediately (never touching person-authored files or symlinks).
//! 2. **Agent Screens** (`~/.local/share/olo/desktop`): when installed and behind the daemon's
//!    exact release `X` (or missing per-agent screen isolation `OLO_SCREENS_STATE`), locate the
//!    `olo-rex-link` helper whose `screen --protocol` reports release `X` (never picking by
//!    mtime) and run `<helper> screen install --tag <X> [--repo <R>] --no-chrome --wait-for-network`
//!    (never `--under-screens`, never `latest`). `R` is the repository that publishes the
//!    daemon's release (`OLO_RELEASE_REPO`): the same tag from another repository is behind
//!    too, and with `R` only a helper whose protocol says `install-repo` is run (an older one
//!    ignores `--repo`). A helper that ends well is believed only once one look at what it
//!    left finds `bin/olo-screen`, per-agent screen isolation, the release's tag and version,
//!    and, where the release names its repository, that repository in the record; anything
//!    else is a failure, and that look is the status published either way.
//!    - While any screen runs, the install exits `4` / `"held"`: record `Held { screens }`,
//!      emit one Activity item for the person, park on a condvar (zero timers), and retry
//!      automatically when `screens_changed` confirms the last holding screen stopped.
//!    - If no helper matches `X`, record `NeedsHelper` ("needs the app to connect once") and
//!      emit one Activity item for the person.
//!    - If the install fails, record `Failed { reason }` and emit one Activity item for the
//!      person with the reason and how to retry; never loop automatically until `X` changes
//!      or a person requests a retry (`Request::HostSyncRetry`).
//!    - On success, refresh skills (`olo-screens`) and emit ONE quiet Activity item naming
//!      every piece that moved (`from → to`).
//! 3. **Token Manager** (`~/.local/share/olo/pool`) & **Helper** (`~/.local/share/olo/rex-link`):
//!    inspected and reported in `HostPiecesStatus` and `pending_updates`. The app installs its
//!    helper as it connects. `Request::HostHelperReady` asks the daemon to check a missing helper
//!    again. A match lets Agent Screens update if it was waiting for that helper. It leaves held
//!    and failed updates alone. The app updates Token Manager from the Update bar, Providers or Set Up Again….
//! 4. **Dev builds** (`is_release == false`): follow nothing and report nothing pending for a
//!    release mismatch so dev and test daemons never download release archives or fail.

use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Read as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use olo_armada_proto::release::{SCREENS_MISSING, SCREENS_NEWER, build_release_repo, build_release_tag, build_release_version, format_release_name, release_matches, release_matches_from, release_ordering, release_spec};
use olo_armada_proto::{CliKind, EventKind, HostPieceInfo, HostPiecesStatus, HostScreensUpdate, HostScreensUpdatePhase, PendingPieceUpdate, PieceSyncState, ServerPush, SkillsStand};
use olo_sync::{Condvar, Mutex};

use crate::engine::{ArmadaEngine, activity::Actor};

/// Environment variable that enables `HostSync` on a scratch daemon (non-default
/// `OLO_ARMADA_STATE_DIR`) for integration tests without ever touching the real account.
pub const TEST_HOST_SYNC_ENV: &str = "OLO_ARMADA_TEST_HOST_SYNC";
/// Test-only override for `OLO_RELEASE_TAG` when `TEST_HOST_SYNC_ENV=1` on a scratch daemon.
pub const TEST_RELEASE_TAG_ENV: &str = "OLO_ARMADA_TEST_RELEASE_TAG";
/// Test-only override for `OLO_RELEASE_VERSION` when `TEST_HOST_SYNC_ENV=1` on a scratch daemon.
pub const TEST_RELEASE_VERSION_ENV: &str = "OLO_ARMADA_TEST_RELEASE_VERSION";
/// Test-only override for `OLO_RELEASE_REPO` when `TEST_HOST_SYNC_ENV=1` on a scratch daemon.
pub const TEST_RELEASE_REPO_ENV: &str = "OLO_ARMADA_TEST_RELEASE_REPO";

/// The daemon's own release identity (or dev build when `is_release == false`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DaemonRelease {
    pub is_release: bool,
    pub tag: Option<String>,
    pub version: Option<String>,
    /// The repository that publishes this release (`owner/name`), where the build says.
    pub repo: Option<String>,
    pub display: Option<String>,
    pub spec: Option<String>,
}

impl DaemonRelease {
    /// Determine this daemon's release identity. Production builds read build-time
    /// `OLO_RELEASE_TAG` / `OLO_RELEASE_VERSION` / `OLO_RELEASE_REPO`; scratch test daemons
    /// with `OLO_ARMADA_TEST_HOST_SYNC=1` may override via `OLO_ARMADA_TEST_RELEASE_*`.
    pub fn for_daemon(home: &Path, state_dir: &Path) -> Self {
        let is_account_own = crate::account_own_daemon(home, state_dir);
        let test_mode = !is_account_own && std::env::var(TEST_HOST_SYNC_ENV).ok().as_deref() == Some("1");
        let given = |name: &str| std::env::var(name).ok().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        let (tag, version, repo) = if test_mode {
            (given(TEST_RELEASE_TAG_ENV), given(TEST_RELEASE_VERSION_ENV), given(TEST_RELEASE_REPO_ENV))
        } else {
            (build_release_tag().map(str::to_owned), build_release_version().map(str::to_owned), build_release_repo().map(str::to_owned))
        };
        let is_release = tag.is_some() || version.is_some();
        let display = format_release_name(tag.as_deref(), version.as_deref());
        let spec = release_spec(tag.as_deref(), version.as_deref()).map(str::to_owned);
        Self { is_release, tag, version, repo, display, spec }
    }
}

/// Cached output of `<helper> screen --protocol`.
#[derive(Clone, Debug, Default)]
struct HelperProto {
    release: Option<String>,
    release_version: Option<String>,
    /// Its `screen install` takes `--repo` (capability `install-repo`).
    installs_from_repo: bool,
}

/// An installation can preserve the old program's size and modification time.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    device: u64,
    inode: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileStamp {
    pub(crate) fn read(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        Some(Self { device: meta.dev(), inode: meta.ino(), len: meta.len(), modified: (meta.mtime(), meta.mtime_nsec()), changed: (meta.ctime(), meta.ctime_nsec()) })
    }
}

type ScreenReloads = Arc<Mutex<Vec<crate::screens::ScreenReload>>>;

/// One look at the host's pieces ([`HostSync::inspect_release`]).
struct Inspection {
    status: HostPiecesStatus,
    /// The helper whose protocol matches the release, to install with.
    helper: Option<PathBuf>,
    /// Agent Screens are installed and behind the release: an update is due.
    screens_behind: bool,
    /// The installed Agent Screens release's name, as people see it.
    screens_from: Option<String>,
    /// Agent Screens under the prefix, as this look found them.
    screens: ScreensSeen,
}

/// Agent Screens under the prefix as one look found them: `bin/olo-screen` there, keeping
/// each agent's screens apart, and what the prefix's record says (the version from
/// `share/olo/version` where there is one).
#[derive(Debug)]
struct ScreensSeen {
    installed: bool,
    problem: Option<&'static str>,
    isolates: bool,
    tag: Option<String>,
    version: Option<String>,
    repo: Option<String>,
}

/// Mutable state coordinated between the daemon and the background host-sync worker.
struct SyncState {
    enabled: bool,
    release: DaemonRelease,
    status: HostPiecesStatus,
    /// Worker thread is currently running (including parked while `Held`).
    worker_running: bool,
    resume_after_handoff: bool,
    /// The newest publication seen, including unavailable inventories.
    screen_inventory_ticket: u64,
    /// Only a complete inventory can wake the held installer as proof of a stop.
    screen_stopped_seq: u64,
    screen_inventory_complete: bool,
    /// Monotonic counter incremented when an operator requests `HostSyncRetry`.
    retry_seq: u64,
    /// Whether `HostSyncRetry` asked for a fresh pass while the worker was already running.
    retry_requested: bool,
    helper_refresh_requested: bool,
    pool_refresh_requested: bool,
    confirmed_update: Option<ConfirmedUpdate>,
    reloading_screens: Option<ScreenReloads>,
    /// Currently running `screen install` child PID so shutdown / `SIGURG` can stop it cleanly.
    active_child_pid: Option<u32>,
    /// Deduplication keys of Activity notices already emitted during this daemon run.
    emitted_notices: Vec<String>,
    /// Only a successful probe can answer a later inspection.
    helper_cache: HashMap<PathBuf, (FileStamp, HelperProto)>,
    pool_release_cache: Option<(FileStamp, String)>,
    live_pool: Option<(crate::pool::SocketStamp, HostPieceInfo)>,
}

/// Manages host-piece inspection and background catch-up for a daemon.
pub struct HostSync {
    state: Mutex<SyncState>,
    wake: Condvar,
    stop: AtomicBool,
    pool_watch: OnceLock<Option<olo_watch::Watch>>,
}

enum Work {
    Inspect { retry: bool },
    RefreshHelper,
    RefreshPool,
    Confirmed(ConfirmedUpdate),
}

struct ConfirmedUpdate {
    id: String,
    actor: Actor,
}

impl HostSync {
    pub fn new(home: &Path, state_dir: &Path) -> Self {
        let is_account_own = crate::account_own_daemon(home, state_dir);
        let test_mode = !is_account_own && std::env::var(TEST_HOST_SYNC_ENV).ok().as_deref() == Some("1");
        let enabled = is_account_own || test_mode;
        let release = DaemonRelease::for_daemon(home, state_dir);
        let initial = HostPiecesStatus {
            daemon_release: release.display.clone(),
            daemon_release_version: release.version.clone(),
            is_release: release.is_release,
            screens: HostPieceInfo { name: "Agent Screens".into(), ..HostPieceInfo::default() },
            screens_isolate: false,
            screens_desktop_managed: false,
            pool: HostPieceInfo { name: "Token Pool".into(), ..HostPieceInfo::default() },
            helper: HostPieceInfo { name: "Helper".into(), ..HostPieceInfo::default() },
            skills: HostPieceInfo { name: "Skills".into(), ..HostPieceInfo::default() },
            pending_updates: Vec::new(),
            can_refresh_helper: enabled && release.is_release,
            can_update_running_screens: enabled && release.is_release,
            screens_update: None,
        };
        Self {
            state: Mutex::new(SyncState {
                enabled,
                release,
                status: initial,
                worker_running: false,
                resume_after_handoff: false,
                screen_inventory_ticket: 0,
                screen_stopped_seq: 0,
                screen_inventory_complete: false,
                retry_seq: 0,
                retry_requested: false,
                helper_refresh_requested: false,
                pool_refresh_requested: false,
                confirmed_update: None,
                reloading_screens: None,
                active_child_pid: None,
                emitted_notices: Vec::new(),
                helper_cache: HashMap::new(),
                pool_release_cache: None,
                live_pool: None,
            }),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
            pool_watch: OnceLock::new(),
        }
    }

    pub fn release(&self) -> DaemonRelease {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).release.clone()
    }

    pub fn enabled(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).enabled
    }

    /// Instant O(1) snapshot of the last inspected host pieces status (zero subprocesses on RPC).
    pub fn snapshot(&self) -> Option<HostPiecesStatus> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.enabled.then(|| st.status.clone())
    }

    pub(crate) fn screen_work_pending(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.enabled
            && (st.confirmed_update.is_some()
                || matches!(
                    st.status.screens.sync,
                    PieceSyncState::Held { .. } | PieceSyncState::Pending { .. } | PieceSyncState::Updating | PieceSyncState::Failed { .. } | PieceSyncState::NeedsHelper
                ))
    }

    /// Start the background catch-up worker after the daemon begins accepting connections.
    pub fn start(self: &Arc<Self>, engine: &Arc<ArmadaEngine>) {
        self.spawn_worker(engine, true);
    }

    fn watch_pool(self: &Arc<Self>, engine: &Arc<ArmadaEngine>) {
        if self.enabled() && self.release().is_release {
            let weak = Arc::downgrade(engine);
            let sync = Arc::downgrade(self);
            self.pool_watch.get_or_init(|| {
                let program = engine.home_dir.join(".local/share/olo/pool/olo-pool-host");
                let paths = std::iter::once(program).chain(engine.pool.host());
                olo_watch::watch(paths, move |_| {
                    if let (Some(sync), Some(engine)) = (sync.upgrade(), weak.upgrade()) {
                        sync.pool_changed(&engine);
                    }
                })
            });
        }
    }

    /// The app can reach its helper after the daemon inspected the host. If an
    /// inspection is still running, decide from its result before doing more work.
    pub(crate) fn helper_ready(self: &Arc<Self>, engine: &Arc<ArmadaEngine>) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.status.can_refresh_helper || self.stop.load(Ordering::SeqCst) {
                return;
            }
            if !st.worker_running && st.status.helper.sync != PieceSyncState::NeedsHelper {
                return;
            }
            st.helper_refresh_requested = true;
            if st.worker_running {
                self.wake.notify_all();
                return;
            }
        }
        self.spawn_worker(engine, false);
    }

    fn pool_changed(self: &Arc<Self>, engine: &Arc<ArmadaEngine>) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.pool_refresh_requested = true;
            if st.worker_running {
                self.wake.notify_all();
                return;
            }
        }
        self.spawn_worker(engine, false);
    }

    /// Operator-requested retry (`Request::HostSyncRetry`): re-inspect all host pieces and
    /// retry any pending/failed Agent Screens catch-up. Returns the current snapshot immediately
    /// after scheduling (or updating synchronously when no install is needed).
    pub fn retry(self: &Arc<Self>, engine: &Arc<ArmadaEngine>) -> HostPiecesStatus {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.enabled {
                return st.status.clone();
            }
            st.retry_seq = st.retry_seq.wrapping_add(1);
            st.retry_requested = true;
            // Clear notice dedup for failed/needs_helper so a fresh retry reports cleanly.
            st.emitted_notices.retain(|k| !k.starts_with("failed:") && !k.starts_with("needs_helper:"));
            if st.worker_running {
                self.wake.notify_all();
                return st.status.clone();
            }
        }
        self.spawn_worker(engine, false);
        self.state.lock().unwrap_or_else(|e| e.into_inner()).status.clone()
    }

    pub(crate) fn update_running_screens(self: &Arc<Self>, engine: &Arc<ArmadaEngine>, expected_release_version: &str, actor: Actor) -> Result<HostPiecesStatus, (String, String)> {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.enabled || !st.release.is_release || self.stop.load(Ordering::SeqCst) {
                return Err(("host_update_unavailable".into(), "This host cannot update Agent Screens through Armada.".into()));
            }
            let version = st.release.version.as_deref().or(st.release.spec.as_deref());
            if version != Some(expected_release_version) {
                return Err(("host_release_changed".into(), "The host release changed. Check Agent Screens again.".into()));
            }
            if st.status.screens_update.as_ref().is_some_and(|u| matches!(u.phase, HostScreensUpdatePhase::Updating { .. })) || matches!(st.status.screens.sync, PieceSyncState::Updating) {
                return Err(("host_update_busy".into(), "Agent Screens is already updating.".into()));
            }
            if !matches!(st.status.screens.sync, PieceSyncState::Held { .. } | PieceSyncState::Pending { .. } | PieceSyncState::Failed { .. }) {
                return Err(("host_update_unavailable".into(), "Agent Screens has no update to confirm.".into()));
            }
            let id = olo_armada_proto::new_id();
            let release = st.release.display.clone().unwrap_or_else(|| expected_release_version.to_owned());
            st.status.screens_update = Some(HostScreensUpdate { id: id.clone(), release, phase: HostScreensUpdatePhase::Updating { step: None, permille: None } });
            st.confirmed_update = Some(ConfirmedUpdate { id, actor });
            self.wake.notify_all();
        }
        self.spawn_worker(engine, false);
        Ok(self.state.lock().unwrap_or_else(|e| e.into_inner()).status.clone())
    }

    /// Recheck a held install and remember screens that start during a confirmed install.
    pub(crate) fn screens_changed(&self, engine: &ArmadaEngine, ticket: u64, inventory: &crate::engine::ScreenInventorySnapshot) {
        let reloading = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.enabled || ticket <= st.screen_inventory_ticket {
                return;
            }
            st.screen_inventory_ticket = ticket;
            st.screen_inventory_complete = inventory.fresh && inventory.view.complete;
            if st.screen_inventory_complete {
                st.screen_stopped_seq = st.screen_stopped_seq.wrapping_add(1);
                if matches!(st.status.screens.sync, PieceSyncState::Held { .. }) {
                    self.wake.notify_all();
                }
            }
            st.reloading_screens.clone()
        };
        if let Some(reloading) = reloading {
            engine.capture_screen_reloads(&inventory.fresh_rows, &mut reloading.lock().unwrap_or_else(|e| e.into_inner()));
        }
    }

    pub(crate) fn screens_unavailable(&self, ticket: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if ticket >= st.screen_inventory_ticket {
            st.screen_inventory_ticket = ticket;
            st.screen_inventory_complete = false;
        }
    }

    /// Cancel any parked worker or in-flight `screen install` child cleanly on daemon stop or
    /// `SIGURG` hot-upgrade.
    pub fn shutdown(&self) {
        let pid = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            self.stop.store(true, Ordering::SeqCst);
            st.resume_after_handoff = false;
            self.wake.notify_all();
            st.active_child_pid.take()
        };
        if let Some(pid) = pid
            && pid > 0
        {
            // SAFETY: terminating our own direct child process started by this worker.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        }
    }

    /// Resume inspection after an unsuccessful daemon exec. A worker that was stopped
    /// must finish its old work before it can start the fresh inspection.
    pub(crate) fn resume_after_handoff(self: &Arc<Self>, engine: &Arc<ArmadaEngine>) {
        let evicted = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !self.stop.load(Ordering::SeqCst) {
                return;
            }
            if st.worker_running {
                st.resume_after_handoff = true;
                self.wake.notify_all();
                return;
            }
            self.resume_locked(&mut st, engine)
        };
        engine.evict_present(&evicted);
        self.spawn_worker(engine, false);
    }

    fn resume_locked(&self, st: &mut SyncState, engine: &ArmadaEngine) -> Vec<u64> {
        st.resume_after_handoff = false;
        st.confirmed_update = None;
        st.reloading_screens = None;
        st.active_child_pid = None;
        let mut changed = false;
        if let Some(update) = st.status.screens_update.as_mut().filter(|update| matches!(update.phase, HostScreensUpdatePhase::Updating { .. })) {
            update.phase = HostScreensUpdatePhase::Failed { reason: "host sync stopped".into() };
            changed = true;
        }
        if matches!(st.status.screens.sync, PieceSyncState::Updating) {
            st.status.screens.sync = PieceSyncState::Failed { reason: "host sync stopped".into() };
            rebuild_pending(&mut st.status, &st.release, None);
            changed = true;
        }
        // Queue the interrupted result before a new confirmation can be accepted.
        let evicted = if changed { engine.enqueue_push(&ServerPush::HostPiecesUpdated(st.status.clone())) } else { Vec::new() };
        st.retry_requested = st.enabled;
        self.stop.store(false, Ordering::SeqCst);
        evicted
    }

    fn spawn_worker(self: &Arc<Self>, engine: &Arc<ArmadaEngine>, startup: bool) {
        self.spawn_worker_with(engine, startup, |sync, weak_engine, startup| {
            std::thread::Builder::new()
                .name("armada-host-sync".into())
                .spawn(move || {
                    sync.worker_loop(weak_engine, startup);
                })
                .map(|_| ())
        });
    }

    fn spawn_worker_with(self: &Arc<Self>, engine: &Arc<ArmadaEngine>, startup: bool, spawn: impl FnOnce(Arc<Self>, Weak<ArmadaEngine>, bool) -> std::io::Result<()>) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.enabled || st.worker_running || self.stop.load(Ordering::SeqCst) {
                return;
            }
            st.worker_running = true;
        }
        let spawned = spawn(Arc::clone(self), Arc::downgrade(engine), startup);
        if let Err(error) = spawned {
            let (failed, resume, evicted) = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.worker_running = false;
                let resume = st.resume_after_handoff;
                let evicted = if resume { self.resume_locked(&mut st, engine) } else { Vec::new() };
                let failed = if let Some(pending) = st.confirmed_update.take()
                    && let Some(update) = st.status.screens_update.as_mut().filter(|update| update.id == pending.id)
                {
                    let reason = format!("Could not start the Agent Screens update: {error}");
                    update.phase = HostScreensUpdatePhase::Failed { reason: reason.clone() };
                    st.status.screens.sync = PieceSyncState::Failed { reason };
                    let release = st.release.clone();
                    rebuild_pending(&mut st.status, &release, None);
                    Some(st.status.clone())
                } else {
                    None
                };
                (failed, resume, evicted)
            };
            engine.evict_present(&evicted);
            if let Some(status) = failed {
                engine.broadcast(ServerPush::HostPiecesUpdated(status));
            }
            if resume {
                self.spawn_worker(engine, false);
            }
        }
    }

    fn worker_loop(self: &Arc<Self>, weak_engine: Weak<ArmadaEngine>, startup: bool) {
        struct Guard<'a>(Option<&'a HostSync>);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                if let Some(sync) = self.0 {
                    let mut st = sync.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.worker_running = false;
                    st.active_child_pid = None;
                }
            }
        }
        let mut guard = Guard(Some(self));
        if startup && let Some(engine) = weak_engine.upgrade() {
            self.watch_pool(&engine);
        }
        let mut first = startup.then_some(Work::Inspect { retry: false });
        loop {
            let mut resumed_engine = None;
            let (work, evicted) = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let evicted = if self.stop.load(Ordering::SeqCst) {
                    if st.resume_after_handoff
                        && let Some(engine) = weak_engine.upgrade()
                    {
                        let evicted = self.resume_locked(&mut st, &engine);
                        resumed_engine = Some(engine);
                        first = None;
                        evicted
                    } else {
                        st.worker_running = false;
                        st.active_child_pid = None;
                        guard.0 = None;
                        return;
                    }
                } else {
                    Vec::new()
                };
                let work = if let Some(work) = first.take() {
                    work
                } else if let Some(update) = st.confirmed_update.take() {
                    Work::Confirmed(update)
                } else if std::mem::take(&mut st.retry_requested) {
                    Work::Inspect { retry: true }
                } else if std::mem::take(&mut st.helper_refresh_requested) && st.status.helper.sync == PieceSyncState::NeedsHelper {
                    Work::RefreshHelper
                } else if std::mem::take(&mut st.pool_refresh_requested) {
                    Work::RefreshPool
                } else {
                    st.worker_running = false;
                    guard.0 = None;
                    return;
                };
                (work, evicted)
            };
            if let Some(engine) = resumed_engine {
                engine.evict_present(&evicted);
            }
            match work {
                Work::Inspect { retry } => self.catch_up(&weak_engine, retry, None),
                Work::Confirmed(update) => self.catch_up(&weak_engine, false, Some(update)),
                Work::RefreshHelper => {
                    let Some(engine) = weak_engine.upgrade() else { return };
                    let Some(mut status) = self.snapshot() else { continue };
                    if !self.refresh_missing_helper(&engine, &self.release(), &mut status) {
                        continue;
                    }
                    if status.screens.sync == PieceSyncState::NeedsHelper {
                        drop(engine);
                        self.catch_up(&weak_engine, false, None);
                    } else {
                        self.publish_status(&engine, status);
                    }
                }
                Work::RefreshPool => {
                    let Some(engine) = weak_engine.upgrade() else { return };
                    let release = self.release();
                    let mut status = self.snapshot().unwrap_or_default();
                    self.refresh_pool_status(&engine, &release, &mut status);
                    self.publish_status(&engine, status);
                }
            }
        }
    }

    fn catch_up(&self, weak_engine: &Weak<ArmadaEngine>, is_retry: bool, mut confirmed: Option<ConfirmedUpdate>) {
        let mut ever_moved_skills = false;

        loop {
            if self.stop.load(Ordering::SeqCst) {
                return;
            }
            let Some(engine) = weak_engine.upgrade() else { return };
            let release = self.release();

            // 1. Dev build boundary: inspect pieces cleanly without downloading anything or
            //    marking release-mismatch updates pending.
            if !release.is_release {
                let status = self.inspect_all(&engine, &release, None);
                self.publish_status(&engine, status);
                return;
            }

            // 2. Refresh Olo-marked skills immediately for release builds (never touching
            //    person-authored files or symlinks).
            let (skills_moved, skills_err) = self.refresh_skills(&engine);
            ever_moved_skills |= skills_moved;

            // 3. Inspect every host piece (Agent Screens, Token Manager, Helper, Skills).
            if confirmed.is_some() {
                engine.screens.invalidate_caches();
            }
            let Inspection { mut status, helper: matching_helper, screens_behind, screens_from, screens } = self.inspect_release(&engine, &release, skills_err.as_deref());
            let previous_sync = self.snapshot().map(|st| st.screens.sync);
            let previous_hold = if is_retry && confirmed.is_none() {
                previous_sync.as_ref().and_then(|sync| match sync {
                    PieceSyncState::Held { screens } => Some(screens.clone()),
                    _ => None,
                })
            } else {
                None
            };

            let target_display = release.display.clone().unwrap_or_else(|| "this release".into());
            let target_spec = release.spec.clone().unwrap_or_else(|| target_display.clone());

            if !screens_behind {
                let completion = confirmed.as_ref().map(|update| {
                    let phase = match installed_as_asked(&screens, &release, &target_display) {
                        Ok(()) => HostScreensUpdatePhase::Finished { reloaded: 0 },
                        Err(_) if !screens.installed => HostScreensUpdatePhase::Failed { reason: "Agent Screens isn’t installed.".into() },
                        Err(reason) => HostScreensUpdatePhase::Failed { reason },
                    };
                    (update.id.as_str(), phase)
                });
                self.publish_status_with_update(&engine, status, completion);
                // Agent Screens are either not installed or already at release X.
                if ever_moved_skills {
                    let line = format!("Updated host to {target_display}: Skills");
                    self.emit_activity_once(&engine, &format!("updated:{target_display}:skills"), "updated", &target_display, &line, serde_json::json!({ "pieces": ["Skills"] }));
                    engine.broadcast(ServerPush::ProvidersUpdated(engine.provider_configs()));
                }
                return;
            }

            if previous_hold.is_none() {
                self.publish_status(&engine, status.clone());
            }
            // 4. Agent Screens are installed and behind release X: require a helper matching X.
            let Some(helper_path) = matching_helper else {
                status.screens.sync = PieceSyncState::NeedsHelper;
                rebuild_pending(&mut status, &release, engine.screens.stale_installed().as_deref());
                self.publish_status(&engine, status);
                let line = format!("Host update to {target_display} needs Olo Agent Armada to connect once so Agent Screens can update");
                self.emit_activity_once(&engine, &format!("needs_helper:{target_display}"), "needs_helper", &target_display, &line, serde_json::json!({}));
                if let Some(update) = confirmed {
                    self.publish_update(&engine, &update.id, HostScreensUpdatePhase::Failed { reason: "Agent Screens needs the matching host helper.".into() });
                }
                return;
            };

            // A screen may stop before the helper finishes reporting its hold.
            engine.endpoints.watch_account_screens(&engine, engine.screens.runtime());
            // A retry while screens still hold the update refreshes the status in place.
            let stop_seq_before = self.state.lock().unwrap_or_else(|e| e.into_inner()).screen_stopped_seq;
            if let Some(previous) = previous_hold {
                engine.screens.invalidate_caches();
                let held = match engine.all_screens_checked() {
                    Some(screens) => {
                        let running = screens.into_iter().filter(|s| s.running).map(|s| s.screen_id).collect::<Vec<_>>();
                        (!running.is_empty()).then_some(running)
                    }
                    None => Some(previous),
                };
                if let Some(screens) = held {
                    status.screens.sync = PieceSyncState::Held { screens };
                    rebuild_pending(&mut status, &release, engine.screens.stale_installed().as_deref());
                    self.publish_status(&engine, status);
                    drop(engine);
                    if self.wait_while_held(weak_engine, &release, stop_seq_before) {
                        continue;
                    }
                    return;
                }
            }
            status.screens.sync = PieceSyncState::Updating;
            rebuild_pending(&mut status, &release, engine.screens.stale_installed().as_deref());
            self.publish_status(&engine, status);

            let reloading = confirmed.as_ref().map(|_| Arc::new(Mutex::new(Vec::new())));
            if let Some(reloading) = &reloading {
                self.state.lock().unwrap_or_else(|e| e.into_inner()).reloading_screens = Some(Arc::clone(reloading));
            }
            let outcome = self.run_screens_install(&engine, &helper_path, &target_spec, release.repo.as_deref(), confirmed.as_ref().zip(reloading.as_deref()));
            if reloading.is_some() {
                self.state.lock().unwrap_or_else(|e| e.into_inner()).reloading_screens = None;
            }
            if self.stop.load(Ordering::SeqCst) {
                return;
            }
            // (A helper that ends well is believed only once one look at what it left finds
            // the release asked for: one that skips an install it takes for done, ignores
            // `--repo`, or leaves no program ends well too. That look is what is published,
            // whichever way it goes.)
            let (outcome, looked) = match outcome {
                InstallOutcome::Installed => {
                    engine.screens.invalidate_caches();
                    let (skills_after, skills_err2) = self.refresh_skills(&engine);
                    ever_moved_skills |= skills_after;
                    let looked = self.inspect_release(&engine, &release, skills_err2.as_deref());
                    let outcome = match installed_as_asked(&looked.screens, &release, &target_display) {
                        Ok(()) => InstallOutcome::Installed,
                        Err(why) => InstallOutcome::Failed(why),
                    };
                    (outcome, Some(looked.status))
                }
                other => (other, None),
            };

            match outcome {
                InstallOutcome::Installed => {
                    let mut moved = Vec::new();
                    let screens_piece = match &screens_from {
                        Some(from) if from != &target_display => format!("Agent Screens {from} → {target_display}"),
                        _ => format!("Agent Screens {target_display}"),
                    };
                    moved.push(screens_piece);
                    if ever_moved_skills {
                        moved.push("Skills".into());
                    }
                    let final_status = looked.unwrap_or_else(|| self.inspect_release(&engine, &release, skills_err.as_deref()).status);
                    let line = format!("Updated host to {target_display}: {}", moved.join(", "));
                    let dedup_key = if is_retry { format!("updated-retry:{target_display}:{}", self.retry_seq()) } else { format!("updated:{target_display}") };
                    let completion = if let Some((update, reloading)) = confirmed.as_ref().zip(reloading) {
                        let (reloads, complete) = {
                            let mut captured = reloading.lock().unwrap_or_else(|e| e.into_inner());
                            let complete = engine.capture_running_screens(&mut captured).is_some();
                            (std::mem::take(&mut *captured), complete)
                        };
                        let Some(reloaded) = engine.finish_screens_update(&update.id, &update.actor, &target_display, reloads, &self.stop) else { return };
                        let phase = if complete { HostScreensUpdatePhase::Finished { reloaded } } else { HostScreensUpdatePhase::Failed { reason: SCREENS_INVENTORY_UNAVAILABLE.into() } };
                        Some((update.id.as_str(), phase))
                    } else {
                        self.emit_activity_once(&engine, &dedup_key, "updated", &target_display, &line, serde_json::json!({ "pieces": moved, "screens_updated": true, "screens_from": screens_from }));
                        None
                    };
                    self.publish_status_with_update(&engine, final_status, completion);
                    engine.screens_changed();
                    engine.broadcast(ServerPush::ProvidersUpdated(engine.provider_configs()));
                    return;
                }
                InstallOutcome::Held(screens) => {
                    let mut held_screens = screens;
                    if held_screens.is_empty() {
                        held_screens = engine.all_screens().into_iter().filter(|s| s.running).map(|s| s.screen_id).collect();
                    }
                    let mut held_status = self.inspect_release(&engine, &release, skills_err.as_deref()).status;
                    held_status.screens.sync = PieceSyncState::Held { screens: held_screens.clone() };
                    rebuild_pending(&mut held_status, &release, engine.screens.stale_installed().as_deref());
                    self.publish_status(&engine, held_status);

                    let line = format!("Agent Screens update to {target_display} is waiting for running screens to stop.");
                    self.emit_activity_once(&engine, &format!("held:{target_display}"), "held", &target_display, &line, serde_json::json!({ "screens": [] }));
                    if let Some(update) = confirmed.take() {
                        self.publish_update(&engine, &update.id, HostScreensUpdatePhase::Failed { reason: "Agent Screens is waiting for running screens to stop.".into() });
                    }

                    drop(engine);
                    if !self.wait_while_held(weak_engine, &release, stop_seq_before) {
                        return;
                    }
                    // Loop around and run the install now that screens have stopped (or retry was asked).
                    continue;
                }
                InstallOutcome::InventoryUnavailable => {
                    let mut kept = self.inspect_release(&engine, &release, skills_err.as_deref()).status;
                    if matches!(kept.screens.sync, PieceSyncState::Pending { .. })
                        && let Some(sync @ (PieceSyncState::Held { .. } | PieceSyncState::Pending { .. } | PieceSyncState::Failed { .. })) = previous_sync
                    {
                        kept.screens.sync = sync;
                    }
                    let held = matches!(kept.screens.sync, PieceSyncState::Held { .. });
                    rebuild_pending(&mut kept, &release, engine.screens.stale_installed().as_deref());
                    let completion = confirmed.as_ref().map(|update| (update.id.as_str(), HostScreensUpdatePhase::Failed { reason: SCREENS_INVENTORY_UNAVAILABLE.into() }));
                    self.publish_status_with_update(&engine, kept, completion);
                    confirmed = None;
                    if held {
                        drop(engine);
                        if self.wait_while_held(weak_engine, &release, stop_seq_before) {
                            continue;
                        }
                    }
                    return;
                }
                InstallOutcome::Failed(reason) => {
                    let mut fail_status = looked.unwrap_or_else(|| self.inspect_release(&engine, &release, skills_err.as_deref()).status);
                    let newer = release_ordering(fail_status.screens.release.as_deref(), fail_status.screens.version.as_deref(), release.tag.as_deref(), release.version.as_deref())
                        == Some(std::cmp::Ordering::Greater);
                    if confirmed.is_some() && (!fail_status.screens.installed || newer) {
                        fail_status.screens.sync = if newer { PieceSyncState::Current } else { PieceSyncState::NotInstalled };
                    } else {
                        fail_status.screens.sync = PieceSyncState::Failed { reason: reason.clone() };
                    }
                    rebuild_pending(&mut fail_status, &release, engine.screens.stale_installed().as_deref());
                    let (guidance, recovery) = if !fail_status.screens.installed {
                        ("Check the Agent Screens tab in Olo Agent Armada.", SCREENS_MISSING)
                    } else if newer {
                        ("The host has a newer release. Keep that release.", SCREENS_NEWER)
                    } else {
                        ("Press Update in Olo Agent Armada to try again.", reason.as_str())
                    };
                    let completion = confirmed.as_ref().map(|update| (update.id.as_str(), HostScreensUpdatePhase::Failed { reason: reason.clone() }));
                    self.publish_status_with_update(&engine, fail_status, completion);

                    let line = format!("Agent Screens update to {target_display} failed: {reason}. {guidance}");
                    self.emit_activity_once(&engine, &format!("failed:{target_display}:{reason}"), "failed", &target_display, &line, serde_json::json!({ "reason": recovery }));

                    return;
                }
            }
        }
    }

    fn retry_seq(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).retry_seq
    }

    /// Wait without timers while screens hold the install. Resume it when the screens stop,
    /// or return to the worker's queue when a person requests another inspection.
    fn wait_while_held(&self, weak_engine: &Weak<ArmadaEngine>, release: &DaemonRelease, mut seen_stop: u64) -> bool {
        loop {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if self.stop.load(Ordering::SeqCst) {
                return false;
            }
            if st.retry_requested || st.confirmed_update.is_some() {
                return false;
            }
            let screens_changed = st.screen_stopped_seq != seen_stop && st.screen_inventory_complete;
            let helper = std::mem::take(&mut st.helper_refresh_requested);
            if !screens_changed && !st.pool_refresh_requested && !helper {
                drop(self.wake.wait(st).unwrap_or_else(|e| e.into_inner()));
                continue;
            }
            let pending_stop = st.screen_stopped_seq;
            let pool = std::mem::take(&mut st.pool_refresh_requested);
            let mut status = st.status.clone();
            drop(st);

            let Some(engine) = weak_engine.upgrade() else { return false };
            if screens_changed && let Some(still_running) = engine.verified_running_screens() {
                seen_stop = pending_stop;
                if still_running.is_empty() {
                    return true;
                }
                status.screens.sync = PieceSyncState::Held { screens: still_running };
            }
            if helper {
                self.refresh_missing_helper(&engine, release, &mut status);
            }
            if screens_changed || pool {
                self.refresh_pool_status(&engine, release, &mut status);
            }
            self.publish_status(&engine, status);
        }
    }

    /// Only a matching protocol reply can clear the warning. Keep the rest
    /// of the last inspection, including any failed or held install.
    fn refresh_missing_helper(&self, engine: &ArmadaEngine, release: &DaemonRelease, status: &mut HostPiecesStatus) -> bool {
        if status.helper.sync != PieceSyncState::NeedsHelper {
            return false;
        }
        let (path, piece) = self.inspect_helper(&engine.home_dir, release, status.screens.installed);
        if path.is_none() {
            return false;
        }
        status.helper = piece;
        status.pending_updates.retain(|pending| pending.piece != "helper");
        true
    }

    fn refresh_pool_status(&self, engine: &ArmadaEngine, release: &DaemonRelease, status: &mut HostPiecesStatus) {
        status.pool = self.inspect_pool(engine, release);
        rebuild_pending(status, release, engine.screens.stale_installed().as_deref());
    }

    fn publish_status(&self, engine: &ArmadaEngine, status: HostPiecesStatus) {
        self.publish_status_with_update(engine, status, None);
    }

    fn publish_status_with_update(&self, engine: &ArmadaEngine, mut status: HostPiecesStatus, phase: Option<(&str, HostScreensUpdatePhase)>) {
        let changed = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            status.screens_update = st.status.screens_update.clone();
            if let Some((id, phase)) = phase
                && let Some(update) = status.screens_update.as_mut().filter(|update| update.id == id)
            {
                update.phase = phase;
            }
            let diff = st.status != status;
            st.status = status.clone();
            diff
        };
        if changed {
            engine.broadcast(ServerPush::HostPiecesUpdated(status));
        }
    }

    fn publish_update(&self, engine: &ArmadaEngine, id: &str, phase: HostScreensUpdatePhase) {
        let status = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(update) = st.status.screens_update.as_mut().filter(|update| update.id == id) else { return };
            if update.phase == phase {
                return;
            }
            update.phase = phase;
            st.status.clone()
        };
        engine.broadcast(ServerPush::HostPiecesUpdated(status));
    }

    fn emit_activity_once(&self, engine: &ArmadaEngine, dedup_key: &str, kind: &str, target: &str, summary: &str, extra: serde_json::Value) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.emitted_notices.iter().any(|k| k == dedup_key) {
                return;
            }
            st.emitted_notices.push(dedup_key.to_owned());
        }
        let mut payload = serde_json::json!({
            "host_update": kind,
            "target": target,
        });
        if let (Some(map), serde_json::Value::Object(ex)) = (payload.as_object_mut(), extra) {
            map.extend(ex);
        }
        for tree in engine.db.list_trees().unwrap_or_default() {
            let _ = engine.emit(&tree.tree_id, None, None, EventKind::DaemonNotice, summary.to_owned(), payload.clone(), None);
        }
    }

    /// Refresh Olo-marked skills in `~/.claude/skills` and `~/.agents/skills`.
    /// Returns `(wrote_any, first_error)`.
    fn refresh_skills(&self, engine: &ArmadaEngine) -> (bool, Option<String>) {
        engine.refresh_program_skills(true)
    }

    /// Inspect all host pieces for a dev build (`is_release == false`).
    fn inspect_all(&self, engine: &ArmadaEngine, release: &DaemonRelease, skills_err: Option<&str>) -> HostPiecesStatus {
        self.inspect_release(engine, release, skills_err).status
    }

    /// Inspect every host piece, once ([`Inspection`]).
    fn inspect_release(&self, engine: &ArmadaEngine, release: &DaemonRelease, skills_err: Option<&str>) -> Inspection {
        let target_tag = release.tag.as_deref();
        let target_ver = release.version.as_deref();
        let target_display = release.display.clone();

        // --- Agent Screens ---
        let crate::screens::ScreenInstallation { installed: screens_installed, isolates: screens_isolate, desktop_managed: screens_desktop_managed, release: installed_release } =
            engine.screens.installation();
        let crate::screens::InstalledRelease { tag: sc_tag, version: sc_ver, repo: sc_repo, problem } = installed_release;
        let seen = ScreensSeen { installed: screens_installed, problem, isolates: screens_isolate, tag: sc_tag.clone(), version: sc_ver.clone(), repo: sc_repo.clone() };
        let screens_from = format_release_name(sc_tag.as_deref(), sc_ver.as_deref());
        let screens_is_newer = release_ordering(sc_tag.as_deref(), sc_ver.as_deref(), target_tag, target_ver) == Some(std::cmp::Ordering::Greater);
        // (The same tag from another repository is another release: the daemon's own
        // repository publishes the release it asks for.)
        let screens_current = problem.is_none() && release_matches_from(sc_tag.as_deref(), sc_ver.as_deref(), sc_repo.as_deref(), target_tag, target_ver, release.repo.as_deref());
        let screens_behind = screens_installed && !screens_desktop_managed && !screens_is_newer && (!screens_isolate || (release.is_release && !screens_current));
        let screens_sync = if !screens_installed {
            PieceSyncState::NotInstalled
        } else if !screens_isolate {
            PieceSyncState::Pending { reason: engine.screens.stale_agent_screens_refusal() }
        } else if release.is_release && screens_behind {
            let target = target_display.as_deref().unwrap_or("this release");
            let reason = match (problem, release.repo.as_deref()) {
                (Some(why), _) => why.to_owned(),
                (_, Some(to)) if !olo_armada_proto::release::same_publisher(sc_repo.as_deref(), Some(to)) => {
                    let from = sc_repo.as_deref().unwrap_or(olo_armada_proto::release::OFFICIAL_RELEASE_REPO);
                    format!("Agent Screens came from {from}, and {to} publishes {target}")
                }
                _ => format!("Agent Screens are behind {target}"),
            };
            PieceSyncState::Pending { reason }
        } else {
            PieceSyncState::Current
        };
        let screens_piece = HostPieceInfo {
            name: "Agent Screens".into(),
            installed: screens_installed,
            release: screens_from.clone(),
            version: sc_ver,
            target_release: if screens_desktop_managed { None } else { target_display.clone() },
            sync: screens_sync,
        };

        // --- Host Helper (`olo-rex-link`) ---
        let (matching_helper, helper_piece) = self.inspect_helper(&engine.home_dir, release, screens_installed);

        // --- Token Manager (`olo-pool-host`) ---
        let pool_piece = self.inspect_pool(engine, release);

        // --- Skills ---
        let carried = engine.account_skills();
        let mut any_older = false;
        let mut any_missing = false;
        for cli in [CliKind::Claude, CliKind::Codex] {
            if let Some(folder) = crate::skills::folder(cli, &engine.home_dir, None) {
                match crate::skills::stand(&folder, &carried) {
                    SkillsStand::Older => any_older = true,
                    SkillsStand::NotInstalled => any_missing = true,
                    SkillsStand::Current | SkillsStand::Own | SkillsStand::Unknown => {}
                }
            }
        }
        let skills_sync = if let Some(err) = skills_err {
            PieceSyncState::Failed { reason: err.to_owned() }
        } else if release.is_release && (any_older || any_missing) {
            PieceSyncState::Pending { reason: "Olo skills are behind this release.".into() }
        } else {
            PieceSyncState::Current
        };
        let skills_piece = HostPieceInfo {
            name: "Skills".into(),
            installed: !any_missing,
            release: if any_older || any_missing { None } else { target_display.clone() },
            version: None,
            target_release: target_display.clone(),
            sync: skills_sync,
        };

        let mut status = HostPiecesStatus {
            daemon_release: target_display,
            daemon_release_version: release.version.clone(),
            is_release: release.is_release,
            screens: screens_piece,
            screens_isolate,
            screens_desktop_managed,
            pool: pool_piece,
            helper: helper_piece,
            skills: skills_piece,
            pending_updates: Vec::new(),
            can_refresh_helper: release.is_release,
            can_update_running_screens: release.is_release && !screens_desktop_managed,
            screens_update: None,
        };
        rebuild_pending(&mut status, release, engine.screens.stale_installed().as_deref());
        Inspection { status, helper: matching_helper, screens_behind, screens_from, screens: seen }
    }

    fn inspect_helper(&self, home: &Path, release: &DaemonRelease, screens_installed: bool) -> (Option<PathBuf>, HostPieceInfo) {
        let target_display = &release.display;
        let (matching_helper, helper_installed, helper_rel) = self.find_helper(home, release);
        let helper_sync = if !helper_installed && !screens_installed {
            PieceSyncState::NotInstalled
        } else if release.is_release && matching_helper.is_none() {
            PieceSyncState::NeedsHelper
        } else if helper_installed {
            PieceSyncState::Current
        } else {
            PieceSyncState::NotInstalled
        };
        let helper_piece = HostPieceInfo {
            name: "Helper".into(),
            installed: helper_installed,
            release: if matching_helper.is_some() { target_display.clone() } else { helper_rel },
            version: matching_helper.as_ref().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())),
            target_release: target_display.clone(),
            sync: helper_sync,
        };
        (matching_helper, helper_piece)
    }

    /// Inspect `~/.local/share/olo/rex-link` for a helper whose `screen --protocol` matches `X`
    /// and, where the daemon's release names its repository, says it takes `--repo`: a helper
    /// from before `--repo` ignores it, and installs the official release, or skips an install
    /// of the same tag and version from another repository as done. Never picks a helper by
    /// file modification time.
    fn find_helper(&self, home: &Path, release: &DaemonRelease) -> (Option<PathBuf>, bool, Option<String>) {
        let needs_repo = release.repo.is_some();
        let dir = home.join(".local/share/olo/rex-link");
        let suffix = format!("-{}", std::env::consts::ARCH);
        let Ok(entries) = std::fs::read_dir(&dir) else { return (None, false, None) };
        let mut candidates: Vec<PathBuf> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with("olo-rex-link-") && name.ends_with(&suffix) && e.file_type().is_ok_and(|t| t.is_file()) {
                    Some(e.path())
                } else {
                    None
                }
            })
            .collect();
        candidates.sort();
        if candidates.is_empty() {
            return (None, false, None);
        }

        let mut best_reported: Option<String> = None;
        for cand in &candidates {
            let proto = self.probe_helper_protocol(home, cand);
            if let Some(rel) = proto.release.as_deref().or(proto.release_version.as_deref()) {
                let shown = format_release_name(proto.release.as_deref(), proto.release_version.as_deref());
                if let Some(shown) = shown
                    && best_reported.as_ref().is_none_or(|prev| olo_armada_proto::release::compare_release_tags(&shown, prev) == std::cmp::Ordering::Greater)
                {
                    best_reported = Some(shown);
                }
                if release.is_release
                    && release_matches(proto.release.as_deref(), proto.release_version.as_deref(), release.tag.as_deref(), release.version.as_deref())
                    && (proto.installs_from_repo || !needs_repo)
                {
                    return (Some(cand.clone()), true, format_release_name(Some(rel), proto.release_version.as_deref()));
                }
            }
        }
        (None, true, best_reported)
    }

    fn probe_helper_protocol(&self, home: &Path, helper: &Path) -> HelperProto {
        let Some(stamp) = FileStamp::read(helper) else { return HelperProto::default() };
        {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached_stamp, proto)) = st.helper_cache.get(helper)
                && *cached_stamp == stamp
            {
                return proto.clone();
            }
        }
        let Some(proto) = run_command_bounded(olo_armada_proto::fds::command(helper).args(["screen", "--protocol"]).env("HOME", home).stdin(Stdio::null()), Duration::from_secs(5), 128 * 1024)
            .and_then(|out| serde_json::from_slice::<serde_json::Value>(&out).ok())
            .filter(serde_json::Value::is_object)
            .map(|v| HelperProto {
                release: v["release"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned),
                release_version: v["release_version"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned),
                installs_from_repo: v["capabilities"].as_array().is_some_and(|caps| caps.iter().any(|c| c == "install-repo")),
            })
        else {
            return HelperProto::default();
        };
        if FileStamp::read(helper) != Some(stamp) {
            return HelperProto::default();
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.helper_cache.insert(helper.to_path_buf(), (stamp, proto.clone()));
        proto
    }

    /// Inspect `~/.local/share/olo/pool` and the running pool (when accessible via `engine.pool`).
    fn inspect_pool(&self, engine: &ArmadaEngine, release: &DaemonRelease) -> HostPieceInfo {
        let pool_bin = engine.home_dir.join(".local/share/olo/pool/olo-pool-host");
        if !pool_bin.is_file() {
            self.state.lock().unwrap_or_else(|e| e.into_inner()).live_pool = None;
            return HostPieceInfo {
                name: "Token Pool".into(),
                installed: false,
                target_release: release.display.clone(),
                sync: PieceSyncState::NotInstalled,
                ..HostPieceInfo::default()
            };
        }
        let link = std::fs::read_link(&pool_bin).ok().map(|p| p.to_string_lossy().into_owned());
        // A desktop pool can answer while the installed host service is
        // stopped. Its release says nothing about the host binary.
        use crate::pool::socket_stamp;
        let socket = engine.pool.host();
        let (identity, live) = if let Some((path, before)) = socket.as_deref().and_then(|path| Some((path, socket_stamp(path)?))) {
            let answer = crate::pool::connect_to(path).and_then(|stream| crate::pool::PoolAt::ask_on(stream, &serde_json::json!({ "do": "status" })));
            let same = socket_stamp(path) == Some(before);
            let transient = answer.as_ref().is_err_and(|error| matches!(error.kind(), std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut));
            if same
                && transient
                && let Some((_, previous)) = self.state.lock().unwrap_or_else(|e| e.into_inner()).live_pool.as_ref().filter(|(old, _)| *old == before)
            {
                return previous.clone();
            }
            (same.then_some(before), answer.ok().filter(|_| same))
        } else {
            (None, None)
        };
        let live_release = live.as_ref().and_then(|v| v["release"].as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let live_version = live.as_ref().and_then(|v| v["release_version"].as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let verified_live = live_release.is_some() || live_version.is_some();
        let disk_release = if live_release.is_some() { None } else { self.probe_pool_release(&engine.home_dir, &pool_bin) };
        let installed_release = live_release.or(disk_release);
        let pool_is_newer = release_ordering(installed_release.as_deref(), live_version.as_deref(), release.tag.as_deref(), release.version.as_deref()) == Some(std::cmp::Ordering::Greater);
        let sync = if !release.is_release
            || pool_is_newer
            || release_matches(installed_release.as_deref(), live_version.as_deref(), release.tag.as_deref(), release.version.as_deref())
        {
            PieceSyncState::Current
        } else {
            PieceSyncState::Pending { reason: "Token Pool on this host is behind the daemon release. Update this host in Olo Agent Armada.".into() }
        };
        let piece = HostPieceInfo { name: "Token Pool".into(), installed: true, release: installed_release, version: live_version.or(link), target_release: release.display.clone(), sync };
        self.state.lock().unwrap_or_else(|e| e.into_inner()).live_pool = identity.filter(|_| verified_live).map(|identity| (identity, piece.clone()));
        piece
    }

    fn probe_pool_release(&self, home: &Path, pool_bin: &Path) -> Option<String> {
        let stamp = FileStamp::read(pool_bin)?;
        {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached_stamp, rel)) = &st.pool_release_cache
                && *cached_stamp == stamp
            {
                return Some(rel.clone());
            }
        }
        let rel = run_command_bounded(olo_armada_proto::fds::command(pool_bin).arg("--release").env("HOME", home).stdin(Stdio::null()), Duration::from_secs(5), 128 * 1024)
            .and_then(|out| String::from_utf8(out).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())?;

        if FileStamp::read(pool_bin) != Some(stamp) {
            return None;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.pool_release_cache = Some((stamp, rel.clone()));
        Some(rel)
    }

    /// Run `<helper> screen install --tag <spec> [--repo <repo>] --no-chrome --wait-for-network`
    /// Only a confirmed update can add `--under-screens`. `repo` publishes this daemon's release, so
    /// the tag and its repository come from one build: an Olo the account installed from
    /// another repository can't send the install there. Without one (a release built
    /// without the stamp), the helper chooses the repository itself.
    fn run_screens_install(
        &self,
        engine: &ArmadaEngine,
        helper: &Path,
        target_spec: &str,
        repo: Option<&str>,
        confirmed: Option<(&ConfirmedUpdate, &Mutex<Vec<crate::screens::ScreenReload>>)>,
    ) -> InstallOutcome {
        use std::os::unix::process::CommandExt as _;
        let mut cmd = olo_armada_proto::fds::command(helper);
        cmd.args(["screen", "install", "--tag", target_spec]);
        if let Some(repo) = repo {
            cmd.args(["--repo", repo]);
        }
        let under_screens = if let Some((_, reloading)) = confirmed {
            let mut captured = reloading.lock().unwrap_or_else(|e| e.into_inner());
            let Some(running) = engine.capture_running_screens(&mut captured) else { return InstallOutcome::InventoryUnavailable };
            running
        } else {
            false
        };
        if under_screens {
            cmd.arg("--under-screens");
        }
        cmd.args(["--no-chrome", "--wait-for-network"])
            .env("HOME", &engine.home_dir)
            .env("XDG_RUNTIME_DIR", engine.screens.runtime())
            .env("OLO_ARMADA_STATE_DIR", &engine.state_dir)
            .env("OLO_HOST_DESKTOP", engine.screens.prefix())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // The spawning thread waits for this child below. If the daemon
        // dies during a route wait, the helper must leave with it.
        let parent = std::process::id() as libc::pid_t;
        // SAFETY: only system calls between fork and exec. Check the parent
        // after setting the signal in case it already died.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
        let child = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if self.stop.load(Ordering::SeqCst) {
                return InstallOutcome::Failed("host sync stopped".into());
            }
            let child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => return InstallOutcome::Failed(format!("could not start helper: {e}")),
            };
            st.active_child_pid = Some(child.id());
            child
        };
        let output = if let Some((update, reloading)) = confirmed {
            let mut noted_installing = false;
            Self::read_install_progress(child, |step, permille| {
                if under_screens && step == "installing" && !noted_installing {
                    engine.capture_running_screens(&mut reloading.lock().unwrap_or_else(|e| e.into_inner()));
                    noted_installing = true;
                }
                self.publish_update(engine, &update.id, HostScreensUpdatePhase::Updating { step: Some(step.to_owned()), permille });
            })
        } else {
            child.wait_with_output()
        };
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.active_child_pid = None;
        }
        let output = match output {
            Ok(o) => o,
            Err(e) => return InstallOutcome::Failed(format!("helper failed while running: {e}")),
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        parse_install_outcome(output.status.code(), &stdout, &stderr)
    }

    fn read_install_progress(mut child: std::process::Child, mut progress: impl FnMut(&str, Option<u16>)) -> std::io::Result<std::process::Output> {
        let mut stderr_pipe = child.stderr.take().unwrap();
        std::thread::scope(|scope| {
            let diagnostics = scope.spawn(move || {
                let mut stderr = Vec::new();
                let _ = stderr_pipe.read_to_end(&mut stderr);
                stderr
            });
            let mut stdout = Vec::new();
            for line in BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line)
                    && let Some(step @ ("downloading" | "unpacking" | "installing")) = value.get("doing").and_then(|value| value.as_str())
                {
                    let permille = value.get("fraction").and_then(|fraction| fraction.as_f64()).filter(|n| (0.0..=1.0).contains(n)).map(|n| (n * 1000.0).round() as u16);
                    progress(step, permille);
                } else {
                    stdout.extend_from_slice(line.as_bytes());
                    stdout.push(b'\n');
                }
            }
            let status = child.wait()?;
            Ok(std::process::Output { status, stdout, stderr: diagnostics.join().unwrap_or_default() })
        })
    }
}

const SCREENS_INVENTORY_UNAVAILABLE: &str = "The host did not list its Agent Screens.";

#[derive(Debug, PartialEq, Eq)]
enum InstallOutcome {
    Installed,
    InventoryUnavailable,
    Held(Vec<String>),
    Failed(String),
}

/// Whether one look after an install, `seen`, found what `release` asked for: Olo's
/// `bin/olo-screen`, keeping each agent's screens apart, of the release's tag and version,
/// and recorded as from its repository where the release names one. `Err` says what is
/// there instead. This is stricter than the check for an update, where a record that names
/// no repository counts as official and a newer release is left alone: neither shows that
/// this install put the release asked for.
fn installed_as_asked(seen: &ScreensSeen, release: &DaemonRelease, target: &str) -> Result<(), String> {
    if !seen.installed {
        return Err(SCREENS_MISSING.into());
    }
    if let Some(problem) = seen.problem {
        return Err(problem.into());
    }
    let tag_ok = release.tag.as_deref().is_none_or(|t| seen.tag.as_deref() == Some(t));
    let version_ok = release.version.as_deref().is_none_or(|v| seen.version.as_deref() == Some(v));
    let repo_ok = release.repo.as_deref().is_none_or(|r| seen.repo.as_deref().is_some_and(|have| have.eq_ignore_ascii_case(r)));
    if tag_ok && version_ok && repo_ok {
        return if seen.isolates { Ok(()) } else { Err("Agent Screens still keeps every agent's screens in the account's folder".into()) };
    }
    let here = format_release_name(seen.tag.as_deref(), seen.version.as_deref()).unwrap_or_else(|| "a release it doesn't name".into());
    let recorded = match (&seen.tag, &seen.repo) {
        (_, Some(repo)) => format!(" from {repo}"),
        (None, None) => ", with no release record".into(),
        (Some(_), None) => ", with no repository recorded".into(),
    };
    Err(match release.repo.as_deref() {
        Some(to) => format!("Agent Screens here are {here}{recorded}. The update requires {target} from {to}"),
        None => format!("Agent Screens here are {here}{recorded}. The update requires {target}"),
    })
}

fn parse_install_outcome(code: Option<i32>, stdout: &str, stderr: &str) -> InstallOutcome {
    let mut held: Option<Vec<String>> = None;
    let mut last_error: Option<String> = None;
    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if let Some(arr) = v.get("held").and_then(|h| h.as_array()) {
            let names: Vec<String> = arr.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect();
            held = Some(names);
        }
        if let Some(err) = v.get("error").and_then(|e| e.as_str()).filter(|s| !s.is_empty()) {
            last_error = Some(err.to_owned());
        }
    }
    if code == Some(4) || held.is_some() {
        return InstallOutcome::Held(held.unwrap_or_default());
    }
    if code == Some(0) && last_error.is_none() {
        return InstallOutcome::Installed;
    }
    let fallback = stderr.lines().rev().find(|l| !l.trim().is_empty()).map(|s| s.trim().to_owned()).unwrap_or_else(|| {
        code.map_or_else(|| "stopped by signal".to_owned(), |c| format!("exited with code {c}"))
    });
    InstallOutcome::Failed(last_error.unwrap_or(fallback))
}

/// Rebuild `status.pending_updates` deterministically from each piece's `sync` state.
fn rebuild_pending(status: &mut HostPiecesStatus, release: &DaemonRelease, stale_reason: Option<&str>) {
    let mut pending = Vec::new();
    let to = release.display.clone();

    match &status.screens.sync {
        PieceSyncState::Held { screens } => {
            pending.push(PendingPieceUpdate {
                piece: "screens".into(),
                name: "Agent Screens".into(),
                from: status.screens.release.clone(),
                to: to.clone(),
                reason: "Waiting for running screens to stop.".into(),
                held_by: screens.clone(),
                failed: false,
                needs_app: false,
            });
        }
        PieceSyncState::NeedsHelper => {
            pending.push(PendingPieceUpdate {
                piece: "screens".into(),
                name: "Agent Screens".into(),
                from: status.screens.release.clone(),
                to: to.clone(),
                reason: "Needs Olo Agent Armada to connect once to install the release helper.".into(),
                held_by: Vec::new(),
                failed: false,
                needs_app: true,
            });
        }
        PieceSyncState::Failed { reason } => {
            pending.push(PendingPieceUpdate {
                piece: "screens".into(),
                name: "Agent Screens".into(),
                from: status.screens.release.clone(),
                to: to.clone(),
                reason: reason.clone(),
                held_by: Vec::new(),
                failed: true,
                needs_app: false,
            });
        }
        PieceSyncState::Pending { reason } => {
            pending.push(PendingPieceUpdate {
                piece: "screens".into(),
                name: "Agent Screens".into(),
                from: status.screens.release.clone(),
                to: to.clone(),
                reason: stale_reason.unwrap_or(reason).to_owned(),
                held_by: Vec::new(),
                failed: false,
                needs_app: false,
            });
        }
        PieceSyncState::Updating => {
            pending.push(PendingPieceUpdate {
                piece: "screens".into(),
                name: "Agent Screens".into(),
                from: status.screens.release.clone(),
                to: to.clone(),
                reason: "Updating Agent Screens in the background…".into(),
                held_by: Vec::new(),
                failed: false,
                needs_app: false,
            });
        }
        PieceSyncState::Current | PieceSyncState::NotInstalled | PieceSyncState::Unknown => {}
    }

    if let PieceSyncState::Pending { reason } | PieceSyncState::Failed { reason } = &status.pool.sync {
        pending.push(PendingPieceUpdate {
            piece: "pool".into(),
            name: "Token Pool".into(),
            from: status.pool.release.clone(),
            to: to.clone(),
            reason: reason.clone(),
            held_by: Vec::new(),
            failed: matches!(status.pool.sync, PieceSyncState::Failed { .. }),
            needs_app: true,
        });
    }

    if matches!(status.helper.sync, PieceSyncState::NeedsHelper) && !pending.iter().any(|p| p.piece == "screens" && p.needs_app) {
        pending.push(PendingPieceUpdate {
            piece: "helper".into(),
            name: "Helper".into(),
            from: status.helper.release.clone(),
            to: to.clone(),
            reason: "Needs Olo Agent Armada to connect once to install the release helper.".into(),
            held_by: Vec::new(),
            failed: false,
            needs_app: true,
        });
    }

    if let PieceSyncState::Pending { reason } | PieceSyncState::Failed { reason } = &status.skills.sync {
        pending.push(PendingPieceUpdate {
            piece: "skills".into(),
            name: "Skills".into(),
            from: status.skills.release.clone(),
            to: to.clone(),
            reason: reason.clone(),
            held_by: Vec::new(),
            failed: matches!(status.skills.sync, PieceSyncState::Failed { .. }),
            needs_app: false,
        });
    }

    status.pending_updates = pending;
}

/// The probe and its output share a deadline. A helper can exit while a descendant
/// still has its output pipe open. Keep the group leader until the pipe closes.
pub(crate) fn run_command_bounded(cmd: &mut std::process::Command, limit: Duration, max: usize) -> Option<Vec<u8>> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;
    let deadline = Instant::now() + limit;
    let mut child = cmd.process_group(0).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut bytes = Vec::new();
    let mut buf = [0; 8192];
    let mut stdout = child.stdout.take()?;
    let mut pipe = libc::pollfd { fd: stdout.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
        // SAFETY: poll has one entry and we own the pipe's only reader.
        match unsafe { libc::poll(&mut pipe, 1, ms) } {
            -1 if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => continue,
            n if n <= 0 => break,
            _ => {}
        }
        match stdout.read(&mut buf) {
            Ok(0) => {
                loop {
                    match child.try_wait() {
                        Ok(Some(status)) => return status.success().then_some(bytes),
                        Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(1)),
                        _ => break,
                    }
                }
                break;
            }
            Ok(n) if n <= max - bytes.len() => bytes.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            _ => break,
        }
    }
    // SAFETY: this probe leads its own group and has not been reaped.
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
    let _ = child.wait();
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_probes_retry_after_failure_and_recognize_replaced_binaries() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let engine = ArmadaEngine::open_in(dir.path().join("state"), dir.path().join("armada.sock"), dir.path().join("home"), "dana".into(), dir.path().join("run")).unwrap();
        let sync = HostSync::new(&engine.home_dir, &engine.state_dir);
        let helper = engine.home_dir.join(format!(".local/share/olo/rex-link/olo-rex-link-test-{}", std::env::consts::ARCH));
        let pool = engine.home_dir.join(".local/share/olo/pool/olo-pool-host");
        let install = |version: &str| {
            for (file, answer) in [(&helper, format!(r#"{{"release":"{version}"}}"#)), (&pool, version.to_owned())] {
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                let next = file.with_extension("next");
                std::fs::write(&next, format!("#!/bin/sh\n[ -f \"$HOME/ready\" ] || exit 1\necho '{answer}'\n")).unwrap();
                std::fs::set_permissions(&next, std::fs::Permissions::from_mode(0o700)).unwrap();
                std::fs::File::open(&next).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
                std::fs::rename(next, file).unwrap();
            }
        };
        let seen = || {
            let status = sync.inspect_release(&engine, &sync.release(), None).status;
            (status.helper.release, status.pool.release)
        };
        install("v2026.01.01");
        assert_eq!(seen(), (None, None));
        std::fs::write(engine.home_dir.join("ready"), "").unwrap();
        assert_eq!(seen(), (Some("v2026.01.01".into()), Some("v2026.01.01".into())));
        install("v2026.01.02");
        assert_eq!(seen(), (Some("v2026.01.02".into()), Some("v2026.01.02".into())));
    }

    #[test]
    fn host_probes_stop_when_a_descendant_keeps_stdout_open() {
        let mut command = olo_armada_proto::fds::command("/bin/sh");
        command.args(["-c", "sleep 2 & echo v2026.01.01"]);
        let result = run_command_bounded(&mut command, Duration::from_millis(200), 128 * 1024);
        assert!(result.is_none(), "the helper never closed its output before the deadline");
    }

    #[test]
    fn using_the_desktop_never_schedules_a_host_bundle_update() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        crate::screens::tests::desktop_olo(&home);
        let engine = ArmadaEngine::open_in(dir.path().join("state"), dir.path().join("armada.sock"), home, "dana".into(), dir.path().join("run")).unwrap();
        let sync = HostSync::new(&engine.home_dir, &engine.state_dir);
        let mut release = sync.release();
        release.is_release = true;
        release.tag = Some("v2026.12.27".into());
        release.version = Some("2026.12.27-test".into());
        let info = sync.inspect_release(&engine, &release, None);
        assert!(info.status.screens.installed);
        assert!(!info.screens_behind);
        assert!(matches!(info.status.screens.sync, PieceSyncState::Current));
        assert!(info.status.screens_desktop_managed);
        assert!(!info.status.can_update_running_screens);
        assert!(info.status.screens.target_release.is_none());
        assert!(!engine.screens.prefix().exists());
    }

    #[test]
    fn issue209_worker_spawn_failure_drops_the_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let engine = ArmadaEngine::open_in(dir.path().join("state"), dir.path().join("armada.sock"), dir.path().join("home"), "dana".into(), dir.path().join("run")).unwrap();
        let sync = Arc::new(HostSync::new(&engine.home_dir, &engine.state_dir));
        {
            let mut state = sync.state.lock().unwrap();
            state.enabled = true;
            state.status.screens.sync = PieceSyncState::Failed { reason: "previous install failed".into() };
            state.status.screens_update = Some(HostScreensUpdate { id: "confirmed".into(), release: "v2026.12.10.3".into(), phase: HostScreensUpdatePhase::Updating { step: None, permille: None } });
            state.confirmed_update = Some(ConfirmedUpdate { id: "confirmed".into(), actor: Actor::default() });
        }
        sync.spawn_worker_with(&engine, false, |_, _, _| Err(std::io::Error::other("test worker did not start")));
        let status = sync.snapshot().unwrap();
        let receipt = status.screens_update.unwrap();
        assert_eq!(receipt.id, "confirmed");
        assert!(matches!(receipt.phase, HostScreensUpdatePhase::Failed { .. }), "{receipt:?}");
        let mut state = sync.state.lock().unwrap();
        assert!(!state.worker_running);
        assert!(state.confirmed_update.take().is_none(), "a later pool change could run the rejected confirmation");
    }

    #[test]
    fn issue209_handoff_resume_restarts_inspection_after_the_old_worker_exits() {
        use std::time::Instant;
        for (overlapping, held) in [(false, false), (false, true), (true, false), (true, true)] {
            let dir = tempfile::tempdir().unwrap();
            let engine = ArmadaEngine::open_in(dir.path().join("state"), dir.path().join("armada.sock"), dir.path().join("home"), "dana".into(), dir.path().join("run")).unwrap();
            let sync = Arc::new(HostSync::new(&engine.home_dir, &engine.state_dir));
            let pushes = engine.subscribe_push();
            {
                let mut st = sync.state.lock().unwrap();
                st.enabled = true;
                st.release.is_release = false;
                st.status.screens.sync = if held { PieceSyncState::Held { screens: vec!["qa".into()] } } else { PieceSyncState::Updating };
                st.status.screens_update = Some(HostScreensUpdate { id: "interrupted".into(), release: "v2026.12.10".into(), phase: HostScreensUpdatePhase::Updating { step: None, permille: None } });
                st.confirmed_update = Some(ConfirmedUpdate { id: "interrupted".into(), actor: Actor::default() });
            }
            let (go, wait) = std::sync::mpsc::channel();
            let mut worker = None;
            if overlapping {
                sync.spawn_worker_with(&engine, false, |sync, weak, startup| {
                    worker = Some(std::thread::spawn(move || {
                        wait.recv_timeout(Duration::from_secs(5)).unwrap();
                        sync.worker_loop(weak, startup);
                    }));
                    Ok(())
                });
            }
            sync.shutdown();
            sync.resume_after_handoff(&engine);
            if let Some(worker) = worker {
                {
                    let st = sync.state.lock().unwrap();
                    assert!(st.worker_running && st.resume_after_handoff && sync.stop.load(Ordering::SeqCst));
                }
                go.send(()).unwrap();
                worker.join().unwrap();
            }
            let ServerPush::HostPiecesUpdated(interrupted) = pushes.recv_timeout(Duration::from_secs(5)).unwrap() else { panic!("the interrupted receipt was not published") };
            assert!(
                if held { matches!(interrupted.screens.sync, PieceSyncState::Held { .. }) } else { matches!(interrupted.screens.sync, PieceSyncState::Failed { .. }) },
                "the interrupted state was not published before reinspection: {:?}",
                interrupted.screens
            );
            assert!(interrupted.screens_update.is_some_and(|update| matches!(update.phase, HostScreensUpdatePhase::Failed { .. })));
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let st = sync.state.lock().unwrap();
                if !st.worker_running && !sync.stop.load(Ordering::SeqCst) {
                    assert!(!st.resume_after_handoff && st.confirmed_update.is_none());
                    assert!(matches!(st.status.screens.sync, PieceSyncState::NotInstalled));
                    assert!(st.status.screens_update.as_ref().is_some_and(|update| matches!(update.phase, HostScreensUpdatePhase::Failed { .. })));
                    break;
                }
                assert!(Instant::now() < deadline, "host sync did not resume after handoff rollback");
                drop(st);
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    #[test]
    fn parse_install_outcome_distinguishes_installed_held_and_failed() {
        assert_eq!(parse_install_outcome(Some(0), "{\"installed\":\"2026.12.10-12345678\",\"changed\":2}\n", ""), InstallOutcome::Installed);
        assert_eq!(
            parse_install_outcome(Some(4), "{\"installed\":\"2026.12.07-9951366e\",\"changed\":0,\"held\":[\"qa@r1\"]}\n", ""),
            InstallOutcome::Held(vec!["qa@r1".into()])
        );
        assert_eq!(
            parse_install_outcome(Some(1), "{\"error\":\"GitHub has no such release\"}\n", ""),
            InstallOutcome::Failed("GitHub has no such release".into())
        );
        assert_eq!(parse_install_outcome(Some(1), "", "network unreachable\n"), InstallOutcome::Failed("network unreachable".into()));
    }
}
