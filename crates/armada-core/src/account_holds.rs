//! The pool decides which programs it owns. Armada needs only the reasons
//! it cannot start them, never the sealed record or its key.
use super::*;
use crate::pool::PoolAt;
use olo_armada_proto::{AccountHold, AccountReason};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::OnceLock;

#[derive(Default)]
pub(super) struct Refresh {
    told: HashSet<String>,
    changed: HashSet<CliKind>,
    repairs: HashMap<CliKind, (AccountReason, olo_armada_proto::CheckRepair)>,
}

#[derive(Default)]
pub(super) struct Ownership {
    pub(super) controls: super::provider_accounts::Controls,
    #[cfg(test)]
    pub(super) no_other_clients: OnceLock<()>,
    pub(super) programs: OnceLock<super::account_admission::account_pool::Programs>,
    pub(super) current: Mutex<Vec<AccountHold>>,
    /// How many times a mode change was saved ([`ArmadaEngine::save_mode_change`]).
    pub(super) mode_saves: std::sync::atomic::AtomicU64,
    /// The pool answers a daemon only once it listens. Until then its news is for nobody
    /// ([`ArmadaEngine::take_up_accounts`]).
    pub(super) accounts_wait: std::sync::atomic::AtomicBool,
    refresh: Mutex<Refresh>,
    files: OnceLock<olo_watch::Watch>,
    stream: Mutex<Option<Subscription>>,
}

struct Subscription {
    stamp: crate::pool::SocketStamp,
    stream: Arc<UnixStream>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

pub(super) enum StartRoute {
    Ordinary(Option<File>),
    Managed,
}

impl ArmadaEngine {
    pub(super) fn account_hold(&self, cli: CliKind) -> Option<AccountHold> {
        self.ownership.current.lock().unwrap().iter().find(|h| h.programs.contains(&cli)).cloned()
    }

    /// Whether the account is the program's no more. Any other hold can pass, and the program's
    /// worker may still have a run to finish.
    pub(super) fn account_lost(&self, cli: CliKind) -> bool {
        self.account_hold(cli).is_none_or(|h| h.reason == AccountReason::Unfinished)
    }

    // Managed excludes the proxy and direct sign-in. A daemon that can
    // launch the program only reports holds that need attention.
    pub(super) fn report_hold(&self, hold: &AccountHold) -> bool {
        hold.reason != AccountReason::Managed || !self.takes_account_runs()
    }

    pub(super) fn account_folder(&self) -> Option<std::path::PathBuf> {
        self.pool.folder(&self.home_dir)
    }

    pub(super) fn account_lock(&self) -> std::io::Result<Option<File>> {
        let Some(folder) = self.account_folder() else { return Ok(None) };
        olo_armada_proto::handover::account_lock(&folder)
    }

    /// The same with no wait: [`std::io::ErrorKind::WouldBlock`] while an account is changed.
    pub(super) fn account_lock_now(&self) -> std::io::Result<Option<File>> {
        let folder = match self.account_folder().map(File::open) {
            None => return Ok(None),
            Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Some(folder) => folder?,
        };
        folder.try_lock_shared()?;
        Ok(Some(folder))
    }

    /// Which file the pool's record of who signs in is: it writes a new one at each change.
    pub(super) fn ownership_record(&self) -> Option<(u64, u64, i64, i64)> {
        use std::os::unix::fs::MetadataExt as _;
        let record = std::fs::symlink_metadata(self.account_folder()?.join("pool.accounts")).ok()?;
        Some((record.dev(), record.ino(), record.ctime(), record.ctime_nsec()))
    }

    /// Decide before the daemon begins to give up sockets and terminals.
    /// A missing answer about ownership needs the same protection as a hold.
    pub fn replacement_lock(&self) -> std::io::Result<(Option<File>, bool)> {
        let lock = self.account_lock()?;
        Ok((lock, self.pool.required(&self.home_dir) != Ok(false)))
    }

    pub(crate) fn admit_program(&self, cli: CliKind) -> Result<Option<File>, String> {
        match self.start_route(cli)? {
            StartRoute::Ordinary(lock) => Ok(lock),
            StartRoute::Managed => Err(format!("Account Pool manages {}. Use Providers to manage sign-ins.", cli.display_name())),
        }
    }

    /// Readers use the last complete answer. Launch and sign-in ask again
    /// under the same lock the pool takes exclusively to begin a change.
    pub(super) fn start_route(&self, cli: CliKind) -> Result<StartRoute, String> {
        if matches!(cli, CliKind::Command | CliKind::Pi) {
            return Ok(StartRoute::Ordinary(None));
        }
        let lock = match self.account_lock() {
            Ok(lock) => lock,
            Err(_) => {
                let holds = self.account_holds();
                let fallback = AccountHold { programs: vec![cli], reason: AccountReason::Unreadable, repair: None };
                return Err(holds.iter().find(|h| h.programs.contains(&cli) && self.report_hold(h)).unwrap_or(&fallback).line());
            }
        };
        if self.changing_mode(cli) { return Err(self.account_paused(cli)) }
        let holds = self.account_holds();
        if let Some(hold) = holds.iter().find(|h| h.programs.contains(&cli)) {
            if !self.report_hold(hold) {
                // The worker takes its own lock and verifies the generation
                // before reserving a run. Never carry this lock into a wait.
                return Ok(StartRoute::Managed);
            }
            return Err(hold.line());
        }
        Ok(StartRoute::Ordinary(lock))
    }

    pub(super) fn account_holds(&self) -> Vec<AccountHold> {
        self.refresh_holds(&mut self.ownership.refresh.lock().unwrap())
    }

    pub(crate) fn status_settings_changed(&self, cli: CliKind, changed: bool) {
        let mut state = self.ownership.refresh.lock().unwrap();
        let updated = if changed { state.changed.insert(cli) } else { state.changed.remove(&cli) };
        if updated {
            self.refresh_holds(&mut state);
        }
    }

    pub(crate) fn writer_outcome(self: &Arc<Self>, cli: CliKind, outcome: crate::pool::managed::State) {
        use crate::pool::managed::State;
        if outcome == State::Released {
            self.quota_writer_released(cli);
            return;
        }
        self.writer_repair(cli, outcome, || true);
    }

    // A quota reply must belong to the same owner from the identity
    // check through the database write and send. The selection comes first.
    pub(super) fn stable_ownership(&self) -> olo_sync::MutexGuard<'_, Refresh> {
        self.ownership.refresh.lock().unwrap()
    }

    pub(super) fn writer_repair(&self, cli: CliKind, outcome: crate::pool::managed::State, current: impl FnOnce() -> bool) {
        use crate::pool::managed::State;
        let mut state = self.ownership.refresh.lock().unwrap();
        if !current() { return }
        let changed = match outcome {
            State::Repair(reason, detail) => state.repairs.insert(cli, (reason, detail)) != Some((reason, detail)),
            State::Reconciled => state.repairs.remove(&cli).is_some(),
            _ => false,
        };
        if changed {
            self.refresh_holds(&mut state);
        }
    }

    // Listing providers must not start a watcher, clear a repair or
    // tell a project about a transition while reading its status.
    pub(super) fn provider_holds(&self) -> Vec<AccountHold> {
        let state = self.ownership.refresh.lock().unwrap();
        let mut snapshot = Refresh {
            changed: state.changed.clone(),
            repairs: state.repairs.clone(),
            ..Refresh::default()
        };
        drop(state);
        self.read_holds(&mut snapshot)
    }

    fn read_holds(&self, state: &mut Refresh) -> Vec<AccountHold> {
        let Refresh { changed, repairs, .. } = state;
        let mut now = self.pool.account_holds(&self.home_dir, changed);
        changed.retain(|cli| now.iter().any(|h| h.programs.contains(cli) && h.reason != AccountReason::Unfinished));
        repairs.retain(|cli, _| now.iter().any(|h| h.programs.contains(cli) && h.reason != AccountReason::Unfinished));
        for cli in crate::pool::PROGRAMS {
            let Some(&(reason, repair)) = repairs.get(&cli) else { continue };
            if let Some(group) = now.iter_mut().find(|h| h.programs.contains(&cli) && matches!(h.reason,
                AccountReason::Managed | AccountReason::ClaudeStatus | AccountReason::AgyStatus | AccountReason::CodexStatus)) {
                group.programs.retain(|&p| p != cli);
                now.push(AccountHold { programs: vec![cli], reason, repair: Some(repair) });
            }
        }
        now.retain(|h| !h.programs.is_empty());
        now
    }

    fn refresh_holds(&self, state: &mut Refresh) -> Vec<AccountHold> {
        let now = self.read_holds(state);
        let Refresh { told, .. } = state;
        if !now.is_empty() {
            self.watch_ownership();
        }
        let before = {
            let mut current = self.ownership.current.lock().unwrap();
            if *current == now {
                return now;
            }
            std::mem::replace(&mut *current, now.clone())
        };
        let reason = |holds: &[AccountHold], cli| holds.iter().find(|h| h.programs.contains(&cli)).map(|h| h.reason);
        for cli in crate::pool::PROGRAMS {
            let (was, is) = (reason(&before, cli), reason(&now, cli));
            if was == is {
                continue;
            }
            if self.account_lost(cli) && let Some(programs) = self.ownership.programs.get() {
                programs.retire(cli);
            }
            if was == Some(AccountReason::Managed) {
                self.quota_ownership_lost(cli);
            }
        }
        for hold in &now {
            if before.contains(hold) {
                continue;
            }
            for &cli in &hold.programs {
                self.agy_auth.cancel_program(cli);
            }
        }
        if now.is_empty() {
            told.clear();
        } else if let Ok(trees) = self.db.list_trees() {
            for tree in trees {
                let known = !told.insert(tree.tree_id.clone());
                for hold in &now {
                    if !known || !before.contains(hold) {
                        self.announce_hold(&tree.tree_id, hold);
                    }
                }
            }
        }
        for agent in self.db.list_stored_agents(None).unwrap_or_default() {
            if before.iter().chain(&now).any(|h| h.programs.contains(&agent.manifest.cli)) {
                self.told(&agent);
            }
        }
        // (Providers says the reason, and which buttons it offers goes by it.)
        self.account_view_changed();
        now
    }

    fn announce_hold(&self, tree: &str, hold: &AccountHold) {
        if !self.report_hold(hold) { return }
        let _ = self.emit(tree, None, None, EventKind::DaemonNotice, hold.line(), serde_json::json!({"account_hold":hold}), None);
    }

    /// A project created after a cold start has no Activity history yet.
    pub(crate) fn announce_existing_holds(&self, tree: &str) {
        let mut state = self.ownership.refresh.lock().unwrap();
        let holds = self.ownership.current.lock().unwrap().clone();
        if !holds.is_empty() && state.told.insert(tree.to_owned()) {
            for hold in holds {
                self.announce_hold(tree, &hold);
            }
        }
    }

    /// A first change can arrive while a direct sign-in is waiting
    /// for a code. Watch for it before opening that prompt.
    pub(crate) fn watch_account_files(&self) {
        if self.ownership.files.get().is_some() {
            return;
        }
        let Some(socket) = self.pool.host() else { return };
        let Some(folder) = self.pool.folder(&self.home_dir) else { return };
        let weak = self.self_weak.lock().unwrap().clone();
        let watch = olo_watch::watch([socket, folder.join("pool.accounts"), folder.join("pool-clients.json")], move |_| {
            let engine = weak.clone();
            std::thread::spawn(move || {
                if let Some(engine) = engine.upgrade() {
                    engine.account_holds();
                    engine.account_roster_changed();
                }
            });
        });
        // A later refresh can retry if inotify ran out of watches.
        if let Some(watch) = watch {
            let _ = self.ownership.files.set(watch);
        }
    }

    /// The host can replace the socket while its previous listener still
    /// serves connections. Subscribe to the one that owns the path now.
    fn watch_ownership(&self) {
        self.watch_account_files();
        let Some(socket) = self.pool.host() else { return };
        let weak = self.self_weak.lock().unwrap().clone();
        let mut watch = self.ownership.stream.lock().unwrap();
        let stamp = crate::pool::socket_stamp(&socket);
        if watch.as_ref().is_some_and(|current| Some(current.stamp) == stamp) {
            return;
        }
        watch.take();
        let Some(stamp) = stamp else { return };
        let Ok(mut stream) = crate::pool::connect_to(&socket) else { return };
        if crate::pool::socket_stamp(&socket) != Some(stamp) || stream.set_write_timeout(Some(Duration::from_secs(1))).is_err() || stream.write_all(b"{\"do\":\"watch\"}\n").is_err() {
            return;
        }
        let stream = Arc::new(stream);
        *watch = Some(Subscription { stamp, stream: stream.clone() });
        let started = std::thread::Builder::new().name("pool-ownership".into()).spawn(move || {
            let mut reader = BufReader::new(stream.as_ref());
            let mut last = None;
            loop {
                let mut line = String::new();
                if !matches!(reader.by_ref().take(32 << 20).read_line(&mut line), Ok(n) if n > 0) {
                    break;
                }
                let Ok(view) = serde_json::from_str::<serde_json::Value>(&line) else { break };
                let status = view["account_pool"].clone();
                if last.as_ref() != Some(&status) {
                    let Some(engine) = weak.upgrade() else { return };
                    engine.account_holds();
                    engine.account_roster_changed();
                    last = Some(status);
                }
            }
            if let Some(engine) = weak.upgrade() {
                if !engine.ownership.stream.lock().unwrap().as_ref().is_some_and(|current| Arc::ptr_eq(&current.stream, &stream)) {
                    return;
                }
                // A peer that rejects watches must not cause an immediate
                // reconnect loop. Refresh once before retiring this stream.
                engine.account_holds();
                engine.ownership.stream.lock().unwrap().take_if(|current| Arc::ptr_eq(&current.stream, &stream));
            }
        });
        if started.is_err() {
            watch.take();
        }
    }

    pub(super) fn pool_for_requests(&self) -> PoolAt {
        if self.ownership.current.lock().unwrap().is_empty() {
            self.pool.clone()
        } else {
            self.pool.host().map(PoolAt::Named).unwrap_or(PoolAt::Nowhere)
        }
    }

    /// Account IDs only mean something to the host holding the store.
    /// An older desktop must never receive these edits during a change.
    pub(super) fn edit_pool(&self, ask: serde_json::Value) -> Result<(), (String, String)> {
        let failed = |e| ("pool_error".to_string(), e);
        if self.pool.required(&self.home_dir) == Ok(false) {
            return self.pool.ask(&ask).map(drop).map_err(failed);
        }
        let holds = self.account_holds();
        if let Some(h) = holds.iter().find(|h| h.programs.len() == crate::pool::PROGRAMS.len()) {
            if !self.report_hold(h) {
                return Err(failed("Account Pool manages these programs. Use Providers to manage sign-ins.".into()));
            }
            return Err(failed(h.line()));
        }
        let host = self.pool.host().map(PoolAt::Named).unwrap_or(PoolAt::Nowhere);
        host.ask(&ask).map(drop).map_err(failed)
    }
}
