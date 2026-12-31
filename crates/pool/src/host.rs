//! A Token Manager's control socket: how a pool is shown and managed by
//! something that isn't its own window. Each computer's pool is its own
//! (`gateway::hosted`), and the one on a Rex host has no window there:
//! Olo Rex Client shows it (the same window Token Manager shows of
//! the desktop's), and everything that window does is one of these
//! askings.
//!
//! They are spoken over a socket in the account's own state folder
//! (`pool-host.sock`, the account's alone: what may speak to it is
//! whoever may read the account's files), a line of JSON asked and a
//! line answered ([`Ask`]). Rex reaches a host's over SSH, through the
//! host's own `olo-pool-host ctl`, which passes its input to the socket
//! and the answer back (`watch`: every line, for as long as it's kept
//! open): no port, no token. The desktop's pool listens the same way,
//! for Rex to ask it which accounts it has and to give those the person
//! chose to a host (Sync from Desktop).

use std::{
    io::{ErrorKind, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::gateway::{Open, Served, Shared, SignedInAs, Synced};
use crate::model::{Account, Provider};

/// What this program speaks: raised when Rex must put a newer one on a
/// host before speaking to it. 3: each pool its own, managed over this
/// socket ([`Ask::View`], the accounts' askings, [`Ask::Take`]); what a
/// desktop's pool from before asked of a host's (`carry`, `lend`,
/// `give_back`, a keeper's `redeem`) is no longer understood, and is
/// answered so.
pub const VERSION: u32 = 3;

/// Release tag stamped at release build time (`v2026.12.10.3`); unset in dev builds.
pub const RELEASE_TAG: Option<&str> = option_env!("OLO_RELEASE_TAG");

/// Release version stamped at release build time (`2026.12.10-12345678`); unset in dev builds.
pub const RELEASE_VERSION: Option<&str> = option_env!("OLO_RELEASE_VERSION");

/// Human-readable release name for this binary (`v2026.12.10.3`), or `None` in dev builds.
pub fn release_display() -> Option<String> {
    if let Some(tag) = RELEASE_TAG.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(tag.to_owned());
    }
    let ver = RELEASE_VERSION.map(str::trim).filter(|s| !s.is_empty())?;
    let base = match ver.rsplit_once('-') {
        Some((head, tail)) if !head.is_empty() && tail.len() >= 6 && tail.bytes().all(|b| b.is_ascii_hexdigit()) => head,
        _ => ver,
    };
    if base.starts_with('v') {
        Some(base.to_owned())
    } else if base.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        Some(format!("v{base}"))
    } else {
        Some(base.to_owned())
    }
}

/// Where a Rex host's pool (`olo-pool-host`) listens for whoever manages
/// it.
pub fn socket() -> PathBuf {
    olo_xdg::state_dir().join("pool-host.sock")
}

/// Where a desktop's pool (Token Manager) listens: a name of its own,
/// so a computer that is both a desktop and a Rex host never has one
/// answer for the other.
pub fn desktop_socket() -> PathBuf {
    olo_xdg::state_dir().join("pool.sock")
}

/// The only operations that can discard an unresolved reset. An old
/// host must reject the new envelope before it can attempt the change.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum AccountChange {
    Add {
        provider: Provider,
    },
    SignIn {
        id: String,
    },
    Remove {
        id: String,
    },
    Take {
        accounts: Vec<Synced>,
        #[serde(default)]
        from: String,
    },
}

/// One thing asked of a pool.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum Ask {
    /// How it stands, for agents and the command line
    /// ([`Shared::hosted_status`]).
    Status,
    /// What a window shows of it ([`View`]); `running`: with the Claude
    /// Code and Codex sessions on this machine and where each one's
    /// connections go (read from /proc as it's asked).
    View {
        #[serde(default)]
        running: bool,
    },
    /// [`Ask::View`] now, and again each time something of it changes,
    /// a line each, until the asker hangs up.
    Watch,
    /// This machine's own client's sign-in added as an account (the one
    /// `claude` or `codex` is signed in with here), or, where the pool has
    /// that account already, its sign-in put in its place.
    Add {
        provider: Provider,
    },
    /// The same, for the account `id`: signed in again.
    SignIn {
        id: String,
    },
    Remove {
        id: String,
    },
    Rename {
        id: String,
        name: String,
    },
    /// An account paused (`on`: false) or resumed.
    Enable {
        id: String,
        on: bool,
    },
    /// One of account `id`'s reset credits claimed now (`credit`: that
    /// one; none: the best to claim by hand).
    Redeem {
        id: String,
        #[serde(default)]
        credit: Option<String>,
    },
    ChangeAccount {
        change: AccountChange,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirmation: Option<crate::gateway::ResetConfirmation>,
    },
    /// Every account's quota read now.
    Refresh,
    /// "Never use usage credits", on or off.
    NeverCredits {
        on: bool,
    },
    /// A client's own switch: its requests the pool's (`on`), or passed
    /// through on its own sign-in.
    Client {
        provider: Provider,
        on: bool,
    },
    /// The pool turned on, or off whole: every client passed through.
    Power {
        on: bool,
    },
    /// What the clients send captured again, for every account.
    Capture,
    /// Codex's own service restarted (`codex_daemon::restart_now`).
    RestartCodex,
    /// The accounts `ids` given to the pool named `to`
    /// ([`Shared::give`]): answered with each one's sign-in.
    Give {
        ids: Vec<String>,
        to: String,
    },
    /// A giver must support a safe return before a Sync begins.
    GiveForSync {
        ids: Vec<String>,
        to: String,
    },
    ReturnSync {
        receipt: String,
    },
    /// Accounts given by another pool taken in ([`Shared::take`]).
    Take {
        accounts: Vec<Synced>,
        #[serde(default)]
        from: String,
    },
    /// The pool's service started again with nothing under way cut: a
    /// copy of the same program takes over beside this one, which finishes
    /// what it has and ends (a host's: [`hand_over`]; a desktop's: its
    /// app's own, `Shared::on_restart`).
    Restart,
    /// The service ends (before it is removed, or replaced). A host's
    /// alone.
    Stop,
    /// The version the account's folder now links takes over, beside this
    /// one, with nothing under way cut ([`hand_over`]): answered
    /// `{"upgrading": true}`, or an error where it couldn't start. A
    /// host's alone.
    Upgrade,
}

/// An account's sign-in as a window may know it: never the sign-in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignIn {
    /// It has a refresh token: this pool keeps it alive.
    pub renewable: bool,
    /// When what it has now runs out (seconds since the epoch).
    #[serde(default)]
    pub expires_at: Option<i64>,
}

/// What a window shows of a pool, whole: its accounts with their meters
/// and use (no sign-in), what it's answering and answered, its day's
/// activity, its switches, and the process that serves it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct View {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_pool_revision: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_pool: Option<crate::ownership::Status>,
    pub version: u32,
    /// Human-readable Olo release name (`v2026.12.10.3`) when built for a release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    /// A Rex host's (`olo-pool-host`), not a desktop's.
    #[serde(default)]
    pub hosted: bool,
    /// The process that serves, and when it started (seconds since the
    /// epoch).
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub since: i64,
    /// Where its gateway and its clients' proxy listen.
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub proxy_port: u16,
    #[serde(default)]
    pub loaded: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub save_error: Option<String>,
    /// Turned off whole ([`Ask::Power`]).
    #[serde(default)]
    pub off: bool,
    #[serde(default)]
    pub never_credits: bool,
    /// Whether each client goes through the pool ([`Ask::Client`]).
    #[serde(default)]
    pub clients: Vec<(Provider, bool)>,
    #[serde(default)]
    pub accounts: Vec<Account>,
    #[serde(default)]
    pub sign_ins: std::collections::BTreeMap<String, SignIn>,
    #[serde(default)]
    pub in_flight: std::collections::HashMap<String, u32>,
    #[serde(default)]
    pub open: Vec<Open>,
    #[serde(default)]
    pub served: Vec<Served>,
    #[serde(default)]
    pub activity: std::collections::VecDeque<crate::activity::Minute>,
    #[serde(default)]
    pub direct: Vec<crate::activity::DirectUse>,
    /// The account whose client is being captured now.
    #[serde(default)]
    pub capturing: Option<String>,
    /// The sessions running here ([`Ask::View`]'s `running`).
    #[serde(default)]
    pub running: Option<crate::running::Running>,
}

/// When this process started serving (seconds since the epoch), as the
/// first to ask found it: [`View::since`].
pub fn started() -> i64 {
    static AT: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *AT.get_or_init(crate::model::now)
}

impl Shared {
    /// What a window shows of this pool now ([`View`]). Reads the clients'
    /// settings (the disk), and with `running` /proc: never on a thread
    /// that draws.
    pub fn view(&self, running: bool) -> View {
        let proxy_port = crate::intercept::port();
        let mut view = {
            let p = self.pool.lock().unwrap();
            View {
                version: VERSION,
                loaded: p.loaded,
                account_pool_revision: Some(crate::ownership::REVISION),
                account_pool: crate::ownership::status(),
                error: p.error.clone(),
                save_error: p.save_error.clone(),
                never_credits: p.saved.never_credits,
                accounts: p
                    .saved
                    .accounts
                    .iter()
                    .filter(|a| a.provider.is_served())
                    .cloned()
                    .map(|mut a| {
                        a.hide_pending_grant();
                        a.redeeming = None;
                        a
                    })
                    .collect(),
                sign_ins: p
                    .saved
                    .accounts
                    .iter()
                    .filter(|a| a.provider.is_served())
                    .map(|a| {
                        let c = p.saved.credentials.get(&a.id);
                        (a.id.clone(), SignIn { renewable: c.is_some_and(|c| c.refresh.is_some()), expires_at: c.and_then(|c| c.expires_at) })
                    })
                    .collect(),
                in_flight: p.in_flight.iter().filter(|(_, n)| **n > 0).map(|(id, n)| (id.clone(), *n)).collect(),
                open: p.open.iter().filter(|o| o.provider.is_served()).cloned().collect(),
                served: p.served.iter().filter(|s| s.provider.is_served()).cloned().collect(),
                activity: p.activity.minutes.clone(),
                direct: p.activity.direct.clone(),
                ..View::default()
            }
        };
        view.release = release_display();
        view.hosted = self.is_hosted();
        view.pid = std::process::id();
        view.since = started();
        view.port = self.bound_port();
        view.proxy_port = proxy_port;
        view.off = self.is_off();
        view.capturing = self.capturing();
        view.clients = Provider::SERVED.iter().map(|p| (*p, crate::clients::enabled(*p, proxy_port))).collect();
        if running {
            view.running = Some(crate::running::scan(proxy_port));
        }
        view
    }

    /// A pool with no accounts of its own made to show `view`, another
    /// pool's (a Rex host's, in Rex's window of it): its rows, what it
    /// answers and answered, its activity and its switches as that pool
    /// said them. Nothing of it is this pool's to serve, renew or save
    /// (made with [`Shared::new`], no vault, no gateway).
    pub fn show(&self, view: &View) {
        {
            let mut p = self.pool.lock().unwrap();
            p.saved.accounts = view.accounts.clone();
            p.saved.never_credits = view.never_credits;
            p.in_flight = view.in_flight.clone();
            p.open = view.open.clone();
            p.served = view.served.iter().cloned().collect();
            p.activity.minutes = view.activity.clone();
            p.activity.direct = view.direct.clone();
            p.remote_ownership = view.account_pool.clone();
            p.error = view.error.clone();
            p.save_error = view.save_error.clone();
            p.loaded = view.loaded;
        }
        self.set_off(view.off);
    }

    /// This machine's own client's sign-in for `provider` taken in: as the
    /// account `target`, else the account it is by its email, else a new
    /// one. Its id, its name, and whether the pool had it already. Blocks
    /// (the client's files; the vault's save, ten seconds at most).
    pub fn add_local(self: &Arc<Self>, provider: Provider, target: Option<&str>) -> Result<(String, String, bool), String> {
        self.add_local_confirmed(provider, target, None).map_err(|e| e.to_string())
    }

    fn add_local_confirmed(
        self: &Arc<Self>,
        provider: Provider,
        target: Option<&str>,
        confirmation: Option<&crate::gateway::ResetConfirmation>,
    ) -> Result<(String, String, bool), crate::gateway::ChangeError> {
        let _work = crate::ownership::admit(provider)?;
        if !provider.is_served() {
            return Err(format!(/* words */ "Token Manager doesn’t serve {}.", provider.client()).into());
        }
        let found = crate::import::this_computer(provider).found?;
        let said = SignedInAs { email: found.email.clone(), plan: found.plan.clone(), org: found.org.clone(), separate: false };
        let mut a = Account::new(crate::store::new_id(), found.name(), found.provider);
        (a.email, a.plan, a.org) = (found.email, found.plan, found.org);
        let taken =
            self.take_sign_in_confirmed(target, a, found.credential, said, confirmation, |_| true)?.ok_or_else(|| /* words */ "A newer sign-in for that account was taken meanwhile.".to_owned())?;
        // (Said added once the vault holds it: a sign-in only memory has
        // is lost with the process.)
        self.keep(Duration::from_secs(10)).map_err(|e| format!(/* words */ "{} was read, but couldn’t be saved yet ({e}). It is tried again by itself.", taken.1))?;
        Ok(taken)
    }
}

/// Set for a copy started by [`hand_over`]: when it hands over in turn it
/// ends once it has finished, the service's own process (its keeper)
/// following the newer copy.
pub const KEPT_ENV: &str = "OLO_POOL_HOST_KEPT";

// Allow a renewal to hold the file lock for the store's full wait,
// plus time for the saver to write and reply.
const SAVE_WITHIN: Duration = crate::store::LOCK_WAIT.saturating_add(Duration::from_secs(5));

fn change_account(shared: &Arc<Shared>, change: AccountChange, confirmation: Option<&crate::gateway::ResetConfirmation>) -> Value {
    use crate::gateway::ChangeError;
    let taking = matches!(&change, AccountChange::Take { .. });
    let result = match change {
        AccountChange::Add { provider } => shared.add_local_confirmed(provider, None, confirmation).map(|(id, name, again)| json!({"ok": true, "id": id, "name": name, "again": again})),
        AccountChange::SignIn { id } => {
            let Some(provider) = shared.pool.lock().unwrap().account(&id).map(|a| a.provider) else {
                return json!({"error": /* words */ "That account isn’t in Token Manager any more."});
            };
            shared.add_local_confirmed(provider, Some(&id), confirmation).map(|(id, name, _)| json!({"ok": true, "id": id, "name": name, "again": true}))
        }
        AccountChange::Remove { id } => {
            let Some(name) = shared.pool.lock().unwrap().account(&id).map(|a| a.name.clone()) else {
                return json!({"error": /* words */ "That account isn’t in Token Manager any more."});
            };
            shared.remove_confirmed(&id, confirmation).map(|()| json!({"ok": true, "name": name}))
        }
        AccountChange::Take { accounts, from } => shared.take_confirmed(accounts, &from, confirmation).map(|taken| json!({"ok": true, "taken": taken})),
    };
    let mut refusal = match result {
        Ok(answer) => return answer,
        // Older senders reclaim the sign-ins on any top-level error.
        // They leave them here if the response has no `taken` list.
        Err(ChangeError::TransferUncertain) => return json!({"transfer_uncertain": true}),
        Err(ref why @ ChangeError::Confirm(ref need)) => json!({"error": why.to_string(), "confirm_reset": need}),
        Err(why @ (ChangeError::Refused(_) | ChangeError::HandingOver | ChangeError::Claiming(_))) => json!({"error": why.to_string()}),
    };
    if taking {
        refusal["not_taken"] = true.into();
    }
    refusal
}

#[derive(Serialize)]
struct GiveReply<'a> {
    ok: bool,
    accounts: &'a [Synced],
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt: Option<&'a str>,
}

// Both readers count the JSON bytes before the newline. Stop counting
// at the limit without keeping another copy of any account data.
fn fits_reply(accounts: &[Synced], receipt: Option<&str>) -> bool {
    struct Remaining(usize);
    impl std::io::Write for Remaining {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.checked_sub(bytes.len()).ok_or(std::io::ErrorKind::WriteZero)?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Remaining(MOST_SAID), &GiveReply { ok: true, accounts, receipt }).is_ok()
}

/// Answers one asking (public for tests over the wire). `Watch`, `Stop`
/// and `Upgrade` are the listener's own ([`serve`]).
pub fn answer(shared: &Arc<Shared>, ask: Ask) -> Value {
    let for_sync = matches!(&ask, Ask::GiveForSync { .. });
    let failed = |why: String| json!({"error": why});
    let done = || json!({"ok": true});
    match ask {
        Ask::Status => shared.hosted_status(),
        Ask::View { running } => serde_json::to_value(shared.view(running)).unwrap_or_else(|e| failed(e.to_string())),
        Ask::Watch => failed("a watch is kept open: `olo-pool-host watch`".into()),
        Ask::ChangeAccount { change, confirmation } => change_account(shared, change, confirmation.as_ref()),
        Ask::Add { provider } => change_account(shared, AccountChange::Add { provider }, None),
        Ask::SignIn { id } => change_account(shared, AccountChange::SignIn { id }, None),
        Ask::Remove { id } => change_account(shared, AccountChange::Remove { id }, None),
        Ask::Rename { id, name } => {
            let name = name.trim();
            if name.is_empty() {
                return failed(/* words */ "An account needs a name.".into());
            }
            shared.rename(&id, name).map_or_else(failed, |()| done())
        }
        Ask::Enable { id, on } => shared.set_enabled(&id, on).map_or_else(failed, |()| done()),
        Ask::Redeem { id, credit } => {
            if !shared.has_runtime() {
                return failed(/* words */ "Token Manager’s gateway isn’t running yet.".into());
            }
            let s = shared.clone();
            match shared.wait(async move { s.redeem_credit(&id, credit.as_deref(), crate::gateway::Why::Asked).await }) {
                Some(Ok(())) => done(),
                Some(Err(e)) => failed(e.to_string()),
                None => failed(/* words */ "The claim is taking longer than it should; look again in a minute.".into()),
            }
        }
        Ask::Refresh => {
            shared.sync_soon(None);
            done()
        }
        Ask::NeverCredits { on } => shared.try_set_never_credits(on).map_or_else(failed, |()| done()),
        Ask::Client { provider, on } => {
            let port = crate::intercept::port();
            match crate::clients::set(provider, on, port) {
                Ok(()) => {
                    shared.set_paused(provider, !on);
                    // (Codex's own service, which reads its settings only as
                    // it starts, put on them where they changed.)
                    if provider == Provider::Codex {
                        let _ = crate::codex_daemon::follow();
                    }
                    shared.nudge();
                    done()
                }
                Err(why) => failed(why),
            }
        }
        Ask::Power { on } => match crate::clients::set_off(!on) {
            Ok(()) => {
                shared.set_off(!on);
                done()
            }
            Err(why) => failed(why),
        },
        Ask::Capture => {
            shared.capture(true);
            done()
        }
        Ask::RestartCodex => match crate::codex_daemon::restart_now() {
            Ok(pid) => json!({"ok": true, "pid": pid}),
            Err(why) => failed(why.to_string()),
        },
        Ask::ReturnSync { receipt } => shared.return_sync(&receipt).map_or_else(failed, |()| done()),
        Ask::Give { ids, to } | Ask::GiveForSync { ids, to } => {
            if !shared.has_runtime() {
                return failed(/* words */ "Token Manager’s gateway isn’t running yet.".into());
            }
            let s = shared.clone();
            match shared.wait(async move {
                let receipt = for_sync.then(crate::store::new_uuid);
                let accounts = s.give_for_sync(&ids, &to, receipt.as_deref(), fits_reply).await?;
                Ok::<_, String>((accounts, receipt))
            }) {
                Some(Ok((accounts, receipt))) => json!(GiveReply { ok: true, accounts: &accounts, receipt: receipt.as_deref() }),
                Some(Err(why)) => failed(why),
                None => failed(/* words */ "Token Manager didn’t answer in time; nothing was given.".into()),
            }
        }
        Ask::Take { accounts, from } => change_account(shared, AccountChange::Take { accounts, from }, None),
        Ask::Stop => match shared.stop(SAVE_WITHIN) {
            Ok(()) => json!({"stopping": true}),
            Err(why) => failed(format!("Token Manager is still running. It couldn’t save the accounts. {why}")),
        },
        // (Done once answered: `serve`'s loop.)
        Ask::Upgrade => json!({"upgrading": true}),
        Ask::Restart => failed("a restart is the listener’s own".into()),
    }
}

/// The new version put beside this one (`Ask::Upgrade`, as the desktop's
/// pool upgrades the host's): started from the program the account's
/// folder now links (`olo-pool-host` beside this one's file, which the
/// upgrade removed), handed the listening sockets, the gateway's and the
/// proxy's (`Drain::for_a_copy`), and this socket's name, so it answers
/// every new request and asking at once; this one retires and finishes
/// what it has under way, streams too, then ends, or, where it is the
/// service's own process, becomes its keeper (`olo-pool-host keep`):
/// systemd follows that process, and the copy is its child. Every stream
/// through a host was cut at each upgrade of the desktop's pool, which
/// stopped the program and restarted its service ("API Error: Connection
/// lost mid-response", Ben, 2026-11-25). The new copy's pid.
enum HandOverError {
    Deferred(String),
    Failed(String),
}

fn hand_over(shared: &Arc<Shared>) -> Result<u32, HandOverError> {
    use std::os::fd::AsRawFd as _;
    let here = std::env::current_exe().map_err(|e| HandOverError::Failed(e.to_string()))?;
    let next = PathBuf::from(here.to_string_lossy().trim_end_matches(" (deleted)")).with_file_name("olo-pool-host");
    if !next.is_file() {
        return Err(HandOverError::Failed(format!("the new version isn’t there: {}", next.display())));
    }
    let (next, _account_lock) = crate::replacement::Program::open(&next, crate::replacement::ACCOUNT_HOST)
        .map_err(|e| HandOverError::Failed(e.to_string()))?;
    // Hold every provider's claim gate from before the final flush until this
    // copy has retired, so no reset claim can start or stay in flight across
    // the successor reading the vault (matching `apps/pool/src/ui.rs`).
    let _claims_held = shared.claims_closed(Duration::from_secs(30)).ok_or_else(|| HandOverError::Deferred("a reset credit claim is still under way; deferring upgrade".into()))?;
    let mut cmd = std::process::Command::new(next.path());
    cmd.arg("serve").env(KEPT_ENV, "1");
    // (The sockets and the pipe inherited by the copy alone, never made
    // inheritable here: `Drain::for_a_copy`.)
    if !shared.drain.for_a_copy(&mut cmd) {
        return Err(HandOverError::Failed("nothing listens to hand over".into()));
    }
    let saved = shared.last_save(SAVE_WITHIN).map_err(HandOverError::Failed)?;
    // (The asking socket's name is the copy's from now: it won't start
    // while something answers there.)
    let _ = std::fs::remove_file(socket());
    let finishing = shared.drain.finishing();
    match &finishing {
        Some(fd) => {
            cmd.env(crate::drain::FINISHING_ENV, fd.as_raw_fd().to_string());
            crate::drain::inherited_by(&mut cmd, vec![fd.as_raw_fd()]);
        }
        // (No pipe to tell it by: its pid, so the copy still knows another
        // finishes beside it, and renews under the store's lock, as the
        // desktop's does; Astra's second review, 2026-11-28, #10.)
        None => {
            cmd.env(crate::drain::PREDECESSOR_ENV, std::process::id().to_string());
        }
    }
    let started = cmd.spawn();
    drop(finishing);
    let child = match started {
        Ok(child) => child,
        Err(e) => {
            shared.drain.finished();
            drop(saved);
            // (Asked here again, as before.)
            let _ = serve(shared.clone());
            return Err(HandOverError::Failed(format!("the new version couldn’t start: {e}")));
        }
    };
    shared.drain.retire();
    drop(saved);
    drop(_claims_held);
    let (shared, kept) = (shared.clone(), std::env::var_os(KEPT_ENV).is_some());
    let _ = std::thread::Builder::new().name("pool-host-handed-over".into()).spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        while shared.drain.busy() {
            std::thread::sleep(Duration::from_millis(250));
        }
        finish_handover(&shared.drain, std::io::stderr());
        if kept {
            std::process::exit(0);
        }
        let e = olo_xdg::exec_self(std::process::Command::new(next.path()).arg("keep"));
        eprintln!("olo-pool-host: couldn’t become the keeper ({e}); ending");
        std::process::exit(0);
    });
    Ok(child.id())
}

// The standalone host has no tracing subscriber. Report the whole
// handover once, after the pool and pipe locks have been released.
fn finish_handover(drain: &crate::drain::Drain, mut warnings: impl Write) {
    if !drain.finished() {
        let _ = writeln!(warnings, "olo-pool-host: the handover lost updates. Usage totals or quota limits may be out of date.");
    }
}

/// Listens on [`socket`] and answers whoever manages the pool, on a
/// thread of its own, for as long as it runs. On a host, an asking to
/// stop ends the process once it is answered. Askings that wait (a
/// client's files, the vault, a provider) are answered on threads of
/// their own, so one never holds up another; a watch is a task of the
/// gateway's.
pub fn serve(shared: Arc<Shared>) -> std::io::Result<()> {
    serve_at(shared, socket())
}

/// How often at most a watch is told of changes: a pool answering many
/// requests changes many times a second, and a window is as well shown
/// once in a while.
const WATCH_EVERY: Duration = Duration::from_secs(2);

/// One watch ([`Ask::Watch`]) kept on `stream`: the view now, and again
/// after each change (no more often than [`WATCH_EVERY`]), until the asker
/// hangs up, which ends it at once whether or not anything changes.
async fn watch(shared: Arc<Shared>, stream: UnixStream) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let Ok(()) = stream.set_nonblocking(true) else { return };
    let Ok(stream) = tokio::net::UnixStream::from_std(stream) else { return };
    let (mut from, mut to) = stream.into_split();
    let mut seen = shared.watch();
    let mut hung_up = [0u8; 64];
    loop {
        seen.borrow_and_update();
        let s = shared.clone();
        let Ok(view) = tokio::task::spawn_blocking(move || s.view(false)).await else { return };
        let Ok(mut line) = serde_json::to_vec(&view) else { return };
        line.push(b'\n');
        if to.write_all(&line).await.is_err() || to.flush().await.is_err() {
            return;
        }
        let rested = tokio::time::Instant::now() + WATCH_EVERY;
        // (The next change, and no sooner than the rest; the asker gone
        // meanwhile ends it.)
        let mut changed = false;
        loop {
            tokio::select! {
                read = from.read(&mut hung_up) => {
                    if !matches!(read, Ok(n) if n > 0) {
                        return;
                    }
                }
                r = seen.changed(), if !changed => {
                    if r.is_err() {
                        return;
                    }
                    changed = true;
                }
                () = tokio::time::sleep_until(rested), if changed => break,
            }
        }
    }
}

/// A desktop's pool listening on [`desktop_socket`], whatever listened
/// there before: the copy an upgrade hands over to takes the name from
/// the copy before, which goes on finishing what it has under way and is
/// asked nothing more (one app serves a desktop's pool at a time:
/// `olo_kit::instance`).
pub fn serve_desktop(shared: Arc<Shared>) -> std::io::Result<()> {
    listen(shared, desktop_socket(), true, SAID_WITHIN)
}

/// Same as [`serve`], bound to `path` (for integration tests).
pub fn serve_at(shared: Arc<Shared>, path: PathBuf) -> std::io::Result<()> {
    listen(shared, path, false, SAID_WITHIN)
}

fn listen(shared: Arc<Shared>, path: PathBuf, take_over: bool, within: Duration) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // (One left by a service that ended badly: nobody listens on it.)
    if !take_over && UnixStream::connect(&path).is_ok() {
        return Err(std::io::Error::new(std::io::ErrorKind::AddrInUse, "a Token Manager already serves this account"));
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    std::thread::Builder::new().name("pool-host".into()).spawn(move || {
        let reply = move |stream: &mut UnixStream, said: Value| {
            if stream.set_nonblocking(true).is_ok() {
                let _ = write_by(stream, format!("{said}\n").as_bytes(), Instant::now() + within);
            }
        };
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            // (Whole within its time, and no longer than an asking is: one
            // that dribbles in, or never ends, holds this, the only thread
            // that takes them, no longer; Astra's second review, #43.)
            let Ok(line) = read_said(&stream, within) else { continue };
            let ask = match serde_json::from_str::<Ask>(line.trim()) {
                Ok(ask) => ask,
                Err(e) => {
                    if !take_over && let Ok(request) = serde_json::from_str::<crate::ownership::managed::Request>(&line) {
                        let pool = shared.clone();
                        let _ = std::thread::Builder::new().name("pool-writer".into()).spawn(move || {
                            let _ = crate::ownership::managed::serve(&pool, stream, request);
                        });
                        continue;
                    }
                    reply(&mut stream, json!({"error": format!("not understood: {e}"), "version": VERSION}));
                    continue;
                }
            };
            match ask {
                Ask::Stop | Ask::Upgrade if !shared.is_hosted() => reply(&mut stream, json!({"error": "This Token Manager is a desktop’s: its session starts and stops it."})),
                // (A desktop's: its app hands over to a copy of itself,
                // which takes this socket's name as it starts.)
                Ask::Restart if !shared.is_hosted() => {
                    let said = if shared.restart() {
                        json!({"ok": true, "restarting": true})
                    } else {
                        json!({"error": "This Token Manager can’t start itself again; restart it in Preferences ▸ Services."})
                    };
                    reply(&mut stream, said);
                }
                Ask::Stop => {
                    let said = answer(&shared, Ask::Stop);
                    let stopping = said["stopping"] == true;
                    reply(&mut stream, said);
                    if stopping {
                        let _ = std::fs::remove_file(&path);
                        std::process::exit(0);
                    }
                }
                // (A host's restart is an upgrade to the version it has: the
                // same hand-over, nothing under way cut.)
                Ask::Upgrade | Ask::Restart => {
                    // (An upgrade is said to have begun only once the new version
                    // has: the asker restarts the service otherwise.)
                    let said = match hand_over(&shared) {
                        Ok(pid) => json!({"ok": true, "upgrading": true, "pid": pid}),
                        Err(HandOverError::Deferred(why)) => json!({"error": why, "deferred": true}),
                        Err(HandOverError::Failed(why)) => json!({"error": why}),
                    };
                    let upgrading = said["upgrading"] == true;
                    reply(&mut stream, said);
                    if upgrading {
                        // (This socket is the copy's now: nothing more is heard here.)
                        return;
                    }
                }
                Ask::Watch => {
                    let s = shared.clone();
                    if !shared.spawn(async move { watch(s, stream).await }) {
                        // (Not spawned: the stream went with the task.)
                        tracing::info!("pool: a watch asked before the gateway runs: let go");
                    }
                }
                quick @ (Ask::Status | Ask::Rename { .. } | Ask::Enable { .. } | Ask::Refresh | Ask::NeverCredits { .. } | Ask::Capture) => {
                    let mut said = answer(&shared, quick);
                    if !take_over && line.trim() == READY_PROBE {
                        said["executable"] = executable().unwrap_or(Value::Null);
                    }
                    reply(&mut stream, said);
                }
                slow => {
                    let s = shared.clone();
                    let _ = std::thread::Builder::new().name("pool-host-req".into()).spawn(move || {
                        let said = answer(&s, slow);
                        reply(&mut stream, said);
                    });
                }
            }
        }
    })?;
    Ok(())
}

/// The asking socket of this machine's pool kept open on a watch
/// ([`Ask::Watch`]), each line it says given to `said` (false: enough),
/// until the pool hangs up: what `olo-pool-host watch` does with its
/// output.
pub fn watch_here(mut said: impl FnMut(&str) -> bool) -> Result<(), String> {
    use std::io::BufRead as _;
    let mut stream = UnixStream::connect(socket()).map_err(|e| format!("Token Manager isn’t running here ({e})."))?;
    stream.write_all(b"{\"do\":\"watch\"}\n").map_err(|e| e.to_string())?;
    let mut lines = std::io::BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        match lines.read_line(&mut line) {
            Ok(0) => return Ok(()),
            Ok(_) if line.len() > MOST_SAID => return Err("What it said is longer than an answer is.".into()),
            Ok(_) => {
                if !said(line.trim_end()) {
                    return Ok(());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// The longest one asking of the service on this machine takes: a hand-over
/// may be a minute and a half in answering.
pub const ASKED_WITHIN: Duration = Duration::from_secs(120);

/// One asking put to the service on this machine, and its answer: what
/// `olo-pool-host ctl` does with its input.
pub fn ask_here(line: &str) -> Result<String, String> {
    ask_here_within(line, ASKED_WITHIN)
}

/// [`ask_here`], given up after `within`.
pub fn ask_here_within(line: &str, within: Duration) -> Result<String, String> {
    ask_at(&socket(), line, within)
}

/// The installer asks the new ctl whether it found an owner. The old
/// service still gets a plain status request. Only connect can establish
/// that nobody is listening, even if the service closes without a reply.
pub const OWNER_PROBE: &str = r#"{"do":"status","if_running":true}"#;

/// After start, the candidate ctl compares its executable with the one
/// serving this socket. Older services answer with ordinary status.
pub const READY_PROBE: &str = r#"{"do":"status","if_current":true}"#;

// The service may have opened the previous build before the link moved.
// /proc/self/exe still identifies that file after a rename or replacement.
fn executable() -> Option<Value> {
    use std::os::unix::fs::MetadataExt as _;
    let file = std::fs::metadata("/proc/self/exe").ok()?;
    Some(json!([file.dev(), file.ino()]))
}

/// `line` asked at the socket `path`, all of it (the connection, the asking,
/// the answer) within `within`: a service that is stuck takes no connection
/// once its queue is full, nor reads what it was sent.
fn ask_at(path: &Path, line: &str, within: Duration) -> Result<String, String> {
    let until = Instant::now() + within;
    let probe = line.trim() == OWNER_PROBE;
    let mut stream = match connect_by(path, until) {
        Ok(stream) => stream,
        Err(e) if probe && matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => return Ok("{\"running\":false}\n".into()),
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => return Err(LATE.into()),
        Err(e) => return Err(format!("Token Manager isn’t running here ({e}).")),
    };
    let asked = format!("{}\n", if probe { r#"{"do":"status"}"# } else { line.trim() });
    write_by(&mut stream, asked.as_bytes(), until)?;
    stream.set_nonblocking(false).map_err(|e| e.to_string())?;
    let said = read_said(&stream, left(until).ok_or(LATE)?)?;
    if probe || line.trim() == READY_PROBE {
        let status = serde_json::from_str::<Value>(&said).ok().filter(|reply| reply["accounts"].is_array()).ok_or("Token Manager here ended before it answered.")?;
        if probe {
            return Ok("{\"running\":true}\n".into());
        }
        let current = executable().is_some_and(|ours| ours == status["executable"]);
        return Ok(format!("{{\"current\":{current}}}\n"));
    }
    if said.trim().is_empty() { Err("Token Manager here ended before it answered.".into()) } else { Ok(format!("{said}\n")) }
}

/// Write a request or reply on a nonblocking control socket. A reader
/// that stops or takes one buffer at a time gets one deadline in all.
fn write_by(stream: &mut UnixStream, mut rest: &[u8], until: Instant) -> Result<(), String> {
    while !rest.is_empty() {
        left(until).ok_or(LATE)?;
        match stream.write(rest) {
            Ok(0) => return Err(ErrorKind::WriteZero.to_string()),
            Ok(n) => rest = &rest[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                use std::os::fd::AsRawFd as _;
                let mut socket = libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
                let ms = left(until).ok_or(LATE)?.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128);
                // SAFETY: poll has one writable entry and stream keeps its descriptor open.
                if unsafe { libc::poll(&mut socket, 1, ms as i32) } < 0 {
                    let e = std::io::Error::last_os_error();
                    if e.kind() != ErrorKind::Interrupted {
                        return Err(e.to_string());
                    }
                }
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

/// What is said of an asking its time ran out on.
const LATE: &str = "It didn’t answer in time.";

/// What is left till `until`: none where nothing is.
fn left(until: Instant) -> Option<Duration> {
    Some(until.saturating_duration_since(Instant::now())).filter(|left| !left.is_zero())
}

/// Connected to the socket `path` by `until`, or `WouldBlock`. (std's
/// `connect` waits for good where the listener's queue is full.)
fn connect_by(path: &Path, until: Instant) -> std::io::Result<UnixStream> {
    use std::os::{
        fd::{AsRawFd as _, FromRawFd as _},
        unix::ffi::OsStrExt as _,
    };
    // (std's own check that it fits, with the 0 that ends it.)
    std::os::unix::net::SocketAddr::from_pathname(path)?;
    // SAFETY: all zeros is an empty address.
    let mut to: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    to.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (to, byte) in to.sun_path.iter_mut().zip(path.as_os_str().as_bytes()) {
        *to = *byte as libc::c_char;
    }
    // SAFETY: a new socket, whose descriptor is the stream's alone.
    let stream = unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        UnixStream::from_raw_fd(fd)
    };
    loop {
        // (Linux ends a connect at the time the socket has for writing.)
        stream.set_write_timeout(Some(left(until).ok_or(ErrorKind::WouldBlock)?))?;
        // SAFETY: `to` is a whole address, and its size is given.
        if unsafe { libc::connect(stream.as_raw_fd(), (&raw const to).cast(), size_of::<libc::sockaddr_un>() as libc::socklen_t) } == 0 {
            // A blocking send can refill its timeout for each buffer it sends.
            stream.set_nonblocking(true)?;
            return Ok(stream);
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// The most one asking or answer on the control socket holds: every
/// account's sign-in carried, with room to spare. Longer is refused before
/// it's decoded (Astra's second review, 2026-11-28, #43).
pub const MOST_SAID: usize = 16 << 20;

/// How long an asking has to come whole.
const SAID_WITHIN: Duration = Duration::from_secs(30);

/// One line from `stream` (its newline left off): [`MOST_SAID`] bytes at
/// most, whole within `within` (each read waits what's left of it), or why
/// not. What follows the line, if anything, isn't read.
pub fn read_said(stream: &UnixStream, within: Duration) -> Result<String, String> {
    use std::io::Read as _;
    let until = Instant::now() + within;
    let mut said = Vec::new();
    let mut chunk = vec![0u8; 64 << 10];
    loop {
        stream.set_read_timeout(Some(left(until).ok_or(LATE)?)).map_err(|e| e.to_string())?;
        match (&mut &*stream).read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(end) = chunk[..n].iter().position(|&b| b == b'\n') {
                    said.extend_from_slice(&chunk[..end]);
                    break;
                }
                said.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => return Err(LATE.into()),
            Err(e) => return Err(e.to_string()),
        }
        if said.len() > MOST_SAID {
            return Err("What it said is longer than an asking is.".into());
        }
    }
    if said.len() > MOST_SAID {
        return Err("What it said is longer than an asking is.".into());
    }
    String::from_utf8(said).map_err(|_| "What it said isn’t text.".to_owned())
}

#[cfg(test)]
#[path = "test_child.rs"]
mod test_child;

#[cfg(test)]
mod tests;
