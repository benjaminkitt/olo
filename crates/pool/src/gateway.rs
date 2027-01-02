//! The gateway: how a request is served from the pool, on loopback. Claude
//! Code and Codex reach it through the proxy (`intercept`), as if talking
//! to their own hosts; the gateway's own HTTP server (`/claude/v1/…`,
//! `/codex/v1/…`, `/pool/status`) takes requests from clients pointed at
//! it by address too. Each request goes to the account the scheduler picks, with
//! that account's sign-in in place of the client's; a refused sign-in is
//! refreshed once, a rejection for quota moves to the next account, both
//! before any of the answer has been passed on. A request the network
//! failed (it changed under it, a cable pulled or Wi-Fi left, and its
//! connection was cut with the network that went; or there was none, or
//! no connection was made) is tried again on the network there is now,
//! once there's one, before any of the answer has been passed on: what the
//! client would do itself, without its wait. Anything else (a server
//! error, a broken stream) is passed back as it is, as the work upstream
//! may have happened: the client's own retries decide. Requests go out on
//! a client made for the network there is (`olo_net::PerNetwork`), so
//! after a change they use the new one, not idle connections on the old.
//! Answers stream through; only their usage counts are kept, never what
//! was asked or answered.

use olo_sync::Mutex;
use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{Path, RawQuery, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

mod hosted;
mod reports;
pub use hosted::{Synced, Taken, Took, same_account};

/// An answer to a single question about a reset. The token cannot be
/// used for another row, another reset or a different proposed change.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetConfirmation {
    pub account: String,
    pub token: String,
}

impl std::fmt::Debug for ResetConfirmation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResetConfirmation").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeError {
    Refused(String),
    Confirm(ResetConfirmation),
    /// A separate sign-in still belongs to the copy that resumes work.
    HandingOver,
    /// A reset still has this account in use.
    Claiming(String),
    /// The receiver changed its accounts and could still save them.
    TransferUncertain,
}

impl From<String> for ChangeError {
    fn from(why: String) -> Self {
        Self::Refused(why)
    }
}

impl std::fmt::Display for ChangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(why) => f.write_str(why),
            Self::HandingOver => f.write_str(STOPPING),
            Self::Claiming(_) => f.write_str(/* words */ "Token Manager is claiming a reset credit for this account. Try again when it’s done."),
            Self::Confirm(_) => f.write_str(/* words */ "This account has an unanswered reset request. Confirm before discarding it."),
            Self::TransferUncertain => f.write_str(/* words */ "Saving Token Manager’s accounts is taking longer than it should."),
        }
    }
}

impl std::error::Error for ChangeError {}

fn changed_reset() -> ChangeError {
    ChangeError::Refused(/* words */ "The reset request or account changed. Review the account and try again.".into())
}

use crate::{
    activity::{Activity, Direct, DirectUse},
    intercept::Route,
    model::{Account, BucketRefusal, ClearedScope, Credential, Outcome, Provider, RemoteClaim, RemoteClaimRecord, Request, Usage, Window, model_family, now, request_family, today},
    schedule,
    store::{Saved, Store},
    upstream::{self, Failure, Upstreams},
};

/// Where the gateway listens unless `OLO_POOL_PORT` says otherwise.
pub const PORT: u16 = 17891;

pub fn port() -> u16 {
    std::env::var("OLO_POOL_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(PORT)
}

/// A request served (for the window's activity list): never its content.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Served {
    pub account: String,
    pub account_id: String,
    pub provider: Provider,
    #[serde(flatten)]
    pub request: Request,
}

/// A request going through the pool now.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Open {
    pub id: u64,
    pub account: String,
    pub account_id: String,
    pub provider: Provider,
    pub model: String,
    pub client: String,
    /// When it was sent on (milliseconds since the epoch).
    pub started: i64,
    /// Sent to be answered from its account's usage credits (`pick_paid`):
    /// what's said spent now, for its model, never another's request on
    /// the same account (Astra's second review, 2026-11-28, #45).
    pub paid: bool,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// `work`, which blocks, done from async code: off the runtime's worker
/// where it has others (`block_in_place`), as it is where it hasn't (a
/// test's one thread, where `block_in_place` would panic).
pub(crate) fn blocking<T>(work: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(work),
        _ => work(),
    }
}

/// The program a request came from, by its user agent.
fn client_of(headers: &HeaderMap) -> String {
    let ua = headers.get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or("");
    let first = ua.split(['/', ' ']).next().unwrap_or("");
    match first {
        "claude-cli" | "claude-code" => "Claude Code".into(),
        f if f.starts_with("codex") => "Codex".into(),
        f if f.eq_ignore_ascii_case("antigravity") => "Antigravity".into(),
        "" => "Unknown".into(),
        f => f.chars().take(40).collect(),
    }
}

/// Everything the gateway and the window share.
#[derive(Default)]
pub struct Pool {
    /// A pool shown here over its control socket.
    pub(crate) remote_ownership: Option<crate::ownership::Status>,
    pub saved: Saved,
    /// The account lately serving each provider and model family.
    sticky: HashMap<(Provider, String), String>,
    /// Requests now going through each account.
    pub in_flight: HashMap<String, u32>,
    /// The latest requests, newest last.
    pub served: VecDeque<Served>,
    /// Requests going through now, oldest first.
    pub open: Vec<Open>,
    next_open: u64,
    /// Why the gateway isn't listening (or the accounts can't be
    /// opened), if so.
    pub error: Option<String>,
    /// Why the accounts couldn't be written into the vault the last time
    /// they were saved, if so: cleared once they are, and never the
    /// listener's `error` (Astra's review, 2026-11-28: a disk full for a
    /// while said "Gateway Stopped" for good).
    pub save_error: Option<String>,
    /// Each minute's requests by client, over the last day.
    pub activity: Activity,
    /// The saved accounts have been read (until then nothing is saved,
    /// so a keyring that isn't open yet can't cost them).
    pub loaded: bool,
    /// Records accepted from the previous copy while the keyring
    /// is locked. A restore never replays them onto its new rows.
    before_open: Option<BeforeOpen>,
    /// Records since the last snapshot, until the next copy starts.
    after_save: Option<String>,
    /// How many times opening them has failed (`error` says why): what a
    /// sign-in kept until they're open watches, so it says why they
    /// didn't open rather than "Opening…" for ever.
    pub open_tries: u64,
    /// Each account's latest confirmed reset. An observation from an older
    /// revision cannot put the account back at its former limit.
    resets: HashMap<String, u64>,
    /// A request from the previous copy may span several resets.
    /// Before the oldest known grant, the whole observation is stale.
    reset_cutoff: HashMap<String, i64>,
    recent_resets: HashMap<String, VecDeque<RecentReset>>,
    // Only the latest Sync can undo its own transfer. Receipts do not
    // cross a restart or appear in a snapshot.
    returns: HashMap<String, hosted::SyncReturn>,
    /// Last `reset_id` seen by this borrower from `(keeper, account)`.
    keeper_reset_id: HashMap<(String, String), String>,
    /// Accounts whose sign-in was just taken in and isn't in the vault yet
    /// (its first save, `Shared::write`), by the sign-in taken (a number
    /// of [`Pool::sign_ins`]'): never chosen for a request, told to clients
    /// as served, renewed or carried to a host meanwhile, so a refresh token
    /// a provider rotates is never one only memory has (Astra's review,
    /// 2026-11-28, #10: the pool ending before that save lost it, the old
    /// one spent). A save takes one out only if it's the sign-in that save
    /// wrote (Astra's second review, #2: a second taken in while the first
    /// was written was let out with the first).
    pub(crate) unsaved: HashMap<String, u64>,
    /// A token rotated here while the store is shared wins over its
    /// spent predecessor until this copy has saved the rotation.
    renewed_here: std::collections::HashSet<String>,
    /// How many sign-ins have been taken in (`unsaved`'s numbers).
    sign_ins: u64,
    /// Of `unsaved`, those a renewal or a quota read waited for: read as
    /// soon as they're saved.
    deferred: std::collections::HashSet<String>,
    /// Each account's identity's generation: moved on, under this lock, as
    /// it's signed in as another account, and checked under it by a quota
    /// read begun before, which then writes nothing of the old one's
    /// (Astra's review, 2026-11-28, #12). (Not its reset revision, which a
    /// request's tries go by: moved on, a request under way tried the
    /// account again with the new sign-in.)
    identities: HashMap<String, u64>,
    /// When each account was last signed in as another account here
    /// (milliseconds): what the copy handed over from saw of it before is
    /// the old one's ([`Late::Seen`]).
    identity_at: HashMap<String, i64>,
}

struct RecentReset {
    at: i64,
    credit: crate::model::ResetCredit,
    scope: ClearedScope,
}

impl Pool {
    fn finished(&mut self, served: Served) {
        self.activity.record(&served.request);
        let at = self.served.partition_point(|s| s.request.at <= served.request.at);
        self.served.insert(at, served);
        while self.served.len() > 50 {
            self.served.pop_front();
        }
    }

    fn record_reset(&mut self, id: &str, at: i64, credit: Option<&crate::model::ResetCredit>, scope: ClearedScope) {
        *self.resets.entry(id.to_owned()).or_default() += 1;
        // A recovered claim can predate one we have already settled.
        // Reports up to the account cutoff are already stale.
        if self.reset_cutoff.get(id).is_some_and(|&cutoff| at <= cutoff) {
            return;
        }
        let Some(credit) = credit else {
            // Older vaults kept the request and grant IDs but no scope.
            self.reset_cutoff.insert(id.to_owned(), at);
            if let Some(history) = self.recent_resets.get_mut(id) {
                history.retain(|r| r.at > at);
            }
            return;
        };
        // Only the latest reset of the same limits affects a late report.
        // Receipt IDs and the order in which limits arrive can both vary.
        let mut credit = crate::model::ResetCredit { clears: credit.clears.clone(), gives_back_weekly: credit.gives_back_weekly, ..Default::default() };
        let mut scope = ClearedScope { reset_id: String::new(), ..scope };
        for names in [&mut credit.clears, &mut scope.cleared_windows, &mut scope.cleared_models] {
            names.sort_unstable();
            names.dedup();
        }
        let history = self.recent_resets.entry(id.to_owned()).or_default();
        if let Some(i) = history.iter().position(|r| r.credit == credit && r.scope == scope) {
            if history[i].at >= at {
                return;
            }
            history.remove(i);
        }
        if history.len() == 8
            && let Some(oldest) = history.front()
        {
            let cutoff = oldest.at.min(at);
            self.reset_cutoff.insert(id.to_owned(), cutoff);
            history.retain(|r| r.at > cutoff);
            if at == cutoff {
                return;
            }
        }
        let index = history.partition_point(|r| r.at <= at);
        history.insert(index, RecentReset { at, credit, scope });
    }

    pub fn account(&self, id: &str) -> Option<&Account> {
        self.saved.accounts.iter().find(|a| a.id == id)
    }
    pub fn account_mut(&mut self, id: &str) -> Option<&mut Account> {
        self.saved.accounts.iter_mut().find(|a| a.id == id)
    }
    fn reset_revision(&self, id: &str) -> u64 {
        self.resets.get(id).copied().unwrap_or(0)
    }

    /// Account `id`'s identity's generation (`identities`).
    fn identity(&self, id: &str) -> u64 {
        self.identities.get(id).copied().unwrap_or(0)
    }

    /// Whether what was begun with account `id` at its reset `revision`
    /// and `identity` is still of it: neither reset nor signed in as
    /// another account since (Astra's second review, #10: an answer of the
    /// old account's put its limits, or its usage credits, on the new one's).
    fn still(&self, id: &str, revision: u64, identity: u64) -> bool {
        self.reset_revision(id) == revision && self.identity(id) == identity
    }

    /// Whether account `a` has a sign-in the pool can use: one, and in the
    /// vault (`unsaved`). What chooses an account for a request, what says
    /// whether the pool serves a provider, and what's told of its spare
    /// allowance all go by this (Astra's second review, #27: one just taken
    /// in was told as served, and its requests then had no account).
    fn usable(&self, a: &Account) -> bool {
        // (Never while the vault isn't open, opened again after a restore
        // included: the rows there may be the ones before; Astra's third
        // review, 2026-11-29, #14.)
        // (Nor one whose sign-in went to another pool, `Account::kept_on`:
        // that pool renews it, and two never do; `hosted`.)
        self.loaded && a.kept_on.is_none() && self.saved.credentials.contains_key(&a.id) && !self.unsaved.contains_key(&a.id)
    }

    // Renewal and network retries can outlast a change of account, a pause
    // or another request's refusal. Check the same limits as the picker
    // before sending with the sign-in we obtained. A new login on
    // the same account also needs its own request body and cookies.
    fn can_dispatch(&self, id: &str, identity: u64, login: i64, provider: Provider, family: &str, paid: bool) -> bool {
        self.identity(id) == identity
            && self.account(id).filter(|a| a.login == login).is_some_and(|a| {
                if paid { !self.saved.never_credits && schedule::paid_for(a, provider, family, now(), self.usable(a)) } else { schedule::eligible(a, provider, family, now(), self.usable(a)) }
            })
    }

    fn pick<'a>(&'a self, provider: Provider, family: &str, sticky: Option<&str>, tried: &HashMap<String, u64>, reconsider: &[String]) -> Option<&'a Account> {
        schedule::pick(&self.saved.accounts, provider, family, sticky, now(), &[], |a| self.usable(a) && (reconsider.contains(&a.id) || tried.get(&a.id) != Some(&self.reset_revision(&a.id))))
    }

    /// The account to use when none has allowance left and no reset
    /// could be claimed: one its provider answers from usage credits
    /// (`schedule::pick_paid`), of those not tried for this request.
    fn pick_paid<'a>(&'a self, provider: Provider, family: &str, sticky: Option<&str>, tried: &HashMap<String, u64>) -> Option<&'a Account> {
        schedule::pick_paid(&self.saved.accounts, provider, family, sticky, now(), |a| self.usable(a) && tried.get(&a.id) != Some(&self.reset_revision(&a.id)))
    }

    pub fn busy(&self, id: &str) -> bool {
        self.in_flight.get(id).is_some_and(|&n| n > 0)
    }
}

fn provider_index(p: Provider) -> usize {
    match p {
        Provider::Claude => 0,
        Provider::Codex => 1,
        Provider::Antigravity => 2,
    }
}

/// The gateway's state, shared with the app.
/// What the saver's told (`touch`, `noted`, `flush`).
enum Save {
    /// Something of the accounts changed: written a moment later.
    Now,
    /// A request's bookkeeping (when used, what it used): written with the
    /// next save, or `USAGE_EVERY` after the first such at the latest.
    Later,
    /// Write what's waiting now, then say so (before a handover).
    Flush(std::sync::mpsc::Sender<()>),
    /// Write what's waiting now, then say how that went: a sign-in's
    /// only copy is let go once it's in the vault ([`Shared::keep`]).
    Kept(std::sync::mpsc::Sender<Result<(), String>>),
    /// Acknowledge earlier work without requesting a write.
    #[cfg(test)]
    Checked(std::sync::mpsc::Sender<()>),
}

// A barrier with no snapshot waits for the initial read and any
// periodic write. The same worker publishes the handover snapshot.
struct ActivityWrite {
    snapshot: Option<Activity>,
    done: std::sync::mpsc::Sender<()>,
}

// The saver runs one batch at a time. A renewal or a direct write can
// run beside it. Count them from before the provider spends a token, or
// the writer takes the file lock, until the new state is saved or queued.
#[derive(Default)]
struct Writes {
    revision: u64,
    active: usize,
    finishing: bool,
    closed: bool,
    // A handover or service stop keeps Activity through the last vault snapshot.
    activity: Option<Activity>,
    resume_sign_ins: Vec<Box<dyn FnOnce() + Send>>,
    // The pipe can close before the reader finishes its last record.
    predecessor: Option<std::thread::JoinHandle<()>>,
}

impl Writes {
    fn snapshot(&mut self, pool: &mut Pool) {
        if self.finishing {
            // A second snapshot already includes the earlier responses.
            // Only later turns travel to the successor by pipe.
            pool.after_save = Some(String::new());
            if let Some(activity) = &mut self.activity
                && pool.activity.dirty
            {
                pool.activity.prune(now());
                *activity = pool.activity.clone();
            }
        }
    }
}

struct Writer<'a>(&'a Shared);

const STOPPING: &str = /* words */ "Token Manager is stopping.";
/// No vault is open, or the open one isn’t the file at its path any more.
pub(crate) const CLOSED: &str = /* words */ "Token Manager’s accounts aren’t open.";

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        let mut writes = self.0.writes.lock().unwrap();
        writes.active -= 1;
        if writes.active == 0 && writes.finishing {
            self.0.idle.notify_all();
        }
    }
}

/// Keep writers out between the last save and starting the next copy.
/// A failed start gives the running copy its writers back.
pub struct LastSave {
    shared: Arc<Shared>,
    stopped: bool,
}

impl Drop for LastSave {
    fn drop(&mut self) {
        // Keep the same order as a response finishing under the pool
        // lock. A later response must follow the saved ones on the pipe.
        let mut pool = self.shared.pool.lock().unwrap();
        let late = pool.after_save.take().unwrap_or_default();
        let mut writes = self.shared.writes.lock().unwrap();
        writes.finishing = false;
        writes.activity = None;
        if writes.closed && !self.stopped {
            // After handover, a request already in flight can still
            // renew its own sign-in under the shared file lock.
            writes.closed = false;
            if self.shared.drain.retired() {
                for line in late.lines() {
                    self.shared.forward(line);
                }
            } else {
                // Include bookkeeping that arrived while spawn failed.
                let _ = self.shared.save.send(Save::Now);
            }
        }
        let pending = std::mem::take(&mut writes.resume_sign_ins);
        self.shared.idle.notify_all();
        drop(writes);
        drop(pool);
        if !self.shared.drain.retired() {
            for resume in pending {
                resume();
            }
        }
    }
}

/// The longest a request's bookkeeping waits to be written (Ben's pool,
/// 2026-11-15: each request asked for two saves, so with agents at work
/// the sealed file was written more than once a second, 38 times in 30 s:
/// disk, sealing, and a wake for everything watching the config folder).
pub const USAGE_EVERY: Duration = Duration::from_secs(30);

/// What a sign-in says of its account, set with it as it's signed in again
/// ([`Shared::reauth_as`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SignedInAs {
    pub email: Option<String>,
    pub plan: Option<String>,
    /// Claude's organization.
    pub org: Option<String>,
    /// Signed in apart from the client's own sign-in (`Account::separate`).
    pub separate: bool,
}

/// An account or sign-in and whether its requests can wait indefinitely between events.
type ClientKey = (String, bool);
type AccountClient = Arc<olo_net::PerNetwork<reqwest::Client>>;

pub struct Shared {
    // Each running pool issues its own confirmations. A restart,
    // including a handover, requires a fresh decision.
    confirmation_key: std::sync::OnceLock<[u8; 32]>,
    pub pool: Mutex<Pool>,
    store: Mutex<Option<Store>>,
    pub(crate) writers: crate::ownership::managed::Writers,
    /// The HTTP client for the network there is now.
    http: olo_net::PerNetwork<reqwest::Client>,
    up: Upstreams,
    reports: reports::Reports,
    /// One refresh at a time per account.
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// One profile/project discovery at a time per account.
    profile_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Whether this pool reads/deletes per-account capture files on disk
    /// (`false` for in-memory test pools so they never touch `~/.local/state`).
    capture_disk: bool,
    save: std::sync::mpsc::Sender<Save>,
    activity_writer: std::sync::OnceLock<std::sync::mpsc::Sender<ActivityWrite>>,
    writes: Mutex<Writes>,
    idle: olo_sync::Condvar,
    changed: Box<dyn Fn() + Send + Sync>,
    runtime: Mutex<Option<tokio::runtime::Handle>>,
    /// Make the sealed store when there's first something to keep.
    lazy: bool,
    /// When each account's quota is next read on its own, and how long
    /// the provider last made it wait (a 429 doubles it).
    due: Mutex<HashMap<String, (i64, i64)>>,
    /// When each account's reset credits are next read.
    credits_due: Mutex<HashMap<String, i64>>,
    /// When each account's reset credits were last read (or tried on exhaustion),
    /// to avoid hammering the provider during a burst of 429s.
    credits_fetched: Mutex<HashMap<String, i64>>,
    /// What is under way, for an upgrade to wait for (`drain`).
    pub drain: crate::drain::Drain,
    /// The clients the person turned the pool off for, still pointed at
    /// its proxy (`clients::set`): their requests pass straight through.
    paused: [std::sync::atomic::AtomicBool; 3],
    /// What opens the app's window when asked over the gateway
    /// (`/pool/open`: a launch that found no copy taking launches, while
    /// this one serves).
    opener: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// Each account's capture, read once (None: it has none yet), kept as
    /// the pool makes another; and how often each account has left the
    /// pool or signed in again, so a capture made before isn't kept.
    captures: Mutex<HashMap<String, Option<Arc<crate::capture::Capture>>>>,
    captures_gen: Mutex<HashMap<String, u64>>,
    jars: Mutex<HashMap<String, crate::likeness::Jar>>,
    /// The account whose client is being captured now (`capture`), for
    /// the window and agents; whether a capture runs, and whether one more
    /// was asked for meanwhile (1: what's due, 2: every account).
    capturing: Mutex<Option<String>>,
    /// Each account's own HTTP client (`client_for`), and the latest few
    /// sign-ins' own whose requests pass through (`own_client`).
    clients: Mutex<HashMap<ClientKey, AccountClient>>,
    own_clients: Mutex<std::collections::VecDeque<(ClientKey, AccountClient)>>,
    /// Each account's own HTTP/1.1 connections to Claude, for requests
    /// passed on exactly as they came (`relay`).
    exact: Arc<crate::relay::Exact>,
    /// Whether a capture runs, and what was asked for meanwhile (0:
    /// nothing, 1: what's due, 2: every account): one lock, so an ask
    /// never falls between a run's last look and its end.
    capture_state: std::sync::Mutex<(bool, u8)>,
    /// This pool is a Rex host's (`hosted`): it serves through its proxy
    /// alone, never by address.
    hosted: std::sync::atomic::AtomicBool,
    /// The pool is turned off whole (`hosted::Shared::set_off`): every
    /// client's requests pass straight through.
    off: std::sync::atomic::AtomicBool,
    /// Monotonic generation per account bumped on capture install and sign-in
    /// replacement/removal so stale async reads cannot overwrite newer state.
    sync_gen: Mutex<HashMap<String, u64>>,
    /// Per-account `(next_issued, last_committed)` read sequence numbers so an
    /// older concurrent quota/credit read cannot overwrite a newer completed one.
    sync_seq: Mutex<HashMap<String, (u64, u64)>>,
    /// Throttle failed `/api/oauth/profile` lookups during background sync.
    profile_tried: Mutex<HashMap<String, i64>>,
    /// The thread opening the vault while it can't be opened yet (the
    /// keyring shut), woken to try again at once ([`Shared::open_again`]).
    vault_opener: Mutex<Option<std::thread::Thread>>,
    /// Whether that thread is at work: a reopen asked meanwhile wakes it,
    /// never starts a second (Neon's third review, 2026-11-29, #10).
    opening: std::sync::atomic::AtomicBool,
    /// Counts what changes here that a window shows (`changed`): what a
    /// watch on the control socket waits on (`host::Ask::Watch`), so that
    /// whoever shows this pool from elsewhere hears of a change without
    /// asking over and over.
    seen: tokio::sync::watch::Sender<u64>,
    /// How this pool's service starts again when asked to
    /// (`Shared::on_restart`): a desktop's app's own way, a copy of itself
    /// that takes over while this one finishes.
    restarter: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Actual TCP port the gateway bound to (useful when launched with port 0).
    bound_port: std::sync::atomic::AtomicU16,
    /// Asynchronous TLS proxy readiness (separate from gateway bind so CA
    /// initialization never blocks the UI looper, while `olo-pool-host` can
    /// await it before configuring clients).
    proxy_ready: (std::sync::Mutex<ProxyReady>, std::sync::Condvar),
    /// The pool itself, for what a save sets going (`saved_sign_ins`).
    me: std::sync::OnceLock<std::sync::Weak<Shared>>,
}

#[derive(Debug, Clone, Default)]
pub struct ProxyReady {
    pub finished: bool,
    pub proxy_ok: bool,
    pub error: Option<String>,
}

/// How often an account's quota is read while nothing asks for it (its
/// answers' headers keep it current meanwhile), and its credits.
const SYNC_EVERY: i64 = 5 * 60;
const CREDITS_EVERY: i64 = 30 * 60;
/// The longest wait after the provider asks the pool to slow down.
const SYNC_BACKOFF_MAX: i64 = 30 * 60;
/// How near a bucket's reset is to the time of a refusal for the refusal
/// to be the bucket's (seconds), and how far it moves and is still the
/// same period's (Google's two clocks for one reset differ by seconds).
const BUCKET_SAME: u64 = 900;

/// The window that shows a refusal of `family` alone (none: of every
/// model) until `until`: spent, named `model:<family>` (`quota`).
fn refusal_window(family: &str, until: i64) -> Window {
    if family.is_empty() {
        Window { name: "quota".to_owned(), label: "Quota".to_owned(), used: 100.0, resets_at: Some(until), models: Vec::new() }
    } else {
        Window { name: format!("model:{family}"), label: family.to_owned(), used: 100.0, resets_at: Some(until), models: vec![family.to_owned()] }
    }
}

/// A refusal kept on an account (`Shared::keep_agy_refusal`), as the copy
/// at work is told it (`Late::Seen`): the window it marked or made, and
/// the account's cooldown, a model's, or a bucket's refusal.
type KeptRefusal = (Vec<Window>, Option<i64>, Option<(String, i64)>, Option<(String, BucketRefusal)>);

impl Shared {
    /// The TCP port this gateway actually bound to (or 0 if not listening).
    pub fn bound_port(&self) -> u16 {
        self.bound_port.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Wait until asynchronous CA + TLS proxy initialization has settled (or
    /// `timeout` elapses), returning which providers' proxy paths are ready.
    pub fn wait_proxy_ready(&self, timeout: Duration) -> ProxyReady {
        let (lock, cv) = &self.proxy_ready;
        let deadline = std::time::Instant::now() + timeout;
        let mut st = lock.lock().unwrap();
        while !st.finished {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            if rem.is_zero() {
                break;
            }
            let (next, res) = cv.wait_timeout(st, rem).unwrap();
            st = next;
            if res.timed_out() {
                break;
            }
        }
        st.clone()
    }

    fn set_proxy_ready(&self, ready: ProxyReady) {
        let (lock, cv) = &self.proxy_ready;
        *lock.lock().unwrap() = ready;
        cv.notify_all();
    }

    /// `store`: where changes are saved (None: kept in memory, for tests);
    /// `changed` is called (from any thread) when there is something new
    /// to show.
    pub fn new(saved: Saved, store: Option<Store>, up: Upstreams, changed: impl Fn() + Send + Sync + 'static) -> Arc<Shared> {
        Shared::make(saved, store, up, false, changed)
    }

    /// The pool as the app runs it: its accounts read from the sealed
    /// store on a worker thread (again every 30 s while the keyring
    /// isn't open), the gateway listening on `port`.
    pub fn launch(port: u16, changed: impl Fn() + Send + Sync + 'static) -> Arc<Shared> {
        // (Its meters written for Deskbar's widgets as they change.)
        let (changed, meters) = crate::meters::and_written(changed);
        let shared = Shared::make(Saved::default(), None, Upstreams::from_env(), true, changed);
        crate::meters::start(&shared, meters);
        // The clients turned off, and the pool itself, before the proxy
        // takes a request.
        for p in Provider::SERVED {
            shared.set_paused(p, crate::clients::paused(p));
        }
        shared.off.store(crate::clients::off(), std::sync::atomic::Ordering::SeqCst);
        shared.start_activity(crate::activity::path());
        Shared::open_vault(&shared);
        if let Err(e) = start(shared.clone(), port) {
            tracing::warn!("pool: {e}");
        }
        shared
    }

    fn start_activity(self: &Arc<Self>, path: std::path::PathBuf) {
        let (send, writes) = std::sync::mpsc::channel::<ActivityWrite>();
        if self.activity_writer.set(send).is_err() {
            return;
        }
        let weak = Arc::downgrade(self);
        if let Err(e) = std::thread::Builder::new().name("pool-activity".into()).spawn(move || {
            let loaded = Activity::load_from(&path);
            match weak.upgrade() {
                Some(s) => {
                    let mut p = s.pool.lock().unwrap();
                    // (Any counted meanwhile go in with it.)
                    let since = std::mem::replace(&mut p.activity, loaded);
                    p.activity.dirty |= since.dirty;
                    for notice in since.direct {
                        p.activity.note_direct(notice);
                    }
                    p.activity.merge_minutes(since.minutes);
                }
                None => return,
            }
            let minute = Duration::from_secs(60);
            let mut next = std::time::Instant::now() + minute;
            loop {
                match writes.recv_timeout(next.saturating_duration_since(std::time::Instant::now())) {
                    Ok(ActivityWrite { snapshot, done }) => {
                        if let Some(mut activity) = snapshot
                            && let Err(e) = activity.save_to(&path)
                        {
                            tracing::warn!("pool: couldn’t keep its activity: {e}");
                        }
                        let _ = done.send(());
                        continue;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => next = std::time::Instant::now() + minute,
                }
                let Some(s) = weak.upgrade() else { return };
                let mut activity = {
                    let mut p = s.pool.lock().unwrap();
                    if s.drain.retired() || s.writes.lock().unwrap().finishing {
                        continue;
                    }
                    p.activity.prune(now());
                    if !p.activity.dirty {
                        continue;
                    }
                    let snapshot = p.activity.clone();
                    p.activity.dirty = false;
                    snapshot
                };
                if let Err(e) = activity.save_to(&path) {
                    s.pool.lock().unwrap().activity.dirty = true;
                    tracing::warn!("pool: couldn’t keep its activity: {e}");
                }
            }
        }) {
            tracing::warn!("pool: couldn’t start the activity writer: {e}");
        }
    }

    fn activity_settled(&self, snapshot: Option<Activity>, within: Duration) -> bool {
        let Some(writer) = self.activity_writer.get() else { return true };
        let (done, wait) = std::sync::mpsc::channel();
        if writer.send(ActivityWrite { snapshot, done }).is_err() {
            return true;
        }
        !matches!(wait.recv_timeout(within), Err(std::sync::mpsc::RecvTimeoutError::Timeout))
    }

    /// The vault opened on a thread of its own (blocks on the keyring),
    /// tried again every 30 s, or at once when the keyring was just
    /// unlocked (`open_again`), until it opens: its accounts the pool's then.
    fn open_vault(shared: &Arc<Shared>) {
        if shared.opening.swap(true, std::sync::atomic::Ordering::SeqCst) {
            shared.open_again();
            return;
        }
        let s = shared.clone();
        let opening = std::thread::Builder::new().name("pool-open".into()).spawn(move || {
            loop {
                // (Looked at and opened under the store's lock, as
                // Preferences puts a backup back under it: never a key read
                // before a restore and a sidecar after; Astra's third
                // review, 2026-11-29, #12.)
                let held = match s.store_lock() {
                    Ok(held) => held,
                    Err(e) => {
                        {
                            let mut p = s.pool.lock().unwrap();
                            p.error = Some(e);
                            p.open_tries += 1;
                        }
                        s.say_changed();
                        std::thread::park_timeout(Duration::from_secs(30));
                        continue;
                    }
                };
                // (Nothing kept yet only where that's known: a folder that
                // can't be looked in now is tried again, never taken for
                // an empty pool, whose first save would write over the
                // vault; Astra's second review, 2026-11-28, #14.)
                match crate::store::kept_at(&crate::store::path()) {
                    Ok(false) => {
                        drop(held);
                        s.take_opened(None, Saved::default());
                        break;
                    }
                    Ok(true) => {}
                    Err(e) => {
                        {
                            let mut p = s.pool.lock().unwrap();
                            p.error = Some(format!(/* words */ "Token Manager’s folder can’t be read: {e}"));
                            p.open_tries += 1;
                        }
                        s.say_changed();
                        std::thread::park_timeout(Duration::from_secs(30));
                        continue;
                    }
                }
                match Store::open() {
                    Ok((store, saved)) => {
                        drop(held);
                        s.take_opened(Some(store), saved);
                        break;
                    }
                    Err(e) => {
                        drop(held);
                        {
                            let mut p = s.pool.lock().unwrap();
                            p.error = Some(e);
                            p.open_tries += 1;
                        }
                        s.say_changed();
                    }
                }
                // (Again in 30 s, or at once when the keyring was just
                // unlocked: `open_again`.)
                std::thread::park_timeout(Duration::from_secs(30));
            }
            s.opening.store(false, std::sync::atomic::Ordering::SeqCst);
            s.say_changed();
            s.sync_soon(None);
            // (Open: the hosts carried what's here now, nothing carried to
            // them before it was; Astra's second review, #1.)
        });
        match opening {
            Ok(t) => *shared.vault_opener.lock().unwrap() = Some(t.thread().clone()),
            Err(_) => shared.opening.store(false, std::sync::atomic::Ordering::SeqCst),
        }
    }

    /// The vault just opened (`store`, what it holds `saved`), the pool's
    /// from now, and nothing of what was live before kept for its rows:
    /// sign-ins waiting on a save, stickiness, reset history, the timers of
    /// reads, captures, cookies and connections; each row's identity moved
    /// on, so whatever was begun before writes nothing on it, a row put back
    /// under the same id included (Astra's and Neon's third reviews,
    /// 2026-11-29, #14 and #10: after a restore the old rows' state stayed,
    /// and a request begun before wrote A's quota on the restored B).
    fn take_opened(&self, store: Option<Store>, mut saved: Saved) {
        if let Some(store) = store {
            *self.store.lock().unwrap() = Some(store);
        }
        // (What a build that shared accounts between a desktop's pool and
        // its hosts' kept of that: `hosted`.)
        let elsewhere = Shared::settle_sharing(&mut saved);
        if elsewhere > 0 {
            tracing::info!("pool: {elsewhere} account(s) have their sign-in kept on another computer’s Token Manager: not used here until signed in here again");
        }
        let mut dormant = false;
        let mut booked = false;
        let ids: Vec<String> = {
            let mut p = self.pool.lock().unwrap();
            let mut ids: Vec<String> = p.saved.accounts.iter().chain(saved.accounts.iter()).map(|a| a.id.clone()).collect();
            ids.sort();
            ids.dedup();
            p.saved = saved;
            p.loaded = true;
            // (An account the pool no longer serves, left in the vault: it is
            // dormant, and the person is told once.)
            if p.saved.accounts.iter().any(|a| !a.provider.is_served()) {
                dormant = true;
            }
            if p.error.as_deref().is_some_and(|e| !e.starts_with("Can’t listen")) {
                p.error = None;
            }
            p.unsaved.clear();
            p.renewed_here.clear();
            p.deferred.clear();
            p.sticky.clear();
            p.resets.clear();
            p.reset_cutoff.clear();
            p.recent_resets.clear();
            p.returns.clear();
            p.keeper_reset_id.clear();
            let early = p.before_open.take();
            let at = now_ms();
            for id in &ids {
                *p.identities.entry(id.clone()).or_default() += 1;
                // Opening the same vault for the first time preserves
                // the sign-in. A restore replaces it, even for the same ID.
                let since = if early.is_some() { p.account(id).map_or(at, |a| a.login) } else { at };
                p.identity_at.insert(id.clone(), since);
            }
            if let Some(early) = early {
                for late in early.records {
                    booked |= Self::apply_late(&mut p, late);
                }
                let _ = early.ready.send(());
            }
            ids
        };
        self.due.lock().unwrap().clear();
        self.credits_due.lock().unwrap().clear();
        self.credits_fetched.lock().unwrap().clear();
        self.profile_tried.lock().unwrap().clear();
        self.captures.lock().unwrap().clear();
        self.jars.lock().unwrap().clear();
        self.clients.lock().unwrap().clear();
        for id in &ids {
            self.bump_sync_gen(id);
        }
        if booked {
            self.noted();
        }
        if dormant {
            tracing::info!("pool: an Antigravity account is in the vault from a build that served it: left there, never used (Token Manager serves Claude Code and Codex)");
        }
    }

    /// The vault put back from a backup since this pool opened it
    /// (`store::RESTORED`): what it holds now opened again, with the key the
    /// keyring has now, this pool's own never saved over it with the key it
    /// opened before (Astra's second review, 2026-11-28, #17).
    fn reopen(&self) {
        let Some(me) = self.me.get().and_then(std::sync::Weak::upgrade) else { return };
        tracing::info!("pool: its accounts were put back from a backup: opened again");
        {
            let mut p = me.pool.lock().unwrap();
            p.loaded = false;
            p.open_tries = 0;
        }
        *me.store.lock().unwrap() = None;
        me.say_changed();
        Shared::open_vault(&me);
    }

    fn make(mut saved: Saved, store: Option<Store>, up: Upstreams, lazy: bool, changed: impl Fn() + Send + Sync + 'static) -> Arc<Shared> {
        // Ensure rustls's post-quantum aws-lc-rs default provider is active
        // before any lazy reqwest client (or test helper) initializes TLS.
        olo_pqc::tls::install_default();
        // (However its accounts come to it: what a build that shared them
        // between pools kept of that is dropped, `hosted`.)
        Shared::settle_sharing(&mut saved);
        let (tx, rx) = std::sync::mpsc::channel::<Save>();
        let http = olo_net::PerNetwork::new(new_client);
        let capture_disk = lazy || store.is_some();
        let shared = Arc::new(Shared {
            confirmation_key: Default::default(),
            pool: Mutex::new(Pool { saved, loaded: !lazy, ..Default::default() }),
            store: Mutex::new(store),
            writers: Default::default(),
            http,
            up,
            reports: reports::Reports::default(),
            locks: Mutex::new(HashMap::new()),
            profile_locks: Mutex::new(HashMap::new()),
            capture_disk,
            save: tx,
            activity_writer: Default::default(),
            writes: Mutex::new(Writes::default()),
            idle: olo_sync::Condvar::new(),
            changed: Box::new(changed),
            runtime: Mutex::new(None),
            lazy,
            due: Mutex::new(HashMap::new()),
            credits_due: Mutex::new(HashMap::new()),
            credits_fetched: Mutex::new(HashMap::new()),
            drain: Default::default(),
            paused: Default::default(),
            opener: Mutex::new(None),
            captures: Mutex::new(HashMap::new()),
            captures_gen: Mutex::new(HashMap::new()),
            jars: Mutex::new(HashMap::new()),
            capturing: Mutex::new(None),
            clients: Mutex::new(HashMap::new()),
            own_clients: Mutex::new(std::collections::VecDeque::new()),
            exact: Default::default(),
            capture_state: std::sync::Mutex::new((false, 0)),
            hosted: Default::default(),
            off: Default::default(),
            sync_gen: Mutex::new(HashMap::new()),
            sync_seq: Mutex::new(HashMap::new()),
            profile_tried: Mutex::new(HashMap::new()),
            vault_opener: Mutex::new(None),
            opening: std::sync::atomic::AtomicBool::new(false),
            seen: tokio::sync::watch::channel(0).0,
            restarter: Mutex::new(None),
            bound_port: std::sync::atomic::AtomicU16::new(0),
            proxy_ready: (std::sync::Mutex::new(ProxyReady::default()), std::sync::Condvar::new()),
            me: std::sync::OnceLock::new(),
        });
        let _ = shared.me.set(Arc::downgrade(&shared));
        // What the copy it took over from finishes after the handover,
        // booked here, where it's saved.
        shared.follow_predecessor();
        // Saving off every async and UI thread, a batch at a time: what
        // changed of the accounts a moment after, a request's bookkeeping
        // with it or `USAGE_EVERY` on at the latest, all of it at a flush.
        let weak = Arc::downgrade(&shared);
        let _ = std::thread::Builder::new().name("pool-save".into()).spawn(move || {
            let mut later: Option<std::time::Instant> = None;
            loop {
                let got = match later {
                    Some(t) => match rx.recv_timeout(t.saturating_duration_since(std::time::Instant::now())) {
                        Ok(m) => Some(m),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    },
                    None => match rx.recv() {
                        Ok(m) => Some(m),
                        Err(_) => break,
                    },
                };
                let (mut flushed, mut kept) = (Vec::new(), Vec::new());
                match got {
                    Some(Save::Later) => {
                        later.get_or_insert_with(|| std::time::Instant::now() + USAGE_EVERY);
                        continue;
                    }
                    #[cfg(test)]
                    Some(Save::Checked(done)) => {
                        let _ = done.send(());
                        continue;
                    }
                    Some(Save::Now) => std::thread::sleep(Duration::from_millis(300)),
                    Some(Save::Flush(done)) => flushed.push(done),
                    Some(Save::Kept(done)) => kept.push(done),
                    None => {}
                }
                while let Ok(m) = rx.try_recv() {
                    match m {
                        #[cfg(test)]
                        Save::Checked(done) => flushed.push(done),
                        Save::Flush(done) => flushed.push(done),
                        Save::Kept(done) => kept.push(done),
                        Save::Now | Save::Later => {}
                    }
                }
                later = None;
                let Some(s) = weak.upgrade() else { break };
                let written = save_once(&s);
                drop(s);
                for done in flushed {
                    let _ = done.send(());
                }
                for done in kept {
                    let _ = done.send(written.clone());
                }
            }
        });
        shared
    }

    fn enqueue(&self, save: Save) -> Result<(), String> {
        let mut writes = self.writes.lock().unwrap();
        if writes.closed {
            return Err(STOPPING.into());
        }
        // Usage joins the next snapshot. If it forced another save,
        // a steady stream of requests could prevent Stop or Upgrade.
        if !matches!(save, Save::Later) {
            writes.revision = writes.revision.wrapping_add(1);
        }
        self.save.send(save).map_err(|_| /* words */ "Token Manager’s saver has stopped.".to_owned())
    }

    fn writer(&self) -> Result<Writer<'_>, String> {
        let mut writes = self.writes.lock().unwrap();
        if writes.closed {
            return Err(STOPPING.into());
        }
        writes.active += 1;
        writes.revision = writes.revision.wrapping_add(1);
        Ok(Writer(self))
    }

    /// Existing requests can renew a sign-in after retirement. Only
    /// the copy still serving new requests can accept account changes.
    fn editing(&self) -> Result<Writer<'_>, String> {
        let writer = self.writer()?;
        if self.drain.retired() {
            return Err(STOPPING.into());
        }
        Ok(writer)
    }

    /// Wait for a successful save with no newer work. Hold the returned
    /// guard until this copy retires or the new one fails to start.
    pub fn last_save(&self, within: Duration) -> Result<LastSave, String> {
        // A third copy can only receive records from this one. Wait
        // for the previous copy and its reader before handing over.
        if self.drain.overlapping() || self.writes.lock().unwrap().predecessor.as_ref().is_some_and(|reader| !reader.is_finished()) {
            return Err(/* words */ "Wait for the last change to finish, then try again.".into());
        }
        self.finish_saving(within)
    }

    fn finish_saving(&self, within: Duration) -> Result<LastSave, String> {
        let end = std::time::Instant::now() + within;
        let left = || end.saturating_duration_since(std::time::Instant::now());
        let late = || "Token Manager couldn’t finish saving its accounts in time.".to_owned();
        let writes = self.writes.lock().unwrap();
        let (mut writes, _) = self.idle.wait_timeout_while(writes, left(), |w| w.finishing).unwrap();
        if writes.closed || self.drain.retired() {
            return Err("Token Manager has already stopped.".into());
        }
        if writes.finishing {
            return Err(late());
        }
        // The desktop keeps the guard across the kit's exec callbacks.
        let shared = self.me.get().and_then(std::sync::Weak::upgrade).ok_or("Token Manager has already stopped.")?;
        writes.finishing = true;
        let with_activity = self.activity_writer.get().is_some();
        writes.activity = with_activity.then(Activity::default);
        drop(writes);
        let last = LastSave { shared, stopped: false };
        // The periodic writer checks finishing before taking another copy.
        // Wait off the locks for its initial load or last pending write.
        if with_activity && !self.activity_settled(None, left()) {
            return Err(late());
        }
        loop {
            let writes = self.writes.lock().unwrap();
            let (writes, _) = self.idle.wait_timeout_while(writes, left(), |w| w.active != 0).unwrap();
            if writes.active != 0 {
                return Err(late());
            }
            let revision = writes.revision;
            let (tx, rx) = std::sync::mpsc::channel();
            self.save.send(Save::Kept(tx)).map_err(|_| /* words */ "Token Manager’s saver has stopped.".to_owned())?;
            drop(writes);
            rx.recv_timeout(left()).map_err(|_| late())??;
            let mut writes = self.writes.lock().unwrap();
            if left().is_zero() {
                return Err(late());
            }
            if writes.revision == revision {
                writes.closed = true;
                let activity = writes.activity.take();
                drop(writes);
                // Only publish the winning snapshot. Leave live counts
                // dirty in case the launcher has to resume this copy.
                if let Some(activity) = activity.filter(|a| a.dirty)
                    && (!self.activity_settled(Some(activity), left()) || left().is_zero())
                {
                    return Err(late());
                }
                return Ok(last);
            }
        }
    }

    /// Stop only after the last vault write has succeeded.
    pub fn stop(&self, within: Duration) -> Result<(), String> {
        let mut saved = self.finish_saving(within)?;
        self.drain.retire();
        saved.stopped = true;
        Ok(())
    }

    /// Something of the accounts changed: save it, and show it.
    pub fn touch(&self) {
        let _ = self.enqueue(Save::Now);
        self.say_changed();
    }

    /// What a window shows of this pool changed: the app told (`changed`),
    /// and every watch on the control socket (`watch`).
    fn say_changed(&self) {
        (self.changed)();
        self.seen.send_modify(|stamp| *stamp = stamp.wrapping_add(1));
    }

    /// What counts this pool's changes, for one that shows it from
    /// elsewhere to wait on (`host::Ask::Watch`).
    pub fn watch(&self) -> tokio::sync::watch::Receiver<u64> {
        self.seen.subscribe()
    }

    /// A request's bookkeeping changed (when an account was used, what it
    /// used): shown now, saved with the next save or within
    /// `USAGE_EVERY`.
    pub fn noted(&self) {
        let _ = self.enqueue(Save::Later);
        self.say_changed();
    }

    /// Write what's waiting now, and return once it's written (a few
    /// seconds at most): before another copy reads the file (a handover).
    pub fn flush(&self) {
        let (tx, rx) = std::sync::mpsc::channel();
        if self.enqueue(Save::Flush(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(3));
        }
    }

    /// Write what's waiting now, and say whether it's in the vault (waited
    /// for `within` at most; blocks: a worker thread's). A separate
    /// sign-in's own copy is let go, and "You can quit agy" said, only
    /// after this (Astra's review, 2026-11-28: with the vault's keyring
    /// shut, or no room on the disk, it was said of a sign-in that was in
    /// memory alone, and gone when Token Manager next started).
    pub fn keep(&self, within: Duration) -> Result<(), String> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.enqueue(Save::Kept(tx))?;
        rx.recv_timeout(within).map_err(|_| /* words */ "Saving Token Manager’s accounts is taking longer than it should.".to_owned())?
    }

    /// Tell the app to look again (nothing to save).
    pub fn nudge(&self) {
        self.say_changed();
    }

    /// The HTTP client requests go out with (the network's there is now).
    /// The accounts whose clients are due a capture: each enabled,
    /// signed-in one whose capture is missing or was made of another
    /// install of its client than the one there now (`all`: every one).
    fn capture_due(&self, all: bool) -> Vec<(String, Provider)> {
        let installed: Vec<(Provider, String)> = Provider::SERVED.into_iter().filter_map(|p| crate::capture::installed(p).map(|i| (p, i.stamp))).collect();
        // (The accounts at a glance under the lock; their captures read
        // after, with nothing held.)
        let accounts: Vec<_> = {
            let p = self.pool.lock().unwrap();
            p.saved.accounts.iter().filter(|a| a.enabled && a.signed_out.is_none() && p.usable(a)).map(|a| (a.id.clone(), a.provider, a.login)).collect()
        };
        accounts
            .into_iter()
            .filter_map(|(id, provider, login)| {
                let (_, stamp) = installed.iter().find(|(p, _)| *p == provider)?;
                (all || self.capture_of(&id, provider, login).is_none_or(|c| c.login.is_none() || c.installed != *stamp)).then_some((id, provider))
            })
            .collect()
    }

    /// What's being captured now ("Claude Code · NAME"), if anything.
    pub fn capturing(&self) -> Option<String> {
        self.capturing.lock().unwrap().clone()
    }

    /// Capture the clients of the accounts that are due one (`all`: every
    /// account's again: the person asked), one account at a time, on a
    /// thread of its own at idle priority (the clients it runs too); one
    /// asked for while one runs is looked at when it ends. Started when a
    /// client changes, when the pool starts, and by hand (Pool ▸ Capture Client
    /// Requests Again, `olo-pool --capture`).
    pub fn capture(self: &Arc<Self>, all: bool) {
        // Only a pool talking to the providers' own hosts: one pointed at
        // made-up ones (a test's) never runs a client, whose reads would go
        // to the real ones with its made-up sign-ins.
        if self.up.origin.is_some() || self.up.claude != Upstreams::default().claude || self.up.chatgpt != Upstreams::default().chatgpt || self.up.agy != Upstreams::default().agy {
            return;
        }
        {
            let mut st = self.capture_state.lock().unwrap();
            if st.0 {
                st.1 = st.1.max(if all { 2 } else { 1 });
                return;
            }
            st.0 = true;
        }
        let s = self.clone();
        let started = std::thread::Builder::new().name("pool-capture".into()).spawn(move || {
            // SAFETY: lowers this thread's own priority; what it starts
            // inherits it.
            unsafe {
                libc::setpriority(libc::PRIO_PROCESS, 0, 19);
            }
            let mut all = all;
            loop {
                for (id, provider) in s.capture_due(all) {
                    // The sign-in as the pool keeps it, never renewed for a
                    // capture (Codex's review: a renewal is the pool's own
                    // business); one due within a quarter of an hour waits
                    // for the next capture.
                    let made = s.captures_gen.lock().unwrap().get(&id).copied().unwrap_or(0);
                    let (account, cred) = {
                        let p = s.pool.lock().unwrap();
                        let Some(a) = p.saved.accounts.iter().find(|a| a.id == id).cloned() else { continue };
                        let Some(c) = p.saved.credentials.get(&id).cloned() else { continue };
                        (a, c)
                    };
                    if cred.expires_at.is_some_and(|e| e - now() < 900) {
                        tracing::info!("pool: {} capture deferred for account {} pending sign-in renewal", provider.client(), journal_account(&id));
                        continue;
                    }
                    *s.capturing.lock().unwrap() = Some(format!("{} · {}", provider.client(), account.name));
                    s.say_changed();
                    let began = std::time::Instant::now();
                    match crate::capture::capture(&account, &cred, &|_| {}) {
                        Ok(c) => {
                            // (Kept only if the account is still the one
                            // captured: it may have left the pool, or signed
                            // in again, meanwhile.)
                            let now_made = s.captures_gen.lock().unwrap();
                            if now_made.get(&id).copied().unwrap_or(0) != made {
                                tracing::info!("pool: discarded {} capture after account {} changed", provider.client(), journal_account(&id));
                                continue;
                            }
                            let Some(c) = s.prepare_capture(&id, c) else { continue };
                            match crate::capture::save_current(c) {
                                Ok(c) => {
                                    tracing::info!("pool: captured {} for account {} ({} requests, {:.0?})", provider.client(), journal_account(&id), c.requests.len(), began.elapsed());
                                    match provider {
                                        Provider::Claude => crate::upstream::refresh_claude_version(),
                                        Provider::Antigravity => crate::upstream::refresh_agy_version(),
                                        Provider::Codex => {}
                                    }
                                    s.publish_capture(&id, c);
                                    // Re-read quota and reset credits right away with the new capture
                                    // instead of waiting up to CREDITS_EVERY (30 min).
                                    s.credits_due.lock().unwrap().remove(&id);
                                    s.credits_fetched.lock().unwrap().remove(&id);
                                    s.sync_soon(Some(id.clone()));
                                }
                                Err(e) => tracing::warn!("pool: saving {} capture for account {} {}", provider.client(), journal_account(&id), journal_reason("failed", &e)),
                            }
                            drop(now_made);
                        }
                        Err(e) => tracing::warn!("pool: {} capture for account {} {}", provider.client(), journal_account(&id), journal_reason("failed", &e)),
                    }
                }
                *s.capturing.lock().unwrap() = None;
                s.say_changed();
                let mut st = s.capture_state.lock().unwrap();
                match std::mem::take(&mut st.1) {
                    0 => {
                        st.0 = false;
                        break;
                    }
                    n => all = n == 2,
                }
            }
        });
        if started.is_err() {
            self.capture_state.lock().unwrap().0 = false;
        }
    }

    /// An account's capture and its own values (`likeness::Like`): what
    /// the pool's own requests for it are made from, when its client was
    /// captured (`capture`).
    pub fn like(&self, id: &str) -> Option<crate::likeness::Like> {
        let (org, email, provider, login) = {
            let p = self.pool.lock().unwrap();
            let a = p.account(id)?;
            (a.org.clone(), a.email.clone(), a.provider, a.login)
        };
        let capture = self.capture_of(id, provider, login)?;
        Some(crate::likeness::Like { capture, org, email, jar: self.jar(id) })
    }

    /// A usage-only capture lacks the ID sent in a model request. Keep
    /// it only from a capture made for this row and this sign-in.
    fn prepare_capture(&self, id: &str, c: crate::capture::Capture) -> Option<crate::capture::Capture> {
        let (provider, login) = {
            let p = self.pool.lock().unwrap();
            let a = p.account(id)?;
            (a.provider, a.login)
        };
        let mut c = c.for_login(id, provider, login)?;
        if provider == Provider::Claude && c.login.is_some() && c.account_uuid.is_none() {
            c.account_uuid = self.capture_of(id, provider, login).and_then(|old| old.account_uuid.clone());
        }
        Some(c)
    }

    /// Install a capture in memory without writing to disk.
    pub fn keep_capture(&self, id: &str, c: crate::capture::Capture) {
        if let Some(c) = self.prepare_capture(id, c) {
            self.publish_capture(id, c);
        }
    }

    fn publish_capture(&self, id: &str, c: crate::capture::Capture) {
        self.captures.lock().unwrap().insert(id.to_owned(), Some(Arc::new(c)));
        self.bump_sync_gen(id);
    }

    fn sync_gen(&self, id: &str) -> u64 {
        self.sync_gen.lock().unwrap().get(id).copied().unwrap_or(0)
    }

    fn bump_sync_gen(&self, id: &str) {
        *self.sync_gen.lock().unwrap().entry(id.to_owned()).or_default() += 1;
        self.reports.forget(id);
    }

    fn begin_sync_seq(&self, id: &str) -> u64 {
        let mut map = self.sync_seq.lock().unwrap();
        let entry = map.entry(id.to_owned()).or_insert((0, 0));
        entry.0 += 1;
        entry.0
    }

    fn commit_sync_seq(&self, id: &str, seq: u64) -> bool {
        let mut map = self.sync_seq.lock().unwrap();
        let entry = map.entry(id.to_owned()).or_insert((0, 0));
        if seq <= entry.1 {
            return false;
        }
        entry.1 = seq;
        true
    }

    /// Account `id`'s capture: read from its file the first time it's
    /// asked for, kept after (the pool keeps it current as it makes one).
    fn capture_of(&self, id: &str, provider: Provider, login: i64) -> Option<Arc<crate::capture::Capture>> {
        let matches = |c: &Arc<crate::capture::Capture>| c.matches_login(id, provider, login);
        if let Some(c) = self.captures.lock().unwrap().get(id) {
            return c.clone().filter(matches);
        }
        if !self.capture_disk {
            return None;
        }
        let c = crate::capture::load(id).and_then(|c| c.for_login(id, provider, login)).map(Arc::new);
        self.captures.lock().unwrap().entry(id.to_owned()).or_insert(c).clone().filter(matches)
    }

    /// What was kept of account `id`'s client goes (it left the pool, or
    /// signed in again, perhaps as another account): its capture (one
    /// under way isn't kept either), cookies and connections.
    fn forget_kept(&self, id: &str) {
        self.bump_sync_gen(id);
        {
            let mut made = self.captures_gen.lock().unwrap();
            *made.entry(id.to_owned()).or_default() += 1;
            self.captures.lock().unwrap().insert(id.to_owned(), None);
            if self.capture_disk {
                // (One small file.)
                match std::fs::remove_file(crate::capture::path(id)) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => tracing::warn!("pool: removing a capture: {e}"),
                }
            }
        }
        self.jars.lock().unwrap().remove(id);
        self.clients.lock().unwrap().retain(|(account, _), _| account != id);
        self.exact.forget(id);
    }

    /// The HTTP client for requests passed through on sign-in `key`'s own
    /// (`intercept::own_key`): one of its own, the latest eight kept (a
    /// sign-in renewed is another).
    pub(crate) fn own_client(&self, key: String, responses: bool) -> reqwest::Client {
        let key = (key, responses);
        let mut own = self.own_clients.lock().unwrap();
        if let Some(at) = own.iter().position(|(k, _)| *k == key) {
            let kept = own.remove(at).expect("found");
            own.push_back(kept);
        } else {
            own.push_back((key, Arc::new(olo_net::PerNetwork::new(move || http_client(responses)))));
            if own.len() > 8 {
                own.pop_front();
            }
        }
        own.back().expect("just put").1.get()
    }

    /// Account `id`'s cookies (`likeness::Jar`).
    pub fn jar(&self, id: &str) -> crate::likeness::Jar {
        self.jars.lock().unwrap().entry(id.to_owned()).or_default().clone()
    }

    /// The HTTP client for account `id`'s requests: one of its own, so no
    /// connection ever carries two accounts' requests (a client has one
    /// account), for the network there is now.
    pub fn client_for(&self, id: &str) -> reqwest::Client {
        self.request_client(id, false)
    }

    fn request_client(&self, id: &str, responses: bool) -> reqwest::Client {
        let made = self.clients.lock().unwrap().entry((id.to_owned(), responses)).or_insert_with(|| Arc::new(olo_net::PerNetwork::new(move || http_client(responses)))).clone();
        made.get()
    }

    /// The connections requests are passed on exactly on (`relay`).
    pub fn exact(&self) -> &Arc<crate::relay::Exact> {
        &self.exact
    }

    /// What a request for account `id` carries of its own: its
    /// organization, and (Claude) the body with the account's id where the
    /// client named its own: in `metadata.user_id`'s string (a JSON text
    /// holding `account_uuid`), there alone, as the client wrote it; the
    /// rest of the body byte for byte (Codex's review: one replaced in what
    /// a person wrote changed their words).
    fn own(&self, id: &str, provider: Provider, headers: &HeaderMap, body: &Bytes) -> Own {
        let org = self.pool.lock().unwrap().saved.accounts.iter().find(|a| a.id == id).and_then(|a| a.org.clone());
        let mut out = Own { org, body: body.clone() };
        if provider != Provider::Claude || headers.get("content-encoding").is_some_and(|c| c.to_str().map(|c| !c.trim().eq_ignore_ascii_case("identity")).unwrap_or(true)) {
            return out;
        }
        let Some(span) = user_id_span(body) else { return out };
        let Some(ours) = self.like(id).and_then(|l| l.capture.account_uuid.clone()) else { return out };
        if let Some(b) = with_account(body, span, &ours) {
            out.body = b;
        }
        out
    }

    pub fn client(&self) -> reqwest::Client {
        self.http.get()
    }

    /// Where a request to `host` the proxy passes through goes.
    pub fn upstream_origin(&self, host: &str) -> String {
        self.up.origin.clone().unwrap_or_else(|| format!("https://{host}"))
    }

    /// Whether `provider`'s client is turned off, its requests passed
    /// straight through though it is pointed at the proxy.
    pub fn paused(&self, provider: Provider) -> bool {
        self.paused[provider_index(provider)].load(std::sync::atomic::Ordering::SeqCst)
    }

    /// What `/pool/open` does: opens the app's window (and takes its
    /// launches again, if no copy does).
    pub fn on_open(&self, open: impl Fn() + Send + Sync + 'static) {
        *self.opener.lock().unwrap() = Some(Box::new(open));
    }

    pub fn set_paused(&self, provider: Provider, paused: bool) {
        self.paused[provider_index(provider)].store(paused, std::sync::atomic::Ordering::SeqCst);
    }

    /// Decide for one request. An unopened store says nothing about
    /// whether this provider has accounts. The last sign-in can also be
    /// waiting for its first save after an account change.
    pub(crate) fn route(&self, provider: Provider) -> Route {
        if crate::ownership::admit(provider).is_err() {
            return Route::Unavailable;
        }
        if self.is_off() {
            return Route::Direct(Direct::Off);
        }
        if self.paused(provider) {
            return Route::Direct(Direct::Paused);
        }
        let p = self.pool.lock().unwrap();
        if !p.loaded {
            return if p.open_tries == 0 { Route::Opening } else { Route::Failed };
        }
        let mut route = Route::Direct(Direct::Empty);
        for a in p.saved.accounts.iter().filter(|a| a.provider == provider) {
            if a.kept_on.is_some() {
                if matches!(route, Route::Direct(_)) {
                    route = Route::Direct(Direct::Elsewhere);
                }
                continue;
            }
            if matches!(route, Route::Direct(_)) {
                route = Route::Unavailable;
            }
            if a.enabled && a.signed_out.is_none() {
                if p.usable(a) {
                    return Route::Pool;
                }
                if p.unsaved.contains_key(&a.id) {
                    route = Route::Opening;
                }
            }
        }
        route
    }

    pub(crate) fn note_direct(&self, provider: Provider, reason: Direct) {
        let mut p = self.pool.lock().unwrap();
        let mut keepers = Vec::new();
        if reason == Direct::Elsewhere {
            keepers.extend(p.saved.accounts.iter().filter(|a| a.provider == provider).filter_map(|a| a.kept_on.clone()));
            // The last sign-in may have moved back since route() chose Elsewhere.
            keepers.retain(|name| !name.trim().is_empty());
            if keepers.is_empty() {
                return;
            }
            keepers.sort();
            keepers.dedup();
        }
        let notice = DirectUse { at: now(), provider, reason, keepers };
        if p.activity.note_direct(notice.clone()) {
            self.tell_late(&mut p, || Late::Direct { notice });
            drop(p);
            self.nudge();
        }
    }

    /// Whether the pool has more to draw from for `provider`'s `family`
    /// than the account `serving` (none given: than the one it would
    /// choose now): another account with allowance, or a reset credit to
    /// claim (`told::more`). While it has, its clients are told nothing
    /// is used.
    pub fn more_to_draw(&self, provider: Provider, family: &str, serving: Option<&str>) -> bool {
        let p = self.pool.lock().unwrap();
        let chosen = match serving {
            Some(id) => Some(id.to_owned()),
            None => {
                let sticky = p.sticky.get(&(provider, family.to_owned())).cloned();
                p.pick(provider, family, sticky.as_deref(), &HashMap::new(), &[]).map(|a| a.id.clone())
            }
        };
        crate::told::more(&p.saved.accounts, provider, family, chosen.as_deref(), now(), |a| p.usable(a))
    }

    /// Whether a saved sign-in is available, independent of the client switch.
    pub fn serves(&self, provider: Provider) -> bool {
        let p = self.pool.lock().unwrap();
        p.loaded && p.saved.accounts.iter().any(|a| a.provider == provider && a.enabled && a.signed_out.is_none() && p.usable(a))
    }

    fn lock_for(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks.lock().unwrap().entry(id.to_owned()).or_default().clone()
    }

    fn profile_lock_for(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.profile_locks.lock().unwrap().entry(id.to_owned()).or_default().clone()
    }

    /// The host may have changed while the sign-in window was open.
    pub fn check_sign_in(&self, p: Provider) -> Result<(), String> {
        if let Some(status) = &self.pool.lock().unwrap().remote_ownership {
            status.check(p)?;
        }
        crate::ownership::admit(p).map(drop)
    }

    pub fn snapshot(&self) -> Pool {
        self.snapshot_with_activity(false)
    }

    /// Activity and status need the request rows and minute counts from
    /// the same instant. Other views can skip copying the minute history.
    pub fn snapshot_with_activity(&self, include_activity: bool) -> Pool {
        let p = self.pool.lock().unwrap();
        let mut saved = p.saved.clone();
        for account in &mut saved.accounts {
            account.hide_pending_grant();
        }
        Pool {
            remote_ownership: p.remote_ownership.clone(),
            saved,
            sticky: HashMap::new(),
            in_flight: p.in_flight.clone(),
            served: p.served.clone(),
            open: p.open.clone(),
            next_open: 0,
            error: p.error.clone(),
            save_error: p.save_error.clone(),
            loaded: p.loaded,
            before_open: None,
            after_save: None,
            open_tries: p.open_tries,
            activity: if include_activity { p.activity.clone() } else { Activity::default() },
            resets: p.resets.clone(),
            reset_cutoff: HashMap::new(),
            recent_resets: HashMap::new(),
            returns: HashMap::new(),
            keeper_reset_id: p.keeper_reset_id.clone(),
            unsaved: p.unsaved.clone(),
            renewed_here: p.renewed_here.clone(),
            sign_ins: p.sign_ins,
            deferred: p.deferred.clone(),
            identities: p.identities.clone(),
            identity_at: p.identity_at.clone(),
        }
    }

    /// Read the pool's activity.
    pub fn activity<T>(&self, f: impl FnOnce(&Activity) -> T) -> T {
        f(&self.pool.lock().unwrap().activity)
    }

    /// Add an account with its sign-in (and read its quota at once).
    pub fn add(self: &Arc<Self>, account: Account, credential: Credential) -> Result<(), String> {
        let _work = crate::ownership::admit(account.provider)?;
        let _edit = self.editing()?;
        let id = account.id.clone();
        {
            let mut p = self.pool.lock().unwrap();
            if !p.loaded {
                return Err(p.error.clone().unwrap_or_else(|| /* words */ "Token Manager’s accounts aren’t open yet.".into()));
            }
            p.saved.credentials.insert(id.clone(), credential);
            let mut account = account;
            account.login = crate::model::next_login(account.login);
            p.saved.accounts.push(account);
        }
        self.after_add(id);
        Ok(())
    }

    fn after_add(self: &Arc<Self>, id: String) {
        self.touch();
        self.sync_soon(Some(id));
        // (Its client captured for it, in a moment: what's due.)
        self.capture(false);
    }

    /// A sign-in read taken in as its account's: `target`'s, else the one
    /// of its provider with its email, else `new`'s, added. Which it is
    /// found, `newest(id)` asked of it (whether no sign-in for that
    /// account began, or was taken, after this one), and its sign-in
    /// written, all under one lock: of two for one account the newer
    /// stays, whichever ends first, and two for one new email make one
    /// account (Astra's and Neon's reviews, 2026-11-28: each was looked up
    /// on its own and written later, an older over a newer, and twice).
    /// The account, its name and whether it was one already; None if a
    /// newer sign-in is its.
    pub fn take_sign_in(
        self: &Arc<Self>,
        target: Option<&str>,
        new: Account,
        credential: Credential,
        said: SignedInAs,
        newest: impl FnOnce(&str) -> bool,
    ) -> Result<Option<(String, String, bool)>, String> {
        self.take_sign_in_confirmed(target, new, credential, said, None, newest).map_err(|why| why.to_string())
    }

    /// Wait for this account’s reset to finish without holding the
    /// sign-in worker or the window. The normal sign-in checks run again.
    pub fn resume_sign_in_after_claim(&self, id: &str, resume: impl FnOnce() + Send + 'static) -> bool {
        let lock = self.lock_for(&format!("redeem:{id}"));
        self.spawn(async move {
            drop(lock.lock().await);
            resume();
        })
    }

    /// A sign-in finished after the last save. If the upgrade fails,
    /// let this copy try again. The launch may already have finished.
    pub fn resume_sign_in_on_failed_upgrade(&self, resume: impl FnOnce() + Send + 'static) {
        let mut writes = self.writes.lock().unwrap();
        if self.drain.retired() {
            return;
        }
        if writes.closed {
            writes.resume_sign_ins.push(Box::new(resume));
        } else {
            drop(writes);
            resume();
        }
    }

    pub fn take_sign_in_confirmed(
        self: &Arc<Self>,
        target: Option<&str>,
        new: Account,
        credential: Credential,
        said: SignedInAs,
        confirmation: Option<&ResetConfirmation>,
        newest: impl FnOnce(&str) -> bool,
    ) -> Result<Option<(String, String, bool)>, ChangeError> {
        let _work = crate::ownership::admit(new.provider)?;
        let _edit = self.editing().map_err(|_| ChangeError::HandingOver)?;
        let taken = {
            let mut p = self.pool.lock().unwrap();
            if !p.loaded {
                return Err(ChangeError::Refused(p.error.clone().unwrap_or_else(|| /* words */ "Token Manager’s accounts aren’t open yet.".into())));
            }
            // (Found by its email; else, where it says none, as the account
            // whose sign-in it is already: one taken twice (in the vault
            // as an upgrade handed it over, taken again by the next copy)
            // is one account, never two with one refresh token between
            // them; Astra's second review, 2026-11-28, #30.)
            let existing = match target {
                Some(t) => Some(p.account(t).map(|a| a.id.clone()).ok_or_else(|| /* words */ "That account left Token Manager while its sign-in was read.".to_owned())?),
                None => p
                    .saved
                    .accounts
                    .iter()
                    // (Its email in whatever case: a provider's answer and
                    // the row's own differ in it, and one account was two.)
                    .find(|a| hosted::same_account(a.provider, a.email.as_deref(), new.provider, said.email.as_deref()))
                    .or_else(|| p.saved.accounts.iter().find(|a| a.provider == new.provider && p.saved.credentials.get(&a.id).is_some_and(|c| same_sign_in(c, &credential))))
                    .map(|a| a.id.clone()),
            };
            // (The client's own sign-in, read for an account to sign it
            // in again, and it is someone else's: never written over the
            // account asked for. It would be shown as that one while it
            // spent another's quota, and where the pool has the other too,
            // two accounts would renew one sign-in and end it.)
            if let Some(row) = target.filter(|_| !said.separate).and_then(|t| p.account(t))
                && let (Some(was), Some(is)) = (row.email.as_deref(), said.email.as_deref())
                && !hosted::same_account(row.provider, Some(was), new.provider, Some(is))
            {
                let client = new.provider.client();
                let other = p.saved.accounts.iter().find(|a| a.id != row.id && hosted::same_account(a.provider, a.email.as_deref(), new.provider, Some(is)));
                return Err(ChangeError::Refused(match other {
                    Some(other) => {
                        format!(
                            /* words */ "{client} is signed in as {is}, which is {} in Token Manager, not {} ({was}). Sign in to {client} as {was}, then choose Sign In Again.",
                            other.name, row.name
                        )
                    }
                    None => format!(
                        /* words */ "{client} is signed in as {is}, not as {was}. Sign in to {client} as {was}, then choose Sign In Again for {}; or choose Add Account to add {is}.",
                        row.name
                    ),
                }));
            }
            let id = existing.clone().unwrap_or_else(|| new.id.clone());
            let row = p.account(&id);
            if row.is_some_and(|a| a.provider != new.provider || existing.is_none()) {
                return Err(changed_reset());
            }
            self.can_replace(&p, &id)?;
            let losing = row.filter(|a| replaces_claim(&p, a, &credential, said.email.as_deref(), said.org.as_deref()));
            self.check_reset(&p, losing, confirmation, ("sign_in", target, new.provider, &credential, &said))?;
            let discard = losing.is_some();
            if !newest(&id) {
                return Ok(None);
            }
            let Some(account) = existing else {
                let mut new = new;
                new.login = crate::model::next_login(new.login);
                let name = new.name.clone();
                taken_in(&mut p, &id);
                p.saved.credentials.insert(id.clone(), credential);
                p.saved.accounts.push(new);
                drop(p);
                self.after_add(id.clone());
                return Ok(Some((id, name, false)));
            };
            // (Not in the vault until its first save: neither served,
            // renewed nor carried meanwhile, `Pool::unsaved`.)
            taken_in(&mut p, &account);
            reauth_locked(&mut p, &account, credential, discard, |a| set_said(a, said)).map(|r| ((account, r.name.clone(), true), r))
        };
        let Some((taken, r)) = taken else {
            return Err(ChangeError::Refused(/* words */ "That account left Token Manager while its sign-in was read.".into()));
        };
        self.after_reauth(&taken.0, r);
        Ok(Some(taken))
    }

    /// The vault tried again at once, while it hasn't opened (the keyring
    /// it waited for was just unlocked), not in up to 30 s.
    pub fn open_again(&self) {
        if let Some(t) = &*self.vault_opener.lock().unwrap() {
            t.unpark();
        }
    }

    /// Replace an account's sign-in (signed in again). Nothing is kept for
    /// one that's gone (removed while the sign-in was read: it was kept
    /// with no account); whether it was there.
    pub fn reauth(self: &Arc<Self>, id: &str, credential: Credential) -> bool {
        self.reauth_with(id, credential, None).is_some()
    }

    /// [`Shared::reauth`], what the sign-in says of the account set with it
    /// under the same lock, where it was signed in too, whichever way that
    /// changed: its name, None if it's gone.
    pub fn reauth_as(self: &Arc<Self>, id: &str, credential: Credential, said: SignedInAs) -> Option<String> {
        self.reauth_with(id, credential, Some(said))
    }

    fn reauth_with(self: &Arc<Self>, id: &str, credential: Credential, said: Option<SignedInAs>) -> Option<String> {
        let _edit = self.editing().ok()?;
        let mut pool = self.pool.lock().unwrap();
        let _work = crate::ownership::admit(pool.account(id)?.provider).ok()?;
        self.can_replace(&pool, id).ok()?;
        let row = pool.account(id)?;
        if replaces_claim(&pool, row, &credential, said.as_ref().and_then(|s| s.email.as_deref()), said.as_ref().and_then(|s| s.org.as_deref())) {
            return None;
        }
        let r = reauth_locked(&mut pool, id, credential, false, |a| {
            if let Some(said) = said {
                set_said(a, said);
            }
        })?;
        drop(pool);
        let name = r.name.clone();
        self.after_reauth(id, r);
        Some(name)
    }

    /// What follows signing account `id` in again (`reauth_locked`): the
    /// host that kept it before asked to sync (what's carried to it waits
    /// for the sign-in's first save, `hosted`), and where it's another
    /// account's now, when it's next read of the old one's forgotten too
    /// (Astra's second review, #30: a read of the old one's begun before
    /// put B's off).
    pub(crate) fn after_reauth(self: &Arc<Self>, id: &str, r: Reauthed) {
        if r.prev_keeper.is_some() {
            tracing::info!("pool: account {} signed in locally again", journal_account(id));
        }
        if r.another {
            self.due.lock().unwrap().remove(id);
            self.credits_due.lock().unwrap().remove(id);
            self.credits_fetched.lock().unwrap().remove(id);
        }
        self.profile_tried.lock().unwrap().remove(id);
        // (Signed in again, perhaps as another account under the same name:
        // what was captured and kept of the old goes, and it's captured
        // anew.)
        self.forget_kept(id);
        self.touch();
        self.sync_soon(Some(id.to_owned()));
        self.capture(false);
    }

    pub fn set_enabled(&self, id: &str, on: bool) -> Result<(), String> {
        self.edit_account(id, |a| a.enabled = on)
    }

    pub fn rename(&self, id: &str, name: &str) -> Result<(), String> {
        self.edit_account(id, |a| a.name = name.to_owned())
    }

    fn edit_account(&self, id: &str, edit: impl FnOnce(&mut Account)) -> Result<(), String> {
        let _edit = self.editing()?;
        let mut pool = self.pool.lock().unwrap();
        if let Some(a) = pool.account_mut(id) {
            let _work = crate::ownership::admit(a.provider)?;
            edit(a);
        }
        drop(pool);
        self.touch();
        Ok(())
    }

    /// Whether the person said never to use usage credits (`Saved::
    /// never_credits`).
    pub fn never_credits(&self) -> bool {
        self.pool.lock().unwrap().saved.never_credits
    }

    /// "Never use usage credits", on or off: from the next request that
    /// would have turned to them (one already on them included); kept with
    /// the accounts, and carried to the Rex hosts' pools. Whether it was
    /// set. Only the running copy accepts changes while the vault is open.
    pub fn set_never_credits(&self, on: bool) -> bool {
        self.try_set_never_credits(on).is_ok()
    }

    pub(crate) fn try_set_never_credits(&self, on: bool) -> Result<(), String> {
        let _edit = self.editing()?;
        {
            let mut p = self.pool.lock().unwrap();
            if !p.loaded {
                return Err(/* words */ "Token Manager’s accounts aren’t open yet.".into());
            }
            p.saved.never_credits = on;
        }
        tracing::info!("pool: usage credits {}", if on { "never used" } else { "used when nothing else can serve" });
        self.touch();
        Ok(())
    }

    /// Keep a claim on its original account until the provider replies.
    /// An unanswered claim on disk alone must not block signing in again.
    fn can_replace(&self, p: &Pool, id: &str) -> Result<(), ChangeError> {
        if p.account(id).is_some_and(|a| a.redeeming.is_some()) && self.lock_for(&format!("redeem:{id}")).try_lock().is_err() {
            return Err(ChangeError::Claiming(id.to_owned()));
        }
        Ok(())
    }

    /// Called under the same lock as the proposed edit. An approval
    /// never turns into an unconditional edit if the request has since
    /// been settled or the target changed.
    fn check_reset(&self, p: &Pool, losing: Option<&Account>, answer: Option<&ResetConfirmation>, change: impl Serialize) -> Result<(), ChangeError> {
        let Some(row) = losing else {
            return if answer.is_some() { Err(changed_reset()) } else { Ok(()) };
        };
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        use sha2::{Digest as _, Sha256};
        // The serialized change can contain a sign-in. Keep no copy
        // after computing the fingerprint, including on cancellation.
        let state = (&row.id, &row.name, row.provider, row.login, p.identity(&row.id), &row.email, &row.org, &row.redeeming, &row.pending_grant);
        let data = zeroize::Zeroizing::new(serde_json::to_vec(&(state, p.saved.credentials.get(&row.id), change)).map_err(|_| changed_reset())?);
        let mut hash = Sha256::new();
        hash.update(self.confirmation_key.get_or_init(crate::store::random));
        hash.update(&*data);
        let confirmation = ResetConfirmation { account: row.id.clone(), token: URL_SAFE_NO_PAD.encode(hash.finalize()) };
        match answer {
            Some(proof) if proof == &confirmation => Ok(()),
            Some(_) => Err(changed_reset()),
            None => Err(ChangeError::Confirm(confirmation)),
        }
    }

    /// Take an account out of the pool (not while it's serving).
    pub fn remove(&self, id: &str) -> Result<(), String> {
        self.remove_confirmed(id, None).map_err(|e| e.to_string())
    }

    pub fn remove_confirmed(&self, id: &str, confirmation: Option<&ResetConfirmation>) -> Result<(), ChangeError> {
        self.remove_selected(id, confirmation, |_| true)
    }

    /// Resolve a reset question on the window thread. Then run the
    /// removal on the sign-in worker, where a blocked capture can wait.
    /// Check again if an earlier sign-in replaced the selected row.
    pub fn prepare_removal(self: &Arc<Self>, id: &str, confirmation: Option<&ResetConfirmation>) -> Result<impl FnOnce() -> Result<String, ChangeError> + Send + use<>, ChangeError> {
        let _edit = self.editing()?;
        let p = self.pool.lock().unwrap();
        let _work = self.check_removal(&p, id, confirmation)?;
        let row = p.account(id).ok_or_else(changed_reset)?;
        let (login, identity, provider, name) = (row.login, p.identity(id), row.provider, row.name.clone());
        let (shared, id, answer) = (self.clone(), id.to_owned(), confirmation.cloned());
        Ok(move || {
            shared.remove_selected(&id, answer.as_ref(), |p| p.identity(&id) == identity && p.account(&id).is_some_and(|a| a.login == login && a.provider == provider && a.name == name))?;
            Ok(name)
        })
    }

    fn check_removal(&self, p: &Pool, id: &str, confirmation: Option<&ResetConfirmation>) -> Result<Option<crate::ownership::Work>, ChangeError> {
        let work = p.account(id).map(|a| crate::ownership::admit(a.provider)).transpose()?;
        if p.busy(id) {
            return Err(ChangeError::Refused(/* words */ "It’s answering a request now; pause it and try again when that’s done.".into()));
        }
        self.can_replace(p, id)?;
        self.check_reset(p, p.account(id).filter(|a| a.redeeming.is_some()), confirmation, ("remove", id))?;
        Ok(work)
    }

    fn remove_selected(&self, id: &str, confirmation: Option<&ResetConfirmation>, current: impl FnOnce(&Pool) -> bool) -> Result<(), ChangeError> {
        let _edit = self.editing()?;
        {
            let mut p = self.pool.lock().unwrap();
            if !current(&p) {
                return Err(changed_reset());
            }
            let _work = self.check_removal(&p, id, confirmation)?;
            settle_unclear_claims(&mut p, id);
            p.saved.accounts.retain(|a| a.id != id);
            p.saved.credentials.remove(id);
            p.returns.remove(id);
            p.resets.remove(id);
            p.reset_cutoff.remove(id);
            p.recent_resets.remove(id);
            p.keeper_reset_id.retain(|(_, aid), _| aid != id);
            p.unsaved.remove(id);
            p.renewed_here.remove(id);
            p.deferred.remove(id);
            p.identity_at.remove(id);
            p.identities.remove(id);
        }
        // (What was kept of it goes with it: its capture, its cookies, its
        // connections.)
        self.forget_kept(id);
        self.touch();
        Ok(())
    }

    /// Run `task` on the gateway's runtime (once it is running).
    /// Whether it went (not while the runtime isn't running: what asked
    /// is told so, never left waiting for it; Astra's review, #33).
    pub fn spawn(&self, task: impl std::future::Future<Output = ()> + Send + 'static) -> bool {
        match self.runtime.lock().unwrap().clone() {
            Some(rt) => {
                rt.spawn(task);
                true
            }
            None => false,
        }
    }

    /// Read quota (and refresh sign-ins due) for one account or all, soon.
    pub fn sync_soon(self: &Arc<Self>, id: Option<String>) {
        let Some(rt) = self.runtime.lock().unwrap().clone() else { return };
        let s = self.clone();
        rt.spawn(async move { s.sync(id.as_deref()).await });
    }

    /// The sign-in for `id`, refreshed first if it's (nearly) expired or
    /// when the provider refused the credential that is still current.
    async fn fresh(&self, id: &str, provider: Provider, refused: Option<&Credential>, within: i64) -> Result<Credential, Failure> {
        let _work = crate::ownership::admit(provider).map_err(Failure::NotSent)?;
        let lock = self.lock_for(id);
        let _held = lock.lock().await;
        // (Nothing renewed or lent while the vault isn't open: the row there
        // may be the one before a restore; Astra's third review, #14.)
        if !self.pool.lock().unwrap().loaded {
            return Err(Failure::Other(/* words */ "Token Manager’s accounts aren’t open.".into()));
        }
        // Another copy of the pool at work beside this one (an upgrade
        // handing over): renewed under the store's lock, after reading what
        // the other may have renewed already.
        let shared_file = if self.drain.shares_store() { tokio::task::block_in_place(|| self.store_lock_and_adopt(id)).map_err(Failure::Other)? } else { None };
        let renewed_there = shared_file.as_ref().is_some_and(|(_, adopted)| *adopted);
        // Someone else may have refreshed it while we waited.
        let (current, login) = {
            let mut p = self.pool.lock().unwrap();
            let current = p.saved.credentials.get(id).cloned().ok_or_else(|| Failure::Refused("No sign-in".into()))?;
            // (Just taken in and not in the vault yet: never renewed until
            // it is, `Pool::unsaved`; read again once it's saved.)
            if p.unsaved.contains_key(id) && (current.expires_at.is_some_and(|e| e - now() < within) || refused.is_some()) {
                p.deferred.insert(id.to_owned());
                return Err(Failure::Other(/* words */ "Its sign-in isn’t saved yet.".into()));
            }
            (current, p.account(id).map_or(0, |a| a.login))
        };
        let due = current.expires_at.is_some_and(|e| e - now() < within);
        // Its sign-in went to another pool: never used or renewed here
        // (`hosted`).
        let kept_on = self.pool.lock().unwrap().account(id).and_then(|a| a.kept_on.clone());
        if let Some(keeper) = kept_on {
            return Err(Failure::Other(format!(/* words */ "Its sign-in is kept on {keeper}’s Token Manager.")));
        }
        // (Refused, but the other copy renewed it since: that one, then.)
        if (renewed_there || refused.is_none_or(|rejected| current.access != rejected.access)) && !due {
            return Ok(current);
        }
        let _renewal = self.writer().map_err(Failure::Other)?;
        match upstream::refresh(&self.client_for(id), &self.up, provider, &current, self.like(id).as_ref()).await {
            Ok(c) => {
                let c = {
                    let mut p = self.pool.lock().unwrap();
                    // Signed in again (or removed) while this renewal was
                    // under way: the newer sign-in stays, and is what's
                    // used (Astra's review, 2026-11-28: the old one's
                    // renewal was written over it). Carried to a keeper
                    // as it was: this renewal, for this request, and
                    // nothing written here (the keeper's now).
                    match since(&p, id, &current, login) {
                        Since::Held => {}
                        Since::Newer(newer) => return Ok(newer),
                        Since::Moved if p.account(id).is_some() => return Ok(c),
                        Since::Moved => return Err(Failure::Refused("No sign-in".into())),
                    }
                    let c = with_found(&p, id, c);
                    p.saved.credentials.insert(id.to_owned(), c.clone());
                    if shared_file.is_some() && !self.drain.retired() {
                        p.renewed_here.insert(id.to_owned());
                    }
                    c
                };
                if self.drain.retired() {
                    // (Handed over: only this sign-in goes into the file,
                    // under the store's lock whether or not the renewal
                    // began under it (the new copy started meanwhile), and
                    // only over the very sign-in renewed: the file's, signed
                    // in anew or renewed there since, is left as it is;
                    // Neon's and Astra's second reviews, 2026-11-28, #4 and
                    // #10/#11.)
                    let written = blocking(|| -> Result<bool, String> {
                        let _held = if shared_file.is_none() { self.store_lock()? } else { None };
                        match self.store.lock().unwrap().as_ref() {
                            Some(st) => st.put_credential(id, &current, &c, login),
                            None => Ok(false),
                        }
                    });
                    match written {
                        Ok(true) => {}
                        Ok(false) => tracing::info!("pool: a sign-in renewed after the handover was signed in anew or renewed by the copy at work: kept as it has it"),
                        Err(e) => tracing::warn!("pool: {e}"),
                    }
                } else if shared_file.is_some() {
                    // Written before the store's lock goes, so the other
                    // copy reads it.
                    self.save_now().await;
                } else {
                    self.touch();
                }
                drop(shared_file);
                Ok(c)
            }
            // (Refused: signed out, unless it was signed in again meanwhile:
            // the old sign-in's refusal says nothing of the new one; or
            // carried to a keeper, whose it is to say.)
            Err(Failure::Refused(why)) => match self.signed_out_if_still(id, &why, &current, login) {
                Some(newer) => Ok(newer),
                None => Err(Failure::Refused(why)),
            },
            // Not refused: the old one may still do, if it's still the
            // account's (never another's sign-in for a request).
            Err(e) => {
                let since = since(&self.pool.lock().unwrap(), id, &current, login);
                match since {
                    Since::Newer(newer) => Ok(newer),
                    Since::Held if refused.is_none() && current.expires_at.is_none_or(|t| t > now()) => {
                        tracing::warn!("pool: {} account {} sign-in renewal {}", provider.client(), journal_account(id), journal_failure(&e));
                        Ok(current)
                    }
                    _ => Err(e),
                }
            }
        }
    }

    // A read that can no longer update the account must not postpone
    // the next attempt either. commit_sync_seq takes the same pool lock.
    fn timers_as(&self, id: &str, version: reports::Version, seq: u64, set: impl FnOnce(&Self)) {
        let p = self.pool.lock().unwrap();
        if !p.still(id, version.revision, version.identity) || self.sync_gen(id) != version.generation || self.sync_seq.lock().unwrap().get(id).is_some_and(|&(_, committed)| seq <= committed) {
            return;
        }
        set(self);
        drop(p);
    }

    /// Whether account `id` is still the identity a request chose it as
    /// (`identity`, `Pool::identity`) and usable (`Pool::usable`: its
    /// sign-in in the vault): what a request checks of the sign-in it got
    /// before sending it.
    fn still_as(&self, id: &str, identity: u64) -> bool {
        let p = self.pool.lock().unwrap();
        p.identity(id) == identity && p.account(id).is_some_and(|a| p.usable(a))
    }

    /// Account `id`'s sign-in, renewed first if it's due within ten minutes
    /// (as a quota read does).
    pub async fn renewed(&self, id: &str, provider: Provider) -> Result<Credential, Failure> {
        self.fresh(id, provider, None, 600).await
    }

    // Include renewals still waiting for the next save.
    pub(crate) fn uses_refresh(&self, refresh: &str) -> bool {
        self.pool.lock().unwrap().saved.credentials.values().any(|c| c.refresh.as_deref() == Some(refresh))
    }

    /// A single durable step of an ownership change. The lock is never
    /// held while waiting for streams or renewals to end.
    pub(crate) fn ownership_step<T, R>(&self, flush: bool, validate: impl FnOnce(&Store) -> Result<T, String>, apply: impl FnOnce(&Store, T) -> Result<R, String>) -> Result<R, String> {
        let _write = self.writer()?;
        let path = crate::store::path().with_extension("lock");
        let lock = if flush { crate::store::lock_at(&path) } else { crate::store::lock_within(&path, crate::ownership::STEP_WAIT) };
        let _held = lock.ok_or(crate::ownership::BUSY)?;
        if self.drain.draining() || self.drain.overlapping() {
            return Err("Wait for the Token Manager upgrade to finish.".into());
        }
        let current = |store: &&Store| store.lock_path() == path && !store.restored();
        let checked = {
            let store = self.store.lock().unwrap();
            validate(store.as_ref().filter(current).ok_or(CLOSED)?)?
        };
        if flush {
            self.write(false)?;
        }
        let store = self.store.lock().unwrap();
        apply(store.as_ref().filter(current).ok_or(CLOSED)?, checked)
    }

    /// The store's lock (`store::lock_at`), waited for with the store itself
    /// let go: its holder takes the store next, so the two are only ever
    /// taken in that order. Blocks.
    fn store_lock(&self) -> Result<Option<std::fs::File>, String> {
        let at = self.store.lock().unwrap().as_ref().map(Store::lock_path).or_else(|| self.lazy.then(|| crate::store::path().with_extension("lock")));
        let Some(at) = at else { return Ok(None) }; // An in-memory fixture.
        if let Some(dir) = at.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        crate::store::lock_at(&at).map(Some).ok_or_else(|| /* words */ "Couldn’t acquire the shared pool store lock.".to_owned())
    }

    /// The store's lock, and whether the file had a newer sign-in for `id`
    /// than this copy's, taken in (the other copy renewed it). Blocks.
    fn store_lock_and_adopt(&self, id: &str) -> Result<Option<(std::fs::File, bool)>, String> {
        let Some(held) = self.store_lock()? else { return Ok(None) };
        if !self.drain.shares_store() {
            return Ok(None);
        }
        let last = !self.drain.overlapping();
        let disk = self.store.lock().unwrap().as_ref().map(Store::read);
        let adopted = match disk {
            Some(Ok(disk)) if last => {
                // The next request may use a different account. Read
                // everyone's last rotation while we have the lock.
                let mut snapshot = self.pool.lock().unwrap().saved.clone();
                let before = snapshot.credentials.get(id).cloned();
                self.adopt_newer(&disk, &mut snapshot);
                self.drain.last_renewals_merged();
                snapshot.credentials.get(id) != before.as_ref()
            }
            Some(Ok(disk)) => {
                let mut p = self.pool.lock().unwrap();
                // (Of a sign-in made before this copy's: never taken over
                // it, whatever it lasts; `adopts`.)
                let theirs_login = disk.accounts.iter().find(|a| a.id == id).map_or(0, |a| a.login);
                let ours_login = p.account(id).map_or(0, |a| a.login);
                match (disk.credentials.get(id), p.saved.credentials.get(id)) {
                    (Some(theirs), Some(ours)) if adopts(theirs_login, theirs, ours_login, ours, p.renewed_here.contains(id)) => {
                        let theirs = theirs.clone();
                        adopt_login(&mut p, id, disk.accounts.iter().find(|a| a.id == id), &theirs);
                        p.saved.credentials.insert(id.to_owned(), theirs);
                        true
                    }
                    _ => false,
                }
            }
            Some(Err(e)) => return Err(e),
            None => false,
        };
        Ok(Some((held, adopted)))
    }

    /// The sign-ins in `disk` newer than `snapshot`'s (another copy renewed
    /// them, or signed them in anew) taken into it and into this copy's
    /// own; never one of a sign-in made before this copy's (`adopts`).
    fn adopt_newer(&self, disk: &Saved, snapshot: &mut Saved) {
        let mut p = self.pool.lock().unwrap();
        for (id, theirs) in &disk.credentials {
            let row = disk.accounts.iter().find(|a| &a.id == id);
            let theirs_login = row.map_or(0, |a| a.login);
            let Some(ours) = snapshot.credentials.get(id).cloned() else { continue };
            let ours_login = snapshot.accounts.iter().find(|a| &a.id == id).map_or(0, |a| a.login);
            if !adopts(theirs_login, theirs, ours_login, &ours, p.renewed_here.contains(id)) {
                continue;
            }
            // (Only while this copy's own is still what the snapshot has: one
            // signed in anew as the file was read is never written over;
            // Astra's third review, 2026-11-29, #10.)
            let live = p.account(id).is_some_and(|a| a.login == ours_login) && p.saved.credentials.get(id).is_some_and(|c| c.access == ours.access && c.refresh == ours.refresh);
            if !live {
                continue;
            }
            snapshot.credentials.insert(id.clone(), theirs.clone());
            // (Of a sign-in made since: its whole row, never the old one's
            // meters and plan written over it; Neon's third review, #4.)
            if let (Some(row), Some(a)) = (row, snapshot.accounts.iter_mut().find(|a| &a.id == id))
                && row.login > a.login
            {
                *a = row.clone();
            }
            adopt_login(&mut p, id, row, theirs);
            p.saved.credentials.insert(id.clone(), theirs.clone());
        }
    }

    /// Account `id` signed out for `why`, its sign-in `started` (kept
    /// here) refused, if that's still its sign-in; else left as it is:
    /// the newer sign-in it has now, if it was signed in again meanwhile
    /// (none if it was removed, or carried to a keeper).
    fn signed_out_if_still(&self, id: &str, why: &str, started: &Credential, login: i64) -> Option<Credential> {
        {
            let mut p = self.pool.lock().unwrap();
            match since(&p, id, started, login) {
                Since::Held => {}
                Since::Newer(newer) => return Some(newer),
                Since::Moved => return None,
            }
            if let Some(a) = p.account_mut(id) {
                a.signed_out = Some(why.to_owned());
            }
        }
        self.touch();
        None
    }

    /// Write the pool now (for what must be kept before a provider is
    /// asked), with the store's lock already held (`fresh`).
    async fn save_now(&self) {
        // A small write, on this worker thread, before the provider is asked.
        if let Err(e) = tokio::task::block_in_place(|| self.write(false)) {
            tracing::warn!("pool: {e}");
        }
    }

    /// Write the pool as it is now: the store first (made now, the first
    /// time there's something to keep), the snapshot after, so that of two
    /// writes the later always has what the earlier had (Codex's review: a
    /// save's older snapshot written after a claim's own left the claim's
    /// intent out of the file). With `file_lock`, while another copy is at
    /// work, under the store's lock, keeping the sign-ins it renewed.
    /// Blocks.
    fn write(&self, file_lock: bool) -> Result<(), String> {
        self.write_opening(file_lock, Store::open)
    }

    fn write_opening(&self, file_lock: bool, open: impl FnOnce() -> Result<(Store, Saved), String>) -> Result<(), String> {
        // (Under the store's lock every time: another copy's renewal, and a
        // backup put back by Preferences, are made under it too; #17.)
        let held = if file_lock { self.store_lock()? } else { None };
        let mut store = self.store.lock().unwrap();
        if self.drain.retired() {
            return Err(/* words */ "This copy of Token Manager has handed over.".into());
        }
        // (Put back from a backup since it was opened: opened again, never
        // saved over.)
        if store.as_ref().is_some_and(Store::restored) {
            drop(store);
            drop(held);
            self.reopen();
            return Err(/* words */ "Token Manager’s accounts were put back from a backup: they’re opened again.".into());
        }
        let (mut snapshot, pending, renewed) = {
            let mut p = self.pool.lock().unwrap();
            if !p.loaded {
                return Err(/* words */ "Token Manager’s accounts aren’t open.".into());
            }
            let mut writes = self.writes.lock().unwrap();
            // A deferred usage save can wake while the launcher holds
            // the final snapshot. Those turns already travel by pipe.
            if writes.closed {
                return Ok(());
            }
            writes.snapshot(&mut p);
            drop(writes);
            (p.saved.clone(), p.unsaved.iter().map(|(id, n)| (id.clone(), *n)).collect::<Vec<_>>(), !p.renewed_here.is_empty())
        };
        // (Whenever another copy works beside this one: a save from a
        // renewal, which holds the store's lock already, as much as the
        // saver's; Neon's third review, 2026-11-29, #4: the renewal's own
        // save wrote back another account's spent token.)
        if self.drain.shares_store()
            && let Some(st) = store.as_ref()
        {
            let last = !self.drain.overlapping();
            self.adopt_newer(&st.read()?, &mut snapshot);
            if last {
                self.drain.last_renewals_merged();
            }
        }
        if store.is_none() && self.lazy {
            // (Found kept after all, where nothing was as the pool opened (a
            // folder that came back, a restore meanwhile): what's there taken
            // in with what's here, never written over; Astra's second
            // review, 2026-11-28, #14.)
            let (st, found) = open()?;
            if !found.accounts.is_empty() || !found.credentials.is_empty() {
                let mut p = self.pool.lock().unwrap();
                taken_found(&mut p.saved, found);
                self.writes.lock().unwrap().snapshot(&mut p);
                snapshot = p.saved.clone();
            } else if found.never_credits {
                // A backup can restore the preference without any rows.
                self.pool.lock().unwrap().saved.never_credits = true;
                snapshot.never_credits = true;
            }
            *store = Some(st);
        }
        let saved = match store.as_ref() {
            Some(st) => st.save(&snapshot),
            // (None to keep it in: a test's.)
            None => Ok(()),
        };
        if saved.is_ok() && renewed {
            // Only a renewal holding this same file lock can add an ID.
            self.pool.lock().unwrap().renewed_here.clear();
        }
        // (Those taken in that this save held: in the vault now, unless
        // another was taken in for it meanwhile, which this save didn't
        // hold.)
        if saved.is_ok() && !pending.is_empty() {
            let deferred = in_the_vault(&mut self.pool.lock().unwrap(), &pending);
            drop(store);
            self.saved_sign_ins(deferred);
        }
        saved
    }

    /// Sign-ins taken in just saved (`write`): what waited on them goes on.
    /// A quota read put off for one (its sign-in due) is made, and the
    /// hosts are carried what's here now: what's carried to them waits for
    /// an account's first save (`hosted`).
    fn saved_sign_ins(&self, deferred: Vec<String>) {
        if let Some(me) = self.me.get().and_then(std::sync::Weak::upgrade) {
            for id in deferred {
                me.sync_soon(Some(id));
            }
        }
        self.say_changed();
    }

    /// Spend one of account `id`'s reset credits (the soonest to expire),
    /// then read its quota again.
    pub async fn redeem(&self, id: &str) -> Result<(), String> {
        self.redeem_credit(id, None, Why::Asked).await.map_err(|e| e.to_string())
    }

    /// The lock a provider's claims are made under, one at a time: one
    /// claimed while a request waited may serve it too (Codex's review: two
    /// requests turned away together each claimed one).
    fn claims_gate(&self, provider: Provider) -> Arc<tokio::sync::Mutex<()>> {
        self.lock_for(&format!("\u{0}claims {}", provider_index(provider)))
    }

    /// Every provider's claims held, once none is being made (waited for
    /// `within` at most; not from the runtime's threads): what a handover
    /// holds while the new copy starts and this one retires, so no claim
    /// is under way across it (Codex's third review: one made here as the
    /// copy started could be made again there, its intent kept but not
    /// how it went). One waiting for the gate meanwhile then finds this
    /// copy retired, and isn't made. None if one is still under way.
    pub fn claims_closed(&self, within: Duration) -> Option<Vec<tokio::sync::OwnedMutexGuard<()>>> {
        let gates: Vec<_> = Provider::SERVED.into_iter().map(|p| self.claims_gate(p)).collect();
        if let Some(held) = gates.iter().map(|g| g.clone().try_lock_owned().ok()).collect::<Option<Vec<_>>>() {
            return Some(held);
        }
        if within.is_zero() {
            return None;
        }
        // Cancel the wait itself. A thread left waiting for Codex
        // would keep Claude's gate long after the handover timed out.
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().ok()?;
        runtime.block_on(async move {
            tokio::time::timeout(within, async move {
                let mut held = Vec::with_capacity(gates.len());
                for gate in gates {
                    held.push(gate.lock_owned().await);
                }
                held
            })
            .await
            .ok()
        })
    }

    /// Claim the credit `credit` of account `id` (None: the best manually
    /// claimable credit via [`Account::manual_credit`]) for `why`, under
    /// `claims_gate(provider)`. Never for an account whose sign-in went to
    /// another pool (`kept_on`): that pool claims for it.
    pub async fn redeem_credit(&self, id: &str, credit: Option<&str>, why: Why) -> Result<(), Claimed> {
        if self.drain.retired() {
            return Err(Claimed::NotNow(/* words */ "This copy of Token Manager has handed over.".into()));
        }
        let provider = self.pool.lock().unwrap().account(id).map(|a| a.provider).filter(|p| p.is_served()).ok_or_else(|| Claimed::NotNow(/* words */ "No such account.".into()))?;
        let _work = crate::ownership::admit(provider).map_err(Claimed::NotNow)?;
        let gate = self.claims_gate(provider);
        let _gate = gate.lock().await;
        if self.drain.retired() {
            return Err(Claimed::NotNow(/* words */ "This copy of Token Manager has handed over.".into()));
        }
        // (Looked at under the gate: given to another pool meanwhile, it
        // is that pool's to claim for, `hosted::give`.)
        if let Some(keeper) = self.pool.lock().unwrap().account(id).and_then(|a| a.kept_on.clone()) {
            return Err(Claimed::NotNow(format!(/* words */ "Its sign-in is kept on {keeper}’s Token Manager, which claims its resets.")));
        }
        self.redeem_locked(id, credit, why, false, None, None, false).await.map(|_| ())
    }

    /// Valid Claude organization UUID check shared by sync and redemption.
    fn valid_claude_org(org: Option<&str>) -> bool {
        org.filter(|o| !o.is_empty() && o.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')).is_some()
    }

    /// Ensure an Antigravity account's `cloudaicompanionProject` is cached in
    /// `Credential::account_id` (and update `Account::plan` from `loadCodeAssist`).
    /// Coalesces concurrent discovery requests per account under a dedicated
    /// async lock so bursts never stampede `loadCodeAssist`.
    /// `cooldown_secs` throttles retries after failures or empty projects (`0` forces).
    /// Returns `true` ONLY when `loadCodeAssist` returned HTTP 401 Unauthorized
    /// (never on 400/403) so callers on the request path refresh and retry once.
    async fn ensure_agy_project(&self, id: &str, cred: &mut Credential, like: Option<&crate::likeness::Like>, cooldown_secs: i64) -> bool {
        if cred.account_id.as_deref().map(str::trim).is_some_and(|s| !s.is_empty()) {
            return false;
        }
        let plock = self.profile_lock_for(id);
        let _held = plock.lock().await;
        // Re-check cached project after acquiring lock in case a concurrent
        // request already discovered it for this same credential.
        // A failed lookup must not postpone another account's first try.
        let identity = {
            let p = self.pool.lock().unwrap();
            if let Some(saved) = p.saved.credentials.get(id)
                && saved.access == cred.access
                && saved.refresh == cred.refresh
                && let Some(proj) = saved.account_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
            {
                cred.account_id = Some(proj.to_owned());
                return false;
            }
            p.identity(id)
        };
        if cooldown_secs > 0 && self.profile_tried.lock().unwrap().get(id).is_some_and(|&at| now() - at < cooldown_secs) {
            return false;
        }
        let sgen = self.sync_gen(id);
        let profiled_access = cred.access.clone();
        let profiled_refresh = cred.refresh.clone();
        let tried = |s: &Self| {
            let p = s.pool.lock().unwrap();
            if p.identity(id) == identity && s.sync_gen(id) == sgen {
                s.profile_tried.lock().unwrap().insert(id.to_owned(), now());
            }
        };
        match upstream::agy_profile(&self.client_for(id), &self.up, cred, like).await {
            Ok((project, plan)) => {
                if self.sync_gen(id) != sgen {
                    return false;
                }
                let mut touched = false;
                {
                    let mut p = self.pool.lock().unwrap();
                    let still_same_cred = p.identity(id) == identity && p.saved.credentials.get(id).is_some_and(|c| c.access == profiled_access && c.refresh == profiled_refresh);
                    // (Under the pool's lock, its sign-in checked: the
                    // pool's, then the timers', `timers_as`.)
                    if still_same_cred {
                        if project.is_none() {
                            self.profile_tried.lock().unwrap().insert(id.to_owned(), now());
                        } else {
                            self.profile_tried.lock().unwrap().remove(id);
                        }
                    }
                    if still_same_cred {
                        if let Some(proj) = project {
                            cred.account_id = Some(proj.clone());
                            if let Some(c) = p.saved.credentials.get_mut(id) {
                                c.account_id = Some(proj);
                                touched = true;
                            }
                        }
                        if let Some(pl) = plan
                            && let Some(a) = p.account_mut(id)
                            && a.plan.as_deref() != Some(pl.as_str())
                        {
                            a.plan = Some(pl);
                            touched = true;
                        }
                    }
                }
                if touched {
                    self.touch();
                }
                false
            }
            Err(ref e) if e.is_unauthorized() => {
                tried(self);
                true
            }
            Err(_) => {
                tried(self);
                false
            }
        }
    }

    fn is_critical_remote_record(r: &RemoteClaimRecord) -> bool {
        matches!(r.result, Some(RemoteClaim::Redeemed { .. })) || r.error_kind.as_deref() == Some("unclear")
    }

    fn prune_remote_claims(records: &mut Vec<RemoteClaimRecord>, t: i64) {
        let mut critical: Vec<RemoteClaimRecord> = Vec::new();
        let mut ephemeral: Vec<RemoteClaimRecord> = Vec::new();
        for r in records.drain(..) {
            if Self::is_critical_remote_record(&r) {
                if t - r.at <= 7 * 86_400 {
                    critical.push(r);
                }
            } else if t - r.at <= 86_400 {
                ephemeral.push(r);
            }
        }
        // (The oldest go first, by when, whatever order they were kept in:
        // a reopened vault has the sidecar's after the base's; Astra's
        // second review, #42: a recent Claude outcome went before 127
        // older Antigravity ones.)
        critical.sort_by_key(|r| r.at);
        ephemeral.sort_by_key(|r| r.at);
        if critical.len() > 128 {
            let excess = critical.len() - 128;
            critical.drain(..excess);
        }
        if ephemeral.len() > 32 {
            let excess = ephemeral.len() - 32;
            ephemeral.drain(..excess);
        }
        records.extend(critical);
        records.extend(ephemeral);
    }

    fn record_remote_claim_pending_locked(p: &mut Pool, op_id: &str, account: &str) {
        let t = now();
        p.saved.remote_claims.retain(|r| r.op_id != op_id);
        p.saved.remote_claims.push(RemoteClaimRecord {
            op_id: op_id.to_owned(),
            at: t,
            account: Some(account.to_owned()),
            result: None,
            error_kind: Some("unclear".into()),
            error: Some("Reset claim is still in flight.".into()),
        });
        Self::prune_remote_claims(&mut p.saved.remote_claims, t);
    }

    fn make_remote_record(op_id: &str, account: Option<String>, outcome: Result<&RemoteClaim, &Claimed>, t: i64) -> RemoteClaimRecord {
        match outcome {
            Ok(claim) => RemoteClaimRecord { op_id: op_id.to_owned(), at: t, account: Some(claim.account().to_owned()), result: Some(claim.clone()), error_kind: None, error: None },
            Err(e) => {
                let kind = match e {
                    Claimed::Refused(_) => "refused",
                    Claimed::NotNow(_) | Claimed::Unsupported(_) => "not_now",
                    Claimed::NoRecord(_) => "no_record",
                    Claimed::Unreachable(_) => "unreachable",
                    Claimed::Unclear(_) => "unclear",
                };
                RemoteClaimRecord { op_id: op_id.to_owned(), at: t, account, result: None, error_kind: Some(kind.into()), error: Some(e.to_string()) }
            }
        }
    }

    fn resolve_pending_ops_for_account_locked(p: &mut Pool, account: &str, outcome: Result<&RemoteClaim, &Claimed>) -> bool {
        let t = now();
        let mut resolved = false;
        for rec in &mut p.saved.remote_claims {
            if rec.error_kind.as_deref() == Some("unclear") && rec.account.as_deref() == Some(account) {
                *rec = Self::make_remote_record(&rec.op_id, Some(account.to_owned()), outcome, t);
                resolved = true;
            }
        }
        if resolved {
            Self::prune_remote_claims(&mut p.saved.remote_claims, t);
        }
        resolved
    }

    /// Google's refusal of `family` on `a` until `until`, kept (under the
    /// pool's lock, as it's decided): of the bucket whose reset its time is,
    /// where exactly one bucket covering `family` resets then (every model
    /// of the bucket out with it: what a spent bucket means), that bucket
    /// marked spent; else of the model alone (two buckets resetting then:
    /// neither marked spent on a guess), with a window of its own to show
    /// it; of the account where the request named no model. Its time only
    /// ever moves later. What the copy at work is told of it, handed over.
    fn keep_agy_refusal(a: &mut Account, family: &str, until: i64) -> KeptRefusal {
        let synthetic = |w: &Window| w.name.starts_with("model:") || w.name == "quota";
        let matched: Vec<usize> =
            a.windows.iter().enumerate().filter(|(_, w)| !synthetic(w) && w.applies_to(family) && w.resets_at.is_some_and(|r| r.abs_diff(until) <= BUCKET_SAME)).map(|(i, _)| i).collect();
        if let [i] = matched[..] {
            // (The bucket keeps its reset as read: what a second refusal of
            // it is matched by, never this one's time; Astra's third review,
            // #5: put in its place, a second refusal 28 minutes the other
            // side of the reset missed the bucket.)
            let (name, models, reset) = (a.windows[i].name.clone(), a.windows[i].models.clone(), a.windows[i].resets_at);
            a.refuse_bucket(&name, &models, reset, until);
            let kept = a.bucket_refusals.get(&name).cloned();
            let w = &mut a.windows[i];
            w.used = w.used.max(100.0);
            return (vec![w.clone()], None, None, kept.map(|r| (name, r)));
        }
        let model_only = !family.is_empty();
        let held = if model_only {
            a.refuse_model(family, until);
            a.model_cooldowns.get(family).copied().unwrap_or(until)
        } else {
            a.refuse_all(until);
            a.cooldown_until.unwrap_or(until)
        };
        let synth = refusal_window(family, held);
        a.merge_windows(vec![synth.clone()]);
        if model_only { (vec![synth], None, Some((family.to_owned(), held)), None) } else { (vec![synth], Some(held), None, None) }
    }

    /// Drop synthetic Antigravity fallback/429 windows once authoritative real
    /// buckets arrive, and set what's read against the refusals Google gave.
    ///
    /// A refusal is true until the time Google gave (`Account::
    /// bucket_refusals`, `model_cooldowns`, `cooldown_until`): nothing a
    /// reading says shortens one, whenever it was asked and whatever it
    /// shows (a sliver left, a refill, its reset left out), so a reading
    /// arriving late has nothing to get wrong. A refused bucket stays spent
    /// in what's read, and ends early only where this reading shows its own
    /// reset moved on past the one it had when refused (a new period).
    /// (Before, a reading that showed a refused window under 100% settled
    /// the refusal: the pool went back at every read to an account Google
    /// had turned away, to be turned away again.)
    fn reconcile_agy_windows(a: &mut Account, real_windows: &mut [Window], t: i64) {
        if a.provider != Provider::Antigravity || real_windows.is_empty() {
            return;
        }
        a.windows.retain(|w| !w.name.starts_with("model:") && w.name != "quota" && !w.name.starts_with("models:") && w.name != "available_models");
        a.bucket_refusals.retain(|name, r| {
            if r.until <= t {
                return false;
            }
            let Some(w) = real_windows.iter_mut().find(|w| &w.name == name) else { return true };
            if let (Some(now_resets), Some(then)) = (w.resets_at, r.reset)
                && now_resets > then.saturating_add(BUCKET_SAME as i64)
            {
                return false;
            }
            // (Spent, its reset as read: `keep_agy_refusal`.)
            w.used = w.used.max(100.0);
            true
        });
        Self::show_refusals(a, t);
    }

    /// Each refusal of an Antigravity model alone, or of every model,
    /// that holds now, shown by a window of its own (`refusal_window`),
    /// whatever a reading or a claim did to the windows. Dropped with the
    /// synthetic windows at the read the refusal itself starts, it was
    /// shown nowhere for days: the Accounts tab and Deskbar showed the
    /// account usable, and a claim of a bucket shared by every model,
    /// finding nothing of the model's own spent, dropped the refusal
    /// (Opus's third review, #1).
    fn show_refusals(a: &mut Account, t: i64) {
        if a.provider != Provider::Antigravity {
            return;
        }
        let mut shown: Vec<Window> = a.model_cooldowns.iter().filter(|&(_, &c)| c > t).map(|(family, &c)| refusal_window(family, c)).collect();
        if let Some(c) = a.cooldown_until.filter(|&c| c > t) {
            shown.push(refusal_window("", c));
        }
        a.merge_windows(shown);
    }

    fn update_credits(a: &mut Account, request: Option<&(String, String)>, report: upstream::CreditReport) -> bool {
        // A list read before this request cannot prove its outcome.
        if !a.credits_match_login() || a.redeeming.as_ref() != request {
            return false;
        }
        let waiting = a.redeeming.as_ref().is_some_and(|(id, _)| report.uncertain(id));
        let changed = a.credits != report.available || a.awaiting_grant_list != waiting;
        a.credits = report.available;
        a.awaiting_grant_list = waiting;
        changed
    }

    /// A missing grant on the same organization's list establishes the
    /// reset even if its saved request still awaits reconciliation.
    fn missing_grant(a: &Account) -> Option<(crate::model::ResetCredit, i64)> {
        let (credit, asked) = Self::pending_grant(a)?;
        (!a.awaiting_grant_list && !a.credits.iter().any(|c| c.id == credit.id)).then_some((credit, asked))
    }

    fn pending_grant(a: &Account) -> Option<(crate::model::ResetCredit, i64)> {
        let (id, request) = a.redeeming.as_ref()?;
        let g = a.pending_grant.as_ref()?;
        if &g.id != id || &g.request != request || !a.credits_match_login() || g.asked_ms <= 0 || g.asked_ms > now_ms() {
            return None;
        }
        let credit = crate::model::ResetCredit { id: g.id.clone(), clears: g.clears.clone(), gives_back_weekly: g.gives_back_weekly, ..Default::default() };
        Some((credit, g.asked_ms))
    }

    /// A predecessor's 429 can reach us after a claim that the provider
    /// has yet to confirm. Keep one previous reading for a refusal whose
    /// deadline identifies one covered meter. Ambiguous holds stand.
    fn before_refusal(a: &mut Account, credit: &crate::model::ResetCredit, windows: &[Window], cooldown: Option<i64>, model: Option<&(String, i64)>) -> Option<Box<crate::model::BeforeRefusal>> {
        let (family, deadline, until, at) = match (cooldown, model) {
            (Some(c), None) => (None, c, a.cooldown_until, a.cooldown_at),
            (None, Some((f, c))) => (Some(f), *c, a.model_cooldowns.get(f).copied(), a.model_cooldown_at.get(f).copied()),
            _ => return None,
        };
        let mut matching = windows.iter().filter(|w| w.used >= 100.0 && w.resets_at == Some(deadline) && family.map_or_else(|| w.is_shared(), |f| !w.is_shared() && w.applies_to(f)));
        let meter = matching.next()?;
        if matching.next().is_some() || !credit.clears(a.provider, meter) || windows.iter().filter(|w| w.name == meter.name).count() != 1 {
            return None;
        }
        if let Some(saved) = a.pending_grant.as_mut()?.before_refusal.take()
            && saved.meter == meter.name
            && saved.family.as_ref() == family
        {
            return Some(saved);
        }
        let window = a.windows.iter().find(|w| w.name == meter.name).cloned();
        Some(Box::new(crate::model::BeforeRefusal { meter: meter.name.clone(), window, family: family.cloned(), until, at, login: a.login, org: a.org.clone() }))
    }

    fn undo_earlier_refusal(a: &mut Account, credit: &crate::model::ResetCredit) {
        let Some(before) = a.pending_grant.as_mut().and_then(|g| g.before_refusal.take()) else { return };
        if before.login != a.login || before.org != a.org {
            return;
        }
        let Some(index) = a.windows.iter().position(|w| w.name == before.meter && w.used >= 100.0 && credit.clears(a.provider, w)) else { return };
        if let Some(f) = before.family {
            a.model_cooldowns.remove(&f);
            a.model_cooldown_at.remove(&f);
            if let Some(until) = before.until {
                a.model_cooldowns.insert(f.clone(), until);
            }
            if let Some(at) = before.at {
                a.model_cooldown_at.insert(f, at);
            }
        } else {
            a.cooldown_until = before.until;
            a.cooldown_at = before.at;
        }
        if let Some(window) = before.window {
            a.windows[index] = window;
        } else {
            a.windows.remove(index);
        }
    }

    /// A recovered claim can arrive after a fresh reading. Keep its
    /// figures and any refusal recorded since the claim went out.
    fn apply_grant(a: &mut Account, credit: &crate::model::ResetCredit, sent: i64, recovered: bool) -> (bool, Vec<String>, Vec<String>) {
        let provider = a.provider;
        if recovered {
            Self::undo_earlier_refusal(a, credit);
        }
        let scope = a.grant_scope(credit);
        let cleared_shared = scope.cleared_shared;
        let agy = provider == Provider::Antigravity;
        let model_at = a.model_cooldown_at.clone();
        let stands = |at: Option<i64>| (agy || recovered) && at.is_some_and(|at| at >= sent);
        if cleared_shared {
            let covers_hold = (recovered && a.cooldown_at.is_none()) || scope.covers_account_hold(a, credit, a.cooldown_until);
            if covers_hold && !stands(a.cooldown_at) && !(recovered && a.windows.iter().any(|w| w.is_shared() && w.exhausted(now()) && !credit.clears(provider, w))) {
                a.cooldown_until = None;
                a.cooldown_at = None;
            }
            // Clear `paid` only when this reset actually covers
            // the meter that put the account on usage credits.
            if a.paid.as_ref().is_some_and(|paid| (!recovered || paid.at_ms() < sent) && scope.covers_paid(credit, &paid.meter)) {
                a.paid = None;
            }
        }
        if !recovered {
            for w in a.windows.iter_mut().filter(|w| credit.clears(provider, w)) {
                w.used = 0.0;
            }
        }
        a.model_cooldowns.retain(|k, until| stands(model_at.get(k).copied()) || !scope.covers_model_hold(provider, &a.windows, credit, k, *until));
        a.model_paid.retain(|k, paid| (recovered && paid.at_ms() >= sent) || !scope.covers_model_paid(provider, credit, k, &paid.meter));
        let ClearedScope { cleared_models, cleared_windows, .. } = scope;
        a.buckets_given_back(cleared_shared, &cleared_windows, sent);
        if cleared_shared && agy {
            let t = now();
            a.model_cooldowns
                .retain(|k, _| stands(model_at.get(k).copied()) || a.windows.iter().any(|w| !w.is_shared() && !credit.clears(provider, w) && w.applies_to(k) && w.exhausted(t)));
            a.model_paid.retain(|k, _| a.windows.iter().any(|w| !w.is_shared() && !credit.clears(provider, w) && w.applies_to(k) && w.exhausted(t)));
        }
        a.model_cooldown_at.retain(|k, _| a.model_cooldowns.contains_key(k));
        // (A refusal that stands, shown, whatever was cleared.)
        Self::show_refusals(a, now());
        (cleared_shared, cleared_models, cleared_windows)
    }

    /// An older vault can contain just the IDs. Only an existing claim
    /// for this request can date a confirmation of an earlier reset.
    fn begin_grant(a: &mut Account, credit: &crate::model::ResetCredit, request: &str) -> Option<(crate::model::ResetCredit, i64)> {
        if a.redeeming.as_ref().is_some_and(|(grant, key)| grant == &credit.id && key == request) {
            return Self::pending_grant(a);
        }
        a.start_claim(credit, request);
        None
    }

    /// A retry can spend the grant now or confirm that it was spent
    /// earlier. Only the second case preserves later refusals.
    fn confirm_grant(p: &mut Pool, id: &str, credit: &crate::model::ResetCredit, sent: i64, previous: Option<(crate::model::ResetCredit, i64)>, reply: &upstream::ClaimReply) -> ClearedScope {
        let a = p.account_mut(id).expect("same login under the pool lock");
        let grant = if reply.already_used { previous.filter(|saved| saved.1 <= sent && Self::pending_grant(a).as_ref() == Some(saved)) } else { Some((credit.clone(), sent)) };
        if reply.summary.is_none() {
            // A refresh can already account for a previous use of this
            // grant. A fresh reset still costs one from the latest balance.
            let before = if reply.already_used && grant.is_some() { a.pending_grant.as_ref().and_then(|g| g.remaining_at_start) } else { None };
            if let Some(c) = a.credits.iter_mut().find(|c| c.id == credit.id)
                && before.is_none_or(|n| c.remaining >= n)
            {
                c.remaining = c.remaining.saturating_sub(1);
            }
            a.credits.retain(|c| c.remaining > 0);
        }
        Self::settle_grant(p, id, grant, reply.already_used)
    }

    /// Both a missing grant and an explicit previous-use reply can
    /// settle a claim. An older vault may lack the time and scope.
    fn settle_grant(p: &mut Pool, id: &str, grant: Option<(crate::model::ResetCredit, i64)>, recovered: bool) -> ClearedScope {
        let a = p.account_mut(id).expect("same login under the pool lock");
        let (cleared_shared, cleared_models, cleared_windows) =
            if let Some((credit, asked)) = &grant { Self::apply_grant(a, credit, *asked, recovered) } else { (a.provider == Provider::Codex, Vec::new(), Vec::new()) };
        a.end_claim();
        a.redeem_tried = None;
        let scope = ClearedScope { reset_id: crate::store::new_uuid(), cleared_shared, cleared_models, cleared_windows };
        let at = if recovered { grant.as_ref().map_or_else(now_ms, |(_, asked)| *asked) } else { now_ms() };
        p.record_reset(id, at, grant.as_ref().map(|(credit, _)| credit), scope.clone());
        scope
    }

    #[allow(clippy::too_many_arguments)]
    async fn redeem_locked(
        &self,
        id: &str,
        credit: Option<&str>,
        why: Why,
        allow_legacy_borrowed: bool,
        remote_op: Option<&str>,
        deadline: Option<std::time::Instant>,
        reconcile_pending_only: bool,
    ) -> Result<RedeemedInfo, Claimed> {
        if self.drain.retired() {
            return Err(Claimed::NotNow(/* words */ "This copy of Token Manager has handed over.".into()));
        }
        let lock = self.lock_for(&format!("redeem:{id}"));
        let _held = lock.lock().await;
        if self.drain.retired() {
            return Err(Claimed::NotNow(/* words */ "This copy of Token Manager has handed over.".into()));
        }
        enum PendingCheck {
            Proceed(Provider, Option<String>, crate::model::ResetCredit, String, bool, (u64, i64)),
            AlreadyUsed(RedeemedInfo, bool),
        }
        let check = {
            let mut p = self.pool.lock().unwrap();
            // (The identity the grant is chosen for, taken with it: what's
            // got, asked and settled after is that one's alone, the claim
            // given up where the row is another's by then; Neon's and
            // Astra's second reviews, 2026-11-28, #2 and #24: taken after
            // the sign-in and profile reads, A's grant was claimed as B's.)
            let a = p.account(id).ok_or_else(|| Claimed::NotNow(/* words */ "No such account.".into()))?;
            let claimed_as = (p.identity(id), a.login);
            if !allow_legacy_borrowed && let Some(keeper) = &a.kept_on {
                return Err(Claimed::NotNow(format!(/* words */ "This account’s reset credits are claimed by {keeper}, which keeps its sign-in.")));
            }
            if reconcile_pending_only && a.redeeming.is_none() {
                return Err(Claimed::NotNow("No pending reset claim remains for this account.".into()));
            }
            if a.redeeming.is_none() && p.saved.accounts.iter().any(|other| other.provider == a.provider && (other.kept_on.is_none() || allow_legacy_borrowed) && other.redeeming.is_some()) {
                return Err(Claimed::Unclear(/* words */ "A previous reset claim still needs to be reconciled.".into()));
            }
            if why != Why::Asked && (!a.enabled || a.signed_out.is_some() || !p.usable(a)) {
                return Err(Claimed::NotNow(/* words */ "This account is unavailable.".into()));
            }
            let a = p.account_mut(id).expect("account checked under this lock");
            let t = now();
            // The organization can change between sign-ins under one
            // address. Its first credit list cannot settle another's claim.
            if let Some(expected) = a.claim_org()
                && a.org.as_deref().is_some_and(|org| org != expected)
            {
                return Err(Claimed::Unclear(/* words */ "A previous reset claim still needs to be reconciled.".into()));
            }
            match a.redeeming.clone() {
                Some((cid, request)) => match a.credits.iter().find(|c| c.id == cid).cloned() {
                    Some(c) => PendingCheck::Proceed(a.provider, a.org.clone(), c, request, true, claimed_as),
                    None if a.awaiting_grant_list || (a.claim_org().is_some() && a.org.is_none()) => {
                        return Err(Claimed::Unclear(/* words */ "A previous reset claim still needs to be reconciled.".into()));
                    }
                    None => {
                        // (Gone from what the provider lists: it was used.)
                        let recovered = Self::missing_grant(a);
                        let ClearedScope { reset_id: rid, cleared_shared, cleared_models, cleared_windows } = Self::settle_grant(&mut p, id, recovered, true);
                        let a = p.account(id).expect("same login under the pool lock");
                        let windows = a.windows.clone();
                        let credits = a.credits.clone();
                        let claim = RemoteClaim::Redeemed {
                            account: id.to_owned(),
                            credit_id: cid.clone(),
                            reset_id: Some(rid.clone()),
                            cleared_shared,
                            cleared_models: cleared_models.clone(),
                            cleared_windows: cleared_windows.clone(),
                            windows,
                            credits,
                        };
                        let resolved = Self::resolve_pending_ops_for_account_locked(&mut p, id, Ok(&claim));
                        PendingCheck::AlreadyUsed(RedeemedInfo { account: id.to_owned(), reset_id: Some(rid), cleared_shared, cleared_models, cleared_windows }, resolved)
                    }
                },
                None => {
                    let chosen = match (credit, &why) {
                        (Some(c), Why::Blocked(family)) => a.claims_for(family, t).into_iter().find(|(x, _)| x.id == c).map(|(x, _)| x.clone()),
                        (Some(c), Why::Expiring) => a.expiring_claim(t).filter(|x| x.id == c).cloned(),
                        (Some(c), Why::Asked) => a.credits.iter().find(|x| x.id == c && a.credit_claimable_now(x, t)).cloned(),
                        (None, _) => a.manual_credit(t).cloned(),
                    };
                    let c = chosen.ok_or_else(|| Claimed::NotNow(/* words */ "No reset credit to use for it now.".into()))?;
                    PendingCheck::Proceed(a.provider, a.org.clone(), c, crate::store::new_uuid(), false, claimed_as)
                }
            }
        };
        let (provider, mut org, credit, request, had_pending, (identity, login)) = match check {
            PendingCheck::Proceed(provider, org, credit, request, had_pending, claimed_as) => (provider, org, credit, request, had_pending, claimed_as),
            PendingCheck::AlreadyUsed(info, resolved) => {
                if resolved {
                    let _ = self.save_checked().await;
                }
                self.touch();
                return Ok(info);
            }
        };
        // Renew/verify the sign-in BEFORE persisting `a.redeeming` so a sign-in
        // failure never leaves a stranded pending reset claim on disk. (Of
        // the identity the grant was chosen for: each write after, a
        // failure's throttle too, made only while the row is still its.)
        // One email can belong to two workspaces. A new sign-in can
        // arrive while the first one is renewing or reading its profile.
        let same_login = |p: &Pool| p.identity(id) == identity && p.account(id).is_some_and(|a| a.login == login);
        let another = || Claimed::NotNow(/* words */ "It was signed in as another account as its reset was claimed.".into());
        let mut cred = match self.fresh(id, provider, None, 60).await {
            Ok(c) => {
                let p = self.pool.lock().unwrap();
                if !same_login(&p) || !p.account(id).is_some_and(|a| p.usable(a)) {
                    return Err(another());
                }
                c
            }
            Err(e) => {
                let mut p = self.pool.lock().unwrap();
                if same_login(&p)
                    && let Some(a) = p.account_mut(id)
                {
                    a.redeem_tried = Some(now());
                }
                return Err(Claimed::NotNow(e.to_string()));
            }
        };
        // For Claude, ensure the organization UUID is known BEFORE persisting
        // `a.redeeming` so a missing org never strands a pending claim and
        // blocks other accounts. If missing, try healing it from `/api/oauth/profile`.
        if provider == Provider::Claude {
            if !Self::valid_claude_org(org.as_deref()) {
                let sgen = self.sync_gen(id);
                if let Ok(Some(fetched)) = upstream::profile_org(&self.client_for(id), &self.up, &cred, self.like(id).as_ref()).await
                    && Self::valid_claude_org(Some(&fetched))
                    && self.sync_gen(id) == sgen
                {
                    let mut p = self.pool.lock().unwrap();
                    if !same_login(&p) {
                        return Err(another());
                    }
                    if let Some(a) = p.account_mut(id) {
                        a.org = Some(fetched.clone());
                    }
                    drop(p);
                    self.touch();
                    org = Some(fetched);
                }
            }
            if !Self::valid_claude_org(org.as_deref()) {
                let mut p = self.pool.lock().unwrap();
                if !same_login(&p) {
                    return Err(another());
                }
                if let Some(a) = p.account_mut(id) {
                    // The first request may have reached Claude before a
                    // new sign-in left the organization to a profile read.
                    if !had_pending {
                        a.end_claim();
                    }
                    a.redeem_tried = Some(now());
                }
                drop(p);
                self.touch();
                let msg = /* words */ "This account's Claude organization isn't known: sign in again.".into();
                return Err(if had_pending { Claimed::Unclear(msg) } else { Claimed::NotNow(msg) });
            }
        } else if provider == Provider::Antigravity {
            self.ensure_agy_project(id, &mut cred, self.like(id).as_ref(), 0).await;
            if cred.account_id.as_deref().map(str::trim).is_none_or(str::is_empty) {
                let mut p = self.pool.lock().unwrap();
                if !same_login(&p) {
                    return Err(another());
                }
                if let Some(a) = p.account_mut(id) {
                    // Never erase an already-persisted pending claim during
                    // reconciliation on a transient project-discovery failure:
                    // keep `a.redeeming` intact so the original requestId is reused.
                    if !had_pending {
                        a.end_claim();
                    }
                    a.redeem_tried = Some(now());
                }
                drop(p);
                self.touch();
                let msg = "This account's Antigravity project isn't known: sync or sign in again.".to_owned();
                return Err(if had_pending { Claimed::Unclear(msg) } else { Claimed::NotNow(msg) });
            }
        }
        // A renewal, a profile lookup and the vault write can each
        // outlast the need for a reset. An existing request ID still
        // needs its answer, and a manual claim is the user's choice.
        let still_needed = |p: &Pool| {
            if had_pending || why == Why::Asked {
                return true;
            }
            let Some(a) = p.account(id).filter(|a| a.enabled && a.signed_out.is_none() && p.usable(a)) else { return false };
            let same = |c: &crate::model::ResetCredit| c.id == credit.id && c.clears == credit.clears && c.gives_back_weekly == credit.gives_back_weekly;
            match &why {
                Why::Blocked(family) => a.claims_for(family, now()).into_iter().any(|(c, _)| same(c)),
                Why::Expiring => a.expiring_claim(now()).is_some_and(same),
                Why::Asked => true,
            }
        };
        let no_credit = || Claimed::NotNow(/* words */ "No reset credit to use for it now.".into());
        // Re-verify deadline, retirement, and ownership under lock right before
        // persisting intent so a slow profile/token refresh or handover can
        // never dispatch an expired or out-of-custody upstream POST. (And the
        // account it's claimed as: what comes back is settled on that one
        // alone, never on one it's signed in as since; Astra's second
        // review, #11.)
        let previous = {
            if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                return Err(Claimed::NotNow("This reset request expired before sending.".into()));
            }
            let mut p = self.pool.lock().unwrap();
            if self.drain.retired() {
                return Err(Claimed::NotNow(/* words */ "This copy of Token Manager has handed over.".into()));
            }
            if !same_login(&p) {
                return Err(another());
            }
            if !still_needed(&p) {
                return Err(no_credit());
            }
            if had_pending && p.account(id).and_then(Account::claim_org).is_some_and(|expected| org.as_deref() != Some(expected)) {
                return Err(Claimed::Unclear(/* words */ "A previous reset claim still needs to be reconciled.".into()));
            }
            let Some(a) = p.account_mut(id) else {
                return Err(Claimed::NotNow(/* words */ "No such account.".into()));
            };
            if !allow_legacy_borrowed && let Some(keeper) = &a.kept_on {
                return Err(Claimed::NotNow(format!(/* words */ "This account’s reset credits are claimed by {keeper}, which keeps its sign-in.")));
            }
            let earlier = Self::begin_grant(a, &credit, &request);
            a.redeem_tried = Some(now());
            if let Some(op) = remote_op {
                Self::record_remote_claim_pending_locked(&mut p, op, id);
            }
            earlier
        };
        // (Kept atomically — both `a.redeeming` and any `remote_op` — before the provider is asked.)
        if let Err(e) = self.save_checked().await {
            let mut p = self.pool.lock().unwrap();
            if !had_pending {
                if same_login(&p)
                    && let Some(a) = p.account_mut(id)
                    && a.redeeming.as_ref().is_some_and(|(grant, key)| grant == &credit.id && key == &request)
                {
                    a.end_claim();
                }
                if let Some(op) = remote_op {
                    p.saved.remote_claims.retain(|r| r.op_id != op);
                }
            }
            return Err(Claimed::NotNow(e));
        }
        // A vault restored during the write may have replaced the row.
        let withdrawn = {
            let mut p = self.pool.lock().unwrap();
            let pending = p.account(id).and_then(|a| a.redeeming.as_ref());
            if !p.loaded || !same_login(&p) || pending.is_none_or(|(grant, key)| grant != &credit.id || key != &request) {
                return Err(another());
            }
            let withdrawn = !still_needed(&p);
            if withdrawn {
                let a = p.account_mut(id).expect("the same saved request under this lock");
                a.end_claim();
                a.redeem_tried = None;
                if let Some(op) = remote_op {
                    p.saved.remote_claims.retain(|r| r.op_id != op);
                }
            }
            withdrawn
        };
        if withdrawn {
            self.save_checked().await.map_err(Claimed::NotNow)?;
            return Err(no_credit());
        }
        // (When it was asked for: an Antigravity refusal recorded since
        // stands, whatever the reset clears; Astra's third review, #2.)
        let sent = now_ms();
        let result = upstream::redeem_reply(&self.client_for(id), &self.up, provider, &cred, org.as_deref(), &credit, &request, self.like(id).as_ref()).await;
        let mut info = RedeemedInfo { account: id.to_owned(), reset_id: None, cleared_shared: false, cleared_models: Vec::new(), cleared_windows: Vec::new() };
        let mut resolved_pending_ops = false;
        {
            let mut p = self.pool.lock().unwrap();
            // (Signed in as another account as it was claimed: the old
            // one's, and nothing of it is written on the new one, its
            // meters, its revision, its credits.)
            if !same_login(&p) {
                drop(p);
                tracing::info!("pool: ignored a {} reset reply after account {} changed", provider.client(), journal_account(id));
                // (Asked by a borrower: settled for good, so it's let go
                // there, nothing of the old one's put on the new; Astra's
                // second review, #25: kept as "not now", the borrower held
                // the provider's claims up till the record aged out.)
                return Err(if remote_op.is_some() { Claimed::Refused(SIGNED_IN_ANEW.into()) } else { another() });
            }
            if p.account(id).is_none_or(|a| !a.credits_match_login() || a.redeeming.as_ref().is_none_or(|(grant, key)| grant != &credit.id || key != &request)) {
                return Err(Claimed::Unclear(/* words */ "A previous reset claim still needs to be reconciled.".into()));
            }
            let confirmed = result.as_ref().ok().map(|reply| Self::confirm_grant(&mut p, id, &credit, sent, previous, reply));
            let mut post_claim: Option<Result<RemoteClaim, Claimed>> = None;
            if let Some(a) = p.account_mut(id) {
                match &result {
                    Ok(reply) => {
                        let ClearedScope { reset_id, cleared_shared, cleared_models, cleared_windows } = confirmed.expect("successful grant");
                        info.reset_id = Some(reset_id.clone());
                        if let Some(summary) = &reply.summary {
                            let t = now();
                            if !summary.windows.is_empty() {
                                a.paid_settled(Some(&summary.windows), t);
                                let mut windows = summary.windows.clone();
                                Self::reconcile_agy_windows(a, &mut windows, t);
                                a.merge_windows(windows);
                                a.synced = Some(t);
                            }
                            a.credits = summary.credits.clone();
                        }
                        info.cleared_shared = cleared_shared;
                        info.cleared_models = cleared_models.clone();
                        info.cleared_windows = cleared_windows.clone();
                        post_claim = Some(Ok(RemoteClaim::Redeemed {
                            account: id.to_owned(),
                            credit_id: credit.id.clone(),
                            reset_id: Some(reset_id),
                            cleared_shared,
                            cleared_models,
                            cleared_windows,
                            windows: a.windows.clone(),
                            credits: a.credits.clone(),
                        }));
                    }
                    // Refused outright: nothing was spent.
                    Err(Failure::Refused(e)) => {
                        a.end_claim();
                        post_claim = Some(Err(Claimed::Refused(e.clone())));
                    }
                    // Never left the pool (local build/validation/connect error): clear if newly set.
                    Err(Failure::NotSent(e)) => {
                        if !had_pending {
                            a.end_claim();
                            post_claim = Some(Err(Claimed::NotNow(e.clone())));
                        }
                    }
                    Err(Failure::Other(_)) => {}
                }
            }
            if let Some(ref outcome) = post_claim {
                resolved_pending_ops = Self::resolve_pending_ops_for_account_locked(&mut p, id, outcome.as_ref());
            }
        }
        if resolved_pending_ops {
            let _ = self.save_checked().await;
        }
        self.touch();
        // (What the provider says now, after either: what it reset, or the
        // credit it refused, which may be gone. Skip a redundant follow-up read
        // when the claim response already included a full `quotaSummary`.)
        let need_sync = !matches!(&result, Ok(reply) if reply.summary.as_ref().is_some_and(|s| !s.windows.is_empty()));
        if need_sync {
            self.sync(Some(id)).await;
        }
        match result {
            Ok(_) => Ok(info),
            Err(Failure::Refused(e)) => Err(Claimed::Refused(e)),
            Err(Failure::NotSent(e)) => Err(Claimed::NotNow(e)),
            Err(Failure::Other(e)) => Err(Claimed::Unclear(e)),
        }
    }

    /// Save now and say whether it was kept (none to keep it in, as in
    /// tests: kept enough).
    async fn save_checked(&self) -> Result<(), String> {
        let _write = self.writer()?;
        tokio::task::block_in_place(|| self.write(true)).map_err(|e| format!(/* words */ "Token Manager couldn’t keep the claim before making it: {e}"))
    }

    /// Refresh reset credits (and missing Claude org, or usage for a Codex
    /// cooldown without an exhausted window) for locally-kept enabled accounts
    /// of `provider` not checked in the last 60 s. Stops early as soon as a
    /// claimable candidate for `family` is found.
    async fn refresh_credits_if_stale(&self, provider: Provider, family: &str) {
        let t = now();
        let fetched_snapshot: HashMap<String, i64> = self.credits_fetched.lock().unwrap().clone();
        let stale: Vec<_> = {
            let p = self.pool.lock().unwrap();
            p.saved
                .accounts
                .iter()
                .filter(|a| a.provider == provider && a.enabled && a.signed_out.is_none() && a.kept_on.is_none() && p.usable(a))
                .filter(|a| fetched_snapshot.get(&a.id).is_none_or(|&at| t - at >= 60))
                .map(|a| {
                    let needs_org = provider == Provider::Claude && !Self::valid_claude_org(a.org.as_deref());
                    let needs_usage = a.cooldown_until.is_some_and(|c| c > t) && !a.windows.iter().any(|w| w.applies_to(family) && w.exhausted(t));
                    (a.id.clone(), a.login, needs_org, needs_usage)
                })
                .collect()
        };
        if stale.is_empty() {
            return;
        }
        let mut changed = false;
        for (id, login, needs_org, needs_usage) in stale {
            if self.drain.retired() {
                break;
            }
            let (revision, identity, request) = {
                let p = self.pool.lock().unwrap();
                (p.reset_revision(&id), p.identity(&id), p.account(&id).and_then(|a| a.redeeming.clone()))
            };
            let sgen = self.sync_gen(&id);
            let seq = self.begin_sync_seq(&id);
            let version = reports::Version { revision, identity, generation: sgen };
            self.timers_as(&id, version, seq, |s| {
                s.credits_fetched.lock().unwrap().insert(id.clone(), now());
            });
            let Ok(mut cred) = self.fresh(&id, provider, None, 60).await else { continue };
            let like = self.like(&id);
            let (fetched_windows, fetched_org, fetched_credits) = if provider == Provider::Antigravity {
                self.ensure_agy_project(&id, &mut cred, like.as_ref(), 60).await;
                let read = upstream::agy_quota_summary(&self.client_for(&id), &self.up, &cred, like.as_ref()).await;
                let c = match read.credits {
                    Ok(Some(c)) => {
                        self.timers_as(&id, version, seq, |s| {
                            s.credits_due.lock().unwrap().insert(id.clone(), now() + CREDITS_EVERY);
                        });
                        Some(c)
                    }
                    Ok(None) => None,
                    Err(e) => {
                        tracing::warn!("pool: {} account {} reset credit lookup {}", provider.client(), journal_account(&id), journal_failure(&e));
                        None
                    }
                };
                let w = match read.windows {
                    Ok(w) if !w.is_empty() => Some(w),
                    _ => None,
                };
                (w, None, c.map(upstream::CreditReport::known))
            } else {
                let fetched_windows = if needs_usage { upstream::usage(&self.client_for(&id), &self.up, provider, &cred, like.as_ref()).await.ok().map(|(w, _)| w) } else { None };
                let fetched_org =
                    if needs_org { upstream::profile_org(&self.client_for(&id), &self.up, &cred, like.as_ref()).await.ok().flatten().filter(|o| Self::valid_claude_org(Some(o))) } else { None };
                let fetched_credits = match upstream::credit_report(&self.client_for(&id), &self.up, provider, &cred, like.as_ref()).await {
                    Ok(c) => {
                        self.timers_as(&id, version, seq, |s| {
                            s.credits_due.lock().unwrap().insert(id.clone(), now() + CREDITS_EVERY);
                        });
                        Some(c)
                    }
                    Err(e) => {
                        tracing::warn!("pool: {} account {} reset credit lookup {}", provider.client(), journal_account(&id), journal_failure(&e));
                        None
                    }
                };
                (fetched_windows, fetched_org, fetched_credits)
            };
            let found_candidate = {
                let mut p = self.pool.lock().unwrap();
                // (Its order against the other reads checked, and kept, under
                // the pool's lock with what it writes: one critical section.)
                if !p.still(&id, revision, identity) || p.account(&id).is_none_or(|a| a.login != login) || self.sync_gen(&id) != sgen || !self.commit_sync_seq(&id, seq) {
                    continue;
                }
                if let Some(a) = p.account_mut(&id) {
                    let t = now();
                    if let Some(mut w) = fetched_windows {
                        a.paid_settled(Some(&w), t);
                        Self::reconcile_agy_windows(a, &mut w, t);
                        a.merge_windows(w);
                        changed = true;
                    }
                    if let Some(org) = fetched_org {
                        a.org = Some(org);
                        changed = true;
                    }
                    if let Some(c) = fetched_credits {
                        changed |= Self::update_credits(a, request.as_ref(), c);
                    }
                    !a.claims_for(family, t).is_empty()
                } else {
                    false
                }
            };
            if found_candidate {
                break;
            }
        }
        if changed {
            self.touch();
        }
    }

    /// Reconcile any locally-kept account with an unclear pending claim
    /// (`a.redeeming.is_some()`). Shared by local-only and mixed/remote paths.
    async fn reconcile_local_pending_locked(&self, provider: Provider, family: &str, tried: &HashMap<String, u64>, not_ready: &[String], kept_only: bool) -> Result<Option<KeptOutcome>, Claimed> {
        let t = now();
        let pending = {
            let p = self.pool.lock().unwrap();
            p.saved.accounts.iter().find(|a| a.provider == provider && a.kept_on.is_none() && a.redeeming.is_some()).map(|a| (a.id.clone(), a.redeem_tried))
        };
        let Some((id, last_tried)) = pending else { return Ok(None) };
        if last_tried.is_some_and(|r| t - r < 10) {
            return Err(Claimed::Unclear(/* words */ "A previous reset claim still needs to be reconciled.".into()));
        }
        match self.redeem_locked(&id, None, Why::Blocked(family.to_owned()), false, None, None, true).await {
            Ok(info) => Ok(Some(KeptOutcome::Redeemed(info))),
            Err(e @ Claimed::Unclear(_)) => {
                tracing::warn!("pool: {} account {} reset claim {}", provider.client(), journal_account(&id), e.journal_reason());
                Err(e)
            }
            Err(Claimed::NotNow(_) | Claimed::Unsupported(_) | Claimed::NoRecord(_) | Claimed::Unreachable(_)) => Err(Claimed::Unclear("A previous reset claim could not be reconciled yet.".into())),
            Err(Claimed::Refused(_)) => {
                let ready = self.pick_available(provider, family, tried, std::slice::from_ref(&id), not_ready, kept_only);
                Ok(ready.map(KeptOutcome::Ready))
            }
        }
    }

    fn pick_available(&self, provider: Provider, family: &str, tried: &HashMap<String, u64>, reconsider: &[String], not_ready: &[String], kept_only: bool) -> Option<String> {
        let p = self.pool.lock().unwrap();
        if kept_only {
            schedule::pick(&p.saved.accounts, provider, family, None, now(), &[], |a| {
                a.kept_on.is_none() && !not_ready.contains(&a.id) && p.usable(a) && (reconsider.contains(&a.id) || tried.get(&a.id) != Some(&p.reset_revision(&a.id)))
            })
            .map(|a| a.id.clone())
        } else {
            schedule::pick(&p.saved.accounts, provider, family, None, now(), &[], |a| {
                !not_ready.contains(&a.id) && p.usable(a) && (reconsider.contains(&a.id) || tried.get(&a.id) != Some(&p.reset_revision(&a.id)))
            })
            .map(|a| a.id.clone())
        }
    }

    /// Reconcile any pending unclear claim on a locally-kept account of
    /// `provider`, then claim the best locally-kept credit for `family`.
    /// Caller MUST hold `self.claims_gate(provider)`.
    #[allow(clippy::too_many_arguments)]
    async fn redeem_kept_locked(
        &self,
        provider: Provider,
        family: &str,
        tried: &HashMap<String, u64>,
        refused: &mut Vec<String>,
        not_ready: &[String],
        kept_only: bool,
        remote_op: Option<&str>,
        deadline: Option<std::time::Instant>,
    ) -> Result<KeptOutcome, Claimed> {
        if let Some(outcome) = self.reconcile_local_pending_locked(provider, family, tried, not_ready, kept_only).await? {
            return Ok(outcome);
        }
        let collect = |now_s: i64, skip: &[(String, String)]| -> Vec<(String, String, f64, usize, i64)> {
            let p = self.pool.lock().unwrap();
            let mut cands: Vec<_> = p
                .saved
                .accounts
                .iter()
                .filter(|a| a.provider == provider && a.enabled && a.signed_out.is_none() && a.kept_on.is_none())
                .filter(|a| a.redeem_tried.is_none_or(|r| now_s - r >= 60))
                .flat_map(|a| {
                    a.claims_for(family, now_s)
                        .into_iter()
                        .filter(|(c, _)| !skip.iter().any(|(si, sc)| si == &a.id && sc == &c.id))
                        .map(|(c, worth)| (a.id.clone(), c.id.clone(), worth, c.breadth(), c.expires_at.unwrap_or(i64::MAX)))
                })
                .collect();
            cands.sort_by(|x, y| y.2.total_cmp(&x.2).then(x.3.cmp(&y.3)).then(x.4.cmp(&y.4)));
            cands
        };
        let mut tried_pairs: Vec<(String, String)> = Vec::new();
        let mut refreshed = false;
        loop {
            let t = now();
            let candidates = collect(t, &tried_pairs);
            if candidates.is_empty() {
                if refreshed {
                    break;
                }
                refreshed = true;
                self.refresh_credits_if_stale(provider, family).await;
                if let Some(ready) = self.pick_available(provider, family, tried, refused, not_ready, kept_only) {
                    return Ok(KeptOutcome::Ready(ready));
                }
                continue;
            }
            for (id, credit, _, _, _) in candidates {
                if let Some(ready) = self.pick_available(provider, family, tried, refused, not_ready, kept_only) {
                    return Ok(KeptOutcome::Ready(ready));
                }
                tried_pairs.push((id.clone(), credit.clone()));
                match self.redeem_locked(&id, Some(&credit), Why::Blocked(family.to_owned()), false, remote_op, deadline, false).await {
                    Ok(info) => return Ok(KeptOutcome::Redeemed(info)),
                    // (The account signed in as another as a borrower's claim
                    // was made on it: no other account's credit spent under
                    // that same claim; #3.)
                    Err(Claimed::Refused(why)) if remote_op.is_some() && why == SIGNED_IN_ANEW => return Err(Claimed::Refused(why)),
                    Err(e @ Claimed::Refused(_)) => {
                        tracing::info!("pool: {} account {} reset claim {}", provider.client(), journal_account(&id), e.journal_reason());
                        refused.push(id);
                    }
                    Err(e @ Claimed::NotNow(_)) => tracing::info!("pool: {} account {} reset claim {}", provider.client(), journal_account(&id), e.journal_reason()),
                    Err(e) => {
                        tracing::warn!("pool: {} account {} reset claim {}", provider.client(), journal_account(&id), e.journal_reason());
                        return Err(e);
                    }
                }
            }
            // If all cached candidates failed definitively, do one bounded
            // stale-credit refresh so newly issued grants on other accounts
            // can still rescue this request.
            if refreshed {
                break;
            }
            refreshed = true;
            self.refresh_credits_if_stale(provider, family).await;
            if let Some(ready) = self.pick_available(provider, family, tried, refused, not_ready, kept_only) {
                return Ok(KeptOutcome::Ready(ready));
            }
        }
        Ok(match self.pick_available(provider, family, tried, refused, not_ready, kept_only) {
            Some(id) => KeptOutcome::Ready(id),
            None => KeptOutcome::None,
        })
    }

    /// Recheck which account can serve under the provider's claim lock, and
    /// where none can, claim the best reset credit of this pool's own
    /// accounts (never one whose sign-in went to another pool, `kept_on`).
    async fn redeem_for(&self, provider: Provider, family: &str, tried: &HashMap<String, u64>) -> RedeemOutcome {
        let gate = self.claims_gate(provider);
        let _gate = gate.lock().await;
        if self.drain.retired() {
            return RedeemOutcome::None;
        }
        if let Some(id) = self.pick_available(provider, family, tried, &[], &[], false) {
            return RedeemOutcome::Ready(id);
        }
        let mut refused: Vec<String> = Vec::new();
        match self.redeem_kept_locked(provider, family, tried, &mut refused, &[], false, None, None).await {
            Ok(KeptOutcome::Redeemed(info)) => RedeemOutcome::Ready(info.account),
            Ok(KeptOutcome::Ready(id)) => RedeemOutcome::Ready(id),
            // (A claim of this pool's own whose outcome isn't known yet:
            // no usage credits spent over a reset that may be there.)
            Err(Claimed::Unclear(_)) => RedeemOutcome::ResetWaits,
            Ok(KeptOutcome::None) | Err(_) => RedeemOutcome::None,
        }
    }

    /// Claim credits that would otherwise expire unused, each at its best
    /// moment (`Account::expiring_claim`). At most once a minute per
    /// account; only for accounts this pool keeps (`kept_on.is_none()`, so
    /// two pools never claim the same reset); none from a copy that has
    /// handed over.
    async fn spend_expiring(&self) {
        if self.drain.retired() {
            return;
        }
        let t = now();
        let due: Vec<(String, String)> = {
            let p = self.pool.lock().unwrap();
            p.saved
                .accounts
                .iter()
                .filter(|a| a.provider.is_served())
                .filter(|a| a.enabled && a.signed_out.is_none() && a.kept_on.is_none() && a.redeem_tried.is_none_or(|r| t - r >= 60))
                .filter_map(|a| a.expiring_claim(t).map(|c| (a.id.clone(), c.id.clone())))
                .collect()
        };
        for (id, credit) in due {
            match self.redeem_credit(&id, Some(&credit), Why::Expiring).await {
                Ok(()) => tracing::info!("pool: redeemed a reset credit before it expired"),
                Err(e) => tracing::warn!("pool: account {} expiring reset claim {}", journal_account(&id), e.journal_reason()),
            }
        }
    }

    /// Refresh sign-ins due within ten minutes and read the quota of
    /// every enabled account due a read (every `SYNC_EVERY`, longer after
    /// the provider asks the pool to slow down), or just `only`'s, now.
    pub async fn sync(&self, only: Option<&str>) {
        // (Handed over: the new copy reads quotas and renews sign-ins.)
        if self.drain.retired() {
            return;
        }
        let t = now();
        let accounts: Vec<_> = {
            let p = self.pool.lock().unwrap();
            let due = self.due.lock().unwrap();
            p.saved
                .accounts
                .iter()
                .filter(|a| a.provider.is_served())
                .filter(|a| only.is_none_or(|o| o == a.id) && (only.is_some() || a.enabled) && a.signed_out.is_none())
                .filter(|a| only.is_some() || due.get(&a.id).is_none_or(|(at, _)| *at <= t))
                .map(|a| (a.id.clone(), a.login, a.provider, a.provider == Provider::Claude && !Self::valid_claude_org(a.org.as_deref())))
                .collect()
        };
        for (id, login, provider, needs_org) in accounts {
            let Ok(_work) = crate::ownership::admit(provider) else { continue };
            let (revision, identity, request) = {
                let p = self.pool.lock().unwrap();
                (p.reset_revision(&id), p.identity(&id), p.account(&id).and_then(|a| a.redeeming.clone()))
            };
            let sgen = self.sync_gen(&id);
            let seq = self.begin_sync_seq(&id);
            let version = reports::Version { revision, identity, generation: sgen };
            let Ok(mut cred) = self.fresh(&id, provider, None, 600).await else { continue };
            let like = self.like(&id);
            let (report, fetched_org, credits) = if provider == Provider::Antigravity {
                self.ensure_agy_project(&id, &mut cred, like.as_ref(), if only.is_some() { 0 } else { 3600 }).await;
                let mut read = upstream::agy_quota_summary(&self.client_for(&id), &self.up, &cred, like.as_ref()).await;
                if read.windows.as_ref().is_err_and(Failure::is_unauthorized) && read.credits.as_ref().is_err_and(Failure::is_unauthorized) {
                    read = match self.fresh(&id, provider, Some(&cred), 0).await {
                        Ok(mut c) => {
                            self.ensure_agy_project(&id, &mut c, like.as_ref(), 0).await;
                            upstream::agy_quota_summary(&self.client_for(&id), &self.up, &c, like.as_ref()).await
                        }
                        Err(e) => upstream::AgyQuotaRead { windows: Err(e.clone()), credits: Err(e) },
                    };
                }
                let rate_limited = read.windows.as_ref().is_err_and(Failure::rate_limited) || read.credits.as_ref().is_err_and(Failure::rate_limited);
                self.timers_as(&id, version, seq, |s| {
                    let mut due = s.due.lock().unwrap();
                    let backoff = due.get(&id).map_or(0, |d| d.1);
                    let next = if rate_limited {
                        let wait = (backoff * 2).clamp(SYNC_EVERY, SYNC_BACKOFF_MAX);
                        (now() + wait, wait)
                    } else {
                        (now() + SYNC_EVERY, 0)
                    };
                    due.insert(id.clone(), next);
                });
                let agy_credits = match read.credits {
                    Ok(Some(c)) => {
                        let ts = now();
                        self.timers_as(&id, version, seq, |s| {
                            s.credits_due.lock().unwrap().insert(id.clone(), ts + CREDITS_EVERY);
                            s.credits_fetched.lock().unwrap().insert(id.clone(), ts);
                        });
                        Some(c)
                    }
                    Ok(None) => None,
                    Err(e) => {
                        tracing::warn!("pool: {} account {} reset credit lookup {}", provider.client(), journal_account(&id), journal_failure(&e));
                        None
                    }
                };
                let report = read.windows.map(|w| (w, None));
                (report, None, agy_credits.map(upstream::CreditReport::known))
            } else {
                let source = reports::Read::Sync { credential: &cred, like: like.as_ref() };
                let report = self.read_meters(&id, provider, version, source).await.map(|r| r.meters.clone());
                // The next read: later, and later again while the provider
                // keeps asking the pool to slow down.
                let rate_limited = matches!(&report, Err(e) if e.rate_limited());
                self.timers_as(&id, version, seq, |s| {
                    let mut due = s.due.lock().unwrap();
                    let backoff = due.get(&id).map_or(0, |d| d.1);
                    let next = if rate_limited {
                        let wait = (backoff * 2).clamp(SYNC_EVERY, SYNC_BACKOFF_MAX);
                        (now() + wait, wait)
                    } else {
                        (now() + SYNC_EVERY, 0)
                    };
                    due.insert(id.clone(), next);
                });
                let credits_due = only.is_some() || self.credits_due.lock().unwrap().get(&id).is_none_or(|&at| at <= now());
                let credits_cred = match &report {
                    Ok(_) if credits_due => {
                        self.timers_as(&id, version, seq, |s| {
                            s.credits_due.lock().unwrap().insert(id.clone(), now() + CREDITS_EVERY);
                        });
                        self.fresh(&id, provider, None, 60).await.ok()
                    }
                    _ => None,
                };
                let profile_allowed = needs_org && self.profile_tried.lock().unwrap().get(&id).is_none_or(|&at| now() - at >= 3600);
                let fetched_org = if profile_allowed && let Some(c) = &credits_cred {
                    match upstream::profile_org(&self.client_for(&id), &self.up, c, like.as_ref()).await {
                        Ok(Some(o)) if Self::valid_claude_org(Some(&o)) => Some(o),
                        _ => {
                            self.timers_as(&id, version, seq, |s| {
                                s.profile_tried.lock().unwrap().insert(id.clone(), now());
                            });
                            None
                        }
                    }
                } else {
                    None
                };
                let credits = match credits_cred {
                    Some(c) => {
                        self.timers_as(&id, version, seq, |s| {
                            s.credits_fetched.lock().unwrap().insert(id.clone(), now());
                        });
                        match upstream::credit_report(&self.client_for(&id), &self.up, provider, &c, like.as_ref()).await {
                            Ok(c) => Some(c),
                            Err(e) => {
                                tracing::warn!("pool: {} account {} reset credit lookup {}", provider.client(), journal_account(&id), journal_failure(&e));
                                None
                            }
                        }
                    }
                    None => None,
                };
                (report, fetched_org, credits)
            };
            let mut p = self.pool.lock().unwrap();
            // (Its order against the other reads checked, and kept, under the
            // pool's lock with what it writes: one critical section.)
            if !p.still(&id, revision, identity) || p.account(&id).is_none_or(|a| a.login != login) || self.sync_gen(&id) != sgen || !self.commit_sync_seq(&id, seq) {
                continue;
            }
            let Some(a) = p.account_mut(&id) else { continue };
            if let Some(org) = fetched_org {
                a.org = Some(org);
            }
            if let Some(c) = credits {
                Self::update_credits(a, request.as_ref(), c);
            }
            let failed = match report {
                Ok((mut windows, plan)) => {
                    // The report is the truth; preserve per-model windows AND
                    // any unexpired exhausted header window (e.g. `five_hour`)
                    // omitted from a sparse report until it resets or the report
                    // explicitly shows headroom (< 100%), and a window Google
                    // turned the account away for while that refusal stands
                    // (`reconcile_agy_windows`).
                    let t = now();
                    a.paid_settled(Some(&windows), t);
                    Self::reconcile_agy_windows(a, &mut windows, t);
                    let fresh_ok = |name: &str| windows.iter().any(|w| w.name == name && w.used < 100.0);
                    a.windows.retain(|w| w.resets_at.is_some_and(|r| r > t) && (w.name.starts_with("model:") || (w.used >= 100.0 && !fresh_ok(&w.name))));
                    a.merge_windows(windows);
                    if plan.is_some() {
                        a.plan = plan;
                    }
                    a.synced = Some(t);
                    if a.cooldown_until.is_some_and(|c| c <= t) {
                        a.cooldown_until = None;
                        a.cooldown_at = None;
                    }
                    a.model_cooldowns.retain(|_, &mut c| c > t);
                    a.model_cooldown_at.retain(|k, _| a.model_cooldowns.contains_key(k));
                    a.bucket_refusals.retain(|_, r| r.until > t);
                    if a.capacity_until.is_some_and(|c| c <= t) {
                        a.capacity_until = None;
                    }
                    a.capacity_cooldowns.retain(|_, &mut c| c > t);
                    None
                }
                Err(e) => Some(e),
            };
            drop(p);
            if let Some(e) = failed {
                tracing::info!("pool: {} account {} quota lookup {}", provider.client(), journal_account(&id), journal_failure(&e));
            }
            self.touch();
        }
    }
}

/// Run the gateway on its own threads; returns once it is listening (or
/// couldn't), the error kept in the pool too.
pub fn start(shared: Arc<Shared>, port: u16) -> Result<(), String> {
    start_in(shared, port, crate::intercept::port(), olo_xdg::config_dir())
}

/// Run the gateway and clients' proxy using an explicit proxy port and config
/// directory.
pub fn start_in(shared: Arc<Shared>, port: u16, proxy_port: u16, config_dir: std::path::PathBuf) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("pool-gateway").enable_all().build().map_err(|e| e.to_string())?;
    let (tx, rx) = std::sync::mpsc::channel();
    *shared.runtime.lock().unwrap() = Some(runtime.handle().clone());
    std::thread::Builder::new()
        .name("pool-gateway".into())
        .spawn(move || {
            runtime.block_on(async move {
                let addr = SocketAddr::from(([127, 0, 0, 1], port));
                // (The one the version before handed over, if it did.)
                let listener = match crate::drain::listen(port).and_then(tokio::net::TcpListener::from_std) {
                    Ok(l) => {
                        if let Ok(local) = l.local_addr() {
                            shared.bound_port.store(local.port(), std::sync::atomic::Ordering::Relaxed);
                        }
                        shared.drain.keep(port, &l);
                        l
                    }
                    Err(e) => {
                        // (Its runtime ends with this: nothing more is taken
                        // on to run there, where it would be dropped unrun
                        // and what asked for it left waiting; what was
                        // taken already is ended as it's dropped, `hosts::
                        // Doing`. Astra's second review, 2026-11-28, #20.)
                        *shared.runtime.lock().unwrap() = None;
                        let msg = format!("Can’t listen on {addr}: {e}");
                        shared.pool.lock().unwrap().error = Some(msg.clone());
                        shared.touch();
                        shared.set_proxy_ready(ProxyReady { finished: true, proxy_ok: false, error: Some(msg.clone()) });
                        let _ = tx.send(Err(msg));
                        return;
                    }
                };
                // Report gateway listening immediately so the UI looper never
                // blocks on CA keygen/fsync; initialize the CA and clients'
                // proxy asynchronously right after on this runtime.
                let _ = tx.send(Ok(()));
                let s_proxy = shared.clone();
                let cfg_dir = config_dir.clone();
                tokio::spawn(async move {
                    let opened_ca = tokio::task::spawn_blocking(move || crate::authority::Authority::open_in(&cfg_dir)).await;
                    let opened_ca = match opened_ca {
                        Ok(res) => res,
                        Err(e) => Err(format!("CA task failed: {e}")),
                    };
                    match opened_ca {
                        Ok(a) => match crate::intercept::serve(s_proxy.clone(), Arc::new(a), proxy_port, crate::intercept::Who::Clients(crate::peer::program)).await {
                            Ok(_) => {
                                s_proxy.set_proxy_ready(ProxyReady { finished: true, proxy_ok: true, error: None });
                                s_proxy.touch();
                            }
                            Err(e) => {
                                tracing::warn!("pool: {e}");
                                s_proxy.pool.lock().unwrap().error = Some(e.clone());
                                s_proxy.set_proxy_ready(ProxyReady { finished: true, proxy_ok: false, error: Some(e) });
                                s_proxy.touch();
                            }
                        },
                        Err(e) => {
                            let msg = format!("Token Manager’s certificate: {e}");
                            tracing::warn!("pool: {msg}");
                            s_proxy.pool.lock().unwrap().error = Some(msg.clone());
                            s_proxy.set_proxy_ready(ProxyReady { finished: true, proxy_ok: false, error: Some(msg) });
                            s_proxy.touch();
                        }
                    }
                });
                let s = shared.clone();
                tokio::spawn(async move {
                    let mut stop = s.drain.watch();
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                        _ = stop.wait_for(|_| s.drain.retired()) => return,
                    }
                    loop {
                        if s.drain.retired() {
                            break;
                        }
                        s.sync(None).await;
                        if s.drain.retired() {
                            break;
                        }
                        s.spend_expiring().await;
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_secs(60)) => {}
                            _ = stop.wait_for(|_| s.drain.retired()) => break,
                        }
                    }
                });
                let mut listener = Some(listener);
                loop {
                    let Some(l) = listener.take().or_else(|| shared.drain.listener(port).and_then(|l| tokio::net::TcpListener::from_std(l).ok())) else { break };
                    // An upgrade waiting: no more connections (they wait
                    // for the new version), the open ones finishing.
                    let mut stop = shared.drain.watch();
                    let stopped = async move {
                        let _ = stop.wait_for(|s| *s).await;
                    };
                    if let Err(e) = axum::serve(l, router(shared.clone(), port)).with_graceful_shutdown(stopped).await {
                        shared.pool.lock().unwrap().error = Some(format!("The gateway stopped: {e}"));
                        shared.touch();
                        break;
                    }
                    // Stopped for an upgrade: the proxy's requests run on
                    // (on this runtime) until the new version takes over,
                    // or, if it never does, connections are taken again.
                    let mut stop = shared.drain.watch();
                    let _ = stop.wait_for(|s| !*s).await;
                }
                std::future::pending::<()>().await;
            })
        })
        .map_err(|e| e.to_string())?;
    rx.recv().map_err(|e| e.to_string())?
}

#[derive(Clone)]
struct Ctx {
    shared: Arc<Shared>,
    port: u16,
}

pub fn router(shared: Arc<Shared>, port: u16) -> Router {
    Router::new()
        .route("/claude/v1/{*rest}", any(claude))
        // A long conversation can already exceed axum’s 2 MiB default at submission.
        .route("/codex/v1/responses", any(codex_responses).layer(axum::extract::DefaultBodyLimit::max(crate::intercept::BODY_MOST)))
        .route("/codex/v1/{*rest}", any(codex))
        .route("/agy/{*rest}", any(agy))
        .route("/pool/status", get(status))
        .route("/pool/open", post(open))
        .route("/pool/capture", post(capture_now))
        .with_state(Ctx { shared, port })
}

/// Only clients on this computer, and never a web page: a browser sends
/// an Origin, and a DNS-rebinding page a Host that isn't ours.
fn local_only(headers: &HeaderMap, port: u16) -> Result<(), Box<Response>> {
    let host = headers.get("host").and_then(|h| h.to_str().ok()).unwrap_or("");
    let ok_host = [format!("127.0.0.1:{port}"), format!("localhost:{port}"), format!("[::1]:{port}")].iter().any(|h| h == host);
    if !ok_host || headers.contains_key("origin") {
        return Err(Box::new((StatusCode::FORBIDDEN, "Only programs on this computer may use Token Manager.").into_response()));
    }
    Ok(())
}

async fn status(State(ctx): State<Ctx>, headers: HeaderMap) -> Response {
    if let Err(r) = local_only(&headers, ctx.port) {
        return *r;
    }
    let mut v = status_json(&ctx.shared.snapshot_with_activity(true));
    v["drain"] = ctx.shared.drain.status();
    v["capturing"] = json!(ctx.shared.capturing());
    // (The person's "Never use usage credits".)
    v["never_credits"] = json!(ctx.shared.never_credits());
    v["pid"] = json!(std::process::id());
    axum::Json(v).into_response()
}

/// Open the app's window: Token Manager launched while the copy serving
/// takes no launches (it is starting, having just taken over, or another
/// took its launch socket), so the launch asks the gateway instead of
/// starting a copy beside it with no gateway of its own.
async fn open(State(ctx): State<Ctx>, headers: HeaderMap) -> Response {
    if let Err(r) = local_only(&headers, ctx.port) {
        return *r;
    }
    match ctx.shared.opener.lock().unwrap().as_ref() {
        Some(open) => {
            open();
            StatusCode::NO_CONTENT.into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Capture every account's client again (`olo-pool --capture`).
async fn capture_now(State(ctx): State<Ctx>, headers: HeaderMap) -> Response {
    if let Err(r) = local_only(&headers, ctx.port) {
        return *r;
    }
    ctx.shared.capture(true);
    StatusCode::ACCEPTED.into_response()
}

/// The pool for agents and the command line: no sign-ins.
pub fn status_json(p: &Pool) -> Value {
    let t = now();
    let day = today();
    let none = Usage::default();
    // (An account the pool no longer serves — Antigravity's, dormant in an
    // older build's vault — is in nothing it says of itself.)
    let accounts: Vec<Value> = p
        .saved
        .accounts
        .iter()
        .filter(|a| a.provider.is_served())
        .map(|a| {
            json!({
                "id": a.id, "name": a.name, "provider": a.provider, "enabled": a.enabled,
                "email": a.email, "plan": a.plan, "signed_out": a.signed_out,
                "reset_credits": a.login_credits().iter().map(|c| json!({"remaining": c.remaining, "usable": c.usable, "needs_limit": c.needs_limit, "unavailable_reason": c.unavailable_reason, "expires_at": c.expires_at})).collect::<Vec<_>>(),
                "blocked_until": schedule::blocked_until(a, "", t),
                // (Its allowance out, its provider answering from usage
                // credits until then: the last the pool turns to.)
                "paid_until": a.paid_until("", t),
                "model_paid": a.model_paid.iter().filter(|(_, p)| p.until > t).map(|(family, p)| (family.clone(), p.until)).collect::<std::collections::BTreeMap<_, _>>(),
                "windows": a.windows, "today": if a.today.0 == day { &a.today.1 } else { &none }, "total": a.total,
                "in_flight": p.in_flight.get(&a.id).copied().unwrap_or(0),
                "last_used": a.last_used, "synced": a.synced, "recent": a.recent,
            })
        })
        .collect();
    let minute = t.div_euclid(60);
    let last_day = minute + 1 - crate::activity::KEEP_MINUTES..=minute;
    let activity: Vec<_> = p.activity.minutes.iter().filter(|m| last_day.contains(&m.minute) && !crate::activity::hidden(&m.client)).collect();
    let mut status = json!({"accounts": accounts, "error": p.error, "loaded": p.loaded, "served": p.served, "open": p.open, "activity": activity, "direct": p.activity.direct});
    if let Some(ownership) = crate::ownership::status() {
        status["account_pool"] = json!(ownership);
    }
    status
}

/// A host's pool serves its clients through its proxy alone, which
/// knows the program that asks (`peer`: the account's own Claude Code
/// or Codex). By address anybody on the machine could spend the
/// accounts: a host has other people on it, a desktop its one person.
fn not_by_address() -> Response {
    (StatusCode::NOT_FOUND, "This Token Manager serves Claude Code and Codex through its proxy only.").into_response()
}

async fn claude(State(ctx): State<Ctx>, Path(rest): Path<String>, RawQuery(q): RawQuery, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if ctx.shared.is_hosted() {
        return not_by_address();
    }
    proxy(ctx, Provider::Claude, rest, q, method, headers, body).await
}

async fn codex_responses(State(ctx): State<Ctx>, RawQuery(q): RawQuery, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    codex(State(ctx), Path("responses".into()), RawQuery(q), method, headers, body).await
}

async fn codex(State(ctx): State<Ctx>, Path(rest): Path<String>, RawQuery(q): RawQuery, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if ctx.shared.is_hosted() {
        return not_by_address();
    }
    proxy(ctx, Provider::Codex, rest, q, method, headers, body).await
}

/// Antigravity is no longer served through the pool (Google's service
/// doesn't work through it): a stale client asking here gets a plain 404,
/// and nothing of Google's is asked on its behalf.
async fn agy() -> Response {
    (StatusCode::NOT_FOUND, "Token Manager doesn’t serve Antigravity.").into_response()
}

/// An HTTP client as the pool's are: a connection's own time to come,
/// and long enough for thinking before the first byte (a connection on a
/// network that went is cut at once).
/// Answers pass as they came, never decoded on the way (the pool reads a
/// decoded copy itself), and nothing asked for that the client didn't.
fn new_client() -> reqwest::Client {
    http_client(false)
}

fn http_client(responses: bool) -> reqwest::Client {
    http_builder(responses).build().expect("HTTP client")
}

fn http_builder(responses: bool) -> reqwest::ClientBuilder {
    olo_pqc::tls::install_default();
    let builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).connect_timeout(Duration::from_secs(20));
    // A persistent response can be quiet for hours, even before its first byte.
    let builder = if responses {
        // One transport check per connection, independent of the number of streams.
        // TCP also covers HTTP/1.1 and a route that disappeared without a close.
        builder
            .http2_keep_alive_interval(Duration::from_secs(45))
            .http2_keep_alive_timeout(Duration::from_secs(30))
            .http2_keep_alive_while_idle(true)
            .tcp_keepalive(Duration::from_secs(45))
            .tcp_keepalive_interval(Duration::from_secs(15))
            .tcp_keepalive_retries(3)
    } else {
        builder.read_timeout(Duration::from_secs(15 * 60))
    };
    builder.no_gzip().no_brotli().no_deflate().no_zstd()
}

/// Why a reset credit is claimed: a request of a model family no account
/// could serve, one about to expire, or the person asked.
#[derive(Debug, Clone, PartialEq)]
pub enum Why {
    Blocked(String),
    Expiring,
    Asked,
}

/// A claim that didn't reset: refused (nothing spent), not made now (not
/// needed, not allowed, not kept first), no record (keeper explicitly confirmed
/// an `op_id` never ran), unreachable (pre-delivery transport/service failure),
/// or unclear (it may have gone: the same claim is reconciled first).
#[derive(Debug, Clone, PartialEq)]
pub enum Claimed {
    Refused(String),
    NotNow(String),
    /// Keeper explicitly confirmed a `reconcile_only` `op_id` has no record
    /// (did not spend a credit); safe for the borrower to clear pending state.
    NoRecord(String),
    /// Failed before delivery to the keeper (SSH refused/unreachable or service
    /// not running); safe to clear an unsent pre-persisted op on initial send,
    /// NEVER safe to clear an already-unclear pending op on reconcile.
    Unreachable(String),
    Unclear(String),
    /// The remote keeper is an older host (`version < 2`) that does not
    /// implement `Ask::Redeem`; the borrower may fall back to direct claiming.
    Unsupported(String),
}

// store::new_id writes eight bytes as lowercase hex. Older IDs can be names.
fn journal_account(id: &str) -> &str {
    if id.len() == 16 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) { &id[..6] } else { "unknown" }
}

// Provider errors can include a whole response body. Keep the diagnostic
// for the caller and give the journal only the category and HTTP status.
fn journal_reason(category: &'static str, error: &str) -> String {
    if let Some((operation, response)) = error.split_once(": HTTP ")
        && matches!(operation, "Refreshing the sign-in" | "Reading the quota" | "Reading reset credits" | "Redeeming a reset credit" | "Reading the profile")
        && let Some(code) = response.split_ascii_whitespace().next().and_then(|word| word.parse::<u16>().ok())
        && (100..=599).contains(&code)
    {
        return format!("{category} (HTTP {code})");
    }
    category.to_owned()
}

fn journal_failure(failure: &Failure) -> String {
    match failure {
        Failure::Refused(e) => journal_reason("refused", e),
        Failure::NotSent(e) => journal_reason("not sent", e),
        Failure::Other(e) => journal_reason("failed", e),
    }
}

impl Claimed {
    fn journal_reason(&self) -> String {
        match self {
            Self::Refused(e) => journal_reason("refused", e),
            Self::NotNow(e) => journal_reason("unavailable", e),
            Self::NoRecord(e) => journal_reason("not recorded", e),
            Self::Unreachable(e) => journal_reason("unreachable", e),
            Self::Unclear(e) => journal_reason("unconfirmed", e),
            Self::Unsupported(e) => journal_reason("unsupported", e),
        }
    }
}

impl std::fmt::Display for Claimed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Claimed::Refused(e) | Claimed::NotNow(e) | Claimed::NoRecord(e) | Claimed::Unreachable(e) | Claimed::Unclear(e) | Claimed::Unsupported(e) => f.write_str(e),
        }
    }
}

/// Outcome of attempting to free an account via reset credits on exhaustion.
enum RedeemOutcome {
    Ready(String),
    ResetWaits,
    None,
}

/// Outcome of a local kept-account reset claim pass.
enum KeptOutcome {
    Redeemed(RedeemedInfo),
    Ready(String),
    None,
}

struct RedeemedInfo {
    account: String,
    reset_id: Option<String>,
    cleared_shared: bool,
    cleared_models: Vec<String>,
    cleared_windows: Vec<String>,
}

/// What a request for one account carries of its own (`Shared::own`).
struct Own {
    org: Option<String>,
    body: Bytes,
}

/// Request headers not passed on: the client's own credentials (the
/// account's go instead), and hop-by-hop ones.
fn forwarded(name: &str) -> bool {
    !matches!(
        name,
        "host"
            | "authorization"
            | "x-api-key"
            | "chatgpt-account-id"
            | "content-length"
            | "connection"
            | "transfer-encoding"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "upgrade"
            // (The account's own: `Shared::jar`.)
            | "cookie"
    ) && !name.starts_with("x-olo-pool-")
}

/// Response headers not passed back: the connection's own, and the
/// cookies the host set for the account (kept in its jar, never the
/// client's: they'd go back with its own sign-in).
fn returned(name: &str) -> bool {
    !matches!(name, "connection" | "transfer-encoding" | "keep-alive" | "set-cookie")
}

/// The host a provider's requests go to, whose cookies an account keeps.
/// A URL's path, as a cookie's is matched against: from its host on, to
/// its query.
fn path_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let path = rest.find('/').map_or("/", |i| &rest[i..]);
    path.split(['?', '#']).next().unwrap_or("/")
}

fn host_of(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "api.anthropic.com",
        Provider::Codex => "chatgpt.com",
        Provider::Antigravity => "daily-cloudcode-pa.googleapis.com",
    }
}

/// `base`'s authority (`https://api.anthropic.com` → `api.anthropic.com`),
/// a request to it names in its `Host`.
fn authority_of(base: &str) -> &str {
    let rest = base.split_once("://").map_or(base, |(_, r)| r);
    rest.split('/').next().unwrap_or(rest)
}

/// The answer when no account can serve, shaped as the client expects.
fn unavailable(provider: Provider, status: StatusCode, message: &str, retry: Option<i64>) -> Response {
    let body = match provider {
        Provider::Claude => {
            let kind = if status == StatusCode::TOO_MANY_REQUESTS { "rate_limit_error" } else { "overloaded_error" };
            json!({"type": "error", "error": {"type": kind, "message": message}})
        }
        Provider::Codex => {
            let kind = if status == StatusCode::TOO_MANY_REQUESTS { "usage_limit_reached" } else { "server_error" };
            json!({"error": {"type": kind, "message": message}})
        }
        Provider::Antigravity => {
            let gstatus = if status == StatusCode::TOO_MANY_REQUESTS { "RESOURCE_EXHAUSTED" } else { "UNAVAILABLE" };
            json!({"error": {"code": status.as_u16(), "message": message, "status": gstatus}})
        }
    };
    let mut r = (status, axum::Json(body)).into_response();
    if let Some(at) = retry
        && let Ok(v) = HeaderValue::from_str(&(at - now()).max(1).to_string())
    {
        r.headers_mut().insert("retry-after", v);
    }
    r
}

async fn proxy(ctx: Ctx, provider: Provider, rest: String, query: Option<String>, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(r) = local_only(&headers, ctx.port) {
        return *r;
    }
    // Under way until its answer has gone (an upgrade waits for it), as a
    // request through the clients' proxy is (`intercept`).
    let work = match crate::ownership::admit(provider) {
        Ok(work) => work,
        Err(why) => return (StatusCode::FORBIDDEN, why).into_response(),
    };
    let underway = crate::drain::Underway::request(&ctx.shared, provider == Provider::Codex && rest == "responses").admitted(work);
    let (parts, body) = serve(ctx.shared, provider, rest, query, method, headers, Default::default(), body).await.into_parts();
    Response::from_parts(parts, axum::body::Body::new(crate::drain::Counted { inner: body, underway }))
}

/// The most a request body is taken to be, decompressed, for a look
/// inside (a model request is far smaller).
const PLAIN_MAX: u64 = 64 << 20;

/// Whether a request refused with `status` goes again with its body
/// decoded: Codex's, compressed, refused with a bare 400. Since
/// 2026-11-01 ChatGPT's backend answers some zstd-compressed requests
/// `{"detail":"Bad Request"}` (most often when the JSON is just past a
/// multiple of 128 KiB, zstd's block size), every time for the same
/// body, and the same JSON sent plain is served. A conversation whose
/// history sits just past such a size failed on every turn, whatever was
/// said (Ben's Codex, 2026-11-09: 395,917 and 396,878 bytes, past
/// 393,216). Once, so a request that's really wrong costs one more try.
fn resend_plain(provider: Provider, status: StatusCode, headers: &HeaderMap) -> bool {
    provider == Provider::Codex
        && status == StatusCode::BAD_REQUEST
        && headers.get("content-encoding").and_then(|v| v.to_str().ok()).is_some_and(|c| !matches!(c.trim().to_ascii_lowercase().as_str(), "" | "identity"))
}

/// A request body as sent, decompressed if its `content-encoding` says it
/// is (zstd, gzip, deflate); empty if it can't be.
fn plain<'a>(headers: &HeaderMap, body: &'a [u8]) -> std::borrow::Cow<'a, [u8]> {
    use std::io::Read;
    let coding = headers.get("content-encoding").and_then(|v| v.to_str().ok()).unwrap_or("").trim().to_ascii_lowercase();
    let reader: Box<dyn Read + 'a> = match coding.as_str() {
        "" | "identity" => return std::borrow::Cow::Borrowed(body),
        "zstd" => match zstd::stream::read::Decoder::new(body) {
            Ok(d) => Box::new(d),
            Err(_) => return std::borrow::Cow::Owned(Vec::new()),
        },
        "gzip" | "x-gzip" => Box::new(flate2::read::GzDecoder::new(body)),
        "deflate" => Box::new(flate2::read::ZlibDecoder::new(body)),
        _ => return std::borrow::Cow::Owned(Vec::new()),
    };
    let mut out = Vec::new();
    match reader.take(PLAIN_MAX).read_to_end(&mut out) {
        Ok(_) => std::borrow::Cow::Owned(out),
        Err(_) => std::borrow::Cow::Owned(Vec::new()),
    }
}

enum ProjectRewrite {
    /// Body already carried `project`.
    AlreadyCorrect,
    /// Body rewritten to `project`; second field is true if compression was stripped.
    Rewritten(Bytes, bool),
    /// Request body could not be decoded or parsed as a JSON object.
    InvalidBody,
}

/// Decode and parse an Antigravity generation JSON request body once before
/// account selection so invalid bodies fail immediately with 400 (spending zero
/// resets) and valid bodies are not decoded repeatedly across retries.
fn parse_agy_request_body(headers: &HeaderMap, body: &Bytes) -> Option<(serde_json::Map<String, Value>, bool)> {
    let decoded_body = plain(headers, body);
    let Value::Object(obj) = serde_json::from_slice::<Value>(&decoded_body).ok()? else {
        return None;
    };
    let was_compressed = headers.get("content-encoding").and_then(|v| v.to_str().ok()).is_some_and(|c| !matches!(c.trim().to_ascii_lowercase().as_str(), "" | "identity"));
    Some((obj, was_compressed))
}

/// Rewrite top-level `"project"` in a pre-validated Antigravity generation JSON
/// request object to the chosen account's `cloudaicompanionProject`.
fn rewrite_agy_project_parsed(obj: &serde_json::Map<String, Value>, was_compressed: bool, project: &str) -> ProjectRewrite {
    if obj.get("project").and_then(Value::as_str) == Some(project) {
        return ProjectRewrite::AlreadyCorrect;
    }
    let mut updated = obj.clone();
    updated.insert("project".to_owned(), Value::String(project.to_owned()));
    let Ok(bytes) = serde_json::to_vec(&Value::Object(updated)) else {
        return ProjectRewrite::InvalidBody;
    };
    ProjectRewrite::Rewritten(Bytes::from(bytes), was_compressed)
}

/// Choose the authoritative matching window on `a` to mark exhausted on an
/// Antigravity 429 `QUOTA_EXHAUSTED` or `consumedCredits` response:
/// - Never falls back to a shared window when `model_only` is set (so a
///   model-scoped 429 never poisons an unrelated shared bucket).
/// - When multiple matching windows exist, only picks one when `until`
///   uniquely matches a single candidate's `resets_at` within 15 minutes
///   (never guessing the shortest bucket to authorize a blind auto-claim).
///
/// Returns `(chosen_window_index, scoped_only, had_multiple_candidates)`.
fn pick_narrowest_agy_window(a: &Account, family: &str, model_only: bool, until: Option<i64>, _t: i64) -> (Option<usize>, bool, bool) {
    let matching: Vec<usize> = a.windows.iter().enumerate().filter(|(_, w)| w.applies_to(family)).map(|(i, _)| i).collect();
    if matching.is_empty() {
        return (None, model_only && !family.is_empty(), false);
    }
    let scoped: Vec<usize> = matching.iter().copied().filter(|&i| !a.windows[i].is_shared()).collect();
    // When the 429 explicitly named a model (`model_only`) and no scoped bucket
    // exists for it yet, record a model refusal rather than poisoning a healthy
    // shared bucket.
    if model_only && scoped.is_empty() {
        return (None, !family.is_empty(), false);
    }
    let shared_near = matching.iter().copied().any(|i| a.windows[i].is_shared() && a.windows[i].used >= 95.0);
    // Prefer scoped buckets when `model_only` is set OR when scoped buckets
    // match and no shared bucket is already near exhaustion.
    let candidates = if !scoped.is_empty() && (model_only || !shared_near) { scoped } else { matching };
    let scoped_only = !family.is_empty() && candidates.iter().all(|&i| !a.windows[i].is_shared());
    if candidates.len() == 1 {
        return (Some(candidates[0]), scoped_only, false);
    }
    // Multiple matching buckets (e.g. 5-hour + weekly): only match when `until`
    // uniquely identifies a single bucket's reset deadline within 15 minutes;
    // otherwise return `None` so callers record a refusal and trigger sync
    // instead of guessing which bucket to auto-claim.
    let best = until.and_then(|u| {
        let mut close: Vec<usize> = candidates.iter().copied().filter(|&i| a.windows[i].resets_at.is_some_and(|r| r.abs_diff(u) <= BUCKET_SAME)).collect();
        (close.len() == 1).then(|| close.remove(0))
    });
    (best, scoped_only || (best.is_none() && !family.is_empty()), true)
}

/// Inspect an Antigravity HTTP 429 body (up to 64 KiB wire AND 64 KiB decoded)
/// for quota/capacity exhaustion; if it is NOT an account/model rejection (or
/// exceeds the limit), return a complete pass-through [`Response`] preserving
/// every byte.
async fn inspect_agy_429(mut r: crate::relay::Answer, mut finish: Finish, family: &str, t: i64) -> Result<upstream::AgyRejection, Box<Response>> {
    const MAX: usize = 64 << 10;
    let status = r.status();
    let headers = r.headers().clone();
    let ext = r.take_extensions();
    let mut stream = r.into_stream();
    let mut prefix = bytes::BytesMut::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut overflow: Option<Option<Result<Bytes, std::io::Error>>> = None;
    loop {
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(None) => break,
            Ok(Some(Ok(piece))) if piece.len() <= MAX - prefix.len() => {
                prefix.extend_from_slice(&piece);
                continue;
            }
            Ok(item) => {
                overflow = Some(item);
                break;
            }
            Err(_) => {
                overflow = Some(None);
                break;
            }
        }
    }
    if overflow.is_none() {
        let coding = headers.get("content-encoding").and_then(|v| v.to_str().ok()).unwrap_or("");
        let plain_bytes = decoded_bounded(coding, &prefix, MAX);
        if let Some(inspect_slice) = plain_bytes.as_deref()
            && let Some(rej) = upstream::agy_rejection(&headers, inspect_slice, family, t)
        {
            finish.outcome = Some(Outcome::RateLimited);
            drop(finish);
            return Ok(rej);
        }
    }
    // Not an account/model rejection (or too big/slow): pass through intact.
    let mut out = HeaderMap::new();
    let transfer_coded = headers.contains_key("transfer-encoding");
    for (k, v) in headers.iter().filter(|(k, _)| returned(k.as_str()) && !(transfer_coded && k.as_str() == "content-length")) {
        out.append(k.clone(), v.clone());
    }
    if let Ok(v) = HeaderValue::from_str(&finish.name) {
        out.insert(HeaderName::from_static("x-olo-pool-account"), v);
    }
    finish.outcome = None;
    let body = if let Some(tail) = overflow {
        let finish = Arc::new(Mutex::new(finish));
        let end = finish.clone();
        let combined = futures_util::stream::iter(std::iter::once(Ok(prefix.freeze())).chain(tail)).chain(stream).map(move |chunk| {
            if chunk.is_err() {
                finish.lock().unwrap().broken = true;
            }
            chunk
        });
        let combined = combined.chain(futures_util::stream::poll_fn(move |_| {
            end.lock().unwrap().ended = true;
            std::task::Poll::Ready(None)
        }));
        Body::from_stream(combined)
    } else {
        finish.ended = true;
        drop(finish);
        Body::from(prefix.freeze())
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    *resp.headers_mut() = out;
    *resp.extensions_mut() = ext;
    Err(Box::new(resp))
}

/// Serve a model request from the pool: `rest` is its path after the
/// provider's API base (`messages`, `responses`), from the gateway's own
/// address or the proxy (`intercept`).
#[allow(clippy::too_many_arguments)]
pub async fn serve(s: Arc<Shared>, provider: Provider, rest: String, query: Option<String>, method: Method, headers: HeaderMap, ext: axum::http::Extensions, body: Bytes) -> Response {
    serve_host(s, provider, None, rest, query, method, headers, ext, body).await
}

/// As [`serve`], preserving the intercepted `target_host` (e.g. distinguishing
/// `cloudcode-pa.googleapis.com` from `daily-cloudcode-pa.googleapis.com`).
#[allow(clippy::too_many_arguments)]
pub async fn serve_host(
    s: Arc<Shared>,
    provider: Provider,
    target_host: Option<String>,
    rest: String,
    query: Option<String>,
    method: Method,
    headers: HeaderMap,
    ext: axum::http::Extensions,
    body: Bytes,
) -> Response {
    let _work = match crate::ownership::admit(provider) {
        Ok(work) => work,
        Err(why) => return (StatusCode::FORBIDDEN, why).into_response(),
    };
    // Validate & parse Antigravity generation JSON bodies ONCE before account
    // selection / automatic reset claims so malformed bodies return 400 with
    // zero resets spent, and reuse the parsed object for project substitution.
    let (model, agy_parsed) = if provider == Provider::Antigravity {
        let Some((obj, was_compressed)) = parse_agy_request_body(&headers, &body) else {
            return unavailable(provider, StatusCode::BAD_REQUEST, "The Antigravity request body could not be decoded for project routing.", None);
        };
        let model = obj.get("model").and_then(Value::as_str).map(str::to_owned).unwrap_or_default();
        (model, Some((obj, was_compressed)))
    } else {
        let model = serde_json::from_slice::<Value>(&plain(&headers, &body)).ok().and_then(|v| v["model"].as_str().map(str::to_owned)).unwrap_or_default();
        (model, None)
    };
    let family = request_family(provider, &model);
    let cookie_host = target_host.as_deref().unwrap_or(host_of(provider));
    let url = {
        let base = match provider {
            Provider::Claude => format!("{}/v1/{rest}", s.up.claude),
            Provider::Codex => format!("{}/{rest}", s.up.codex),
            Provider::Antigravity => format!("{}/{}", s.up.agy_for_host(target_host.as_deref()), rest.trim_start_matches('/')),
        };
        match &query {
            Some(q) => format!("{base}?{q}"),
            None => base,
        }
    };
    let client = client_of(&headers);
    // The client's connection (the pool's upstream follow it), and whether
    // the request came through the proxy (to the provider's own host, its
    // `Host` the host's) or to the gateway's own address.
    let conn = ext.get::<crate::relay::ClientConn>().copied().unwrap_or_default();
    let proxied = ext.get::<crate::relay::ClientOffer>().is_some();
    let mut tried: HashMap<String, u64> = HashMap::new();
    // Tries the network failed (not counted against an account).
    let mut network_tries = 0;
    let mut refresh_error: Option<String> = None;
    // No account has allowance left and no reset could be claimed: the
    // request goes to one its provider answers from usage credits, the
    // last the pool turns to (never before another account or a reset).
    let mut on_credits = false;
    let mut reset_retries = 0u8;
    loop {
        // Choose, and count it as busy at once.
        let chosen = {
            let mut p = s.pool.lock().unwrap();
            let t = now();
            let sticky = p.sticky.get(&(provider, family.clone())).cloned();
            // (Usage credits never used, where the person said so since
            // this request turned to them: no other account on them is
            // chosen for it; Astra's second review, #26.)
            let pick = if on_credits && p.saved.never_credits {
                None
            } else if on_credits {
                p.pick_paid(provider, &family, sticky.as_deref(), &tried)
            } else {
                p.pick(provider, &family, sticky.as_deref(), &tried, &[])
            }
            .map(|a| (a.id.clone(), a.name.clone(), a.login));
            match pick {
                Some((id, name, login)) => {
                    p.sticky.insert((provider, family.clone()), id.clone());
                    *p.in_flight.entry(id.clone()).or_default() += 1;
                    p.next_open += 1;
                    let open = p.next_open;
                    let o = Open { id: open, account: name.clone(), account_id: id.clone(), provider, model: model.clone(), client: client.clone(), started: now_ms(), paid: on_credits };
                    p.open.push(o);
                    let (revision, identity) = (p.reset_revision(&id), p.identity(&id));
                    Ok((id, name, open, revision, identity, login))
                }
                None => {
                    if !p.loaded {
                        let msg = format!("Token Manager’s accounts aren’t open yet: {}", p.error.clone().unwrap_or_default());
                        return unavailable(provider, StatusCode::SERVICE_UNAVAILABLE, &msg, None);
                    }
                    if let Some(answer) = saving(&p, provider) {
                        return answer;
                    }
                    let any = p.saved.accounts.iter().any(|a| a.provider == provider && a.enabled && a.signed_out.is_none());
                    let retry = schedule::next_available(&p.saved.accounts, provider, &family, t);
                    Err((any, retry))
                }
            }
        };
        let (id, name, open, mut revision, identity, login) = match chosen {
            Ok(c) => {
                // (Its use, bookkeeping: saved with the next, or soon.)
                s.noted();
                c
            }
            Err((any, retry)) => {
                // Every account out: a reset credit keeps things going if an
                // account with a working sign-in can redeem one (bounded so a
                // misbehaving upstream or stale peer can never loop).
                let mut reset_waits = false;
                if any && !on_credits && reset_retries < 4 {
                    match s.redeem_for(provider, &family, &tried).await {
                        RedeemOutcome::Ready(id) => {
                            reset_retries += 1;
                            tried.remove(&id);
                            continue;
                        }
                        RedeemOutcome::ResetWaits => reset_waits = true,
                        RedeemOutcome::None => {}
                    }
                }
                // Nothing with allowance, no reset to claim: an account
                // its provider answers from usage credits, if there is
                // one (the next turn of the loop finds it, or none).
                // Usage credits are held back only when a reset waits on an
                // unreachable/unclear keeper or an unresolved pending claim.
                // (Never, where the person said so: the pool stops here,
                // saying when the soonest allowance comes back.)
                if any && !on_credits && !reset_waits {
                    let (waiting, never) = {
                        let p = s.pool.lock().unwrap();
                        (p.pick_paid(provider, &family, None, &tried).is_some(), p.saved.never_credits)
                    };
                    if waiting && !never {
                        on_credits = true;
                        continue;
                    }
                    if waiting {
                        tracing::debug!("pool: {} allowance exhausted and usage credits disabled", provider.client());
                    }
                }
                // If unblocked accounts failed sign-in renewal (e.g., keeper
                // couldn't lend/renew), surface the actual sign-in error as 502
                // instead of claiming every account is out of quota (429).
                if let Some(err) = refresh_error {
                    return unavailable(provider, StatusCode::BAD_GATEWAY, &err, None);
                }
                return if any {
                    let msg = if reset_waits {
                        format!("Every {} account in the pool is out of quota for now. A reset credit waits on the pool that keeps its sign-in.", provider.client())
                    } else {
                        format!("Every {} account in the pool is out of quota for now.", provider.client())
                    };
                    unavailable(provider, StatusCode::TOO_MANY_REQUESTS, &msg, retry)
                } else {
                    let msg = format!("There are no {} accounts in the pool to use (open Token Pool to add one).", provider.client());
                    unavailable(provider, StatusCode::SERVICE_UNAVAILABLE, &msg, None)
                };
            }
        };
        // Records how this try ends, whichever way, when dropped.
        let mut finish = Finish {
            id: id.clone(),
            name,
            open,
            provider,
            revision,
            identity,
            dispatched_at: now_ms(),
            model: model.clone(),
            client: client.clone(),
            started: std::time::Instant::now(),
            status: 0,
            outcome: Some(Outcome::Failed),
            ended: false,
            length: None,
            passed: 0,
            broken: false,
            scan: Scan::new(),
            decode: Decode::Plain,
            shared: Some(s.clone()),
        };
        let seen = olo_net::generation();
        let mut cred = match s.fresh(&id, provider, None, 60).await {
            // (Signed in as another account since it was chosen, or given a
            // sign-in that isn't in the vault yet: chosen again, never sent
            // with one's token as the other's; Neon's and Astra's second
            // reviews, 2026-11-28, #1 and #23.)
            Ok(_) if !s.still_as(&id, identity) => {
                drop(finish);
                on_credits = false;
                continue;
            }
            Ok(c) => c,
            // (The network, not the account: the same one again, once
            // there's a network.)
            Err(Failure::Other(_)) if network_tries < NETWORK_TRIES && network_failed(seen) => {
                network_tries += 1;
                drop(finish);
                tracing::info!("pool: retrying {} sign-in renewal after a network failure", provider.client());
                network_back().await;
                continue;
            }
            Err(e) => {
                if let Failure::Other(why) = e {
                    refresh_error.get_or_insert(why);
                }
                drop(finish);
                tried.insert(id.clone(), revision);
                continue;
            }
        };
        // For Antigravity, discover `cloudaicompanionProject` if not yet cached
        // (with bounded 60 s failure cooldown on request paths so concurrent
        // turns don't stampede `loadCodeAssist`). Fail closed and try the next
        // account if this account's project cannot be established.
        let mut own = s.own(&id, provider, &headers, &body);
        let mut agy_stripped_encoding = false;
        let mut refreshed = false;
        if provider == Provider::Antigravity {
            let unauth = s.ensure_agy_project(&id, &mut cred, s.like(&id).as_ref(), 60).await;
            if unauth {
                refreshed = true;
                if let Ok(mut c) = s.fresh(&id, provider, Some(&cred), 0).await {
                    let _ = s.ensure_agy_project(&id, &mut c, s.like(&id).as_ref(), 0).await;
                    cred = c;
                }
            }
            let Some(proj) = cred.account_id.as_deref().map(str::trim).filter(|p| !p.is_empty()).map(str::to_owned) else {
                refresh_error.get_or_insert_with(|| "This Antigravity account's project could not be discovered.".into());
                drop(finish);
                tried.insert(id.clone(), revision);
                continue;
            };
            let (ref agy_obj, agy_was_compressed) = *agy_parsed.as_ref().expect("validated before loop");
            match rewrite_agy_project_parsed(agy_obj, agy_was_compressed, &proj) {
                ProjectRewrite::AlreadyCorrect => {}
                ProjectRewrite::Rewritten(rewritten, stripped) => {
                    own.body = rewritten;
                    agy_stripped_encoding = stripped;
                }
                ProjectRewrite::InvalidBody => {
                    drop(finish);
                    return unavailable(provider, StatusCode::BAD_REQUEST, "The Antigravity request body could not be decoded for project routing.", None);
                }
            }
        }
        // The body as decoded, once sent so (`resend_plain`).
        let mut sent_plain: Option<Bytes> = None;
        // (Where its sign-in was kept as it went: a refusal of it signs
        // out only that.)
        let mut sent_kept_on: Option<String>;
        let mut moved = false;
        let response = loop {
            let seen = olo_net::generation();
            let still;
            (revision, still, sent_kept_on) = {
                let p = s.pool.lock().unwrap();
                (p.reset_revision(&id), p.can_dispatch(&id, identity, login, provider, &family, on_credits), p.account(&id).and_then(|a| a.kept_on.clone()))
            };
            if !still {
                moved = true;
                break None;
            }
            finish.revision = revision;
            finish.dispatched_at = now_ms();
            // The client's request as it came, in its order, the account's
            // own in place of the client's: its sign-in where the client's
            // was, its ChatGPT account and Claude organization, the OAuth
            // beta in the client's list (Claude Code signed in to it sends
            // them so). Claude's goes exactly so, each name in its case, on
            // a connection of the account's own (`relay`).
            let response_jar = s.jar(&id);
            let _attempt = match crate::ownership::admit(provider) {
                Ok(work) => work,
                Err(why) => return (StatusCode::FORBIDDEN, why).into_response(),
            };
            let sent = if provider == Provider::Claude {
                let target = match &query {
                    Some(q) => format!("/v1/{rest}?{q}"),
                    None => format!("/v1/{rest}"),
                };
                let mut b = hyper::Request::builder().method(method.clone()).uri(target);
                let mut signed = false;
                let cookie = crate::likeness::cookie(&response_jar, host_of(provider), path_of(&url));
                for (k, v) in headers.iter() {
                    match k.as_str() {
                        "authorization" | "x-api-key" if !signed => {
                            signed = true;
                            b = b.header("authorization", format!("Bearer {}", cred.access));
                        }
                        "authorization" | "x-api-key" => {}
                        "x-organization-uuid" | "anthropic-organization-id" => {
                            if let Some(o) = &own.org {
                                b = b.header(k, o.as_str());
                            }
                        }
                        "anthropic-beta" => b = b.header(k, upstream::with_oauth_beta(v.to_str().ok())),
                        // (To the gateway's own address: the host's.)
                        "host" if !proxied => b = b.header(k, authority_of(&s.up.claude)),
                        // (The body's, which may have the account's id.)
                        "content-length" => b = b.header(k, own.body.len()),
                        // (The account's cookies, where the client's were.)
                        "cookie" => {
                            if let Some(c) = &cookie {
                                b = b.header(k, c.as_str());
                            }
                        }
                        // (The connection's own.)
                        "proxy-connection" | "proxy-authorization" | "te" | "trailer" | "upgrade" => {}
                        name if name.starts_with("x-olo-pool-") => {}
                        _ => b = b.header(k, v),
                    }
                }
                if !signed {
                    b = b.header("authorization", format!("Bearer {}", cred.access));
                }
                if !headers.contains_key("anthropic-beta") {
                    b = b.header("anthropic-beta", upstream::with_oauth_beta(None));
                }
                if !headers.contains_key("cookie")
                    && let Some(c) = &cookie
                {
                    b = b.header("cookie", c.as_str());
                }
                match b.body(http_body_util::Full::new(own.body.clone())) {
                    Ok(mut req) => {
                        *req.extensions_mut() = ext.clone();
                        // (The client's own offer; a request from the
                        // gateway's own address, Claude Code's SDK's.)
                        let alpn: Vec<&str> = match ext.get::<crate::relay::ClientOffer>() {
                            Some(o) => o.0.iter().map(String::as_str).collect(),
                            None => vec!["http/1.1"],
                        };
                        s.exact.send(&id, conn, &s.up.claude, &alpn, req).await.map_err(Sent::from)
                    }
                    Err(e) => Err(Sent::Other(e.to_string())),
                }
            } else {
                let mut req = s.request_client(&id, provider == Provider::Codex && rest == "responses").request(method.clone(), &url);
                let mut signed = false;
                for (k, v) in headers.iter() {
                    match k.as_str() {
                        "authorization" | "x-api-key" if !signed => {
                            signed = true;
                            req = req.header("authorization", format!("Bearer {}", cred.access));
                            // (Codex names its account right after: where it
                            // names none, the account's goes there.)
                            if provider == Provider::Codex
                                && !headers.contains_key("chatgpt-account-id")
                                && let Some(account) = &cred.account_id
                            {
                                req = req.header("chatgpt-account-id", account.as_str());
                            }
                        }
                        "authorization" | "x-api-key" => {}
                        "chatgpt-account-id" => {
                            if provider == Provider::Codex
                                && let Some(account) = &cred.account_id
                            {
                                req = req.header(k, account.as_str());
                            }
                        }
                        "content-encoding" if sent_plain.is_some() || agy_stripped_encoding => {}
                        name if forwarded(name) => req = req.header(k, v),
                        _ => {}
                    }
                }
                if !signed {
                    req = upstream::authorize(req, provider, &cred);
                }
                // (The account's cookies, as Codex's store adds its own.)
                if let Some(c) = crate::likeness::cookie(&response_jar, cookie_host, path_of(&url)) {
                    req = req.header("cookie", c);
                }
                req.body(sent_plain.clone().unwrap_or_else(|| own.body.clone())).send().await.map(crate::relay::Answer::Reqwest).map_err(Sent::from)
            };
            if let Ok(r) = &sent {
                crate::likeness::keep(&response_jar, cookie_host, path_of(&url), r.headers().get_all("set-cookie").iter().filter_map(|v| v.to_str().ok()));
            }
            match sent {
                Ok(r) if sent_plain.is_none() && resend_plain(provider, r.status(), &headers) => {
                    let plain = plain(&headers, &own.body);
                    if plain.is_empty() {
                        break Some(r);
                    }
                    tracing::info!("pool: ChatGPT refused a compressed Codex request ({} bytes decoded); sending it again uncompressed", plain.len());
                    sent_plain = Some(Bytes::from(plain.into_owned()));
                }
                Ok(r) if r.status() == StatusCode::UNAUTHORIZED && !refreshed => {
                    refreshed = true;
                    match s.fresh(&id, provider, Some(&cred), 0).await {
                        Ok(mut c) => {
                            if provider == Provider::Antigravity {
                                if c.account_id.as_deref().map(str::trim).is_none_or(str::is_empty) {
                                    s.ensure_agy_project(&id, &mut c, s.like(&id).as_ref(), 0).await;
                                }
                                let Some(proj) = c.account_id.as_deref().map(str::trim).filter(|p| !p.is_empty()).map(str::to_owned) else {
                                    break None;
                                };
                                let (ref agy_obj, agy_was_compressed) = *agy_parsed.as_ref().expect("validated before loop");
                                match rewrite_agy_project_parsed(agy_obj, agy_was_compressed, &proj) {
                                    ProjectRewrite::AlreadyCorrect => {
                                        own.body = body.clone();
                                        agy_stripped_encoding = false;
                                    }
                                    ProjectRewrite::Rewritten(rewritten, stripped) => {
                                        own.body = rewritten;
                                        agy_stripped_encoding = stripped;
                                    }
                                    ProjectRewrite::InvalidBody => break None,
                                }
                            }
                            cred = c;
                        }
                        Err(e) => {
                            if let Failure::Other(why) = e {
                                refresh_error.get_or_insert(why);
                            }
                            break None;
                        }
                    }
                }
                Ok(r) => break Some(r),
                // Never reached the host: again, once there's a network.
                Err(e) if network_tries < NETWORK_TRIES && e.is_connect() => {
                    network_tries += 1;
                    tracing::info!("pool: retrying a request after a connection failure to {}", provider.client());
                    if network_failed(seen) {
                        s.exact.clear();
                    }
                    network_back().await;
                }
                // It may have reached the host (sent, then its connection
                // cut, the network changing under it): never sent twice by
                // the pool, which the host would see as no client sends it
                // (Codex's review reproduced the double). Answered once
                // there's a network again, so the client's own retry
                // (Claude Code's SDK, Codex's) asks again on it, as a
                // client whose own connection dropped does.
                Err(e) => {
                    if network_failed(seen) {
                        s.exact.clear();
                        network_back().await;
                    }
                    drop(finish);
                    return unavailable(provider, StatusCode::BAD_GATEWAY, &format!("Token Manager couldn’t reach {}: {e}", provider.client()), None);
                }
            }
        };
        let Some(r) = response else {
            if moved {
                drop(finish);
                // The account may have its allowance back.
                on_credits = false;
                continue;
            }
            finish.status = StatusCode::UNAUTHORIZED.as_u16();
            drop(finish);
            tried.insert(id.clone(), revision);
            continue;
        };
        let status = r.status();
        finish.status = status.as_u16();
        let t = now();
        // Antigravity carries 429 `RESOURCE_EXHAUSTED` quota/capacity details
        // in the JSON response body rather than HTTP headers.
        if provider == Provider::Antigravity && status == StatusCode::TOO_MANY_REQUESTS {
            let dispatched_at = finish.dispatched_at;
            match inspect_agy_429(r, finish, &family, t).await {
                Ok(rej) => {
                    let target_family = if rej.model_family.is_empty() { family.clone() } else { rej.model_family.clone() };
                    let mut need_summary_sync = false;
                    {
                        // A refusal is true until the time Google gave, for its
                        // scope, kept with the account: the time only ever moves
                        // later, and nothing a reading, a keeper or a claim's
                        // reply says shortens it (`reconcile_agy_windows`).
                        // Decided and kept under this one lock.
                        let mut p = s.pool.lock().unwrap();
                        // (Kept whatever was claimed since the request went:
                        // only a reading is ordered against a refusal, and a
                        // refusal always holds; a reset claimed of another
                        // bucket meanwhile dropped it, and the turn went back
                        // to be turned away again (Astra's third review, #1).
                        // Of the old account's where another was signed in in
                        // its place since.)
                        if p.identity(&id) == identity
                            && let Some(a) = p.account_mut(&id)
                        {
                            if rej.capacity_only {
                                // Transient capacity / rate-limit pressure: store in separate
                                // capacity fields so quota resets never discard active capacity
                                // backoff, and never mark quota windows 100% spent.
                                if rej.model_only && !target_family.is_empty() {
                                    let c = a.capacity_cooldowns.entry(target_family.clone()).or_insert(rej.until);
                                    *c = (*c).max(rej.until);
                                } else {
                                    a.capacity_until = a.capacity_until.max(Some(rej.until));
                                }
                            } else {
                                let kept = Shared::keep_agy_refusal(a, &target_family, rej.until);
                                // (No bucket of its own: its buckets read now.)
                                need_summary_sync = kept.3.is_none();
                                let (windows, cooldown, model_cooldown, bucket) = kept;
                                s.tell_late(&mut p, || Late::Seen { id: id.clone(), at: dispatched_at, windows, cooldown, model_cooldown, paid: None, bucket });
                            }
                        }
                    }
                    if need_summary_sync {
                        s.sync_soon(Some(id.clone()));
                    }
                    s.noted();
                    tried.insert(id.clone(), revision);
                    continue;
                }
                Err(pass_through) => return *pass_through,
            }
        }
        let (mut windows, rejection) = upstream::header_windows(r.headers(), provider, &family, status.as_u16(), t);
        // An answer given although the account's allowance is out: paid
        // for from its usage credits. It goes back (it is answered, and
        // paid for), and the account is left for another from the next
        // request on, or for a reset that clears its meter.
        let paid = upstream::paid_by_credits(r.headers(), provider, &family, status.as_u16(), t, &mut windows);
        let mut began_paid = false;
        {
            let mut p = s.pool.lock().unwrap();
            let current = p.still(&id, revision, identity);
            if current && (!windows.is_empty() || rejection.is_some() || paid.is_some()) {
                s.tell_late(&mut p, || {
                    let (cooldown, model_cooldown) = match &rejection {
                        Some(rej) if rej.model_only => (None, Some((family.clone(), rej.until))),
                        Some(rej) => (Some(rej.until), None),
                        None => (None, None),
                    };
                    let paid = paid.as_ref().map(|p| (family.clone(), p.model_only, p.until, p.meter.clone()));
                    Late::Seen { id: id.clone(), at: finish.dispatched_at, windows: windows.clone(), cooldown, model_cooldown, paid, bucket: None }
                });
            }
            // (Signed in again, or carried, while it was answered: the
            // refusal was of the sign-in it was sent with, not of the
            // account's now; Astra's review, 2026-11-28.)
            let refused_still = status == StatusCode::UNAUTHORIZED && p.account(&id).is_some_and(|a| a.login == login) && still_holds(&p, &id, &cred, sent_kept_on.as_deref());
            if let Some(a) = p.account_mut(&id) {
                if current {
                    a.merge_windows(windows);
                }
                if refused_still {
                    a.signed_out = Some(/* words */ "Its provider refused the sign-in.".into());
                }
                if current && let Some(rej) = &rejection {
                    if rej.model_only {
                        a.model_cooldowns.insert(family.clone(), rej.until);
                        a.model_cooldown_at.insert(family.clone(), now_ms());
                    } else {
                        a.cooldown_until = Some(rej.until);
                        a.cooldown_at = Some(now_ms());
                    }
                }
                if current && let Some(paid) = &paid {
                    // (Said once as it begins, not at each answer of an
                    // account the pool went to knowing so.)
                    began_paid = a.paid_until(&family, t).is_none();
                    a.now_paid(&family, paid.model_only, paid.until, &paid.meter);
                }
                // (An answer within its allowance, by Claude's own word:
                // what said it was answered from usage credits no longer
                // holds. A reset made elsewhere, seen at its first use.)
                let within = r.headers().get("anthropic-ratelimit-unified-status").and_then(|v| v.to_str().ok()).is_some_and(|s| matches!(s.trim(), "allowed" | "allowed_warning"));
                if current && paid.is_none() && status.is_success() && within {
                    a.paid = None;
                    a.model_paid.remove(&family);
                }
            }
        }
        if began_paid {
            tracing::info!("pool: {} account {} began using usage credits", provider.client(), journal_account(&id));
        }
        if status == StatusCode::UNAUTHORIZED || rejection.is_some() {
            // Nothing passed on yet: the next account may serve it.
            if rejection.is_some() {
                finish.outcome = Some(Outcome::RateLimited);
            }
            drop(finish);
            tried.insert(id.clone(), revision);
            continue;
        }
        // Passed on: how it ends is up to the answer.
        finish.outcome = None;
        return respond(r, finish, &method);
    }
}

/// A Codex socket: its Responses over a WebSocket, as Codex 0.170 asks
/// for them first (Ben, 2026-11-19: "all requests from the pool need to be
/// exactly the same as if they came from claude code / codex"; answered
/// 426, Codex spoke HTTP for the rest of its session, which no Codex left
/// to itself does). The handshake goes on as Codex sent it, the account's
/// own in place of Codex's (its sign-in, its ChatGPT account, its
/// cookies), on a connection of its own offering what Codex offered; one
/// refused there (a 429, a sign-in refused) gives way to the next account
/// before Codex hears a thing. Switched, the socket is passed on both ways
/// as it came, the server's side read as it passes (`socket::Reader`):
/// each turn counted from its `response.created` to its end, with its
/// usage; an account that runs out inside the socket (an `error` event
/// with status 429, which Codex takes as final) is marked so, and the
/// socket closed instead of that being said: Codex takes it as a stream
/// that broke and asks again, which the pool gives another account.
pub async fn serve_socket(s: Arc<Shared>, path: String, query: Option<String>, headers: HeaderMap, ext: axum::http::Extensions, on: hyper::upgrade::OnUpgrade) -> Response {
    let provider = Provider::Codex;
    let work = match crate::ownership::admit(provider) {
        Ok(work) => work,
        Err(why) => return (StatusCode::FORBIDDEN, why).into_response(),
    };
    let family = headers.get("x-codex-routing-hint").and_then(|h| h.to_str().ok()).and_then(|hint| hint.split(';').find_map(|p| p.trim().strip_prefix("model="))).map(model_family).unwrap_or_default();
    let client = client_of(&headers);
    let target = match &query {
        Some(q) => format!("{path}?{q}"),
        None => path,
    };
    let base = s.upstream_origin(host_of(provider));
    let offer: Vec<String> = ext.get::<crate::relay::ClientOffer>().map(|o| o.0.clone()).unwrap_or_default();
    let offer: Vec<&str> = offer.iter().map(String::as_str).collect();
    let mut tried: HashMap<String, u64> = HashMap::new();
    let mut network_tries = 0;
    let mut reset_retries = 0u8;
    let mut refresh_error: Option<String> = None;
    loop {
        let chosen = {
            let mut p = s.pool.lock().unwrap();
            let sticky = p.sticky.get(&(provider, family.clone())).cloned();
            match p.pick(provider, &family, sticky.as_deref(), &tried, &[]).map(|a| (a.id.clone(), a.name.clone(), a.login)) {
                Some((id, name, login)) => {
                    p.sticky.insert((provider, family.clone()), id.clone());
                    let (revision, identity) = (p.reset_revision(&id), p.identity(&id));
                    Ok((id, name, revision, identity, login))
                }
                None => {
                    if !p.loaded {
                        let msg = format!("Token Manager’s accounts aren’t open yet: {}", p.error.clone().unwrap_or_default());
                        return unavailable(provider, StatusCode::SERVICE_UNAVAILABLE, &msg, None);
                    }
                    if let Some(answer) = saving(&p, provider) {
                        return answer;
                    }
                    let any = p.saved.accounts.iter().any(|a| a.provider == provider && a.enabled && a.signed_out.is_none());
                    Err((any, schedule::next_available(&p.saved.accounts, provider, &family, now())))
                }
            }
        };
        let (id, name, mut revision, identity, login) = match chosen {
            Ok(c) => c,
            Err((any, retry)) => {
                if any
                    && reset_retries < 4
                    && let RedeemOutcome::Ready(id) = s.redeem_for(provider, &family, &tried).await
                {
                    reset_retries += 1;
                    tried.remove(&id);
                    continue;
                }
                if let Some(err) = refresh_error {
                    return unavailable(provider, StatusCode::BAD_GATEWAY, &err, None);
                }
                return if any {
                    let msg = format!("Every {} account in the pool is out of quota for now.", provider.client());
                    unavailable(provider, StatusCode::TOO_MANY_REQUESTS, &msg, retry)
                } else {
                    let msg = format!("There are no {} accounts in the pool to use (open Token Pool to add one).", provider.client());
                    unavailable(provider, StatusCode::SERVICE_UNAVAILABLE, &msg, None)
                };
            }
        };
        let seen = olo_net::generation();
        let mut cred = match s.fresh(&id, provider, None, 60).await {
            // (As `serve_host`: chosen again where it's another's now.)
            Ok(_) if !s.still_as(&id, identity) => continue,
            Ok(c) => c,
            Err(Failure::Other(_)) if network_tries < NETWORK_TRIES && network_failed(seen) => {
                network_tries += 1;
                network_back().await;
                continue;
            }
            Err(e) => {
                if let Failure::Other(why) = e {
                    refresh_error.get_or_insert(why);
                }
                tried.insert(id, revision);
                continue;
            }
        };
        let jar = s.jar(&id);
        let mut refreshed = false;
        let mut moved = false;
        let mut dispatched_at = now_ms();
        let answer = loop {
            let still;
            (revision, still) = {
                let p = s.pool.lock().unwrap();
                (p.reset_revision(&id), p.can_dispatch(&id, identity, login, provider, &family, false))
            };
            if !still {
                moved = true;
                break None;
            }
            dispatched_at = now_ms();
            let req = match socket_request(&headers, &target, &cred, &jar, &ext) {
                Ok(r) => r,
                Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
            };
            match crate::relay::upgrade(&base, &offer, req).await {
                Ok(r) => {
                    crate::likeness::keep(&jar, host_of(provider), target.split('?').next().unwrap_or(&target), r.headers().get_all("set-cookie").iter().filter_map(|v| v.to_str().ok()));
                    if r.status() == StatusCode::UNAUTHORIZED && !refreshed {
                        refreshed = true;
                        match s.fresh(&id, provider, Some(&cred), 0).await {
                            Ok(c) => {
                                cred = c;
                                continue;
                            }
                            Err(e) => {
                                if let Failure::Other(why) = e {
                                    refresh_error.get_or_insert(why);
                                }
                                break None;
                            }
                        }
                    }
                    break Some(r);
                }
                // (Never reached the host: again, once there's a network.)
                Err(crate::relay::SendError::Connect(_)) if network_tries < NETWORK_TRIES => {
                    network_tries += 1;
                    tracing::info!("pool: retrying the Codex socket after a connection failure");
                    network_back().await;
                }
                Err(e) => return unavailable(provider, StatusCode::BAD_GATEWAY, &format!("Token Manager couldn’t reach {}: {e}", provider.client()), None),
            }
        };
        let Some(mut r) = answer else {
            if !moved {
                tried.insert(id, revision);
            }
            continue;
        };
        let status = r.status();
        let (windows, rejection) = upstream::header_windows(r.headers(), provider, &family, status.as_u16(), now());
        if status == StatusCode::TOO_MANY_REQUESTS {
            let reset = match handshake_quota(passed_back(r)).await {
                Ok(reset) => reset,
                Err(response) => return response,
            };
            {
                let mut p = s.pool.lock().unwrap();
                if p.still(&id, revision, identity) {
                    let until = reset.or_else(|| rejection.map(|r| r.until));
                    s.tell_late(&mut p, || Late::Seen { id: id.clone(), at: dispatched_at, windows: windows.clone(), cooldown: until, model_cooldown: None, paid: None, bucket: None });
                    if let Some(a) = p.account_mut(&id) {
                        a.merge_windows(windows);
                        a.cooldown_until = a.cooldown_until.max(until);
                        if until.is_some() {
                            a.cooldown_at = Some(now_ms());
                        }
                    }
                }
            }
            s.noted();
            tried.insert(id, revision);
            continue;
        }
        {
            let mut p = s.pool.lock().unwrap();
            let current = p.still(&id, revision, identity);
            let same_signin = p.account(&id).is_some_and(|a| a.login == login) && still_holds(&p, &id, &cred, None);
            if status == StatusCode::UNAUTHORIZED && !same_signin {
                continue;
            }
            if let Some(a) = p.account_mut(&id) {
                if current && same_signin {
                    a.merge_windows(windows);
                }
                if status == StatusCode::UNAUTHORIZED && same_signin {
                    a.signed_out = Some(/* words */ "Its provider refused the sign-in.".into());
                }
            }
        }
        if status == StatusCode::UNAUTHORIZED {
            s.noted();
            tried.insert(id, revision);
            continue;
        }
        // Not switched: its answer, as it came.
        if status != StatusCode::SWITCHING_PROTOCOLS {
            return passed_back(r);
        }
        let extensions = r.headers().get("sec-websocket-extensions").and_then(|v| v.to_str().ok()).map(str::to_owned);
        let host = hyper::upgrade::on(&mut r);
        let mut out = Response::new(Body::empty());
        *out.status_mut() = status;
        for (k, v) in r.headers().iter().filter(|(k, _)| k.as_str() != "set-cookie") {
            out.headers_mut().append(k.clone(), v.clone());
        }
        // (Each name in its case, the status line's reason.)
        *out.extensions_mut() = std::mem::take(r.extensions_mut());
        let switching = crate::drain::Underway::new(&s);
        let relay = relay_socket(s.clone(), Turns { id, name, client, revision, identity, dispatched_at, jar, family }, on, host, extensions, switching);
        tokio::spawn(async move {
            let _work = work;
            relay.await;
        });
        return out;
    }
}

/// Codex's handshake as it sent it, in its order, the account's own in
/// place of Codex's: its sign-in where Codex's was, its ChatGPT account
/// (after its sign-in where Codex named none), its cookies where Codex's
/// were (or at the end).
fn socket_request(headers: &HeaderMap, target: &str, cred: &Credential, jar: &crate::likeness::Jar, ext: &axum::http::Extensions) -> Result<hyper::Request<http_body_util::Full<Bytes>>, String> {
    let cookie = crate::likeness::cookie(jar, host_of(Provider::Codex), target.split('?').next().unwrap_or(target));
    let mut b = hyper::Request::builder().method(Method::GET).uri(target);
    let mut signed = false;
    for (k, v) in headers.iter() {
        match k.as_str() {
            "authorization" | "x-api-key" if !signed => {
                signed = true;
                b = b.header("authorization", format!("Bearer {}", cred.access));
                if !headers.contains_key("chatgpt-account-id")
                    && let Some(account) = &cred.account_id
                {
                    b = b.header("chatgpt-account-id", account.as_str());
                }
            }
            "authorization" | "x-api-key" => {}
            "chatgpt-account-id" => {
                if let Some(account) = &cred.account_id {
                    b = b.header(k, account.as_str());
                }
            }
            "cookie" => {
                if let Some(c) = &cookie {
                    b = b.header(k, c.as_str());
                }
            }
            "proxy-connection" | "proxy-authorization" => {}
            name if name.starts_with("x-olo-pool-") => {}
            _ => b = b.header(k, v),
        }
    }
    if !signed {
        b = b.header("authorization", format!("Bearer {}", cred.access));
        if !headers.contains_key("chatgpt-account-id")
            && let Some(account) = &cred.account_id
        {
            b = b.header("chatgpt-account-id", account.as_str());
        }
    }
    if !headers.contains_key("cookie")
        && let Some(c) = &cookie
    {
        b = b.header("cookie", c.as_str());
    }
    let mut req = b.body(http_body_util::Full::new(Bytes::new())).map_err(|e| e.to_string())?;
    *req.extensions_mut() = ext.clone();
    Ok(req)
}

/// An answer that didn't switch protocols, passed back as it came (each
/// name in its case, its reason, its length unless chunked), but for the
/// cookies set for the account.
fn passed_back(mut r: hyper::Response<hyper::body::Incoming>) -> Response {
    let ext = std::mem::take(r.extensions_mut());
    let (status, headers) = (r.status(), r.headers().clone());
    let chunked = headers.contains_key("transfer-encoding");
    let mut out = Response::new(Body::from_stream(crate::relay::Answer::Exact(r, None).into_stream()));
    *out.status_mut() = status;
    *out.extensions_mut() = ext;
    for (k, v) in headers.iter().filter(|(k, _)| returned(k.as_str()) && !(chunked && k.as_str() == "content-length")) {
        out.headers_mut().append(k.clone(), v.clone());
    }
    out
}

/// Inspect a small, plain JSON refusal. When it is a different error or
/// inspection runs out of time or space, preserve its complete body.
#[allow(clippy::result_large_err)]
async fn handshake_quota(response: Response) -> Result<Option<i64>, Response> {
    const MAX: usize = 64 << 10;
    let headers = response.headers();
    if headers.contains_key("content-encoding") || headers.get("x-codex-active-limit").is_some_and(|h| h != "codex") || headers.contains_key("x-codex-rate-limit-reached-type") {
        return Err(response);
    }
    let (parts, body) = response.into_parts();
    let mut stream = body.into_data_stream();
    let mut prefix = bytes::BytesMut::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    loop {
        let tail = match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(None) => break,
            Ok(Some(Ok(piece))) if piece.len() <= MAX - prefix.len() => {
                prefix.extend_from_slice(&piece);
                continue;
            }
            Ok(item) => item,
            Err(_) => None,
        };
        let body = futures_util::stream::iter(std::iter::once(Ok(prefix.freeze())).chain(tail)).chain(stream);
        return Err(Response::from_parts(parts, Body::from_stream(body)));
    }
    if let Ok(v) = serde_json::from_slice::<Value>(&prefix)
        && v["error"]["type"] == "usage_limit_reached"
    {
        return Ok(v["error"]["resets_at"].as_i64().filter(|&reset| reset > now()));
    }
    Err(Response::from_parts(parts, Body::from(prefix.freeze())))
}

/// Whose a socket's turns are counted as: the account (and the reset it
/// was chosen at), the client.
struct Turns {
    id: String,
    name: String,
    client: String,
    revision: u64,
    /// Its account's identity's generation as it was chosen (`Pool::still`).
    identity: u64,
    /// When its handshake went (milliseconds): what the socket says later
    /// is of the sign-in it was opened with, as of then, told so to the
    /// copy at work after a handover (Astra's second review, #27: told as
    /// of when it came, after a sign-in anew there, it was taken as the
    /// new sign-in's).
    dispatched_at: i64,
    jar: crate::likeness::Jar,
    family: String,
}

/// What a message the server sent on a socket says, to the pool.
enum Said {
    /// A turn began (its model).
    Began(String),
    /// A turn ended: its status (200, or the error's), the event (its usage).
    Ended(u16, Value),
    /// The account ran out (an `error` event with status 429).
    Out(Value),
    /// The account's meters (`codex.rate_limits`, as ChatGPT says them on
    /// a socket where it would say them in an answer's headers).
    Limits(Value),
    /// Nothing the pool counts.
    Other,
}

/// What `m` (a text message from the server) says (read only where it can
/// say something: a turn's delta is passed over unparsed).
fn said(m: &str) -> Said {
    let kinds = ["response.created", "response.completed", "response.done", "response.failed", "response.incomplete", "\"error\"", "codex.rate_limits"];
    if !kinds.iter().any(|k| m.contains(k)) {
        return Said::Other;
    }
    let Ok(v) = serde_json::from_str::<Value>(m) else { return Said::Other };
    match v["type"].as_str() {
        Some("response.created") => Said::Began(v["response"]["model"].as_str().unwrap_or_default().to_owned()),
        Some("response.completed" | "response.done" | "response.incomplete") => Said::Ended(200, v),
        Some("response.failed") => Said::Ended(500, v),
        Some("error") => {
            let status = v["status"].as_u64().or_else(|| v["status_code"].as_u64()).and_then(|n| u16::try_from(n).ok()).unwrap_or(500);
            let scoped = [&v["headers"], &v["error"]["headers"]].iter().any(|h| {
                h.as_object()
                    .into_iter()
                    .flatten()
                    .any(|(k, v)| k.eq_ignore_ascii_case("x-codex-rate-limit-reached-type") || k.eq_ignore_ascii_case("x-codex-active-limit") && v.as_str() != Some("codex"))
            });
            if status == 429
                && !scoped
                && v["error"]["type"] == "usage_limit_reached"
                && !matches!(v["error"]["code"].as_str(), Some("websocket_connection_limit_reached" | "previous_response_not_found"))
            {
                Said::Out(v)
            } else {
                Said::Ended(status, v)
            }
        }
        Some("codex.rate_limits") => Said::Limits(v),
        _ => Said::Other,
    }
}

/// Pass a switched socket on both ways, as it came, counting its turns
/// (`Said`), until either side closes it, or the account runs out inside
/// it: then marked, and the socket closed with that unsaid.
async fn relay_socket(s: Arc<Shared>, turns: Turns, on: hyper::upgrade::OnUpgrade, host: hyper::upgrade::OnUpgrade, extensions: Option<String>, switching: crate::drain::Underway) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    async fn write<W: tokio::io::AsyncWrite + Unpin>(writer: &mut W, bytes: &[u8]) -> bool {
        matches!(tokio::time::timeout(Duration::from_secs(15 * 60), writer.write_all(bytes)).await, Ok(Ok(())))
    }
    let (theirs, ours) = match tokio::join!(on, host) {
        (Ok(a), Ok(b)) => (hyper_util::rt::TokioIo::new(a), hyper_util::rt::TokioIo::new(b)),
        _ => return,
    };
    let drain = &s.drain;
    let _tunnel = drain.tunnel();
    drop(switching);
    let (mut from_client, mut to_client) = tokio::io::split(theirs);
    let (mut from_host, mut to_host) = tokio::io::split(ours);
    // A clean TCP FIN permits a final reply in the other direction. A
    // reset, a failed write, or a deliberate cutoff ends both directions.
    // Codex serializes response streams on a socket. Keep a drain request
    // from the first data frame, including the wait for response.created.
    let active = Mutex::new(None);
    let allow = || {
        let mut active = active.lock().unwrap();
        if active.is_some() {
            return true; // The current turn can still be interrupted.
        }
        let guard = crate::drain::Underway::request(&s, true);
        let current = {
            let p = s.pool.lock().unwrap();
            p.still(&turns.id, turns.revision, turns.identity) && p.account(&turns.id).is_some_and(|a| schedule::eligible(a, Provider::Codex, &turns.family, now(), p.usable(a)))
        };
        if !current || drain.draining() || s.is_off() || s.paused(Provider::Codex) || !s.jars.lock().unwrap().get(&turns.id).is_some_and(|jar| Arc::ptr_eq(jar, &turns.jar)) {
            return false;
        }
        *active = Some(guard);
        true
    };
    enum End {
        Stop,
        Close,
        Fin,
    }
    let up = async {
        let mut frames = crate::socket::ClientFrames::default();
        let mut buf = vec![0u8; 16 << 10];
        loop {
            match from_client.read(&mut buf).await {
                Ok(0) => return if matches!(tokio::time::timeout(Duration::from_secs(5), to_host.shutdown()).await, Ok(Ok(()))) { End::Fin } else { End::Stop },
                Err(_) => return End::Stop,
                Ok(n) => {
                    let (pass, close) = frames.before_data(&buf[..n], allow);
                    if !write(&mut to_host, &buf[..pass]).await {
                        return End::Stop;
                    }
                    if pass != 0 {
                        drain.tunnel_crossed();
                    }
                    if close {
                        return End::Close;
                    }
                    if pass < n {
                        return End::Stop;
                    }
                }
            }
        }
    };
    let down = async {
        let mut reader = crate::socket::Reader::new(extensions.as_deref());
        let mut turn: Option<Finish> = None;
        let mut exposed_output = false;
        let mut buf = vec![0u8; 16 << 10];
        let clean_eof = loop {
            let n = match from_host.read(&mut buf).await {
                Ok(0) => break End::Fin,
                Err(_) => break End::Stop,
                Ok(n) => n,
            };
            drain.tunnel_crossed();
            let mut finishing = Vec::new();
            let (bytes, stop) = reader.read_while(&buf[..n], |m| {
                match said(m) {
                    Said::Began(model) => {
                        active.lock().unwrap().get_or_insert_with(|| crate::drain::Underway::request(&s, true));
                        turn = Some(s.begin_turn(&turns, &model));
                    }
                    Said::Ended(status, v) => {
                        finishing.extend(active.lock().unwrap().take());
                        exposed_output = false;
                        if let Some(mut f) = turn.take() {
                            f.status = status;
                            f.scan.event(&v);
                            f.ended = true;
                            if v["type"] == "response.incomplete" {
                                f.outcome = Some(if v["response"]["incomplete_details"]["reason"] == "interrupted" { Outcome::Cancelled } else { Outcome::Failed });
                            }
                        }
                    }
                    Said::Out(v) => {
                        s.socket_out(&turns, &v);
                        finishing.extend(active.lock().unwrap().take());
                        if let Some(mut f) = turn.take() {
                            f.status = 429;
                            f.ended = exposed_output;
                            f.outcome = Some(Outcome::RateLimited);
                        }
                        // Once a result or tool item has gone to the client,
                        // preserve the actual terminal error as well.
                        return exposed_output;
                    }
                    Said::Limits(v) => s.socket_limits(&turns, &v),
                    Said::Other => exposed_output = true,
                }
                true
            });
            if reader.blind() {
                finishing.extend(active.lock().unwrap().take());
                if let Some(mut f) = turn.take() {
                    f.broken = true;
                }
            }
            if !write(&mut to_client, &bytes).await || stop {
                break End::Stop;
            }
            if reader.closed {
                break End::Close;
            }
        };
        if let Some(mut f) = turn.take() {
            f.broken = true;
        }
        if !write(&mut to_client, &reader.finish()).await {
            return End::Stop;
        }
        if !matches!(clean_eof, End::Close) {
            let _ = tokio::time::timeout(Duration::from_secs(5), to_client.shutdown()).await;
        }
        clean_eof
    };
    tokio::pin!(up, down);
    let (half_closed, other) = tokio::select! {
        half_closed = &mut up => (half_closed, futures_util::future::Either::Left(down)),
        half_closed = &mut down => (half_closed, futures_util::future::Either::Right(up)),
    };
    let grace = match half_closed {
        End::Stop => return,
        End::Close => Duration::from_secs(5),
        End::Fin => Duration::from_secs(15 * 60),
    };
    let _ = tokio::time::timeout(grace, other).await;
}

impl Shared {
    /// A turn begins on a socket for `turns`' account: open, and counted
    /// as busy, until it ends (its `Finish` dropped).
    fn begin_turn(self: &Arc<Self>, turns: &Turns, model: &str) -> Finish {
        let open = {
            let mut p = self.pool.lock().unwrap();
            *p.in_flight.entry(turns.id.clone()).or_default() += 1;
            p.next_open += 1;
            let open = p.next_open;
            p.open.push(Open {
                id: open,
                account: turns.name.clone(),
                account_id: turns.id.clone(),
                provider: Provider::Codex,
                model: model.to_owned(),
                client: turns.client.clone(),
                started: now_ms(),
                paid: false,
            });
            open
        };
        self.noted();
        let mut scan = Scan::new();
        scan.sse = true;
        Finish {
            id: turns.id.clone(),
            name: turns.name.clone(),
            open,
            provider: Provider::Codex,
            revision: turns.revision,
            identity: turns.identity,
            model: model.to_owned(),
            client: turns.client.clone(),
            started: std::time::Instant::now(),
            dispatched_at: now_ms(),
            status: 0,
            outcome: None,
            ended: false,
            length: None,
            passed: 0,
            broken: false,
            scan,
            decode: Decode::Plain,
            shared: Some(self.clone()),
        }
    }

    /// `turns`' account's meters as a socket says them (`event`, a
    /// `codex.rate_limits`), read as the same meters in an answer's
    /// headers are, unless it's been reset since it was chosen.
    fn socket_limits(&self, turns: &Turns, event: &Value) {
        let mut headers = HeaderMap::new();
        for kind in ["primary", "secondary"] {
            let w = &event["rate_limits"][kind];
            for (field, name) in [("used_percent", "used-percent"), ("window_minutes", "window-minutes"), ("reset_at", "reset-at"), ("reset_after_seconds", "reset-after-seconds")] {
                if let Some(n) = w[field].as_f64()
                    && let (Ok(k), Ok(v)) = (HeaderName::from_bytes(format!("x-codex-{kind}-{name}").as_bytes()), HeaderValue::from_str(&n.to_string()))
                {
                    headers.insert(k, v);
                }
            }
        }
        let (mut windows, _) = upstream::header_windows(&headers, Provider::Codex, "", 200, now());
        if windows.is_empty() {
            return;
        }
        {
            let mut p = self.pool.lock().unwrap();
            if !p.still(&turns.id, turns.revision, turns.identity) {
                return;
            }
            if let Some(a) = p.account(&turns.id) {
                let limit = event["metered_limit_name"].as_str().or_else(|| event["limit_name"].as_str());
                if let Some(limit) = limit.filter(|name| !name.eq_ignore_ascii_case("codex")) {
                    let scope = limit.to_ascii_lowercase().replace('-', "_");
                    windows.retain_mut(|w| {
                        let name = format!("{scope}/{}", w.name);
                        if let Some(known) = a.windows.iter().find(|known| known.name == name) {
                            w.models.clone_from(&known.models);
                            w.label.clone_from(&known.label);
                        } else if let Some(title) = event["limit_name"].as_str().filter(|t| !t.trim().is_empty()) {
                            w.models.push(upstream::codex_family(title));
                            w.label = format!("{title} {}", w.label);
                        } else {
                            return false;
                        }
                        w.name = name;
                        true
                    });
                }
            }
            self.tell_late(&mut p, || Late::Seen { id: turns.id.clone(), at: turns.dispatched_at, windows: windows.clone(), cooldown: None, model_cooldown: None, paid: None, bucket: None });
            if let Some(a) = p.account_mut(&turns.id) {
                a.merge_windows(windows);
            }
        }
        self.noted();
    }

    /// `turns`' account ran out inside a socket (`event`, the 429 Codex
    /// would have been told): its meters from the headers the event
    /// carries, and a wait until its limit resets (as the event says, else
    /// a minute), unless it's been reset since it was chosen.
    fn socket_out(&self, turns: &Turns, event: &Value) {
        let mut headers = HeaderMap::new();
        for named in [&event["headers"], &event["error"]["headers"]] {
            for (k, v) in named.as_object().into_iter().flatten() {
                let v = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                if let (Ok(k), Ok(v)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(&v)) {
                    headers.append(k, v);
                }
            }
        }
        let t = now();
        let (windows, rejection) = upstream::header_windows(&headers, Provider::Codex, "", 429, t);
        // (When its limit resets, as the event says; else as its headers
        // say, else a minute.)
        let until = event["error"]["resets_at"].as_i64().filter(|&r| r > t).or_else(|| rejection.map(|r| r.until)).unwrap_or(t + 60);
        {
            let mut p = self.pool.lock().unwrap();
            if !p.still(&turns.id, turns.revision, turns.identity) {
                return;
            }
            self.tell_late(&mut p, || Late::Seen { id: turns.id.clone(), at: turns.dispatched_at, windows: windows.clone(), cooldown: Some(until), model_cooldown: None, paid: None, bucket: None });
            if let Some(a) = p.account_mut(&turns.id) {
                a.merge_windows(windows);
                a.cooldown_until = a.cooldown_until.max(Some(until));
                a.cooldown_at = Some(now_ms());
            }
        }
        self.noted();
    }
}

/// What a copy of the pool that handed over (retired) tells the copy now
/// at work of what it saw after: a turn it finished, what an answer or a
/// socket said of an account. The copy at work books it, and saves it: the
/// retired one saves nothing (Codex's fourth review: a turn that finished
/// there was counted in its memory only, a refusal it learned too).
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[serde(tag = "late", rename_all = "snake_case")]
pub(crate) enum Late {
    /// The first direct request of the day adds a notice to Activity only.
    Direct { notice: DirectUse },
    Turn {
        id: String,
        name: String,
        provider: Provider,
        usage: Usage,
        passed: bool,
        request: Request,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dispatched_at: Option<i64>,
    },
    /// Its meters, and a refusal's cooldown (the account's, or a model
    /// family's), as of `at`.
    Seen {
        id: String,
        at: i64,
        windows: Vec<crate::model::Window>,
        cooldown: Option<i64>,
        model_cooldown: Option<(String, i64)>,
        /// Answered from usage credits (`upstream::Paid`): the request's
        /// family, whether its own meter alone, until when, the meter.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        paid: Option<(String, bool, i64, String)>,
        /// A refusal of one of its buckets (Antigravity's): the bucket's
        /// name, and the refusal (`Account::bucket_refusals`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bucket: Option<(String, BucketRefusal)>,
    },
}

struct BeforeOpen {
    records: Vec<Late>,
    ready: std::sync::mpsc::Sender<()>,
}

impl Shared {
    /// Record a response under the same lock as the snapshot. Before
    /// retirement there may be no pipe yet, or the launch may fail.
    fn tell_late(&self, p: &mut Pool, late: impl FnOnce() -> Late) {
        if p.after_save.is_none() && !self.drain.retired() {
            return;
        }
        let Ok(line) = serde_json::to_string(&late()) else {
            self.drain.missed_line();
            tracing::warn!("pool: couldn’t encode a response for the next copy");
            return;
        };
        if let Some(pending) = p.after_save.as_mut() {
            if line.len() < crate::drain::HANDOVER_BYTES - pending.len() {
                pending.push_str(&line);
                pending.push('\n');
            } else {
                let mut writes = self.writes.lock().unwrap();
                if !writes.closed {
                    // The next snapshot will include these responses.
                    writes.revision = writes.revision.wrapping_add(1);
                    pending.clear();
                } else {
                    self.drain.missed_line();
                    tracing::warn!("pool: a response didn’t fit in the handover");
                }
            }
        } else {
            self.forward(&line);
        }
    }

    fn forward(&self, line: &str) {
        if !self.drain.tell(line) {
            tracing::warn!("pool: couldn’t forward a response to the new copy");
        }
    }

    /// Book the previous copy's observations against the same sign-in,
    /// leaving any limits that have reset since the request alone.
    pub(crate) fn book_late(&self, late: Late) {
        let direct = matches!(late, Late::Direct { .. });
        let booked = Self::apply_late(&mut self.pool.lock().unwrap(), late);
        if booked {
            if direct {
                self.nudge();
            } else {
                self.noted();
            }
        }
    }

    fn apply_late(p: &mut Pool, late: Late) -> bool {
        match late {
            Late::Direct { notice } => return p.activity.note_direct(notice),
            _ if !p.loaded => return false,
            Late::Turn { id, name, provider, usage, passed, request, dispatched_at } => {
                // Older copies sent the end time and duration.
                let at = dispatched_at.unwrap_or_else(|| request.at.saturating_mul(1000).saturating_sub(i64::try_from(request.ms).unwrap_or(i64::MAX)));
                if p.identity_at.get(&id).is_some_and(|&r| r >= at) {
                    return false;
                }
                if let Some(a) = p.account_mut(&id).filter(|a| a.provider == provider) {
                    if passed {
                        a.record(&usage, &request.local_day(), request.at);
                    }
                    a.finished(request.clone());
                } else {
                    return false;
                }
                p.finished(Served { account: name, account_id: id, provider, request });
            }
            Late::Seen { id, at, mut windows, cooldown, model_cooldown, paid, bucket } => {
                let to_ms = |v: i64| if v > 0 && v < 10_000_000_000 { v.saturating_mul(1000) } else { v };
                let at = to_ms(at);
                if p.reset_cutoff.get(&id).is_some_and(|&r| r >= at) || p.identity_at.get(&id).is_some_and(|&r| r >= at) {
                    return false;
                }
                let Some(a) = p.saved.accounts.iter_mut().find(|a| a.id == id) else { return false };
                // A late reply may race reconciliation. Filter it against the
                // same known reset without settling the saved request here.
                let pending = Self::pending_grant(a).filter(|(_, asked)| *asked >= at);
                let (listed, missing) = match pending {
                    Some((credit, _)) if a.awaiting_grant_list || a.credits.iter().any(|c| c.id == credit.id) => (Some(credit), None),
                    Some((credit, at)) => (None, Some(RecentReset { at, scope: a.grant_scope(&credit), credit })),
                    None => (None, None),
                };
                let resets = || p.recent_resets.get(&id).into_iter().flatten().filter(|r| r.at >= at).chain(missing.as_ref());
                let advanced = |name: &str, period: Option<i64>| a.windows.iter().any(|w| w.name == name && w.resets_at.zip(period).is_some_and(|(current, old)| current > old));
                let current = |w: &Window| !advanced(&w.name, w.resets_at) && !resets().any(|r| r.credit.clears(a.provider, w));
                // The refusal and its meter travel together. A reset of
                // another shared limit leaves this one in force.
                let stands = |model: Option<&str>, until: i64| {
                    let mut meters = windows.iter().filter(|w| w.used >= 100.0 && w.resets_at == Some(until) && model.map_or_else(|| w.is_shared(), |m| !w.is_shared() && w.applies_to(m))).peekable();
                    if meters.peek().is_some() {
                        meters.any(current)
                    } else {
                        !resets().any(|r| match model {
                            Some(family) => r.scope.covers_model_hold(a.provider, &a.windows, &r.credit, family, until),
                            None => r.scope.covers_account_hold(a, &r.credit, Some(until)),
                        })
                    }
                };
                let cooldown = cooldown.filter(|&until| stands(None, until));
                let model_cooldown = model_cooldown.filter(|(family, until)| stands(Some(family), *until));
                let bucket =
                    bucket.filter(|(name, r)| !advanced(name, r.reset) && !resets().any(|reset| reset.scope.cleared_windows.contains(name) || (reset.credit.clears.is_empty() && r.models.is_empty())));
                let paid = paid.filter(|(family, model_only, until, meter)| {
                    let newer = if *model_only { a.model_paid.get(family) } else { a.paid.as_ref() };
                    newer.is_none_or(|p| p.at_ms() < at)
                        && !advanced(meter, Some(*until))
                        && !resets().any(|r| if *model_only { r.scope.covers_model_paid(a.provider, &r.credit, family, meter) } else { r.scope.covers_paid(&r.credit, meter) })
                });
                let after_reset = resets().next().is_some();
                let t = now();
                // A pre-claim refusal can also report headroom on another
                // meter. Keep a later refusal of that meter in force.
                windows.retain(|w| {
                    let held = listed.is_some() && a.windows.iter().any(|old| old.name == w.name && old.exhausted(t));
                    current(w) && (!(after_reset || held) || w.exhausted(t))
                });
                if windows.is_empty() && cooldown.is_none() && model_cooldown.is_none() && bucket.is_none() && paid.is_none() {
                    return false;
                }
                let before = listed
                    .filter(|_| at > 0 && a.provider != Provider::Antigravity && paid.is_none() && bucket.is_none())
                    .and_then(|credit| Self::before_refusal(a, &credit, &windows, cooldown, model_cooldown.as_ref()));
                a.merge_windows(windows);
                if let Some(c) = cooldown {
                    a.refuse_all(c);
                }
                if let Some((family, until)) = model_cooldown {
                    a.refuse_model(&family, until);
                }
                if let Some((name, r)) = bucket {
                    a.refuse_bucket(&name, &r.models, r.reset, r.until);
                }
                if let Some((family, model_only, until, meter)) = paid {
                    a.now_paid(&family, model_only, until, &meter);
                }
                if let Some(g) = a.pending_grant.as_mut() {
                    g.before_refusal = before;
                }
            }
        }
        true
    }

    /// Read what the copy this one took over from tells (`Drain::tell`),
    /// on a thread of its own, until it has finished: booked as it comes.
    pub fn follow_predecessor(self: &Arc<Self>) {
        let Some(pipe) = self.drain.told_by_predecessor() else { return };
        let weak = Arc::downgrade(self);
        let mut opening = {
            let mut p = self.pool.lock().unwrap();
            (!p.loaded).then(|| {
                let (ready, wait) = std::sync::mpsc::channel();
                p.before_open = Some(BeforeOpen { records: Vec::new(), ready });
                wait
            })
        };
        let reader = std::thread::Builder::new().name("pool-late".into()).spawn(move || {
            use std::io::{BufRead as _, Read as _};
            let mut reader = std::io::BufReader::new(std::fs::File::from(pipe));
            let mut line = String::new();
            let mut queued_bytes = 0;
            loop {
                line.clear();
                match (&mut reader).take(crate::drain::HANDOVER_BYTES as u64).read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) if line.ends_with('\n') => {}
                    Ok(_) => {
                        tracing::warn!("pool: incomplete or oversized handover line");
                        break;
                    }
                    Err(e) => {
                        tracing::warn!("pool: reading the handover pipe: {e}");
                        break;
                    }
                }
                let Some(s) = weak.upgrade() else { break };
                match serde_json::from_str::<Late>(&line) {
                    Ok(late) => {
                        if let Some(wait) = &opening
                            && !matches!(late, Late::Direct { .. })
                        {
                            let mut p = s.pool.lock().unwrap();
                            if let Some(early) = p.before_open.as_mut() {
                                if line.len() <= crate::drain::HANDOVER_BYTES - queued_bytes {
                                    early.records.push(late);
                                    queued_bytes += line.len();
                                    continue;
                                }
                                // The next record stays on this reader until
                                // the vault opens or the pool drops the sender.
                                drop(p);
                                drop(s);
                                if wait.recv().is_err() {
                                    break;
                                }
                                opening = None;
                                let Some(opened) = weak.upgrade() else { break };
                                opened.book_late(late);
                                continue;
                            }
                            opening = None;
                        }
                        s.book_late(late);
                    }
                    Err(e) => tracing::warn!("pool: what the copy handed over from told: {e}"),
                }
            }
        });
        self.writes.lock().unwrap().predecessor = reader.ok();
    }
}

/// Where `metadata.user_id`'s string is in a JSON request body (its
/// quotes with it), if it has one.
fn user_id_span(body: &[u8]) -> Option<std::ops::Range<usize>> {
    use serde_json::value::RawValue;
    #[derive(serde::Deserialize)]
    struct Top<'a> {
        #[serde(borrow)]
        metadata: Option<&'a RawValue>,
    }
    #[derive(serde::Deserialize)]
    struct Meta<'a> {
        #[serde(borrow)]
        user_id: Option<&'a RawValue>,
    }
    let top: Top = serde_json::from_slice(body).ok()?;
    let meta: Meta = serde_json::from_str(top.metadata?.get()).ok()?;
    let raw = meta.user_id?.get();
    if !raw.starts_with('"') {
        return None;
    }
    // (Both read in place: the string's own bytes in the body.)
    let start = (raw.as_ptr() as usize).checked_sub(body.as_ptr() as usize)?;
    (start + raw.len() <= body.len()).then(|| start..start + raw.len())
}

/// Map a byte boundary in a decoded JSON string back to its original
/// spelling. `text` is the validated decoding of `raw`, including any
/// escaped BMP characters or surrogate pairs.
fn spelling_offset(raw: &[u8], text: &str, offset: usize) -> Option<usize> {
    let mut at = 1;
    for (decoded, c) in text.char_indices() {
        if decoded == offset {
            return Some(at);
        }
        at += match raw.get(at)? {
            b'\\' if raw.get(at + 1) == Some(&b'u') => 6 * c.len_utf16(),
            b'\\' => 2,
            _ => c.len_utf8(),
        };
    }
    (offset == text.len()).then_some(at)
}

/// Replace the actual inner JSON field, preserving the original spelling
/// of everything around it at both levels of JSON encoding.
fn with_account(body: &[u8], span: std::ops::Range<usize>, ours: &str) -> Option<Bytes> {
    #[derive(serde::Deserialize)]
    struct UserId<'a> {
        #[serde(borrow)]
        account_uuid: &'a serde_json::value::RawValue,
    }
    let raw = &body[span.clone()];
    let text: String = serde_json::from_slice(raw).ok()?;
    let id = serde_json::from_str::<UserId<'_>>(&text).ok()?.account_uuid.get();
    let theirs: String = serde_json::from_str(id).ok()?;
    if theirs.is_empty() || theirs == ours {
        return None;
    }
    let start = (id.as_ptr() as usize).checked_sub(text.as_ptr() as usize)?;
    let from = span.start + spelling_offset(raw, &text, start + 1)?;
    let to = span.start + spelling_offset(raw, &text, start + id.len() - 1)?;
    let inner = serde_json::to_string(ours).ok()?;
    let outer = serde_json::to_vec(&inner[1..inner.len() - 1]).ok()?;
    let mut result = Vec::with_capacity(body.len() - (to - from) + outer.len() - 2);
    result.extend_from_slice(&body[..from]);
    result.extend_from_slice(&outer[1..outer.len() - 1]);
    result.extend_from_slice(&body[to..]);
    Some(Bytes::from(result))
}

/// Why a try failed: before it reached the host (`is_connect`), or
/// perhaps after.
#[derive(Debug)]
enum Sent {
    Connect(String),
    Other(String),
}

impl Sent {
    fn is_connect(&self) -> bool {
        matches!(self, Sent::Connect(_))
    }
}

impl std::fmt::Display for Sent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Sent::Connect(e) | Sent::Other(e) => f.write_str(e),
        }
    }
}

impl From<reqwest::Error> for Sent {
    fn from(e: reqwest::Error) -> Sent {
        if e.is_connect() { Sent::Connect(e.to_string()) } else { Sent::Other(e.to_string()) }
    }
}

impl From<crate::relay::SendError> for Sent {
    fn from(e: crate::relay::SendError) -> Sent {
        match e {
            crate::relay::SendError::Connect(m) => Sent::Connect(m),
            crate::relay::SendError::Other(m) => Sent::Other(m),
        }
    }
}

/// Tries a request has that the network fails (its changes, none there).
const NETWORK_TRIES: u32 = 4;
/// How long a request waits for a network to come back.
const NETWORK_PATIENCE: Duration = Duration::from_secs(60);

/// Whether a failure since `seen` was the network's: it changed (a
/// connection on the old one cut), or there's none.
fn network_failed(seen: u64) -> bool {
    olo_net::generation() != seen || !olo_net::online()
}

/// Once there's a network (at once if there is; else waiting for one, up
/// to [`NETWORK_PATIENCE`], off the runtime's threads).
async fn network_back() -> bool {
    if olo_net::online() {
        return true;
    }
    tokio::task::spawn_blocking(|| olo_net::wait_online(Some(std::time::Instant::now() + NETWORK_PATIENCE), &|| false)).await.unwrap_or(false)
}

/// One try at a request on one account: when dropped (the answer done,
/// the client gone, or the try given up) it frees the account, counts
/// what the answer reported and keeps how it ended.
struct Finish {
    id: String,
    name: String,
    open: u64,
    provider: Provider,
    revision: u64,
    /// Its account's identity's generation as it was sent (`Pool::still`).
    identity: u64,
    /// Wall-clock timestamp when this request was dispatched (used to order
    /// late pre-handover observations against resets and paid observations).
    dispatched_at: i64,
    model: String,
    client: String,
    started: std::time::Instant,
    status: u16,
    /// How it ended, when known before the answer (None: passed on).
    outcome: Option<Outcome>,
    /// The answer reached its end; how long it said it is, and how much of
    /// it has passed (a server passing on an answer of a known length reads
    /// no further than that: its end is its last byte).
    ended: bool,
    length: Option<u64>,
    passed: u64,
    /// The answer broke off upstream.
    broken: bool,
    scan: Scan,
    decode: Decode,
    shared: Option<Arc<Shared>>,
}

impl Drop for Finish {
    fn drop(&mut self) {
        let Some(s) = self.shared.take() else { return };
        let passed = self.ended || self.outcome.is_none();
        let outcome = self.outcome.unwrap_or(match self.status {
            _ if self.broken => Outcome::Failed,
            _ if !self.ended => Outcome::Cancelled,
            429 => Outcome::RateLimited,
            400.. => Outcome::Failed,
            _ => Outcome::Completed,
        });
        let decode = std::mem::replace(&mut self.decode, Decode::Plain);
        let (mut usage, decoded_ok) = if matches!(decode, Decode::Plain) {
            (self.scan.finish(), !self.scan.truncated && !self.scan.malformed)
        } else if self.ended
            && !self.broken
            && let Some(tail) = decode.finish()
        {
            self.scan.feed(&tail);
            (self.scan.finish(), !self.scan.truncated && !self.scan.malformed)
        } else {
            (Usage::default(), false)
        };
        let agy_consumed_credits = self.provider == Provider::Antigravity && passed && (200..300).contains(&self.status) && self.scan.consumed_credits;
        let agy_clean_ok = self.provider == Provider::Antigravity
            && passed
            && self.ended
            && !self.broken
            && decoded_ok
            && self.scan.recognized_response
            && (200..300).contains(&self.status)
            && !self.scan.consumed_credits;
        usage.requests = 1;
        let t = now();
        let request = Request {
            at: t,
            model: self.model.clone(),
            client: self.client.clone(),
            outcome,
            status: self.status,
            ms: self.started.elapsed().as_millis() as u64,
            usage: if passed { usage.clone() } else { Usage::default() },
        };
        #[allow(clippy::type_complexity)]
        let mut late_paid: Option<(Vec<Window>, (String, bool, i64, String))> = None;
        let mut need_agy_sync = false;
        {
            let mut p = s.pool.lock().unwrap();
            if let Some(n) = p.in_flight.get_mut(&self.id) {
                *n = n.saturating_sub(1);
            }
            p.open.retain(|o| o.id != self.open);
            let current = p.still(&self.id, self.revision, self.identity);
            if let Some(a) = p.account_mut(&self.id) {
                if passed {
                    a.record(&usage, &request.local_day(), t);
                }
                if current && agy_consumed_credits {
                    let family = request_family(self.provider, &self.model);
                    let (chosen_idx, scoped_only, multi) = pick_narrowest_agy_window(a, &family, false, None, t);
                    need_agy_sync = multi || chosen_idx.is_none();
                    let effective_scoped = scoped_only || (chosen_idx.is_none() && !family.is_empty());
                    let mut marked = Vec::new();
                    let (meter, until) = if let Some(idx) = chosen_idx {
                        let w = &mut a.windows[idx];
                        let until = w.resets_at.filter(|&r| r > t).unwrap_or(t + upstream::PAID_UNKNOWN);
                        if w.used < 100.0 {
                            w.used = 100.0;
                            if w.resets_at.is_none() {
                                w.resets_at = Some(until);
                            }
                            marked.push(w.clone());
                        }
                        (w.name.clone(), until)
                    } else {
                        // Before first sync (or when multiple buckets match
                        // ambiguously), record a model-scoped synthetic window
                        // and trigger sync instead of marking the whole account paid.
                        let until = t + upstream::PAID_UNKNOWN;
                        let synth_name = if !family.is_empty() { format!("model:{family}") } else { "quota".to_owned() };
                        let synth = Window {
                            name: synth_name.clone(),
                            label: if !family.is_empty() { family.clone() } else { "Quota".to_owned() },
                            used: 100.0,
                            resets_at: Some(until),
                            models: if !family.is_empty() { vec![family.clone()] } else { Vec::new() },
                        };
                        marked.push(synth.clone());
                        a.merge_windows(vec![synth]);
                        (synth_name, until)
                    };
                    if a.paid_until(&family, t).is_none() {
                        tracing::info!("pool: {} answered a {family} request using Antigravity AI credits ({meter}): left for another account or a banked reset from here on", a.name);
                    }
                    a.now_paid(&family, effective_scoped, until, &meter);
                    late_paid = Some((marked, (family, effective_scoped, until, meter)));
                } else if current && agy_clean_ok {
                    let family = request_family(self.provider, &self.model);
                    let dispatched = self.dispatched_at;
                    if let Some(paid) = &a.paid
                        && dispatched > paid.at_ms()
                        && (paid.meter == "quota" || a.windows.iter().any(|w| w.name == paid.meter && w.applies_to(&family)))
                    {
                        a.paid = None;
                    }
                    if a.model_paid.get(&family).is_some_and(|pf| dispatched > pf.at_ms()) {
                        a.model_paid.remove(&family);
                    }
                }
                a.finished(request.clone());
            }
            p.finished(Served { account: self.name.clone(), account_id: self.id.clone(), provider: self.provider, request: request.clone() });
            if let Some((windows, paid)) = late_paid {
                s.tell_late(&mut p, || Late::Seen { id: self.id.clone(), at: self.dispatched_at, windows, cooldown: None, model_cooldown: None, paid: Some(paid), bucket: None });
            }
            s.tell_late(&mut p, || Late::Turn { id: self.id.clone(), name: self.name.clone(), provider: self.provider, usage, passed, request, dispatched_at: Some(self.dispatched_at) });
        }
        if need_agy_sync && !s.drain.retired() {
            s.sync_soon(Some(self.id.clone()));
        }
        // (What it used, bookkeeping: saved with the next, or soon.)
        s.noted();
    }
}

fn respond(mut r: crate::relay::Answer, finish: Finish, method: &Method) -> Response {
    let status = r.status();
    // (Each name in its case, the status line's reason: hyper's notes.)
    let ext = r.take_extensions();
    let mut out = HeaderMap::new();
    let transfer_coded = r.headers().contains_key("transfer-encoding");
    for (k, v) in r.headers().iter().filter(|(k, _)| returned(k.as_str()) && !(transfer_coded && k.as_str() == "content-length")) {
        out.append(k.clone(), v.clone());
    }
    if let Ok(v) = HeaderValue::from_str(&finish.name) {
        out.insert(HeaderName::from_static("x-olo-pool-account"), v);
    }
    // What the client is told of its usage: nothing used, for as long as
    // the pool has more to draw from than the account that answered
    // (`told`). The pool's own reading of this answer is done: `serve`.
    if finish.shared.as_ref().is_some_and(|s| s.more_to_draw(finish.provider, &request_family(finish.provider, &finish.model), Some(&finish.id))) {
        crate::told::headers(finish.provider, &mut out);
    }
    let finish = Arc::new(Mutex::new(finish));
    {
        let mut f = finish.lock().unwrap();
        f.scan.sse = r.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|c| c.starts_with("text/event-stream"));
        f.length = out.get("content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse().ok());
        f.ended = f.length == Some(0) || method == Method::HEAD || matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED);
    }
    // (Passed on as it came, compressed as the client asked; the pool reads
    // a decoded copy as it goes by.)
    finish.lock().unwrap().decode = Decode::of(r.headers().get("content-encoding").and_then(|v| v.to_str().ok()).unwrap_or(""));
    let end = finish.clone();
    let stream = r
        .into_stream()
        .map(move |chunk| {
            let mut f = finish.lock().unwrap();
            match &chunk {
                Ok(b) => {
                    let Finish { scan, decode, .. } = &mut *f;
                    scan.feed(&decode.push(b));
                    f.passed += b.len() as u64;
                    if f.length.is_some_and(|n| f.passed >= n) {
                        f.ended = true;
                    }
                }
                Err(_) => f.broken = true,
            }
            chunk
        })
        // Reached only when the answer has all been read.
        .chain(futures_util::stream::poll_fn(move |_| {
            end.lock().unwrap().ended = true;
            std::task::Poll::Ready(None)
        }));
    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = status;
    *resp.headers_mut() = out;
    *resp.extensions_mut() = ext;
    resp
}

/// An answer's body decoded as it streams by, for the pool's own reading
/// (its `content-encoding`: what the client asked for; one the pool can't
/// read is passed on all the same, its usage unread).
enum Decode {
    Plain,
    Gzip(flate2::write::GzDecoder<Vec<u8>>),
    Deflate(flate2::Decompress, bool),
    Br(Box<brotli_decompressor::DecompressorWriter<Vec<u8>>>),
    Zstd(Box<zstd::stream::write::Decoder<'static, Vec<u8>>>),
    Unread,
}

/// A whole body as it reads once its `content-encoding` is undone (none:
/// as it is), capping decoded output at `max_bytes` so a small compressed
/// payload cannot allocate unbounded memory during error inspection.
pub(crate) fn decoded_bounded(coding: &str, body: &[u8], max_bytes: usize) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut out = Vec::new();
    let reader: Box<dyn std::io::Read + '_> = match coding.trim().to_ascii_lowercase().as_str() {
        "" | "identity" => {
            return (body.len() <= max_bytes).then(|| body.to_vec());
        }
        "gzip" | "x-gzip" => Box::new(flate2::read::GzDecoder::new(body)),
        "deflate" => Box::new(flate2::read::ZlibDecoder::new(body)),
        "br" => Box::new(brotli_decompressor::Decompressor::new(body, 4096)),
        "zstd" => Box::new(zstd::stream::read::Decoder::new(body).ok()?),
        _ => return None,
    };
    reader.take((max_bytes + 1) as u64).read_to_end(&mut out).ok()?;
    (out.len() <= max_bytes).then_some(out)
}

impl Decode {
    fn of(coding: &str) -> Decode {
        match coding.trim().to_ascii_lowercase().as_str() {
            "" | "identity" => Decode::Plain,
            "gzip" | "x-gzip" => Decode::Gzip(flate2::write::GzDecoder::new(Vec::new())),
            "deflate" => Decode::Deflate(flate2::Decompress::new(true), false),
            "br" => Decode::Br(Box::new(brotli_decompressor::DecompressorWriter::new(Vec::new(), 4096))),
            "zstd" => zstd::stream::write::Decoder::new(Vec::new()).map(|d| Decode::Zstd(Box::new(d))).unwrap_or(Decode::Unread),
            _ => Decode::Unread,
        }
    }

    fn finish(self) -> Option<Vec<u8>> {
        match self {
            Decode::Plain | Decode::Deflate(_, true) => Some(Vec::new()),
            Decode::Unread | Decode::Deflate(_, false) => None,
            Decode::Gzip(d) => d.finish().ok(),
            Decode::Br(d) => d.into_inner().ok(),
            Decode::Zstd(d) => d.finish().ok(),
        }
    }

    /// What `chunk` decodes to, as far as it goes so far (nothing more,
    /// once it doesn't decode: that answer's usage goes unread).
    fn push<'a>(&mut self, chunk: &'a [u8]) -> std::borrow::Cow<'a, [u8]> {
        use std::io::Write;
        fn out<W: Write>(w: &mut W, chunk: &[u8], inner: impl FnOnce(&mut W) -> &mut Vec<u8>) -> Option<Vec<u8>> {
            w.write_all(chunk).ok()?;
            w.flush().ok()?;
            Some(std::mem::take(inner(w)))
        }
        let decoded = match self {
            Decode::Plain => return std::borrow::Cow::Borrowed(chunk),
            Decode::Unread => return std::borrow::Cow::Borrowed(&[]),
            Decode::Gzip(d) => out(d, chunk, |d| d.get_mut()),
            Decode::Deflate(d, ended) => inflate(d, ended, chunk),
            Decode::Br(d) => out(d.as_mut(), chunk, |d| d.get_mut()),
            Decode::Zstd(d) => out(d.as_mut(), chunk, |d| d.get_mut()),
        };
        match decoded {
            Some(d) => std::borrow::Cow::Owned(d),
            None => {
                *self = Decode::Unread;
                std::borrow::Cow::Borrowed(&[])
            }
        }
    }
}

/// A zlib writer's flush accepts an incomplete input. Remember whether the
/// inflater actually reached the end, including the checksum.
fn inflate(d: &mut flate2::Decompress, ended: &mut bool, mut input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    if *ended {
        return input.is_empty().then_some(out);
    }
    let mut buf = [0; 8192];
    loop {
        let (before_in, before_out) = (d.total_in(), d.total_out());
        let status = d.decompress(input, &mut buf, flate2::FlushDecompress::None).ok()?;
        let consumed = (d.total_in() - before_in) as usize;
        let produced = (d.total_out() - before_out) as usize;
        input = &input[consumed..];
        out.extend_from_slice(&buf[..produced]);
        if status == flate2::Status::StreamEnd {
            *ended = true;
            return input.is_empty().then_some(out);
        }
        if input.is_empty() && produced < buf.len() {
            return Some(out);
        }
        if consumed == 0 && produced == 0 {
            return None;
        }
    }
}

/// Reads the usage counts out of an answer as it passes, keeping nothing
/// else: server-sent events a line at a time, JSON whole (up to 8 MB).
struct Scan {
    sse: bool,
    pending: Vec<u8>,
    usage: Usage,
    /// Antigravity `GenerateContentResponse.consumedCredits` was non-empty
    /// (paid AI credits spent after subscription allowance ran out).
    consumed_credits: bool,
    /// True only when at least one recognized generation JSON object/event
    /// parsed cleanly (so empty/malformed 200 bodies never clear paid marks).
    recognized_response: bool,
    /// True if a relevant SSE `data:` JSON line or non-SSE body failed to parse.
    malformed: bool,
    /// True if the body exceeded scan limits so billing fields may have been missed.
    truncated: bool,
}

impl Scan {
    fn new() -> Scan {
        Scan { sse: false, pending: Vec::new(), usage: Usage::default(), consumed_credits: false, recognized_response: false, malformed: false, truncated: false }
    }

    fn feed(&mut self, chunk: &[u8]) {
        if !self.sse {
            if self.pending.len() + chunk.len() <= 8 << 20 {
                self.pending.extend_from_slice(chunk);
            } else {
                self.truncated = true;
            }
            return;
        }
        self.pending.extend_from_slice(chunk);
        while let Some(i) = self.pending.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=i).collect();
            self.line(&line);
        }
        // A runaway line (a huge delta) needn't be kept: usage lines are short.
        if self.pending.len() > 1 << 20 {
            self.pending.clear();
            self.truncated = true;
        }
    }

    fn is_recognized_object(v: &Value) -> bool {
        let Some(obj) = v.as_object() else { return false };
        obj.contains_key("candidates")
            || obj.contains_key("response")
            || obj.contains_key("usageMetadata")
            || obj.contains_key("usage")
            || obj.contains_key("consumedCredits")
            || obj.contains_key("id")
            || obj.contains_key("content")
            || obj.contains_key("type")
    }

    fn line(&mut self, line: &[u8]) {
        let Some(data) = line.strip_prefix(b"data:") else { return };
        let trimmed = data.trim_ascii();
        if trimmed.is_empty() || trimmed == b"[DONE]" {
            return;
        }
        let has_billing = trimmed.windows(5).any(|w| w == b"usage") || trimmed.windows(15).any(|w| w == b"consumedCredits");
        let check_shape = !self.recognized_response && (trimmed.windows(10).any(|w| w == b"candidates") || trimmed.windows(8).any(|w| w == b"response"));
        if !has_billing && !check_shape {
            return;
        }
        match serde_json::from_slice::<Value>(trimmed) {
            Ok(v) => {
                if Self::is_recognized_object(&v) {
                    self.recognized_response = true;
                }
                self.event(&v);
            }
            Err(_) => {
                self.malformed = true;
            }
        }
    }

    fn event(&mut self, v: &Value) {
        let u = match v["type"].as_str() {
            Some("message_start") => &v["message"]["usage"],
            Some("message_delta") => &v["usage"],
            Some("response.completed" | "response.done" | "response.incomplete" | "response.failed") => &v["response"]["usage"],
            _ => &v["usage"],
        };
        let n = |k: &str| u[k].as_u64();
        let input = [n("input_tokens"), n("cache_creation_input_tokens"), n("cache_read_input_tokens")].into_iter().flatten().sum::<u64>();
        if input > 0 {
            self.usage.input_tokens = self.usage.input_tokens.max(input);
        }
        if let Some(out) = n("output_tokens") {
            self.usage.output_tokens = self.usage.output_tokens.max(out);
        }
        // Antigravity (`GenerateContentResponse`): `response.usageMetadata` or top-level `usageMetadata`.
        let um = if v["response"]["usageMetadata"].is_object() { &v["response"]["usageMetadata"] } else { &v["usageMetadata"] };
        if um.is_object() {
            if let Some(prompt) = um["promptTokenCount"].as_u64() {
                self.usage.input_tokens = self.usage.input_tokens.max(prompt);
            }
            let cand = um["candidatesTokenCount"].as_u64().unwrap_or(0);
            let thoughts = um["thoughtsTokenCount"].as_u64().unwrap_or(0);
            let out = cand + thoughts;
            if out > 0 {
                self.usage.output_tokens = self.usage.output_tokens.max(out);
            }
        }
        if v["consumedCredits"].as_array().is_some_and(|a| !a.is_empty()) || v["response"]["consumedCredits"].as_array().is_some_and(|a| !a.is_empty()) {
            self.consumed_credits = true;
        }
    }

    fn finish(&mut self) -> Usage {
        if !self.sse && !self.pending.is_empty() {
            match serde_json::from_slice::<Value>(&self.pending) {
                Ok(v) => {
                    if Self::is_recognized_object(&v) {
                        self.recognized_response = true;
                    }
                    self.event(&v);
                }
                Err(_) => {
                    self.malformed = true;
                }
            }
        } else if self.sse && !self.pending.is_empty() {
            let rest = std::mem::take(&mut self.pending);
            self.line(&rest);
        }
        self.pending.clear();
        self.usage.clone()
    }
}

/// Refresh tokens can rotate twice within the same expiry second.
/// Under the file lock the saved rotation is newer unless this copy
/// has a rotation of its own still to save.
fn newer(theirs: &Credential, ours: &Credential) -> bool {
    (theirs.refresh.is_some() && theirs.refresh != ours.refresh)
        || (theirs.access != ours.access && theirs.expires_at.unwrap_or(0) > ours.expires_at.unwrap_or(0))
}

/// What a store found kept at its first save (`found`) taken into `saved`,
/// which was opened as empty: each account and sign-in it hasn't, each
/// claim's record, and the person's spending preference, the stricter.
fn taken_found(saved: &mut Saved, found: Saved) {
    for a in found.accounts {
        if !saved.accounts.iter().any(|b| b.id == a.id) {
            if let Some(c) = found.credentials.get(&a.id) {
                saved.credentials.entry(a.id.clone()).or_insert_with(|| c.clone());
            }
            saved.accounts.push(a);
        }
    }
    for c in found.pending_remote_claims {
        if !saved.pending_remote_claims.iter().any(|b| b.op_id == c.op_id) {
            saved.pending_remote_claims.push(c);
        }
    }
    for r in found.remote_claims {
        if !saved.remote_claims.iter().any(|b| b.op_id == r.op_id) {
            saved.remote_claims.push(r);
        }
    }
    saved.never_credits |= found.never_credits;
}

/// Whether `a` and `b` are the same sign-in: the same refresh token, or,
/// with none, the same access token.
fn same_sign_in(a: &Credential, b: &Credential) -> bool {
    match (&a.refresh, &b.refresh) {
        (Some(x), Some(y)) if !x.trim().is_empty() && !y.trim().is_empty() => x == y,
        _ => !a.access.trim().is_empty() && a.access == b.access,
    }
}

/// Whether the file's sign-in for an account (`theirs`, of a sign-in made
/// as `theirs_login`, `Account::login`) is taken over this copy's (`ours`,
/// of `ours_login`): one made since (another copy signed it in anew), or
/// the same sign-in renewed since; never one of a sign-in made before
/// this copy's, however long it lasts (Astra's second review, 2026-11-28,
/// #11: a flag held for the copy's life kept the successor's renewal out
/// as well, and the spent refresh token was used again).
fn adopts(theirs_login: i64, theirs: &Credential, ours_login: i64, ours: &Credential, renewed_here: bool) -> bool {
    match theirs_login.cmp(&ours_login) {
        // A new workspace can share both tokens with the previous one.
        std::cmp::Ordering::Greater => theirs.access != ours.access || theirs.account_id != ours.account_id,
        std::cmp::Ordering::Equal => !renewed_here && newer(theirs, ours),
        std::cmp::Ordering::Less => false,
    }
}

fn same_known(before: Option<&str>, after: Option<&str>) -> Option<bool> {
    match (before, after) {
        (Some(old), Some(new)) if !old.trim().is_empty() && !new.trim().is_empty() => Some(old == new),
        _ => None,
    }
}

/// A newer sign-in on disk may belong to another workspace under
/// the same email. Earlier responses still belong to that old workspace.
fn adopt_login(p: &mut Pool, id: &str, row: Option<&Account>, incoming: &Credential) {
    let Some(row) = row else { return };
    let Some(a) = p.account(id) else { return };
    if row.login <= a.login {
        return;
    }
    let workspace = match row.provider {
        Provider::Claude => same_known(a.org.as_deref(), row.org.as_deref()),
        Provider::Codex => same_known(p.saved.credentials.get(id).and_then(|c| c.account_id.as_deref()), incoming.account_id.as_deref()),
        Provider::Antigravity => None,
    };
    if workspace == Some(false) || !hosted::same_account(a.provider, a.email.as_deref(), row.provider, row.email.as_deref()) {
        new_identity(p, id);
    }
    // Clear the previous identity first. The incoming account may
    // already have its own meters and an unanswered reset claim.
    if let Some(a) = p.account_mut(id) {
        *a = row.clone();
    }
}

/// Whether account `id` still has the sign-in `started` with (its tokens:
/// an id found for it meanwhile, Antigravity's project, is no other
/// sign-in), kept where it was (`kept_on`: on that keeper; None: here):
/// what a renewal, a refusal or a keeper's loan begun with it may change.
/// One signed in again meanwhile (Sign In Again: another sign-in, kept
/// here now), or removed, is left as it is.
pub(crate) fn still_holds(p: &Pool, id: &str, started: &Credential, kept_on: Option<&str>) -> bool {
    p.saved.credentials.get(id).is_some_and(|c| c.access == started.access && c.refresh == started.refresh) && p.account(id).is_some_and(|a| a.kept_on.as_deref() == kept_on)
}

/// What a sign-in says of its account, set on it as it's signed in again
/// (`Shared::reauth_as`).
fn set_said(a: &mut Account, said: SignedInAs) {
    // (Its email is what the new sign-in says, none where it says none:
    // kept, the old one matched this row to that account's next sign-in,
    // which then replaced this one; Astra's review, 2026-11-28. Its name
    // is the person's, and stays.)
    a.email = said.email;
    if said.plan.is_some() {
        a.plan = said.plan;
    }
    if said.org.is_some() {
        a.org = said.org;
    }
    a.separate = said.separate;
}

/// Account `id` signed in again with `credential`, under the pool's lock
/// (`p`), `update` setting what the sign-in says of it: its name, and the
/// keeper it was kept on before (None: here); None if it's gone.
/// The answer for a request of `provider`'s whose only accounts have a
/// sign-in just taken in, being saved (`Pool::unsaved`): not "no accounts",
/// nor "out of quota", but in a moment.
fn saving(p: &Pool, provider: Provider) -> Option<Response> {
    let usable = |a: &Account| a.provider == provider && a.enabled && a.signed_out.is_none();
    if p.saved.accounts.iter().any(|a| usable(a) && p.usable(a)) || !p.saved.accounts.iter().any(|a| usable(a) && p.unsaved.contains_key(&a.id)) {
        return None;
    }
    let msg = format!("A {} sign-in was just added to Token Manager and is being saved; try again in a moment.", provider.client());
    Some(unavailable(provider, StatusCode::SERVICE_UNAVAILABLE, &msg, Some(now() + 2)))
}

/// What signing an account in again changed (`reauth_locked`).
pub(crate) struct Reauthed {
    /// Its name.
    pub(crate) name: String,
    /// The host that kept it before (it's this pool's to keep now).
    pub(crate) prev_keeper: Option<String>,
    /// It's another account's now (`new_identity`).
    pub(crate) another: bool,
}

/// The sign-ins taken in a save wrote (`pending`: each account's, by its
/// number, `Pool::unsaved`) let out, those alone: one taken in since for
/// the same account wasn't written, and waits. Those a renewal or a quota
/// read waited for.
fn in_the_vault(p: &mut Pool, pending: &[(String, u64)]) -> Vec<String> {
    let mut deferred = Vec::new();
    for (id, n) in pending {
        if p.unsaved.get(id) == Some(n) {
            p.unsaved.remove(id);
            if p.deferred.remove(id) {
                deferred.push(id.clone());
            }
        }
    }
    deferred
}

/// A sign-in taken in for account `id` (`take_sign_in`): not in the vault
/// until its first save (`Pool::unsaved`), under a number of its own, and
/// a sign-in made now (`Account::login`; `reauth_locked` moves an
/// existing account's on).
fn taken_in(p: &mut Pool, id: &str) {
    p.sign_ins += 1;
    let n = p.sign_ins;
    p.unsaved.insert(id.to_owned(), n);
}

/// Account `id`'s row is another account's now (signed in as another
/// here, or carried so from the desktop): what routing knew of the old one
/// goes, its meters, its model's and capacity's waits, its usage credits'
/// marks and its reset credits, read again for this one (Astra's review,
/// 2026-11-28, #12: a row signed in as another account kept them, and was
/// held up, or claimed for, by the old one's); so does a reset claim of the
/// old one's not yet settled, which this one's credits would settle wrongly
/// (#11 of the second: its grant missing from B's list was taken for used),
/// and what this pool asked a keeper to claim for it. Whatever was begun
/// with the old one (a request, a quota read, a claim) writes nothing of
/// it: checked under this lock against its identity's generation as it's
/// written, and what the copy handed over from saw of it before, by when.
fn new_identity(p: &mut Pool, id: &str) {
    p.returns.remove(id);
    p.renewed_here.remove(id);
    if let Some(a) = p.account_mut(id) {
        a.windows.clear();
        a.cooldown_until = None;
        a.cooldown_at = None;
        a.model_cooldowns.clear();
        a.model_cooldown_at.clear();
        a.bucket_refusals.clear();
        a.capacity_until = None;
        a.capacity_cooldowns.clear();
        a.paid = None;
        a.model_paid.clear();
        a.credits.clear();
        a.synced = None;
        a.end_claim();
        a.redeem_tried = None;
    }
    p.saved.pending_remote_claims.retain(|c| c.account.as_deref() != Some(id));
    // (Its resets' history, the old one's: a borrower's report of B's
    // limits is never held against A's reset, nor A's cleared scope said of
    // B; Astra's second review, #26.)
    p.recent_resets.remove(id);
    p.reset_cutoff.remove(id);
    p.keeper_reset_id.retain(|(_, aid), _| aid != id);
    settle_unclear_claims(p, id);
    *p.identities.entry(id.to_owned()).or_default() += 1;
    p.identity_at.insert(id.to_owned(), now_ms());
}

/// Why a borrower's claim on an account is refused for good when the
/// account was signed in as another as it was made.
const SIGNED_IN_ANEW: &str = "The account was signed in as another before its reset was confirmed.";

/// What a borrower asked this keeper to claim on account `id` and is
/// unclear still, settled for good as refused: the account is another's
/// now, or gone, and whatever became of the old one's claim is nothing
/// of the pool's (Neon's second review, 2026-11-28, #2: left unclear, the
/// borrower was told "unclear" for a week and claimed nothing meanwhile).
fn settle_unclear_claims(p: &mut Pool, id: &str) {
    let why = Claimed::Refused("The account was signed in as another, or removed, before its reset was confirmed.".into());
    let _ = Shared::resolve_pending_ops_for_account_locked(p, id, Err(&why));
}

/// An email identifies an account only within the same provider and
/// workspace. Missing identity on a different sign-in is not proof.
fn replaces_claim(p: &Pool, row: &Account, credential: &Credential, email: Option<&str>, org: Option<&str>) -> bool {
    if row.redeeming.is_none() {
        return false;
    }
    let prior = p.saved.credentials.get(&row.id);
    let same = hosted::same_account(row.provider, row.email.as_deref(), row.provider, email);
    let unchanged = prior.is_some_and(|c| same_sign_in(c, credential));
    if !same && !(unchanged && email.is_none()) {
        return true;
    }
    match row.provider {
        Provider::Claude => {
            let known = row.claim_org().or(row.org.as_deref());
            match (known, org.filter(|s| !s.trim().is_empty())) {
                (Some(before), Some(after)) => before != after,
                (Some(_), None) => !unchanged && row.claim_org().is_none(),
                (None, _) => !unchanged,
            }
        }
        Provider::Codex => {
            let before = prior.and_then(|c| c.account_id.as_deref()).filter(|s| !s.trim().is_empty());
            match before {
                // An older record without a workspace ID can still
                // identify a renewal of the very same sign-in.
                None => !unchanged,
                Some(id) => credential.account_id.as_deref() != Some(id),
            }
        }
        Provider::Antigravity => true,
    }
}

fn reauth_locked(p: &mut Pool, id: &str, credential: Credential, discard: bool, update: impl FnOnce(&mut Account)) -> Option<Reauthed> {
    let prior = p.saved.credentials.get(id);
    let identical = prior == Some(&credential);
    let changed_sign_in = prior.is_some_and(|c| !same_sign_in(c, &credential));
    let same_id = same_known(prior.and_then(|c| c.account_id.as_deref()), credential.account_id.as_deref());
    let a = p.account_mut(id)?;
    let was = a.email.clone();
    a.signed_out = None;
    // Signing in again does not refill the account. Keep its retry
    // deadline until a reset covers it or new_identity clears it.
    // Invalidate any stale org UUID so `/api/oauth/profile` heals the new
    // sign-in's real organization; its plan as the new sign-in says, the
    // old one's kept only for the same account (Neon's review, 2026-11-28,
    // #6).
    let was_org = a.org.take();
    let was_plan = a.plan.take();
    update(a);
    // A sign-in can change workspaces during renewal, before a claim
    // was written. A pending claim has its own identity check above.
    let same_workspace = match a.provider {
        Provider::Claude => same_known(was_org.as_deref(), a.org.as_deref()),
        Provider::Codex => same_id,
        Provider::Antigravity => Some(true),
    };
    // An upgrade can deliver the exact same sign-in twice without
    // an email. The second import still has the first one's limits.
    let repeated = identical && was.is_none() && a.email.is_none() && was_org == a.org;
    let same = !discard && (a.redeeming.is_some() || repeated || (same_workspace != Some(false) && hosted::same_account(a.provider, was.as_deref(), a.provider, a.email.as_deref())));
    // Keep the account's quotas. Its old credits cannot be spent with
    // fresh credentials until a report ties them to this sign-in.
    if same && a.redeeming.is_none() && changed_sign_in && same_workspace.is_none() {
        a.credits.clear();
    }
    if same && a.plan.is_none() {
        a.plan = was_plan;
    }
    if !same {
        new_identity(p, id);
    }
    let a = p.account_mut(id)?;
    // An exact reimport can correct the organization while the retiring
    // copy renews this sign-in. Keep its login so that renewal still applies.
    let same_owner = was == a.email || hosted::same_account(a.provider, was.as_deref(), a.provider, a.email.as_deref());
    if !identical || !same_owner || discard || a.kept_on.is_some() {
        a.login = crate::model::next_login(a.login);
    }
    // (Signed in anew here: this pool's own from now on, whichever pool
    // kept the one before. Nothing waits on that pool: a build from before
    // held this account's reset claims until the old keeper had taken the
    // new sign-in, which no pool does any more, and they were refused for
    // good, "Waiting for build to accept the updated sign-in".)
    let prev = a.kept_on.take();
    a.reauth_pending_host = None;
    let name = a.name.clone();
    p.returns.remove(id);
    p.saved.credentials.insert(id.to_owned(), credential);
    Some(Reauthed { name, prev_keeper: prev, another: !same })
}

/// What became of the local sign-in while the provider was renewing it.
#[derive(Debug, PartialEq)]
pub(crate) enum Since {
    /// Its sign-in as it was: what's renewed or lent is kept.
    Held,
    /// A later sign-in or renewal took its place.
    Newer(Credential),
    /// Removed, or its sign-in carried to another keeper (or back here)
    /// as it was: nothing for it written here, the old token never
    /// handed back (Astra's and Neon's reviews, 2026-11-28: a keeper's
    /// carry was taken for a newer sign-in, and the token just refused
    /// given back as fresh).
    Moved,
}

fn since(p: &Pool, id: &str, started: &Credential, login: i64) -> Since {
    let Some(row) = p.account(id).filter(|a| a.kept_on.is_none()) else { return Since::Moved };
    // A new workspace can use the same token pair. The login tells it
    // apart from a correction to the same sign-in or a discovered project.
    if row.login == login && still_holds(p, id, started, None) {
        return Since::Held;
    }
    match p.saved.credentials.get(id) {
        Some(c) if row.login != login || c.access != started.access => Since::Newer(c.clone()),
        _ => Since::Moved,
    }
}

/// `c`, an account's sign-in renewed or lent, with what was found for it
/// meanwhile that it hasn't (Antigravity's project, found by a request
/// while it was renewed: Astra's review, 2026-11-28).
pub(crate) fn with_found(p: &Pool, id: &str, mut c: Credential) -> Credential {
    if c.account_id.as_deref().is_none_or(|a| a.trim().is_empty()) {
        c.account_id = p.saved.credentials.get(id).and_then(|kept| kept.account_id.clone()).or(c.account_id);
    }
    c
}

/// One save of the pool as it is now (the saver's): how it went.
fn save_once(s: &Shared) -> Result<(), String> {
    // Handed over: the new copy owns the file (a sign-in renewed
    // here is written in on its own: `fresh`).
    if s.drain.retired() {
        return Err("This copy of Token Manager has handed over.".into());
    }
    let written = s.write(true);
    match &written {
        Ok(()) => {
            let cleared = s.pool.lock().unwrap().save_error.take().is_some();
            if cleared {
                s.say_changed();
            }
        }
        // (Not open yet: nothing to save.)
        Err(_) if s.drain.retired() || !s.pool.lock().unwrap().loaded => {}
        Err(e) => {
            tracing::warn!("pool: {e}");
            s.pool.lock().unwrap().save_error = Some(e.clone());
            s.say_changed();
        }
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn status_reports_the_last_day_of_visible_activity() {
        use crate::activity::{KEEP_MINUTES, Minute};

        let account = Account::new("a".into(), "A".into(), Provider::Codex);
        let s = Shared::new(Saved { accounts: vec![account], ..Saved::default() }, None, Upstreams::fake("http://127.0.0.1:0"), || {});
        let turn = previous_turn();
        let minute = turn["request"]["at"].as_i64().unwrap().div_euclid(60);
        s.book_late(serde_json::from_value(turn).unwrap());
        s.note_direct(Provider::Claude, Direct::Empty);
        {
            // A quiet pool can still have expired minutes between saves.
            let mut p = s.pool.lock().unwrap();
            let m = p.activity.minutes[0].clone();
            p.activity.minutes.push_front(Minute { minute: minute - KEEP_MINUTES, ..m.clone() });
            for client in ["Antigravity", "AGY"] {
                p.activity.minutes.push_back(Minute { client: client.into(), ..m.clone() });
            }
            p.activity.minutes.push_back(Minute { minute: minute + KEEP_MINUTES, ..m });
        }

        let mut headers = HeaderMap::new();
        headers.insert("host", "localhost:1234".parse().unwrap());
        let response = status(State(Ctx { shared: s.clone(), port: 1234 }), headers).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 65_536).await.unwrap();
        let desktop: Value = serde_json::from_slice(&body).unwrap();
        for report in [desktop, s.hosted_status()] {
            assert_eq!(report["activity"], json!([{"minute":minute, "client":"codex", "requests":1, "failed":0, "input_tokens":11, "output_tokens":4}]));
            assert_eq!(report["direct"][0]["reason"], "empty");
        }
        assert_eq!(s.activity(|a| a.minutes.len()), 5, "reading status must leave the stored history alone");
    }

    #[test]
    fn activity_omits_an_unknown_keeper_until_it_can_name_one() {
        let mut a = Account::new("sam".into(), "Work".into(), Provider::Claude);
        a.kept_on = Some("build".into());
        let s = Shared::new(Saved { accounts: vec![a], ..Saved::default() }, None, Upstreams::fake("http://127.0.0.1:0"), || {});
        let Route::Direct(reason) = s.route(Provider::Claude) else { panic!("expected a direct request") };
        // The sign-in moved back before the proxy recorded the request.
        s.pool.lock().unwrap().account_mut("sam").unwrap().kept_on = None;
        s.note_direct(Provider::Claude, reason);
        assert_eq!(s.hosted_status()["direct"], json!([]));
        s.pool.lock().unwrap().account_mut("sam").unwrap().kept_on = Some("work".into());
        s.note_direct(Provider::Claude, reason);
        assert_eq!(s.hosted_status()["direct"][0]["keepers"], json!(["work"]));
    }

    /// A sign-in just taken in isn't the pool's to use until the vault has
    /// it: never chosen for a request, nor handed to a host with its
    /// refresh token, until a save holds it (Astra's review, 2026-11-28,
    /// #10); then it is.
    /// A sign-in the pool made for itself (in the browser) is the
    /// account's whose email it has, in whatever case the provider wrote
    /// it: an account kept on another computer signed in again here is
    /// that one row, this pool's own again, never a second account with
    /// the same email beside it.
    #[test]
    fn a_sign_in_of_the_pools_own_is_its_accounts_whatever_the_emails_case() {
        let mut kept = Account::new("a".into(), "Work".into(), Provider::Claude);
        kept.email = Some("Ben@Example.com".into());
        kept.kept_on = Some("build".into());
        let s = Shared::new(Saved { accounts: vec![kept], ..Saved::default() }, None, Upstreams::fake("http://127.0.0.1:9"), || {});
        let cred = Credential { access: "a".into(), refresh: Some("r".into()), expires_at: Some(now() + 3600), account_id: None };
        let said = SignedInAs { email: Some("ben@example.com".into()), plan: Some("max".into()), org: None, separate: true };
        let taken = s.take_sign_in(None, Account::new("n".into(), "ben@example.com".into(), Provider::Claude), cred, said, |_| true).unwrap();
        assert_eq!(taken, Some(("a".into(), "Work".into(), true)));
        let p = s.pool.lock().unwrap();
        assert_eq!(p.saved.accounts.len(), 1, "a second account for one email");
        let a = p.account("a").unwrap();
        assert!(a.kept_on.is_none() && a.signed_out.is_none() && a.separate, "still another computer's: {a:?}");
        assert_eq!(p.saved.credentials.get("a").and_then(|c| c.refresh.as_deref()), Some("r"));
    }

    #[test]
    fn a_sign_in_is_used_once_the_vault_has_it() {
        let s = Shared::new(Saved::default(), None, Upstreams::fake("http://127.0.0.1:9"), || {});
        // (The saver held off till the test saves itself: it writes a moment
        // after a sign-in, and a pause of the test's longer than that let it
        // out before the first look; Astra's second review, #48.)
        let saver_held = s.store.lock().unwrap();
        let new = Account::new("n1".into(), "New".into(), Provider::Claude);
        let cred = Credential { access: "a".into(), refresh: Some("r".into()), expires_at: Some(now() + 3600), account_id: None };
        let said = SignedInAs { email: Some("new@example.com".into()), plan: None, org: None, separate: false };
        let (id, ..) = s.take_sign_in(None, new, cred, said, |_| true).unwrap().unwrap();
        let chosen = |s: &Shared| s.pool.lock().unwrap().pick(Provider::Claude, "opus", None, &HashMap::new(), &[]).map(|a| a.id.clone());
        assert_eq!(chosen(&s), None, "chosen before the vault had it");
        // Nor told to the clients as served, nor its allowance as more to
        // draw (Astra's second review, #27: the proxy took the client's
        // requests in, and had no account for them).
        assert!(!s.serves(Provider::Claude), "served before the vault had it");
        // Nor given to another pool meanwhile (its refresh token, before
        // the vault had it).
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        assert!(rt.block_on(s.give(std::slice::from_ref(&id), "build")).is_err(), "given to another pool before the vault had it");
        drop(saver_held);
        s.write(true).unwrap();
        assert_eq!(chosen(&s), Some(id.clone()), "not chosen once saved");
        assert!(s.serves(Provider::Claude));
        assert!(s.pool.lock().unwrap().unsaved.is_empty());
        // Beside one serving, another just taken in isn't told as more to
        // draw from: nothing could draw on it yet.
        let other = Account::new("n2".into(), "Other".into(), Provider::Claude);
        let cred = Credential { access: "b".into(), refresh: Some("r2".into()), expires_at: Some(now() + 3600), account_id: None };
        let said = SignedInAs { email: Some("other@example.com".into()), plan: None, org: None, separate: false };
        s.take_sign_in(None, other, cred, said, |_| true).unwrap().unwrap();
        assert!(!s.more_to_draw(Provider::Claude, "opus", Some(&id)), "told as more to draw before the vault had it");
        s.write(true).unwrap();
        assert!(s.more_to_draw(Provider::Claude, "opus", Some(&id)));
    }

    /// A save lets out the sign-ins it wrote and those alone: one taken in
    /// for the same account while it was written waits for the next
    /// (Astra's second review, #2; Neon's, #7: the first's save let the
    /// second out, used and renewed before the vault had it). One a renewal
    /// waited for is read once it's out.
    #[test]
    fn a_save_lets_out_only_the_sign_in_it_wrote() {
        let mut p = Pool::default();
        taken_in(&mut p, "a");
        let pending: Vec<(String, u64)> = p.unsaved.iter().map(|(id, n)| (id.clone(), *n)).collect();
        // (Taken in again as the first was being written.)
        taken_in(&mut p, "a");
        p.deferred.insert("a".into());
        assert!(in_the_vault(&mut p, &pending).is_empty());
        assert!(p.unsaved.contains_key("a"), "the second sign-in let out by the first's save");
        let pending: Vec<(String, u64)> = p.unsaved.iter().map(|(id, n)| (id.clone(), *n)).collect();
        assert_eq!(in_the_vault(&mut p, &pending), ["a"], "a renewal that waited for it not made");
        assert!(p.unsaved.is_empty() && p.deferred.is_empty());
    }

    /// Signed in here since this copy began, an account's sign-in is never
    /// taken over by the one the copy handed over from renews into the
    /// file, however long that lasts: that's the sign-in before (Astra's
    /// second review, #3: B's email went into the vault with A's sign-in).
    /// Another's is; and so is a renewal of this very sign-in by the other
    /// copy, after (#11 of the third: a flag held for the copy's life kept
    /// it out, and the spent refresh token was used again).
    #[test]
    fn a_sign_in_taken_here_is_never_taken_over_from_the_file() {
        let mut saved = Saved::default();
        for id in ["a", "b"] {
            saved.accounts.push(Account::new(id.into(), id.into(), Provider::Claude));
            saved.credentials.insert(id.into(), Credential { access: format!("{id}-1"), refresh: Some("r".into()), expires_at: Some(now() + 600), account_id: None });
        }
        let s = Shared::new(saved, None, Upstreams::fake("http://127.0.0.1:9"), || {});
        // (The file as the copy before has it: of the sign-ins before.)
        let mut disk = s.snapshot().saved;
        let b_cred = Credential { access: "a-new".into(), refresh: Some("r-new".into()), expires_at: Some(now() + 300), account_id: None };
        let said = SignedInAs { email: Some("sam@example.com".into()), plan: None, org: None, separate: false };
        s.take_sign_in(Some("a"), Account::new("x".into(), "x".into(), Provider::Claude), b_cred, said, |_| true).unwrap().unwrap();
        for id in ["a", "b"] {
            disk.credentials.insert(id.into(), Credential { access: format!("{id}-renewed"), refresh: Some("r2".into()), expires_at: Some(now() + 7200), account_id: None });
        }
        let mut snapshot = s.snapshot().saved;
        s.adopt_newer(&disk, &mut snapshot);
        assert_eq!(snapshot.credentials["a"].access, "a-new", "the old account's renewal taken over a sign-in taken here");
        assert_eq!(s.pool.lock().unwrap().saved.credentials["a"].access, "a-new");
        assert_eq!(snapshot.credentials["b"].access, "b-renewed", "another account's renewal there not taken");
        // The other copy renewed this very sign-in since (its number, its
        // tokens newer): taken.
        let mut disk = s.snapshot().saved;
        disk.credentials.insert("a".into(), Credential { access: "a-new-renewed".into(), refresh: Some("r-new-2".into()), expires_at: Some(now() + 7200), account_id: None });
        let mut snapshot = s.snapshot().saved;
        s.adopt_newer(&disk, &mut snapshot);
        assert_eq!(snapshot.credentials["a"].access, "a-new-renewed", "the other copy's renewal of this sign-in kept out");
    }

    /// Signed in as another account, a row's unsettled reset claim of the
    /// old one's goes (its grant missing from the new one's credits was
    /// taken for used: Astra's second review, #11); its next reads aren't
    /// put off by the old one's (#30);
    /// what's under way with the old one is no longer its (#10), and what
    /// the copy handed over from saw of it before is old; its plan is the
    /// new sign-in's, none where that says none (Neon's review, #6).
    #[test]
    fn signed_in_as_another_nothing_of_the_old_ones_is_settled_on_it() {
        let mut saved = Saved::default();
        let mut a = Account::new("a".into(), "Work".into(), Provider::Claude);
        a.email = Some("pat@example.com".into());
        a.plan = Some("max".into());
        a.redeeming = Some(("g1".into(), "req-1".into()));
        a.redeem_tried = Some(now());
        saved.accounts.push(a);
        let s = Shared::new(saved, None, Upstreams::fake("http://127.0.0.1:9"), || {});
        {
            let mut p = s.pool.lock().unwrap();
            p.record_reset("a", now_ms(), Some(&Default::default()), ClearedScope { reset_id: "r-a".into(), ..Default::default() });
        }
        s.due.lock().unwrap().insert("a".into(), (now() + 3600, 600));
        s.credits_due.lock().unwrap().insert("a".into(), now() + 3600);
        s.credits_fetched.lock().unwrap().insert("a".into(), now());
        s.profile_tried.lock().unwrap().insert("a".into(), now());
        let (revision, identity) = {
            let p = s.pool.lock().unwrap();
            (p.reset_revision("a"), p.identity("a"))
        };
        let before = now_ms() - 5;
        let cred = Credential { access: "t2".into(), refresh: None, expires_at: None, account_id: None };
        let sign_in = |email: &str, answer| {
            let said = SignedInAs { email: Some(email.into()), plan: None, org: None, separate: true };
            let row = Account::new("new".into(), "Work".into(), Provider::Claude);
            s.take_sign_in_confirmed(Some("a"), row, cred.clone(), said, answer, |_| true)
        };
        // This older vault has only a grant and request ID. A reply to
        // the question for Sam cannot approve signing in as someone else.
        let Err(ChangeError::Confirm(answer)) = sign_in("sam@example.com", None) else { panic!("no confirmation for the pending request") };
        assert!(sign_in("other@example.com", Some(&answer)).is_err());
        assert!(s.snapshot().account("a").unwrap().redeeming.is_some());
        sign_in("sam@example.com", Some(&answer)).unwrap().unwrap();
        {
            let p = s.pool.lock().unwrap();
            let a = p.account("a").unwrap();
            assert_eq!((&a.redeeming, a.redeem_tried, &a.plan), (&None, None, &None), "the old account's claim, or plan, kept");
            // (The old one's resets' history gone: Astra's second review, #26.)
            assert!(!p.recent_resets.contains_key("a"), "the old account's resets kept on the new one");
            assert!(!p.still("a", revision, identity), "an answer of the old account's would be written on the new one");
        }
        assert!(s.due.lock().unwrap().get("a").is_none() && s.credits_due.lock().unwrap().get("a").is_none() && s.credits_fetched.lock().unwrap().get("a").is_none());
        assert!(s.profile_tried.lock().unwrap().get("a").is_none());
        let window = crate::model::Window { name: "five_hour".into(), label: String::new(), used: 100.0, resets_at: Some(now() + 3600), models: vec![] };
        s.book_late(Late::Seen { id: "a".into(), at: before, windows: vec![window], cooldown: Some(now() + 600), model_cooldown: None, paid: None, bucket: None });
        let p = s.snapshot();
        let a = p.account("a").unwrap();
        assert!(a.windows.is_empty() && a.cooldown_until.is_none(), "what the copy before saw of the old account booked on the new one");
        // Signed in again as itself, its plan stays where the sign-in says none.
        drop(p);
        s.pool.lock().unwrap().account_mut("a").unwrap().plan = Some("pro".into());
        let cred = Credential { access: "t3".into(), refresh: None, expires_at: None, account_id: None };
        s.reauth_as("a", cred, SignedInAs { email: Some("sam@example.com".into()), plan: None, org: None, separate: false }).unwrap();
        assert_eq!(s.pool.lock().unwrap().account("a").unwrap().plan.as_deref(), Some("pro"));
    }

    /// Signed in as another account (or one whose sign-in can't say whose
    /// it is), a row starts clean: no meter, wait, usage-credit mark or
    /// reset credit of the old one's, and a quota read begun with the old
    /// sign-in writes nothing (checked against its identity's generation).
    /// Signed in again as itself, what it
    /// knew stays (Astra's review, 2026-11-28, #12).
    #[test]
    fn signed_in_as_another_account_a_row_starts_clean() {
        let mut saved = Saved::default();
        let mut a = Account::new("a".into(), "Work".into(), Provider::Claude);
        a.email = Some("pat@example.com".into());
        a.windows = vec![crate::model::Window { name: "five_hour".into(), label: "5-hour".into(), used: 100.0, resets_at: Some(now() + 3600), models: vec![] }];
        a.model_cooldowns.insert("opus".into(), now() + 600);
        a.capacity_until = Some(now() + 60);
        a.now_paid("opus", false, now() + 3600, "five_hour");
        a.credits = vec![crate::model::ResetCredit { id: "g1".into(), remaining: 1, usable: true, ..Default::default() }];
        a.synced = Some(now());
        saved.accounts.push(a);
        let s = Shared::new(saved, None, Upstreams::fake("http://127.0.0.1:9"), || {});
        let cred = |t: &str| Credential { access: t.into(), refresh: None, expires_at: None, account_id: None };
        let said = |email: Option<&str>| SignedInAs { email: email.map(Into::into), plan: None, org: None, separate: false };
        // As itself: kept.
        let before = s.pool.lock().unwrap().identity("a");
        s.reauth_as("a", cred("t2"), said(Some("pat@example.com"))).unwrap();
        {
            let p = s.pool.lock().unwrap();
            let a = p.account("a").unwrap();
            assert!(!a.windows.is_empty() && !a.credits.is_empty() && a.paid.is_some(), "its own state lost signed in again as itself");
            assert_eq!(p.identity("a"), before);
        }
        // As another: clean, and what was under way from before is old.
        s.reauth_as("a", cred("t3"), said(Some("sam@example.com"))).unwrap();
        {
            let p = s.pool.lock().unwrap();
            let a = p.account("a").unwrap();
            assert!(
                a.windows.is_empty() && a.model_cooldowns.is_empty() && a.capacity_until.is_none() && a.paid.is_none() && a.model_paid.is_empty() && a.credits.is_empty() && a.synced.is_none(),
                "{a:?}"
            );
            assert!(p.identity("a") > before, "a quota read begun before would write the old one's");
        }
        // One whose sign-in says no email can't be told from another.
        let rev = s.pool.lock().unwrap().identity("a");
        s.pool.lock().unwrap().account_mut("a").unwrap().credits = vec![crate::model::ResetCredit { id: "g2".into(), remaining: 1, usable: true, ..Default::default() }];
        s.reauth_as("a", cred("t4"), said(None)).unwrap();
        let p = s.pool.lock().unwrap();
        assert!(p.account("a").unwrap().credits.is_empty() && p.identity("a") > rev);
    }

    /// A refusal the copy handed over from tells (`book_late`), and one
    /// kept by its own name (`Account::refuse_all`, `refuse_bucket`), is
    /// bounded at 31 days: a year's time holds no account for good, now
    /// that no reading shortens a refusal (Opus's third review, #3).
    #[test]
    fn a_refusal_the_copy_before_tells_is_bounded() {
        let mut saved = Saved::default();
        saved.accounts.push(Account::new("a".into(), "A".into(), Provider::Antigravity));
        let s = Shared::new(saved, None, Upstreams::fake("http://127.0.0.1:9"), || {});
        let year = now() + 365 * 86400;
        s.pool.lock().unwrap().account_mut("a").unwrap().refuse_all(year);
        s.book_late(Late::Seen { id: "a".into(), at: now(), windows: vec![], cooldown: Some(year), model_cooldown: Some(("gemini-3-flash".into(), year)), paid: None, bucket: None });
        s.pool.lock().unwrap().account_mut("a").unwrap().refuse_bucket("gemini-weekly", &["gemini".into()], Some(year), year);
        let p = s.snapshot();
        let a = p.account("a").unwrap();
        let most = now() + 31 * 86400 + 5;
        assert!(a.cooldown_until.is_some_and(|c| c <= most), "{:?}", a.cooldown_until);
        assert!(!a.model_cooldowns.is_empty() && a.model_cooldowns.values().all(|&c| c <= most), "{:?}", a.model_cooldowns);
        assert!(a.bucket_refusals.get("gemini-weekly").is_some_and(|r| r.until <= most), "{:?}", a.bucket_refusals);
    }

    /// Signing an Antigravity account in again as itself keeps its
    /// refusals: they're of its quota at Google, not of a sign-in. Another
    /// account signed in in its place clears them (Opus's third review,
    /// #4; Astra's, #6).
    #[test]
    fn signed_in_again_as_itself_an_account_keeps_its_refusals() {
        let t = now();
        let mut saved = Saved::default();
        let mut a = Account::new("a".into(), "A".into(), Provider::Antigravity);
        a.email = Some("pat@example.com".into());
        a.cooldown_until = Some(t + 86400);
        a.refuse_model("gemini-4-neon", t + 2 * 86400);
        a.refuse_bucket("gemini-weekly", &["gemini".into()], Some(t + 3 * 86400), t + 3 * 86400);
        saved.accounts.push(a);
        saved.credentials.insert("a".into(), Credential { access: "t1".into(), refresh: None, expires_at: None, account_id: None });
        let s = Shared::new(saved, None, Upstreams::fake("http://127.0.0.1:9"), || {});
        let cred = |t: &str| Credential { access: t.into(), refresh: None, expires_at: None, account_id: None };
        let said = |email: &str| SignedInAs { email: Some(email.into()), plan: None, org: None, separate: false };
        let refusals = |s: &Shared| {
            let p = s.snapshot();
            let a = p.account("a").unwrap();
            (a.cooldown_until, a.model_cooldowns.get("gemini-4-neon").copied(), a.bucket_refusals.get("gemini-weekly").map(|r| r.until))
        };
        s.reauth_as("a", cred("t2"), said("pat@example.com")).unwrap();
        assert_eq!(refusals(&s), (Some(t + 86400), Some(t + 2 * 86400), Some(t + 3 * 86400)), "signed in again as itself, its refusals cleared");
        s.reauth_as("a", cred("t3"), said("sam@example.com")).unwrap();
        assert_eq!(refusals(&s), (None, None, None), "another account's row kept the old one's refusals");
    }

    #[test]
    fn a_failed_transfer_keeps_both_refusals_of_the_same_account() {
        let scratch = crate::test_dir::new("pool-transfer-");
        let blocked = scratch.path().join("vault");
        std::fs::write(&blocked, b"a file where its folder goes").unwrap();
        for provider in Provider::SERVED {
            let mut saved = Saved::default();
            let mut row = Account::new("work".into(), "Work".into(), provider);
            row.email = Some("sam@example.invalid".into());
            row.login = 1;
            let until = now() + 7200;
            row.refuse_all(until);
            let stamp = row.cooldown_at;
            let credential = |token: &str| Credential { access: token.into(), refresh: Some("fake".into()), expires_at: None, account_id: None };
            saved.accounts.push(row);
            saved.credentials.insert("work".into(), credential("first"));

            // A request already dispatched by the old copy is refused
            // after the row changes, before the transfer's save returns.
            let waiting = Arc::new(Mutex::new(None::<std::sync::Weak<Shared>>));
            let pending = waiting.clone();
            let began = now_ms();
            let store = Store::with_key(blocked.join("pool.vault"), [7; 32]);
            let shared = Shared::new(saved, Some(store), Upstreams::fake("http://127.0.0.1:0"), move || {
                let request = pending.lock().unwrap().take();
                if let Some(s) = request.and_then(|w| w.upgrade()) {
                    s.book_late(Late::Seen { id: "work".into(), at: began, windows: vec![], cooldown: None, model_cooldown: Some(("model".into(), until + 1800)), paid: None, bucket: None });
                }
            });
            *waiting.lock().unwrap() = Some(Arc::downgrade(&shared));
            let transfer =
                Synced { name: "Work".into(), provider, email: Some("SAM@example.invalid".into()), plan: None, org: None, login: 2, for_id: Some("work".into()), credential: credential("second") };
            assert!(shared.take(vec![transfer], "desk").is_err());
            let after = shared.snapshot();
            assert!(after.save_error.is_some());
            let a = after.account("work").unwrap();
            assert_eq!(schedule::blocked_until(a, "model", now()), Some(until + 1800), "lost the in-flight refusal");
            assert_eq!(schedule::blocked_until(a, "other", now()), Some(until), "lost the original account limit");
            assert_eq!(a.cooldown_at, stamp);
        }
    }

    #[test]
    fn reset_scope_handover_routes_by_the_meter_that_used_credits() {
        let t = now();
        let week = t + 4 * 86400;
        let mut headers = HeaderMap::new();
        headers.insert("anthropic-ratelimit-unified-status", "rejected".parse().unwrap());
        headers.insert("anthropic-ratelimit-unified-overage-status", "allowed".parse().unwrap());
        headers.insert("anthropic-ratelimit-unified-representative-claim", "seven_day_opus".parse().unwrap());
        headers.insert("anthropic-ratelimit-unified-reset", week.to_string().parse().unwrap());
        let provider = Provider::Claude;
        let route = |usage: Value, clears: &[&str]| {
            let mut a = Account::new("a".into(), "Work".into(), provider);
            a.windows = upstream::parse_usage(provider, &usage).0;
            let grants = json!({"cedar_ember":{"eligible":true,"grants":[{"id":"grant","usable_now":true,"resets_left":1,"clears":clears}]}});
            let grant = upstream::parse_credits(provider, &grants).remove(0);
            let reset = now_ms();
            let scope = a.grant_scope(&grant);
            Shared::apply_grant(&mut a, &grant, reset, false);
            let mut pool = Pool { loaded: true, ..Pool::default() };
            pool.saved.accounts.push(a);
            pool.record_reset("a", reset, Some(&grant), scope);

            // A response dispatched before the handover arrives after the grant.
            let (mut windows, _) = upstream::header_windows(&headers, provider, "opus", 200, t);
            let paid = upstream::paid_by_credits(&headers, provider, "opus", 200, t, &mut windows).unwrap();
            Shared::apply_late(
                &mut pool,
                Late::Seen { id: "a".into(), at: reset - 1000, windows, cooldown: None, model_cooldown: None, paid: Some(("opus".into(), paid.model_only, paid.until, paid.meter)), bucket: None },
            );
            let a = pool.account("a").unwrap();
            (schedule::eligible(a, provider, "opus", t, true), schedule::paid_for(a, provider, "opus", t, true))
        };
        // One grant names a meter missing from the new copy's report.
        // Another restores only the same model's shorter allowance.
        let week_back = route(json!({"seven_day":{"utilization":100,"resets_at":week}}), &["seven_day", "seven_day_opus"]);
        let short_back = route(json!({"five_hour_opus":{"utilization":100,"resets_at":t+3600}}), &["five_hour_opus"]);
        assert_eq!([week_back, short_back], [(true, false), (false, true)]);
    }

    #[test]
    fn reset_scope_checks_the_paid_meter_before_and_after_a_local_grant() {
        let (t, provider) = (now(), Provider::Claude);
        let (short, week) = (t + 3600, t + 4 * 86400);
        let check = |family: &str, meter: &str, until: i64, usage: Value, clears: &[&str]| {
            let mut headers = HeaderMap::new();
            headers.insert("anthropic-ratelimit-unified-status", "rejected".parse().unwrap());
            headers.insert("anthropic-ratelimit-unified-overage-status", "allowed".parse().unwrap());
            headers.insert("anthropic-ratelimit-unified-representative-claim", meter.parse().unwrap());
            headers.insert("anthropic-ratelimit-unified-reset", until.to_string().parse().unwrap());
            let paid = upstream::paid_by_credits(&headers, provider, family, 200, t, &mut Vec::new()).unwrap();
            let mut a = Account::new("a".into(), "Work".into(), provider);
            a.now_paid(family, paid.model_only, paid.until, &paid.meter);
            // An omitted meter leaves its paid mark in effect.
            a.windows = upstream::parse_usage(provider, &usage).0;
            let grants = json!({"cedar_ember":{"eligible":true,"grants":[{"id":"grant","usable_now":true,"resets_left":1,"clears":clears}]}});
            a.credits = upstream::parse_credits(provider, &grants);
            let grant = a.manual_credit(t).unwrap().clone();
            let routes = |a: &Account| (schedule::eligible(a, provider, family, t, true), schedule::paid_for(a, provider, family, t, true));
            assert_eq!(routes(&a), (false, true));
            let claimable = a.claim_for(family, t).is_some();
            let promised = crate::told::more(std::slice::from_ref(&a), provider, family, Some("a"), t, |_| true);

            // Confirmation of an earlier request must not erase a paid
            // response received after that request went out.
            let charged = a.model_paid[family].at_ms();
            let mut recovered = a.clone();
            Shared::apply_grant(&mut recovered, &grant, charged - 1, true);
            assert_eq!(recovered.paid_until(family, t), Some(until));
            Shared::apply_grant(&mut a, &grant, charged + 1, false);
            (claimable, promised, routes(&a))
        };
        let restored = (true, true, (true, false));
        let still_paid = (false, false, (false, true));
        let week_missing = check("opus", "seven_day_opus", week, json!({"seven_day":{"utilization":100,"resets_at":week}}), &["seven_day", "seven_day_opus"]);
        let short_missing = check("opus", "five_hour_opus", short, json!({"five_hour":{"utilization":100,"resets_at":short}}), &["five_hour", "five_hour_opus"]);
        let week_only = check("opus", "five_hour_opus", short, json!({"seven_day_opus":{"utilization":100,"resets_at":week}}), &["seven_day_opus"]);
        let short_only = check("opus", "seven_day_opus", week, json!({"five_hour_opus":{"utilization":100,"resets_at":short}}), &["five_hour_opus"]);
        let fable = check("fable", "seven_day_overage_included", week, json!({"seven_day":{"utilization":100,"resets_at":week}}), &["seven_day", "seven_day_overage_included"]);
        assert_eq!([week_missing, short_missing, week_only, short_only, fable], [restored, restored, still_paid, still_paid, restored]);
    }

    #[test]
    fn reset_scope_keeps_a_weekly_model_refusal_after_a_short_reset() {
        let (provider, t) = (Provider::Claude, now());
        let (short, week) = (t + 3 * 3600, t + 4 * 86400);
        let mut headers = HeaderMap::new();
        headers.insert("anthropic-ratelimit-unified-status", "rejected".parse().unwrap());
        headers.insert("anthropic-ratelimit-unified-representative-claim", "seven_day_opus".parse().unwrap());
        headers.insert("anthropic-ratelimit-unified-reset", week.to_string().parse().unwrap());
        let (windows, rejection) = upstream::header_windows(&headers, provider, "opus", 429, t);
        let mut pool = Pool { loaded: true, ..Pool::default() };
        pool.saved.accounts.push(Account::new("a".into(), "Work".into(), provider));
        let seen = json!({"late":"seen","id":"a","at":now_ms(),"windows":windows,"model_cooldown":["opus",rejection.unwrap().until]});
        assert!(Shared::apply_late(&mut pool, serde_json::from_value(seen).unwrap()));

        // The new report shows a sliver of weekly allowance. Its reset
        // time still matches the refusal, unlike the five-hour meter's.
        let report = json!({"five_hour_opus":{"utilization":100,"resets_at":short},"seven_day_opus":{"utilization":99.5,"resets_at":week}});
        let mut account: Account = serde_json::from_slice(&serde_json::to_vec(pool.account("a").unwrap()).unwrap()).unwrap();
        account.merge_windows(upstream::parse_usage(provider, &report).0);
        assert_eq!(schedule::blocked_until(&account, "opus", t), Some(week));
        for both in [false, true] {
            let mut a = account.clone();
            let mut clears = vec!["five_hour_opus"];
            if both {
                clears.push("seven_day_opus");
            }
            let grants = json!({"cedar_ember":{"eligible":true,"grants":[{"id":"grant","usable_now":true,"resets_left":1,"clears":clears}]}});
            a.credits = upstream::parse_credits(provider, &grants);
            let grant = a.manual_credit(t).unwrap().clone();
            let offered = a.claim_for("opus", t).is_some();
            let promised = crate::told::more(std::slice::from_ref(&a), provider, "opus", Some("a"), t, |_| true);
            let sent = a.model_cooldown_at["opus"] + 1;
            Shared::apply_grant(&mut a, &grant, sent, false);
            assert_eq!((offered, promised, schedule::blocked_until(&a, "opus", t)), (both, both, (!both).then_some(week)));
        }
    }

    #[test]
    fn reset_scope_keeps_a_sparse_handover_refusal_with_another_deadline() {
        let t = now();
        let week = t + 5 * 86400;
        let other = t + 4 * 86400;
        for (until, full, expected) in [(week, false, None), (other, true, None), (other, false, Some(other))] {
            let mut a = Account::new("a".into(), "Work".into(), Provider::Claude);
            a.windows.push(Window { name: "seven_day".into(), label: "Weekly".into(), used: 0.0, resets_at: Some(week), models: vec![] });
            let mut grant = crate::model::ResetCredit { clears: vec!["seven_day".into()], ..Default::default() };
            if full {
                grant.clears.push("five_hour".into());
            }
            let scope = a.grant_scope(&grant);
            let s = Shared::new(Saved { accounts: vec![a], ..Saved::default() }, None, Upstreams::fake("http://127.0.0.1:0"), || {});
            let reset = now_ms();
            s.pool.lock().unwrap().record_reset("a", reset, Some(&grant), scope);

            // The previous copy's 429 names no meter. A weekly grant
            // alone can explain it only if the deadlines match.
            let mut headers = HeaderMap::new();
            headers.insert("anthropic-ratelimit-unified-status", "rejected".parse().unwrap());
            headers.insert("anthropic-ratelimit-unified-reset", until.to_string().parse().unwrap());
            let (windows, rejection) = upstream::header_windows(&headers, Provider::Claude, "opus", 429, t);
            s.book_late(Late::Seen { id: "a".into(), at: reset - 1000, windows, cooldown: Some(rejection.unwrap().until), model_cooldown: None, paid: None, bucket: None });
            assert_eq!(schedule::blocked_until(s.snapshot().account("a").unwrap(), "opus", t), expected, "deadline {until}, full reset {full}");
        }
    }

    #[tokio::test]
    async fn reset_scope_keeps_a_late_refusal_after_a_recovered_grant() {
        let asked = now_ms() - 5000;
        let until = now() + 3600;
        let mut account = Account::new("a".into(), "Work".into(), Provider::Claude);
        account.login = asked - 5000;
        account.org = Some("work".into());
        let credit = crate::model::ResetCredit { id: "session".into(), remaining: 1, usable: true, clears: vec!["five_hour".into()], ..Default::default() };
        account.start_claim(&credit, "original");
        account.pending_grant.as_mut().unwrap().asked_ms = asked;
        // The reply was lost. The new report shows headroom and no grant.
        account.windows.push(Window { name: "five_hour".into(), label: String::new(), used: 12.0, resets_at: Some(until), models: vec![] });
        let saved = serde_json::to_vec(&Saved { accounts: vec![account], ..Saved::default() }).unwrap();
        let seen = |at, meter: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("anthropic-ratelimit-unified-status", "rejected".parse().unwrap());
            headers.insert("anthropic-ratelimit-unified-representative-claim", meter.parse().unwrap());
            headers.insert("anthropic-ratelimit-unified-reset", until.to_string().parse().unwrap());
            let (windows, refusal) = upstream::header_windows(&headers, Provider::Claude, "opus", 429, now());
            Late::Seen { id: "a".into(), at, windows, cooldown: Some(refusal.unwrap().until), model_cooldown: None, paid: None, bucket: None }
        };
        // The request's dispatch time determines whether its refusal stands.
        // Its reply may reach the new copy on either side of reconciliation.
        for (at, expected) in [(asked - 1000, None), (asked + 1000, Some(until))] {
            for early in [false, true] {
                let s = Shared::new(serde_json::from_slice(&saved).unwrap(), None, Upstreams::fake("http://127.0.0.1:0"), || {});
                if early {
                    s.book_late(seen(at, "five_hour"));
                    assert!(s.snapshot().account("a").unwrap().redeeming.is_some());
                }
                s.redeem("a").await.unwrap();
                if !early {
                    s.book_late(seen(at, "five_hour"));
                }
                let p = s.snapshot();
                let a = p.account("a").unwrap();
                assert!(a.redeeming.is_none());
                assert_eq!(schedule::blocked_until(a, "opus", now()), expected, "requested at {at}, grant at {asked}, arrived early {early}");
                if expected.is_none() {
                    assert!(a.windows.iter().any(|w| w.name == "five_hour" && w.used == 12.0));
                }
            }
        }
        // An earlier list arrives after the request was saved. Its
        // missing row says nothing about this still-pending reset.
        let mut pending: Saved = serde_json::from_slice(&saved).unwrap();
        let a = &mut pending.accounts[0];
        a.credits.push(credit.clone());
        let old = json!({"cedar_ember":{"eligible":true,"grants":[]}});
        Shared::update_credits(a, None, upstream::CreditReport::read(Provider::Claude, &old));
        let mut pool = Pool { saved: pending, loaded: true, ..Pool::default() };
        Shared::apply_late(&mut pool, seen(asked - 1000, "five_hour"));
        assert_eq!(schedule::blocked_until(pool.account("a").unwrap(), "opus", now()), Some(until));

        // The provider can pause the same grant or omit its list on
        // this client. Neither answer establishes a reset, even on disk.
        for report in
            [json!({"eligible":true,"grants":[{"id":"session","resets_left":1,"paused":true}]}), json!({"eligible":false,"ineligible_reason":"surface","grants":[]}), json!({"eligible":true})]
        {
            let mut pending: Saved = serde_json::from_slice(&saved).unwrap();
            let a = &mut pending.accounts[0];
            a.credits.push(credit.clone());
            let request = a.redeeming.clone();
            Shared::update_credits(a, request.as_ref(), upstream::CreditReport::read(Provider::Claude, &json!({"cedar_ember":report})));
            let restored = serde_json::from_slice(&serde_json::to_vec(&pending).unwrap()).unwrap();
            let s = Shared::new(restored, None, Upstreams::fake("http://127.0.0.1:0"), || {});
            s.book_late(seen(asked - 1000, "five_hour"));
            assert!(matches!(s.redeem_credit("a", None, Why::Asked).await, Err(Claimed::Unclear(_))));
            {
                let mut p = s.pool.lock().unwrap();
                let a = p.account_mut("a").unwrap();
                assert!(a.redeeming.is_some() && a.credits.is_empty());
                assert_eq!(schedule::blocked_until(a, "opus", now()), Some(until));
                // A complete report can settle this grant even when
                // another grant is paused.
                let fresh = json!({"cedar_ember":{"eligible":true,"grants":[{"id":"other","resets_left":1,"paused":true}]}});
                Shared::update_credits(a, request.as_ref(), upstream::CreditReport::read(Provider::Claude, &fresh));
            }
            s.redeem("a").await.unwrap();
            assert_eq!(schedule::blocked_until(s.snapshot().account("a").unwrap(), "opus", now()), None);
        }
        // Keep the refusal if the grant is still listed, the organization
        // is different or unknown, or the grant covers another limit.
        for (listed, org, meter) in [(true, Some("work"), "five_hour"), (false, Some("other"), "five_hour"), (false, None, "five_hour"), (false, Some("work"), "seven_day")] {
            let mut pending: Saved = serde_json::from_slice(&saved).unwrap();
            let a = &mut pending.accounts[0];
            a.org = org.map(str::to_owned);
            if listed {
                a.credits.push(credit.clone());
            }
            let s = Shared::new(pending, None, Upstreams::fake("http://127.0.0.1:0"), || {});
            s.book_late(seen(asked - 1000, meter));
            assert_eq!(schedule::blocked_until(s.snapshot().account("a").unwrap(), "opus", now()), Some(until));
        }
    }

    /// A still-listed grant can be retried after the first answer was lost.
    /// The provider's reply tells us whether the retry actually reset it.
    #[test]
    fn an_already_used_grant_preserves_a_later_refusal_in_either_order() {
        let t = now();
        let until = t + 900;
        let asked = now_ms() - 60_000;
        let sent = asked + 30_000;
        for (provider, prior, fresh) in
            [(Provider::Claude, json!({"result":"already_used"}), json!({"result":"reset"})), (Provider::Codex, json!({"code":"already_redeemed"}), json!({"code":"reset"}))]
        {
            let mut headers = HeaderMap::new();
            if provider == Provider::Claude {
                headers.insert("anthropic-ratelimit-unified-status", "rejected".parse().unwrap());
                headers.insert("anthropic-ratelimit-unified-representative-claim", "five_hour".parse().unwrap());
                headers.insert("anthropic-ratelimit-unified-reset", until.to_string().parse().unwrap());
            } else {
                headers.insert("x-codex-primary-used-percent", "100".parse().unwrap());
                headers.insert("x-codex-primary-reset-at", until.to_string().parse().unwrap());
                headers.insert("retry-after", "900".parse().unwrap());
            }
            let seen = |at| {
                let (windows, refused) = upstream::header_windows(&headers, provider, "model", 429, t);
                Late::Seen { id: "a".into(), at, windows, cooldown: Some(refused.unwrap().until), model_cooldown: None, paid: None, bucket: None }
            };
            let mut a = Account::new("a".into(), "A".into(), provider);
            a.org = (provider == Provider::Claude).then(|| "test".to_owned());
            let credit = crate::model::ResetCredit {
                id: "grant".into(),
                remaining: 1,
                usable: true,
                clears: if provider == Provider::Claude { vec!["five_hour".into()] } else { Vec::new() },
                ..Default::default()
            };
            a.credits.push(credit.clone());
            a.start_claim(&credit, "same-request");
            a.pending_grant.as_mut().unwrap().asked_ms = asked;
            let saved = serde_json::to_vec(&Saved { accounts: vec![a], ..Default::default() }).unwrap();

            // ID-only vaults must survive even an inconclusive retry
            // followed by another restart without acquiring a new date.
            for date in [None, Some(0), Some(i64::MAX)] {
                let mut pool = Pool { saved: serde_json::from_slice(&saved).unwrap(), loaded: true, ..Pool::default() };
                let a = pool.account_mut("a").unwrap();
                if let Some(ms) = date {
                    a.pending_grant.as_mut().unwrap().asked_ms = ms;
                } else {
                    a.pending_grant = None;
                }
                assert!(Shared::begin_grant(a, &credit, "same-request").is_none());
                pool.saved = serde_json::from_slice(&serde_json::to_vec(&pool.saved).unwrap()).unwrap();
                assert_eq!(pool.account("a").unwrap().pending_grant.as_ref().map(|g| g.asked_ms), date);
                let previous = Shared::begin_grant(pool.account_mut("a").unwrap(), &credit, "same-request");
                Shared::apply_late(&mut pool, seen(asked + 1_000));
                let reply = upstream::claimed(provider, &prior).unwrap();
                Shared::confirm_grant(&mut pool, "a", &credit, now_ms(), previous, &reply);
                assert_eq!(schedule::blocked_until(pool.account("a").unwrap(), "model", t), Some(until));
            }

            // A five-hour rejection can carry a reading of the weekly
            // meter as well. The older one cannot shorten the weekly wait.
            let later = until + 3_600;
            let mut pool = Pool { saved: serde_json::from_slice(&saved).unwrap(), loaded: true, ..Pool::default() };
            let previous = Shared::begin_grant(pool.account_mut("a").unwrap(), &credit, "same-request");
            for (at, used) in [(asked + 1, 100.0), (asked - 1, 12.0)] {
                let mut report = seen(at);
                let Late::Seen { windows, .. } = &mut report else { unreachable!() };
                let name = if provider == Provider::Claude { "seven_day" } else { "secondary_window" };
                windows.push(Window { name: name.into(), label: String::new(), used, resets_at: Some(later), models: Vec::new() });
                Shared::apply_late(&mut pool, report);
                assert_eq!(schedule::blocked_until(pool.account("a").unwrap(), "model", t), Some(later));
            }
            let reply = upstream::claimed(provider, &prior).unwrap();
            Shared::confirm_grant(&mut pool, "a", &credit, sent, previous, &reply);
            assert_eq!(schedule::blocked_until(pool.account("a").unwrap(), "model", t), Some(later));

            // A genuinely later refusal can have the very same deadline.
            // Recover the original reading only with uninterrupted proof.
            for (times, restart) in [(&[asked - 1][..], false), (&[asked - 1], true), (&[asked - 1, asked + 1], false), (&[asked + 1, asked - 1], false)] {
                let mut pool = Pool { saved: serde_json::from_slice(&saved).unwrap(), loaded: true, ..Pool::default() };
                let name = if provider == Provider::Claude { "five_hour" } else { "primary_window" };
                let reading = Window { name: name.into(), used: 12.0, label: String::new(), resets_at: None, models: Vec::new() };
                pool.account_mut("a").unwrap().windows.push(reading.clone());
                for &at in times {
                    Shared::apply_late(&mut pool, seen(at));
                    assert_eq!(schedule::blocked_until(pool.account("a").unwrap(), "model", t), Some(until));
                }
                if restart {
                    pool.saved = serde_json::from_slice(&serde_json::to_vec(&pool.saved).unwrap()).unwrap();
                }
                let previous = Shared::begin_grant(pool.account_mut("a").unwrap(), &credit, "same-request");
                let reply = upstream::claimed(provider, &prior).unwrap();
                Shared::confirm_grant(&mut pool, "a", &credit, sent, previous, &reply);
                let a = pool.account("a").unwrap();
                let blocked = restart || times.iter().any(|&at| at > asked);
                assert_eq!(schedule::blocked_until(a, "model", t), blocked.then_some(until));
                if !blocked {
                    assert_eq!(a.windows, [reading]);
                }
            }

            for (answer, expected) in [(&prior, Some(until)), (&fresh, None)] {
                for early in [true, false] {
                    let mut pool = Pool { saved: serde_json::from_slice(&saved).unwrap(), loaded: true, ..Pool::default() };
                    let previous = Shared::begin_grant(pool.account_mut("a").unwrap(), &credit, "same-request");
                    if early {
                        Shared::apply_late(&mut pool, seen(asked + 1_000));
                    }
                    let reply = upstream::claimed(provider, answer).unwrap();
                    Shared::confirm_grant(&mut pool, "a", &credit, sent, previous, &reply);
                    if !early {
                        Shared::apply_late(&mut pool, seen(asked + 1_000));
                    }
                    let a = pool.account("a").unwrap();
                    assert_eq!(schedule::blocked_until(a, "model", t), expected, "{provider:?} {answer} early {early}");
                    assert!(a.redeeming.is_none());
                    assert_eq!(a.windows.iter().any(|w| w.exhausted(t)), expected.is_some());
                    // An older dispatch must still be ignored after confirmation.
                    assert!(!Shared::apply_late(&mut pool, seen(asked - 1_000)));
                }
            }
        }
    }

    #[tokio::test]
    async fn reset_scope_preserves_a_predecessors_refusal_of_a_different_meter() {
        let mut a = Account::new("a".into(), "A".into(), Provider::Claude);
        // Nine different listings of the same limits must leave the
        // unrelated Fable weekly refusal in effect.
        let grants: Vec<_> = (0..9)
            .map(|i| {
                let mut limits = ["five_hour", "seven_day", "seven_day_opus", "seven_day_sonnet"];
                limits.rotate_left(i % 4);
                limits.swap(1, 1 + i / 4);
                json!({"id":format!("grant-{i}"),"usable_now":true,"use_requires_limit":false,"resets_left":1,"clears":limits})
            })
            .collect();
        a.credits = upstream::parse_credits(a.provider, &json!({"cedar_ember":{"eligible":true,"grants":grants}}));
        let s = Shared::new(Saved { accounts: vec![a], ..Saved::default() }, None, Upstreams::fake("http://127.0.0.1:9"), || {});
        let reset = now_ms();
        let until = now() + 86_400;
        for i in 0..9 {
            {
                let mut p = s.pool.lock().unwrap();
                let a = p.account_mut("a").unwrap();
                // A new credit list confirms use after a lost reply.
                let credit = a.credit().unwrap().clone();
                a.start_claim(&credit, &format!("request-{i}"));
                a.credits.retain(|c| c.id != credit.id);
            }
            s.redeem("a").await.unwrap();
        }
        let meter = |name: &str, models| crate::model::Window { name: name.into(), label: String::new(), used: 100.0, resets_at: Some(until), models };
        s.book_late(Late::Seen {
            id: "a".into(),
            at: reset - 1000,
            windows: vec![meter("five_hour", vec![]), meter("seven_day_fable", vec!["fable".into()])],
            cooldown: None,
            model_cooldown: Some(("fable".into(), until)),
            paid: None,
            bucket: None,
        });
        let p = s.snapshot();
        let a = p.account("a").unwrap();
        assert_eq!(schedule::blocked_until(a, "fable", now()), Some(until));
        assert_eq!(schedule::blocked_until(a, "opus", now()), None, "restored the reset five-hour limit");
        assert!(a.windows.iter().any(|w| w.name == "seven_day_fable" && w.exhausted(now())));
        assert!(a.windows.iter().all(|w| w.name != "five_hour"));
        // The next report belongs to the five-hour period *after* its
        // reset, but it is still older than the period the account shows.
        let mut fresh = meter("five_hour", vec![]);
        fresh.resets_at = Some(until + 18_000);
        fresh.used = 10.0;
        s.pool.lock().unwrap().account_mut("a").unwrap().merge_windows(vec![fresh]);
        s.book_late(Late::Seen { id: "a".into(), at: reset + 1000, windows: vec![meter("five_hour", vec![])], cooldown: Some(until), model_cooldown: None, paid: None, bucket: None });
        let p = s.snapshot();
        let a = p.account("a").unwrap();
        assert_eq!(schedule::blocked_until(a, "opus", now()), None, "restored an older period");
        assert_eq!(a.windows.iter().find(|w| w.name == "five_hour").unwrap().used, 10.0);
    }

    #[test]
    fn recovered_resets_cannot_move_the_handover_cutoff_backwards() {
        let base = now_ms() - 60_000;
        let until = now() + 3_600;
        let new_pool = || Pool { saved: Saved { accounts: vec![Account::new("a".into(), "A".into(), Provider::Claude)], ..Saved::default() }, loaded: true, ..Pool::default() };
        let reset = |p: &mut Pool, second: i64, limits: &[&str]| {
            let credit = (!limits.is_empty()).then(|| crate::model::ResetCredit { clears: limits.iter().map(|s| (*s).to_owned()).collect(), ..Default::default() });
            let scope = credit.as_ref().map(|c| p.account("a").unwrap().grant_scope(c)).unwrap_or_default();
            p.record_reset("a", base + second * 1000, credit.as_ref(), scope);
        };
        let refused = |p: &mut Pool, second: i64| {
            let meter = Window { name: "model:fable/seven_day".into(), label: String::new(), used: 100.0, models: vec!["fable".into()], resets_at: Some(until) };
            let late = Late::Seen { id: "a".into(), at: base + second * 1000, windows: vec![meter], cooldown: None, model_cooldown: Some(("fable".into(), until)), paid: None, bucket: None };
            Shared::apply_late(p, late);
            schedule::blocked_until(p.account("a").unwrap(), "fable", now())
        };
        // Nine distinct scopes leave Fable's weekly meter untouched.
        let grants: &[&[&str]] = &[
            &["five_hour"],
            &["seven_day"],
            &["seven_day_opus"],
            &["seven_day_sonnet"],
            &["five_hour", "seven_day"],
            &["five_hour", "seven_day_opus"],
            &["five_hour", "seven_day_sonnet"],
            &["seven_day", "seven_day_opus"],
            &["seven_day", "seven_day_sonnet"],
        ];
        let mut p = new_pool();
        reset(&mut p, 5, &[]);
        reset(&mut p, 0, grants[0]);
        for (i, grant) in grants[1..].iter().enumerate() {
            reset(&mut p, 10 + i as i64, grant);
        }
        assert_eq!(refused(&mut p, 5), None);
        reset(&mut p, 3, &[]);
        assert_eq!(refused(&mut p, 4), None);
        assert_eq!(refused(&mut p, 6), Some(until));

        // An older unknown scope must preserve a newer known reset.
        let mut p = new_pool();
        reset(&mut p, 10, &["seven_day_overage_included"]);
        reset(&mut p, 5, &[]);
        assert_eq!(refused(&mut p, 8), None);
        assert_eq!(refused(&mut p, 11), Some(until));

        // The oldest claim can be recovered before or at capacity.
        for oldest in [1, 8] {
            let mut p = new_pool();
            for (i, grant) in grants.iter().enumerate() {
                reset(&mut p, if i == oldest { 2 } else { 10 + i as i64 }, grant);
            }
            assert_eq!(refused(&mut p, 2), None);
            assert_eq!(refused(&mut p, 3), Some(until));
        }
    }

    /// What the copy handed over from tells is booked as this copy's own,
    /// but what it saw before a reset confirmed here is old: it doesn't
    /// put the account back at its former limit.
    #[test]
    fn a_late_observation_from_before_a_reset_is_old() {
        let mut saved = Saved::default();
        saved.accounts.push(Account::new("a".into(), "a".into(), Provider::Codex));
        let s = Shared::new(saved, None, Upstreams::fake("http://127.0.0.1:9"), || {});
        let window = |used: f64| crate::model::Window { name: "primary_window".into(), label: String::new(), used, resets_at: Some(now() + 3600), models: vec![] };
        let seen = |at: i64, used: f64| Late::Seen { id: "a".into(), at, windows: vec![window(used)], cooldown: Some(now() + 600), model_cooldown: None, paid: None, bucket: None };
        let base = now_ms();
        s.pool.lock().unwrap().record_reset("a", base - 10_000, None, ClearedScope::default());
        s.book_late(seen(base - 60_000, 100.0));
        // Same millisecond as the reset is also rejected (`r >= at`).
        s.book_late(seen(base - 10_000, 100.0));
        let p = s.snapshot();
        let a = p.account("a").unwrap();
        assert!(a.windows.is_empty() && a.cooldown_until.is_none(), "an old observation taken: {:?}", a.windows);
        s.book_late(seen(base, 12.0));
        let p = s.snapshot();
        let a = p.account("a").unwrap();
        assert_eq!(a.windows.iter().map(|w| w.used).collect::<Vec<_>>(), [12.0]);
        assert!(a.cooldown_until.is_some());
        // A turn: its usage counted, its request among those served.
        let request =
            Request { at: now(), model: "gpt-5".into(), client: "codex".into(), outcome: Outcome::Completed, status: 200, ms: 5, usage: Usage { requests: 1, input_tokens: 11, output_tokens: 4 } };
        s.book_late(Late::Turn { id: "a".into(), name: "a".into(), provider: Provider::Codex, usage: request.usage.clone(), passed: true, request, dispatched_at: None });
        let p = s.snapshot();
        assert_eq!((p.account("a").unwrap().total.input_tokens, p.served.len()), (11, 1));
    }

    const HANG_GUARD: Duration = Duration::from_secs(75);

    #[test]
    fn the_final_save_refuses_account_changes_until_a_failed_launch_returns() {
        use crate::host::{Ask, answer};
        let mut saved = Saved::default();
        let account = |id: &str| Account::new(id.into(), id.into(), Provider::Claude);
        let credential = |id: &str| Credential { access: id.into(), refresh: Some(format!("r-{id}")), expires_at: Some(now() + 3600), account_id: None };
        for id in ["work", "unused"] {
            saved.accounts.push(account(id));
            saved.credentials.insert(id.into(), credential(id));
        }
        let s = Shared::new(saved, None, Upstreams::fake("http://127.0.0.1:0"), || {});
        let edits = || {
            let incoming = Synced {
                provider: Provider::Claude, name: "Work".into(), email: None, for_id: Some("work".into()),
                login: i64::MAX, plan: None, org: None, credential: credential("sync"),
            };
            [
                answer(&s, Ask::Rename { id: "work".into(), name: "New".into() })["ok"] == true,
                answer(&s, Ask::NeverCredits { on: true })["ok"] == true,
                s.add(account("extra"), credential("extra")).is_ok(),
                s.reauth("work", credential("again")),
                s.take_sign_in(Some("work"), account("work"), credential("other"), SignedInAs::default(), |_| true).is_ok_and(|v| v.is_some()),
                s.take(vec![incoming], "desktop").is_ok(),
                s.remove("unused").is_ok(),
            ]
        };
        let held = s.last_save(HANG_GUARD).unwrap();
        assert_eq!(edits(), [false; 7], "changes reported as saved after the last snapshot");
        let p = s.snapshot();
        assert_eq!(p.saved.credentials["work"].access, "work");
        assert_eq!(p.account("work").unwrap().name, "work");
        assert_eq!(p.saved.accounts.len(), 2);
        assert!(!p.saved.never_credits);
        drop(held);
        assert_eq!(edits(), [true; 7], "a failed launch left account changes blocked");
        let held = s.last_save(HANG_GUARD).unwrap();
        s.drain.retire();
        drop(held);
        assert!(s.rename("work", "too late").is_err());
    }

    #[test]
    fn a_timed_out_handover_releases_the_other_providers_claims() {
        let mut saved = Saved::default();
        saved.accounts.push(Account::new("a".into(), "A".into(), Provider::Claude));
        let s = Shared::new(saved, None, Upstreams::fake("http://127.0.0.1:0"), || {});
        let _codex = s.claims_gate(Provider::Codex).blocking_lock_owned();
        assert!(s.claims_closed(Duration::from_millis(100)).is_none());
        // Claude has no credits. Its answer must not wait for Codex.
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(1), s.redeem("a")).await.expect("a cancelled restart still holds Claude").expect_err("no grant");
        });
    }

    fn previous_turn() -> serde_json::Value {
        let usage = Usage { requests: 1, input_tokens: 11, output_tokens: 4 };
        let request = Request { at: now(), model: "gpt-5".into(), client: "codex".into(), outcome: Outcome::Completed, status: 200, ms: 5, usage: usage.clone() };
        serde_json::json!({"late":"turn","id":"a","name":"A","provider":Provider::Codex,"usage":usage,"passed":true,"request":request})
    }

    #[test]
    fn handover_counts_a_late_turn_on_the_day_it_finished() {
        let mut pool = Pool { loaded: true, ..Pool::default() };
        pool.saved.accounts.push(Account::new("a".into(), "Work".into(), Provider::Codex));
        let midnight = chrono::NaiveDate::from_ymd_opt(2024, 1, 10).unwrap().and_hms_opt(0, 0, 0).unwrap().and_local_timezone(chrono::Local).earliest().unwrap().timestamp();
        let mut turn = previous_turn();
        // Both lists are full when the last turn from the previous day arrives.
        for at in (midnight..midnight + 50).chain([midnight - 1]) {
            turn["request"]["at"] = at.into();
            assert!(Shared::apply_late(&mut pool, serde_json::from_value(turn.clone()).unwrap()));
        }
        let account: Account = serde_json::from_slice(&serde_json::to_vec(pool.account("a").unwrap()).unwrap()).unwrap();
        assert_eq!((account.total.requests, account.today.0.as_str(), account.today.1.requests), (51, "2024-01-10", 50));
        assert_eq!(account.last_used, Some(midnight + 49));
        assert_eq!(account.recent.front().unwrap().at, midnight + 50 - crate::model::RECENT as i64);
        assert_eq!(pool.served.front().unwrap().request.at, midnight);
        // The status command can run days after the account's last request.
        let status = status_json(&pool);
        assert_eq!(status["accounts"][0]["today"]["requests"], 0);
        assert_eq!(status["accounts"][0]["total"]["requests"], 51);
    }

    #[test]
    fn a_deferred_save_during_handover_counts_the_last_turn_once() {
        let dir = crate::test_dir::new("pool-");
        let store = || Store::with_key(dir.path().join("pool.vault"), [7; 32]);
        let fake = || Upstreams::fake("http://127.0.0.1:0");
        let mut saved = Saved::default();
        saved.accounts.push(Account::new("a".into(), "A".into(), Provider::Codex));
        saved.accounts[0].total = Usage { requests: 1, input_tokens: 3, output_tokens: 1 };
        store().save(&saved).unwrap();

        // Finish a real turn between the final snapshot and its receipt.
        // Clearing a previous save error notifies the window at that point.
        let pending = Arc::new(Mutex::new(None::<Finish>));
        let reply = pending.clone();
        let old = Shared::new(saved, Some(store()), fake(), move || {
            let turn = reply.lock().unwrap().take();
            drop(turn);
        });
        let socket = Turns { id: "a".into(), name: "A".into(), client: "Codex".into(), revision: 0, identity: 0, dispatched_at: now_ms(), jar: Default::default(), family: "gpt-5".into() };
        let activity = dir.path().join("pool-activity.json");
        let mut existing = Activity::default();
        existing.note_direct(DirectUse { at: now(), provider: Provider::Claude, reason: Direct::Off, keepers: Vec::new() });
        let turn = |input, output| {
            let mut turn = old.begin_turn(&socket, "gpt-5");
            turn.status = 200;
            turn.ended = true;
            turn.scan.event(&json!({"usage":{"input_tokens":input,"output_tokens":output}}));
            turn
        };
        drop(turn(7, 3));
        // The first turn finished before the initial activity read.
        // Use its minute so a clock boundary cannot separate the two.
        let minute = old.activity(|a| a.minutes[0].minute);
        existing.minutes.push_back(crate::activity::Minute { minute, client: "Codex".into(), requests: 1, failed: 0, input_tokens: 3, output_tokens: 1 });
        existing.save_to(&activity).unwrap();
        old.start_activity(activity.clone());

        // Failure to write the optional history does not stop an upgrade.
        // If launch fails too, the next attempt still has the first turn.
        let blocked = activity.with_extension("json.tmp");
        std::fs::create_dir(&blocked).unwrap();
        drop(old.last_save(HANG_GUARD).unwrap());
        std::fs::remove_dir(&blocked).unwrap();
        old.keep(HANG_GUARD).unwrap();

        let late = turn(11, 4);
        *pending.lock().unwrap() = Some(late);
        old.pool.lock().unwrap().save_error = Some("vault full".into());
        let hold = old.last_save(HANG_GUARD).unwrap();
        assert_eq!(old.snapshot().account("a").unwrap().total.requests, 3);
        assert_eq!(store().read().unwrap().accounts[0].total, Usage { requests: 2, input_tokens: 10, output_tokens: 4 });

        // A slow launch can outlast USAGE_EVERY. Wake the same saver
        // that received the turn's deferred write and wait for its reply.
        let (saved, ack) = std::sync::mpsc::channel();
        old.save.send(Save::Kept(saved)).unwrap();
        ack.recv_timeout(HANG_GUARD).unwrap().unwrap();

        let totals = |a: &Activity| a.totals("Codex", 0);
        let disk = Activity::load_from(&activity);
        assert_eq!(disk.direct.len(), 1);
        assert_eq!(disk.minutes.len(), 1, "one client was listed twice in the same minute");
        assert_eq!(totals(&disk), crate::activity::Totals { requests: 2, failed: 0, input_tokens: 10, output_tokens: 4 });

        let (changed, received) = std::sync::mpsc::channel();
        let next = Shared::new(store().read().unwrap(), Some(store()), fake(), move || {
            let _ = changed.send(());
        });
        next.start_activity(activity.clone());
        next.drain.took_over_from(old.drain.finishing().unwrap());
        next.follow_predecessor();
        old.drain.retire();
        drop(hold);
        old.drain.finished();
        received.recv_timeout(HANG_GUARD).expect("the successor never received the turn");
        next.keep(HANG_GUARD).unwrap();
        assert!(next.activity_settled(None, HANG_GUARD));
        assert_eq!(store().read().unwrap().accounts[0].total, Usage { requests: 3, input_tokens: 21, output_tokens: 8 });
        let all = crate::activity::Totals { requests: 3, failed: 0, input_tokens: 21, output_tokens: 8 };
        let shown = next.snapshot_with_activity(true);
        assert_eq!(totals(&shown.activity), all);
        // Only the request forwarded after the handover is in this
        // copy's list. Its minute also counts the earlier activity.
        assert_eq!(shown.served.len(), 1);
        let late = &shown.served[0].request;
        assert_eq!((late.usage.input_tokens, late.usage.output_tokens), (11, 4));
        assert_eq!(shown.activity.series_with_totals("Codex", late.at, 60, 1).1, all);

        // Stop before the next minute tick. Reopening Activity must
        // still show the turn the previous copy sent through the pipe.
        next.stop(HANG_GUARD).unwrap();
        assert_eq!(totals(&Activity::load_from(&activity)), all);
    }

    #[test]
    fn direct_requests_during_handover_reach_activity_before_the_vault_opens() {
        let dir = crate::test_dir::new("pool-");
        let activity = dir.path().join("pool-activity.json");
        let fake = || Upstreams::fake("http://127.0.0.1:0");
        let mut a = Account::new("a".into(), "Work".into(), Provider::Claude);
        a.kept_on = Some("build".into());
        let old = Shared::new(Saved { accounts: vec![a], ..Saved::default() }, None, fake(), || {});
        old.start_activity(activity.clone());
        let saved = old.last_save(HANG_GUARD).unwrap();
        let Route::Direct(claude) = old.route(Provider::Claude) else { panic!("expected a direct request") };
        let Route::Direct(codex) = old.route(Provider::Codex) else { panic!("expected a direct request") };
        old.note_direct(Provider::Claude, claude);

        let (changed, received) = std::sync::mpsc::channel();
        let store = Store::with_key(dir.path().join("pool.vault"), [7; 32]);
        let next = Shared::make(Saved::default(), Some(store), fake(), true, move || {
            let _ = changed.send(());
        });
        next.drain.took_over_from(old.drain.finishing().unwrap());
        next.follow_predecessor();
        old.drain.retire();
        drop(saved);
        old.note_direct(Provider::Codex, codex);
        assert!(old.drain.finished());

        // The pipe reader can run before the activity file is read.
        for _ in 0..2 {
            received.recv_timeout(Duration::from_secs(5)).expect("the next copy never saw both direct requests");
        }
        next.start_activity(activity);
        assert!(next.activity_settled(None, HANG_GUARD));
        let status = next.hosted_status();
        assert_eq!(status["loaded"], false);
        assert_eq!(status["direct"], old.hosted_status()["direct"]);
        assert_eq!(status["direct"][0]["keepers"], json!(["build"]));
        assert_eq!(status["activity"], json!([]));
    }

    #[test]
    fn a_second_handover_keeps_a_turn_from_the_first_copy() {
        const WAIT: Duration = Duration::from_secs(5);
        for closed in [false, true] {
            let dir = crate::test_dir::new("pool-");
            let store = || Store::with_key(dir.path().join("pool.vault"), [7; 32]);
            let mut saved = Saved::default();
            let mut a = Account::new("a".into(), "A".into(), Provider::Codex);
            a.login = now_ms() - 60_000;
            saved.accounts.push(a);
            store().save(&saved).unwrap();
            let first = crate::drain::Drain::default();
            let (read, observed) = std::sync::mpsc::channel();
            let (resume, wait) = std::sync::mpsc::channel();
            let hold = Mutex::new(Some(wait));
            let fake = || Upstreams::fake("http://127.0.0.1:0");
            let middle = Shared::new(saved, Some(store()), fake(), move || {
                let wait = hold.lock().unwrap().take();
                let _ = read.send(());
                if let Some(wait) = wait {
                    wait.recv_timeout(WAIT).expect("the second upgrade never started");
                }
            });
            middle.drain.took_over_from(first.finishing().unwrap());
            middle.follow_predecessor();
            first.retire();
            let marker = serde_json::json!({"late":"seen","id":"a","at":now_ms(),"windows":[],"cooldown":now()+600});
            assert!(first.tell(&marker.to_string()));
            observed.recv_timeout(WAIT).expect("the middle copy never saw the first observation");
            // The reader is still handling the first observation. Closing
            // the pipe can leave the final turn unread behind it.
            assert!(first.tell(&previous_turn().to_string()));
            if closed {
                first.finished();
            }
            let hand_over = || {
                let saved = middle.last_save(WAIT)?;
                let pipe = middle.drain.finishing().unwrap();
                let third = Shared::new(store().read().unwrap(), Some(store()), fake(), || {});
                third.drain.took_over_from(pipe);
                third.follow_predecessor();
                middle.drain.retire();
                drop(saved);
                middle.drain.finished();
                Ok::<_, String>(third)
            };
            let mut next = hand_over();
            if !closed {
                first.finished();
            }
            resume.send(()).unwrap();
            let end = std::time::Instant::now() + WAIT;
            while middle.snapshot().served.is_empty() {
                observed.recv_timeout(end.saturating_duration_since(std::time::Instant::now())).expect("the middle copy never read the final turn");
            }
            while let Err(why) = &next {
                assert!(std::time::Instant::now() < end, "couldn't retry after the first copy finished: {why}");
                std::thread::sleep(Duration::from_millis(5));
                next = hand_over();
            }
            assert_eq!(next.unwrap().snapshot().account("a").unwrap().total.input_tokens, 11, "the third copy missed the turn (pipe closed: {closed})");
        }
    }

    #[test]
    fn the_first_save_keeps_the_credits_preference_of_a_vault_with_no_rows() {
        for (layout, local, expected) in [("empty", false, false), ("empty", true, true), ("sidecar", false, true), ("inline", false, true)] {
            let dir = crate::test_dir::new("late-policy-");
            let path = dir.path().join("pool.vault");
            let store = || Store::with_key(path.clone(), [7; 32]);
            let shared = Shared::make(Saved::default(), None, Upstreams::fake("http://127.0.0.1:0"), true, || {});
            // Nothing was there at startup. Add a row before the first save.
            shared.take_opened(None, Saved::default());
            {
                let mut p = shared.pool.lock().unwrap();
                p.saved.never_credits = local;
                p.saved.accounts.push(Account::new("local".into(), "Sample".into(), Provider::Codex));
            }
            if layout == "sidecar" {
                store().save(&Saved { never_credits: true, ..Default::default() }).unwrap();
                std::fs::remove_file(&path).unwrap();
            }
            shared
                .write_opening(false, || {
                    let found = if layout == "inline" {
                        // Before the sidecar the field was in the vault itself.
                        serde_json::from_str(r#"{"accounts":[],"credentials":{},"never_credits":true}"#).unwrap()
                    } else {
                        store().read()?
                    };
                    Ok((store(), found))
                })
                .unwrap();
            let back = store().read().unwrap();
            assert_eq!(back.never_credits, expected, "{layout} on disk");
            assert_eq!(shared.never_credits(), expected, "{layout} while running");
            assert_eq!(back.accounts.len(), 1);
            assert_eq!(back.accounts[0].id, "local");
        }
    }

    #[test]
    fn the_first_vault_open_keeps_what_the_previous_copy_finished() {
        let dir = crate::test_dir::new("pool-");
        let path = dir.path().join("pool.vault");
        let disk = Store::with_key(path.clone(), [7; 32]);
        let mut saved = Saved::default();
        let mut a = Account::new("a".into(), "A".into(), Provider::Codex);
        a.login = now_ms() - 60_000;
        saved.accounts.push(a);
        disk.save(&saved).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let s = Shared::make(Saved::default(), Some(Store::with_key(path, [7; 32])), Upstreams::fake("http://127.0.0.1:0"), true, move || {
            let _ = tx.send(());
        });
        let old = crate::drain::Drain::default();
        s.drain.took_over_from(old.finishing().unwrap());
        s.follow_predecessor();
        old.retire();
        let until = now() + 600;
        let seen = serde_json::json!({"late":"seen","id":"a","at":now_ms()-10_000,"windows":[],"cooldown":until});
        assert!(old.tell(&seen.to_string()));
        // An older copy sends a turn without its dispatch time.
        assert!(old.tell(&previous_turn().to_string()));
        old.finished();
        assert!(!s.drain.overlapping());
        s.take_opened(None, disk.read().unwrap());
        let end = std::time::Instant::now() + HANG_GUARD;
        loop {
            let snapshot = s.snapshot();
            if !snapshot.served.is_empty() {
                break;
            }
            rx.recv_timeout(end.saturating_duration_since(std::time::Instant::now())).expect("the handover sent no turn");
        }
        s.keep(HANG_GUARD).unwrap();
        let saved = disk.read().unwrap();
        let a = &saved.accounts[0];
        assert_eq!((a.cooldown_until, a.total.input_tokens), (Some(until), 11));
    }

    #[test]
    fn a_previous_copys_turn_does_not_count_on_a_replacement_account() {
        let mut saved = Saved::default();
        let mut a = Account::new("a".into(), "A".into(), Provider::Codex);
        a.email = Some("pat@example.invalid".into());
        saved.accounts.push(a);
        let s = Shared::new(saved, None, Upstreams::fake("http://127.0.0.1:0"), || {});
        let mut turn = previous_turn();
        turn["dispatched_at"] = (now_ms() - 10_000).into();
        let signed_in = SignedInAs { email: Some("sam@example.invalid".into()), plan: None, org: None, separate: true };
        let credential = Credential { access: "sam".into(), refresh: None, expires_at: None, account_id: None };
        s.reauth_as("a", credential, signed_in).unwrap();
        s.book_late(serde_json::from_value(turn).unwrap());
        let p = s.snapshot();
        let a = p.account("a").unwrap();
        assert_eq!(a.total.input_tokens, 0);
        assert!(a.recent.is_empty());
    }

    #[test]
    fn a_busy_pool_can_stop_while_requests_keep_arriving() {
        let mut saved = Saved::default();
        saved.accounts.push(Account::new("sam".into(), "Sam".into(), Provider::Claude));
        let window = Arc::new(Mutex::new(std::sync::Weak::<Shared>::new()));
        let changed = window.clone();
        let shared = Shared::new(saved, None, Upstreams::fake("http://127.0.0.1:9"), move || {
            let Some(s) = changed.lock().unwrap().upgrade() else { return };
            // Each save clears the error and calls the window before
            // replying. Count a request then and arm the next save.
            // The request's own notification sees the error still set.
            let mut p = s.pool.lock().unwrap();
            if p.save_error.is_some() {
                return;
            }
            p.save_error = Some("vault full".into());
            let total = &mut p.saved.accounts[0].total;
            total.requests += 1;
            let requests = total.requests;
            drop(p);
            s.noted();
            assert_eq!(requests, 1, "Stop repeated the save for usage alone");
        });
        *window.lock().unwrap() = Arc::downgrade(&shared);
        shared.pool.lock().unwrap().save_error = Some("vault full".into());
        shared.stop(HANG_GUARD).unwrap();
        assert_eq!(shared.pool.lock().unwrap().saved.accounts[0].total.requests, 1);
    }

    #[test]
    fn a_timed_out_stop_leaves_the_saver_running() {
        let dir = crate::test_dir::new("pool-");
        let path = dir.path().join("pool.vault");
        let store = Store::with_key(path.clone(), [7; 32]);
        let held = crate::store::lock_within(&store.lock_path(), Duration::ZERO).unwrap();
        let shared = Shared::new(Saved::default(), Some(store), Upstreams::fake("http://127.0.0.1:9"), || {});
        shared.set_never_credits(true);
        let (tx, rx) = std::sync::mpsc::channel();
        shared.save.send(Save::Kept(tx)).unwrap();
        assert!(shared.stop(Duration::ZERO).is_err());
        drop(held);
        rx.recv_timeout(HANG_GUARD).unwrap().unwrap();
        assert!(Store::with_key(path, [7; 32]).read().unwrap().never_credits);
        assert!(!shared.drain.retired());
        shared.stop(HANG_GUARD).unwrap();
        assert!(shared.drain.retired());
    }

    #[test]
    fn stop_keeps_a_change_queued_as_the_vault_recovers() {
        // Clearing a save error tells the window. Make a change on
        // that notification, after the snapshot but before the reply.
        let dir = crate::test_dir::new("pool-");
        let path = dir.path().join("pool.vault");
        let store = Store::with_key(path.clone(), [7; 32]);
        let window = Arc::new(Mutex::new(None::<std::sync::Weak<Shared>>));
        let changed = window.clone();
        let shared = Shared::new(Saved::default(), Some(store), Upstreams::fake("http://127.0.0.1:9"), move || {
            let notify = changed.lock().unwrap().take();
            if let Some(s) = notify.and_then(|s| s.upgrade()) {
                s.set_never_credits(true);
            }
        });
        shared.pool.lock().unwrap().save_error = Some("vault full".into());
        *window.lock().unwrap() = Some(Arc::downgrade(&shared));
        shared.stop(HANG_GUARD).unwrap();
        assert!(Store::with_key(path, [7; 32]).read().unwrap().never_credits);
    }

    /// Each request used to trigger a vault write. Bookkeeping should
    /// wait for an account change or a flush at handover.
    #[test]
    fn bookkeeping_waits_changes_dont_and_a_flush_writes_all() {
        let dir = crate::test_dir::new("pool-");
        let path = dir.path().join("pool.vault");
        let store = Store::with_key(path.clone(), [7; 32]);
        let mut saved = Saved::default();
        saved.accounts.push(Account::new("claude-a".into(), "claude-a".into(), Provider::Claude));
        store.save(&saved).unwrap();
        let shared = Shared::new(saved, Some(store), Upstreams::fake("http://127.0.0.1:9"), || {});
        // Each save replaces the vault. Keep its old inode open so
        // the filesystem cannot reuse that number for the next save.
        use std::os::unix::fs::MetadataExt as _;
        let vault = || std::fs::File::open(&path).unwrap();
        let inode = |file: &std::fs::File| file.metadata().unwrap().ino();
        let after_batch = || {
            let (tx, rx) = std::sync::mpsc::channel();
            shared.save.send(Save::Checked(tx)).unwrap();
            rx.recv_timeout(HANG_GUARD).expect("the saver did not finish its batch");
            vault()
        };
        let before = vault();
        for _ in 0..10 {
            shared.noted();
        }
        assert_eq!(inode(&after_batch()), inode(&before), "bookkeeping wrote the vault immediately");
        shared.touch();
        let changed = after_batch();
        assert_ne!(inode(&changed), inode(&before), "the account change did not write the vault");
        shared.noted();
        shared.flush();
        assert_ne!(inode(&after_batch()), inode(&changed), "the flush left bookkeeping unwritten");
    }

    /// A sign-in is said to be kept only on the saver's own word that its
    /// write went into the vault, and a write that didn't is said as such
    /// (Astra's review, 2026-11-28: "You can quit agy" came before the only
    /// copy was written, and a failed write was a log line).
    #[test]
    fn keeping_says_whether_it_was_written() {
        let s = Shared::new(Saved::default(), None, Upstreams::fake("http://127.0.0.1:9"), || {});
        assert_eq!(s.keep(Duration::from_secs(5)), Ok(()));
        s.pool.lock().unwrap().loaded = false;
        let e = s.keep(Duration::from_secs(5)).unwrap_err();
        assert!(e.contains("aren’t open"), "{e}");
    }

    /// A save that failed, then went through: said as the vault's while
    /// it fails, never as the listener's, and cleared once it goes
    /// (Astra's review, 2026-11-28: a disk full for a while said "Gateway
    /// Stopped" for good).
    #[test]
    fn a_failed_save_is_the_vaults_and_clears_once_it_goes() {
        let scratch = crate::test_dir::new("olo-pool-save-");
        let blocked = scratch.path().join("vault");
        std::fs::write(&blocked, b"a file where its folder goes").unwrap();
        let st = Store::with_key(blocked.join("pool.vault"), [7; 32]);
        let s = Shared::new(Saved::default(), Some(st), Upstreams::fake("http://127.0.0.1:9"), || {});
        // The saver replies after updating the pool's status. A timeout
        // here means the saver hung. Only its reply can report a vault error.
        let save = || {
            let (tx, rx) = std::sync::mpsc::channel();
            s.save.send(Save::Kept(tx)).expect("the saver is running");
            rx.recv_timeout(HANG_GUARD).expect("the saver answered")
        };
        let error = save().expect_err("the vault folder is blocked");
        let p = s.snapshot();
        assert!(p.error.is_none(), "a save's failure said as the gateway's: {:?}", p.error);
        assert_eq!(p.save_error, Some(error));
        std::fs::remove_file(&blocked).unwrap();
        std::fs::create_dir(&blocked).unwrap();
        assert_eq!(save(), Ok(()));
        let p = s.snapshot();
        assert!(p.save_error.is_none() && p.error.is_none(), "{:?} {:?}", p.save_error, p.error);
    }

    // Poll a real HTTP/2 peer through the response headers. Keep its socket
    // open but stop polling it, so it can no longer answer PING frames.
    #[ignore = "live: Token Manager, real processes and sockets"]
    #[tokio::test]
    async fn a_lost_http2_peer_ends_the_response_and_releases_the_drain() {
        use hyper_util::rt::{TokioExecutor, TokioIo};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = async {
            let (socket, _) = listener.accept().await.unwrap();
            let service = hyper::service::service_fn(|_: hyper::Request<hyper::body::Incoming>| async {
                let events = futures_util::stream::pending::<Result<Bytes, std::io::Error>>();
                Response::builder().header("content-type", "text/event-stream").body(axum::body::Body::from_stream(events))
            });
            hyper::server::conn::http2::Builder::new(TokioExecutor::new()).serve_connection(TokioIo::new(socket), service).await
        };
        tokio::pin!(peer);
        let mut saved = Saved::default();
        saved.accounts.push(Account::new("a".into(), "Dana".into(), Provider::Codex));
        saved.credentials.insert("a".into(), Credential { access: "dana".into(), refresh: None, expires_at: None, account_id: None });
        let shared = Shared::new(saved, None, Upstreams::fake(&format!("http://{address}")), || {});
        // The loopback peer speaks cleartext HTTP/2, without TLS negotiation.
        shared.clients.lock().unwrap().insert(("a".into(), true), Arc::new(olo_net::PerNetwork::new(|| http_builder(true).http2_prior_knowledge().build().unwrap())));
        let mut headers = HeaderMap::new();
        headers.insert("host", address.to_string().parse().unwrap());
        let request = proxy(
            Ctx { shared: shared.clone(), port: address.port() },
            Provider::Codex,
            "responses".into(),
            None,
            Method::POST,
            headers,
            Bytes::from_static(br#"{"model":"gpt-6.3-astra","stream":true}"#),
        );
        let response = tokio::select! {
            result = &mut peer => panic!("upstream closed before the response: {result:?}"),
            answer = request => answer,
        };
        assert_eq!(response.status(), StatusCode::OK);
        shared.drain.begin();
        assert!(shared.drain.busy());
        // The 120 seconds are virtual. Allow for the 45 seconds before a
        // PING and another 30 for the missing reply, with the socket open.
        tokio::time::pause();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX);
        let result = tokio::time::timeout(Duration::from_secs(120), body).await.expect("no error after a lost HTTP/2 peer");
        assert!(result.is_err());
        assert!(!shared.drain.busy());
    }

    /// A token endpoint of a test's own, for one request: it says when
    /// it's asked (`asked`), and answers `answer` once let go (`go`).
    fn held_endpoint(answer: String) -> (String, std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (asked_tx, asked) = std::sync::mpsc::channel();
        let (go, gone) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let Ok((mut conn, _)) = listener.accept() else { return };
            let mut buf = [0u8; 16 << 10];
            let _ = std::io::Read::read(&mut conn, &mut buf);
            let _ = asked_tx.send(());
            let _ = gone.recv_timeout(Duration::from_secs(20));
            let _ = std::io::Write::write_all(&mut conn, answer.as_bytes());
        });
        (url, asked, go)
    }

    fn http_answer(status: &str, body: &str) -> String {
        format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_earlier_renewal_cannot_undo_the_workspace_chosen_during_reimport() {
        let prior = Credential { access: "local".into(), refresh: Some("local-r".into()), expires_at: Some(now() - 5), account_id: Some("first".into()) };
        let imported = Credential { account_id: Some("second".into()), ..prior.clone() };
        let mut row = Account::new("work".into(), "Work".into(), Provider::Codex);
        row.email = Some("work@example.invalid".into());
        row.login = 1;
        let mut saved = Saved::default();
        saved.accounts.push(row.clone());
        saved.credentials.insert(row.id.clone(), prior);
        let renewed = r#"{"access_token":"renewed","refresh_token":"rotated","expires_in":3600}"#;
        for reply in [http_answer("200 OK", renewed), http_answer("400 Bad Request", "{}")] {
            let (url, asked, go) = held_endpoint(reply);
            let shared = Shared::new(saved.clone(), None, Upstreams::fake(&url), || {});
            let renewing = shared.clone();
            let pending = tokio::spawn(async move { renewing.renewed("work", Provider::Codex).await });
            tokio::task::block_in_place(|| asked.recv_timeout(Duration::from_secs(10))).expect("the renewal never started");
            let said = SignedInAs { email: row.email.clone(), ..Default::default() };
            shared.take_sign_in(Some("work"), row.clone(), imported.clone(), said, |_| true).unwrap().unwrap();
            go.send(()).unwrap();
            let _ = pending.await.unwrap();
            let state = shared.snapshot();
            assert_eq!(state.saved.credentials["work"].account_id.as_deref(), Some("second"), "the renewal restored the previous workspace");
            assert!(state.account("work").unwrap().signed_out.is_none(), "the previous workspace signed out the new one");
        }
    }

    /// A renewal, a refusal or a keeper's loan begun with a sign-in
    /// never lands on the one that replaced it meanwhile (Sign In Again):
    /// the newer stays, signed in, and is what's used. With nothing in
    /// between, the renewal is kept and the refusal signs the account
    /// out, as before (Astra's review, 2026-11-28: the old one's renewal
    /// was written over the new sign-in, its refusal signed it out, and a
    /// keeper's late loan replaced its refresh token with none).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_renewal_never_undoes_a_sign_in_made_meanwhile() {
        let old = Credential { access: "old".into(), refresh: Some("r-old".into()), expires_at: Some(now() - 10), account_id: None };
        let newer = Credential { access: "signed-in-again".into(), refresh: Some("r-new".into()), expires_at: Some(now() + 3600), account_id: None };
        let renewed = r#"{"access_token":"renewed-old","refresh_token":"r-old-2","expires_in":3600}"#;
        let pool = |url: &str| {
            let mut saved = Saved::default();
            saved.accounts.push(Account::new("a".into(), "A".into(), Provider::Codex));
            saved.credentials.insert("a".into(), old.clone());
            Shared::new(saved, None, Upstreams::fake(url), || {})
        };
        let said = || SignedInAs { email: Some("a@example.com".into()), separate: true, ..Default::default() };
        for (answer, again) in
            [(http_answer("200 OK", renewed), true), (http_answer("400 Bad Request", "{}"), true), (http_answer("200 OK", renewed), false), (http_answer("400 Bad Request", "{}"), false)]
        {
            let refusal = answer.starts_with("HTTP/1.1 400");
            let (url, asked, go) = held_endpoint(answer);
            let s = pool(&url);
            let renewal = {
                let s = s.clone();
                tokio::spawn(async move { s.fresh("a", Provider::Codex, None, 600).await })
            };
            tokio::task::block_in_place(|| asked.recv_timeout(Duration::from_secs(10))).expect("the renewal asked");
            if again {
                assert_eq!(s.reauth_as("a", newer.clone(), said()).as_deref(), Some("A"));
            }
            go.send(()).unwrap();
            let used = renewal.await.unwrap();
            let p = s.snapshot();
            let (kept, signed_out) = (p.saved.credentials.get("a").cloned(), p.account("a").unwrap().signed_out.clone());
            match (again, refusal) {
                (true, _) => {
                    assert!(kept == Some(newer.clone()), "the new sign-in written over (refused: {refusal})");
                    assert!(signed_out.is_none(), "the new sign-in signed out: {signed_out:?}");
                    assert!(used.is_ok_and(|c| c == newer), "not the new sign-in used (refused: {refusal})");
                }
                (false, false) => assert!(kept.is_some_and(|c| c.access == "renewed-old" && c.refresh.as_deref() == Some("r-old-2")) && used.is_ok()),
                (false, true) => assert!(signed_out.is_some() && used.is_err()),
            }
        }
    }

    /// A renewal that ends as the account's sign-in went to another pool
    /// (as it was) writes nothing here and signs nothing out, and never
    /// hands back the token just refused; one that failed for a while
    /// gives the sign-in made meanwhile, never the old; a project found
    /// while it was renewed stays (Astra's and Neon's reviews,
    /// 2026-11-28).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_renewal_ending_after_a_carry_or_a_find_keeps_whats_true() {
        #[derive(Clone, Copy, Debug)]
        enum Meanwhile {
            Carried,
            Again,
            Found,
        }
        let old = Credential { access: "old".into(), refresh: Some("r-old".into()), expires_at: Some(now() + 300), account_id: None };
        let newer = Credential { access: "signed-in-again".into(), refresh: Some("r-new".into()), expires_at: Some(now() + 3600), account_id: None };
        let renewed = r#"{"access_token":"renewed-old","refresh_token":"r-old-2","expires_in":3600}"#;
        let said = || SignedInAs { email: Some("a@example.com".into()), separate: true, ..Default::default() };
        for (answer, meanwhile) in [
            (http_answer("200 OK", renewed), Meanwhile::Carried),
            (http_answer("400 Bad Request", "{}"), Meanwhile::Carried),
            (http_answer("503 Service Unavailable", "{}"), Meanwhile::Carried),
            (http_answer("503 Service Unavailable", "{}"), Meanwhile::Again),
            (http_answer("200 OK", renewed), Meanwhile::Found),
        ] {
            let status = answer[9..12].to_owned();
            let (url, asked, go) = held_endpoint(answer);
            let mut saved = Saved::default();
            saved.accounts.push(Account::new("a".into(), "A".into(), Provider::Codex));
            saved.credentials.insert("a".into(), old.clone());
            let s = Shared::new(saved, None, Upstreams::fake(&url), || {});
            let renewal = {
                let s = s.clone();
                tokio::spawn(async move { s.fresh("a", Provider::Codex, None, 600).await })
            };
            tokio::task::block_in_place(|| asked.recv_timeout(Duration::from_secs(10))).expect("the renewal asked");
            match meanwhile {
                // (As `give` marks it: another pool's now.)
                Meanwhile::Carried => s.pool.lock().unwrap().account_mut("a").unwrap().kept_on = Some("keeper".into()),
                Meanwhile::Again => assert!(s.reauth_as("a", newer.clone(), said()).is_some()),
                // (As a request's `ensure_agy_project` does.)
                Meanwhile::Found => s.pool.lock().unwrap().saved.credentials.get_mut("a").unwrap().account_id = Some("proj-1".into()),
            }
            go.send(()).unwrap();
            let used = renewal.await.unwrap();
            let p = s.snapshot();
            let (kept, signed_out) = (p.saved.credentials["a"].clone(), p.account("a").unwrap().signed_out.clone());
            assert!(signed_out.is_none(), "{meanwhile:?} {status}: signed out: {signed_out:?}");
            match (meanwhile, status.as_str()) {
                (Meanwhile::Carried, "200") => {
                    assert!(kept == old, "a renewal written over the sign-in carried to its keeper");
                    assert!(used.is_ok_and(|c| c.access == "renewed-old"), "not this renewal used");
                }
                (Meanwhile::Carried, _) => {
                    assert!(kept == old);
                    assert!(used.is_err(), "{status}: the old token handed back as fresh");
                }
                (Meanwhile::Again, _) => assert!(used.is_ok_and(|c| c == newer), "not the newer sign-in used after a failed renewal"),
                (Meanwhile::Found, _) => {
                    assert_eq!((kept.access.as_str(), kept.account_id.as_deref()), ("renewed-old", Some("proj-1")), "the project found meanwhile lost");
                    assert!(used.is_ok_and(|c| c.account_id.as_deref() == Some("proj-1")));
                }
            }
        }
    }

    #[test]
    fn scans_usage_only() {
        let mut s = Scan::new();
        s.sse = true;
        let events = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":90,\"output_tokens\":1}}}\n\n\
            data: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"secret words\"}}\n\n\
            data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":42}}\n\n";
        // Fed in awkward pieces.
        for piece in events.as_bytes().chunks(7) {
            s.feed(piece);
        }
        assert_eq!(s.finish(), Usage { requests: 0, input_tokens: 100, output_tokens: 42 });
        let mut s = Scan::new();
        s.feed(br#"{"id":"x","usage":{"input_tokens":5,"output_tokens":6}}"#);
        assert_eq!(s.finish(), Usage { requests: 0, input_tokens: 5, output_tokens: 6 });
        let mut s = Scan::new();
        s.sse = true;
        s.feed(b"data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":101,\"output_tokens\":13}}}\n\ndata: [DONE]\n\n");
        assert_eq!(s.finish(), Usage { requests: 0, input_tokens: 101, output_tokens: 13 });
    }

    /// An answer compressed as the client asked is read as it streams by,
    /// whichever encoding, however it's cut into chunks.
    #[test]
    fn compressed_answers_read_as_they_pass() {
        use std::io::Write;
        let text = b"event: message_delta\ndata: {\"usage\":{\"output_tokens\":42}}\n\n".repeat(20);
        let gz = {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            e.write_all(&text).unwrap();
            e.finish().unwrap()
        };
        let zs = zstd::encode_all(&text[..], 3).unwrap();
        let br = {
            let mut out = Vec::new();
            let mut w = brotli::CompressorWriter::new(&mut out, 4096, 5, 22);
            w.write_all(&text).unwrap();
            drop(w);
            out
        };
        for (coding, bytes) in [("gzip", gz), ("zstd", zs), ("br", br), ("identity", text.clone())] {
            let mut d = Decode::of(coding);
            let mut got = Vec::new();
            for chunk in bytes.chunks(7) {
                got.extend_from_slice(&d.push(chunk));
            }
            assert_eq!(got, text, "{coding}");
        }
    }

    /// The client's sign-in is put in its place (the account's), never
    /// passed on as it came, nor what belongs to its connection; the rest
    /// of what it sends goes on as it is (its cookies and origin too, as
    /// Claude Code and Codex send them), and what the host answers comes
    /// back so (its cookies too).
    #[test]
    fn headers_kept_back() {
        // (The client's cookies: the account's go instead.)
        for h in ["authorization", "x-api-key", "host", "connection", "content-length", "x-olo-pool-x", "cookie"] {
            assert!(!forwarded(h), "{h}");
        }
        for h in ["anthropic-version", "x-stainless-lang", "session_id", "origin", "x-organization-uuid", "accept-encoding"] {
            assert!(forwarded(h), "{h}");
        }
        // (Cookies set for the account stay with it.)
        assert!(!returned("set-cookie") && !returned("transfer-encoding"));
        assert!(returned("anthropic-ratelimit-unified-5h-utilization") && returned("content-encoding") && returned("content-length"));
    }

    #[test]
    fn a_blocked_capture_write_never_holds_the_window_during_removal() {
        use std::sync::mpsc;
        let dir = crate::test_dir::new("pool-capture-delayed-");
        let at = dir.path().join("other.json");
        let lock = std::fs::File::create(dir.path().join(".captures.lock")).unwrap();
        lock.lock().unwrap();
        let account = Account::new("row".into(), "Sample".into(), Provider::Claude);
        let shared = Shared::new(Saved { accounts: vec![account], ..Saved::default() }, None, Upstreams::fake("http://127.0.0.1:0"), || {});
        let sample = crate::capture::Capture {
            provider: Provider::Codex,
            version: "1".into(),
            installed: "sample".into(),
            account: "other".into(),
            at: 1,
            login: None,
            account_uuid: None,
            requests: vec![],
            hellos: vec![],
        };
        let (saving, started) = mpsc::channel();
        let (delivered, queued) = mpsc::channel();
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                let _capture = shared.captures_gen.lock().unwrap();
                saving.send(()).unwrap();
                crate::capture::save_to(&at, &sample).unwrap();
            });
            if started.recv_timeout(Duration::from_secs(5)).is_err() {
                drop(lock);
                panic!("the capture writer did not start");
            }
            let window = scope.spawn(|| {
                let remove = shared.prepare_removal("row", None).unwrap();
                delivered.send(()).unwrap();
                remove().unwrap()
            });
            let free = queued.recv_timeout(Duration::from_secs(3));
            drop(lock);
            writer.join().unwrap();
            assert_eq!(window.join().unwrap(), "Sample");
            assert!(free.is_ok(), "the capture save held the window");
        });
        assert!(shared.snapshot().account("row").is_none());
        assert!(crate::capture::load_from(&at).as_ref() == Some(&sample));
    }

    fn claude_sample(s: &Shared, uuid: Option<&str>) -> crate::capture::Capture {
        crate::capture::Capture {
            provider: Provider::Claude,
            version: "0".into(),
            installed: String::new(),
            account: "work".into(),
            at: now(),
            requests: vec![
                serde_json::from_value(json!({
                    "run":"session", "method":"GET", "host":"api.anthropic.com", "target":"/api/oauth/usage", "headers":[]
                }))
                .unwrap(),
            ],
            login: Some(s.pool.lock().unwrap().account("work").unwrap().login),
            account_uuid: uuid.map(str::to_owned),
            hellos: vec![],
        }
    }

    fn captured_pool(url: &str) -> Arc<Shared> {
        let mut saved = Saved::default();
        let mut row = Account::new("work".into(), "Work".into(), Provider::Claude);
        row.email = Some("work@example.invalid".into());
        row.login = 1;
        saved.accounts.push(row);
        saved.credentials.insert("work".into(), Credential { access: "fixture".into(), refresh: None, expires_at: None, account_id: None });
        Shared::new(saved, None, Upstreams::fake(url), || {})
    }

    #[test]
    fn the_current_capture_keeps_its_account_id_after_a_usage_only_read() {
        let s = captured_pool("http://127.0.0.1:0");
        let id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        s.keep_capture("work", claude_sample(&s, Some(id)));
        s.keep_capture("work", claude_sample(&s, None));
        assert_eq!(s.like("work").unwrap().capture.account_uuid.as_deref(), Some(id));
        let said = SignedInAs { email: Some("other@example.invalid".into()), ..Default::default() };
        assert!(s.reauth_as("work", Credential { access: "other".into(), refresh: None, expires_at: None, account_id: None }, said).is_some());
        s.keep_capture("work", claude_sample(&s, None));
        assert!(s.like("work").unwrap().capture.account_uuid.is_none(), "the earlier sign-in supplied this account’s ID");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_current_capture_supplies_the_id_when_retrying_after_sign_in_again() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let s = captured_pool(&format!("http://{}", listener.local_addr().unwrap()));
        let (original, replacement) = ("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", "cccccccc-dddd-eeee-ffff-aaaaaaaaaaaa");
        s.keep_capture("work", claude_sample(&s, Some(original)));
        let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let copy = s.clone();
        let peer = Router::new().route(
            "/v1/messages",
            post(move |body: Bytes| {
                let (copy, first) = (copy.clone(), first.clone());
                async move {
                    // The account signs in again before the first response arrives.
                    if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        let said = SignedInAs { email: Some("work@example.invalid".into()), ..Default::default() };
                        assert!(copy.reauth_as("work", Credential { access: "next".into(), refresh: None, expires_at: None, account_id: None }, said).is_some());
                        copy.keep_capture("work", claude_sample(&copy, Some(replacement)));
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    body.into_response()
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, peer).await.unwrap() });
        let user = json!({"account_uuid":"11111111-2222-3333-4444-555555555555"}).to_string();
        let body = Bytes::from(json!({"model":"opus", "metadata":{"user_id":user}}).to_string());
        let req = serve(s, Provider::Claude, "messages".into(), None, Method::POST, HeaderMap::new(), Default::default(), body);
        let echoed = tokio::time::timeout(Duration::from_secs(15), async {
            let response = req.await;
            assert_eq!(response.status(), StatusCode::OK);
            axum::body::to_bytes(response.into_body(), 4096).await.unwrap()
        })
        .await
        .expect("the private retry did not finish");
        server.abort();
        let payload: Value = serde_json::from_slice(&echoed).unwrap();
        let named: Value = serde_json::from_str(payload["metadata"]["user_id"].as_str().unwrap()).unwrap();
        assert_eq!(named["account_uuid"], replacement);
    }

    #[test]
    fn the_current_capture_accepts_old_templates_without_borrowing_an_unverified_id() {
        use crate::capture::{load_from, save_to};
        let dir = crate::test_dir::new("pool-old-capture-");
        let path = dir.path().join("work.json");
        let id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let mut raw = json!({
            "provider": "claude", "version": "1", "installed": "fixture", "account": "work", "at": now(), "account_uuid": id,
            "requests": [{"run":"session", "method":"GET", "host":"api.anthropic.com", "target":"/api/oauth/usage", "headers":[]}]
        });
        let reopen = |file: &Value| {
            crate::store::write_private(&path, &serde_json::to_vec(file).unwrap()).unwrap();
            let s = captured_pool("http://127.0.0.1:0");
            s.keep_capture("work", load_from(&path).unwrap());
            s.like("work").map(|l| l.capture)
        };
        let old = reopen(&raw).expect("an older client’s usage template was lost");
        assert_eq!(old.requests[0].target, "/api/oauth/usage");
        assert!(old.account_uuid.is_none(), "the old file did not identify the sign-in");
        raw["login"] = json!(2);
        assert!(reopen(&raw).is_none(), "accepted another sign-in on this row");
        raw["login"] = json!(1);
        raw["account"] = json!("other");
        assert!(reopen(&raw).is_none(), "another row reused the same login number");
        raw["account"] = json!("work");
        raw["provider"] = json!("codex");
        assert!(reopen(&raw).is_none(), "accepted a different provider’s capture");
        raw["provider"] = json!("claude");
        let current = reopen(&raw).unwrap();
        save_to(&path, &current).unwrap();
        let next = captured_pool("http://127.0.0.1:0");
        next.keep_capture("work", load_from(&path).unwrap());
        assert_eq!(next.like("work").unwrap().capture.account_uuid.as_deref(), Some(id));
    }

    #[test]
    fn the_current_capture_survives_a_late_usage_only_save_from_the_other_copy() {
        use crate::capture::{load_from, save_to};
        let dir = crate::test_dir::new("pool-capture-overlap-");
        let path = dir.path().join("work.json");
        let a = captured_pool("http://127.0.0.1:0");
        let b = captured_pool("http://127.0.0.1:0");
        let id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        // Both copies began before either had saved a capture.
        let mut later = claude_sample(&a, None);
        later.installed = "new-client".into();
        save_to(&path, &claude_sample(&b, Some(id))).unwrap();
        save_to(&path, &later).unwrap();
        let loaded = load_from(&path).unwrap();
        assert_eq!(loaded.installed, "new-client");
        assert_eq!(loaded.account_uuid.as_deref(), Some(id), "the other copy lost the ID");
        // A different login reusing this filename must start over.
        later.login = Some(2);
        save_to(&path, &later).unwrap();
        assert!(load_from(&path).unwrap().account_uuid.is_none());
    }

    /// The account's id goes into `metadata.user_id` alone: the same id in
    /// what a person wrote stays as they wrote it (Codex's review), and one
    /// written escaped is still found; the rest of the body byte for byte.
    #[test]
    fn the_account_id_changes_in_its_place_alone() {
        let (theirs, ours) = ("11111111-2222-3333-4444-555555555555", "99999999-8888-7777-6666-000000000000");
        let user_id = format!(r#"{{\"device_id\":\"d\",\"account_uuid\":\"{theirs}\",\"session_id\":\"s\"}}"#);
        let body = format!(r#"{{"model":"claude-opus-5-5","messages":[{{"role":"user","content":"my id is {theirs}"}}],"metadata":{{"user_id":"{user_id}"}}}}"#);
        let span = user_id_span(body.as_bytes()).expect("found");
        let made = with_account(body.as_bytes(), span, ours).expect("changed");
        assert_eq!(String::from_utf8(made.to_vec()).unwrap(), body.replacen(&format!(r#"account_uuid\":\"{theirs}"#), &format!(r#"account_uuid\":\"{ours}"#), 1));
        assert!(String::from_utf8_lossy(&made).contains(&format!("my id is {theirs}")));
        // Escaped where it's named (its first character), and only there.
        let escaped = body.replacen(&format!(r#"account_uuid\":\"{theirs}"#), &format!(r#"account_uuid\":\"\\u0031{}"#, &theirs[1..]), 1);
        let span = user_id_span(escaped.as_bytes()).expect("found");
        let made = with_account(escaped.as_bytes(), span.clone(), ours).expect("changed");
        let v: Value = serde_json::from_slice(&made).unwrap();
        let named: Value = serde_json::from_str(v["metadata"]["user_id"].as_str().unwrap()).unwrap();
        assert_eq!(named["account_uuid"], ours);
        assert_eq!(v["messages"][0]["content"], format!("my id is {theirs}"));
        assert_eq!(&made[..span.start], &escaped.as_bytes()[..span.start]);
        // Nothing to change: its own already, or none named.
        let span = user_id_span(body.as_bytes()).unwrap();
        assert!(with_account(body.as_bytes(), span, theirs).is_none());
        assert!(user_id_span(br#"{"model":"m","metadata":{"user_id":7}}"#).is_none());
        assert!(user_id_span(br#"{"model":"m"}"#).is_none());
    }

    /// The vault opened again (put back from a backup) is taken whole:
    /// nothing live of the rows before is kept for its rows (a sign-in
    /// waiting on a save, stickiness, resets, read timers, captures,
    /// cookies, clients), and each row's identity moves on, so what was
    /// begun before writes nothing on a row put back under the same id;
    /// while it isn't open, nothing is chosen, lent or renewed (Astra's and
    /// Neon's third reviews, 2026-11-29, #14 and #10).
    #[test]
    fn a_vault_opened_again_keeps_nothing_of_the_rows_before() {
        let mut saved = Saved::default();
        saved.accounts.push(Account::new("a".into(), "Work".into(), Provider::Claude));
        saved.credentials.insert("a".into(), Credential { access: "before".into(), refresh: Some("r".into()), expires_at: Some(now() + 3600), account_id: None });
        let s = Shared::new(saved.clone(), None, Upstreams::fake("http://127.0.0.1:9"), || {});
        {
            let mut p = s.pool.lock().unwrap();
            taken_in(&mut p, "a");
            p.deferred.insert("a".into());
            p.sticky.insert((Provider::Claude, "session".into()), "a".into());
            p.resets.insert("a".into(), 2);
            p.reset_cutoff.insert("a".into(), now_ms());
        }
        s.due.lock().unwrap().insert("a".into(), (now() + 60, 60));
        s.credits_due.lock().unwrap().insert("a".into(), now() + 60);
        s.captures.lock().unwrap().insert("a".into(), None);
        let (revision, identity) = {
            let p = s.pool.lock().unwrap();
            (p.reset_revision("a"), p.identity("a"))
        };
        let generation = s.sync_gen("a");
        // Put back: the same account, another sign-in.
        saved.credentials.insert("a".into(), Credential { access: "restored".into(), refresh: Some("r2".into()), expires_at: Some(now() + 3600), account_id: None });
        s.take_opened(None, saved);
        {
            let p = s.pool.lock().unwrap();
            assert_eq!(p.saved.credentials["a"].access, "restored");
            assert!(
                p.unsaved.is_empty() && p.deferred.is_empty() && p.sticky.is_empty() && p.resets.is_empty() && p.reset_cutoff.is_empty() && p.recent_resets.is_empty(),
                "the rows before's state kept"
            );
            assert!(p.usable(p.account("a").unwrap()), "the row put back left waiting on a save");
        }
        assert!(!s.pool.lock().unwrap().still("a", revision, identity), "a read begun before still writes on the row put back");
        assert!(s.sync_gen("a") > generation);
        assert!(s.due.lock().unwrap().is_empty() && s.credits_due.lock().unwrap().is_empty() && s.captures.lock().unwrap().is_empty(), "the rows before's timers or capture kept");
        // Not open (opened again, not yet read): nothing chosen or renewed.
        s.pool.lock().unwrap().loaded = false;
        assert!(!s.pool.lock().unwrap().usable(&Account::new("a".into(), "Work".into(), Provider::Claude)), "chosen with the vault shut");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        assert!(rt.block_on(s.renewed("a", Provider::Claude)).is_err(), "lent with the vault shut");
    }

    #[test]
    fn an_exact_reimport_keeps_the_previous_copys_renewal_and_the_corrected_organization() {
        let dir = crate::test_dir::new("pool-");
        let path = dir.path().join("pool.vault");
        let disk = Store::with_key(path.clone(), [7; 32]);
        let mut saved = Saved::default();
        let t = now();
        let until = t + 900;
        for id in ["access", "refresh", "workspace", "owner", "same", "caps"] {
            let workspace = id == "workspace";
            let mut row = Account::new(id.into(), id.into(), if workspace { Provider::Codex } else { Provider::Claude });
            row.login = 1;
            row.email = Some(format!("{id}@example.invalid"));
            row.org = (!workspace).then(|| "old".into());
            // A quota refusal can arrive without the meter that caused it.
            row.refuse_all(until);
            saved.accounts.push(row);
            let prior = Credential { access: id.into(), refresh: Some(format!("r-{id}")), expires_at: Some(now() + 3600), account_id: workspace.then(|| "old".into()) };
            saved.credentials.insert(id.into(), prior);
        }
        disk.save(&saved).unwrap();
        // Use only this private store. In-memory fixtures never read
        // or remove a real client's capture.
        let next = Shared::new(saved.clone(), None, Upstreams::fake("http://127.0.0.1:0"), || {});
        *next.store.lock().unwrap() = Some(Store::with_key(path, [7; 32]));
        let old = crate::drain::Drain::default();
        next.drain.took_over_from(old.finishing().unwrap());
        old.retire();
        let writing = crate::store::lock_at(&disk.lock_path()).unwrap();
        let mut expected = Vec::new();
        for row in &saved.accounts {
            let id = row.id.as_str();
            let prior = &saved.credentials[id];
            let rotated = Credential { access: format!("renewed-{id}"), refresh: Some(format!("second-{id}")), ..prior.clone() };
            let mut incoming = prior.clone();
            let mut said = SignedInAs { email: row.email.clone(), org: row.org.clone(), separate: true, ..Default::default() };
            match id {
                "access" => incoming.access = "different".into(),
                "refresh" => incoming.refresh = Some("different".into()),
                "workspace" => incoming.account_id = Some("different".into()),
                "owner" => said.email = Some("other@example.invalid".into()),
                "same" => said.org = Some("corrected".into()),
                "caps" => said.email = Some("CAPS@example.invalid".into()),
                _ => unreachable!(),
            }
            next.take_sign_in(Some(id), row.clone(), incoming.clone(), said, |_| true).unwrap().unwrap();
            assert!(disk.put_credential(id, prior, &rotated, row.login).unwrap());
            expected.push((id, if matches!(id, "same" | "caps") { rotated } else { incoming }));
        }
        old.finished();
        drop(writing);
        next.keep(HANG_GUARD).unwrap();
        for committed in [disk.read().unwrap(), next.snapshot().saved] {
            let row = committed.accounts.iter().find(|a| a.id == "same").unwrap();
            assert_eq!(row.org.as_deref(), Some("corrected"));
            for account in &committed.accounts {
                let same_quota = matches!(account.id.as_str(), "access" | "refresh" | "caps");
                assert_eq!(schedule::blocked_until(account, "opus", t), same_quota.then_some(until), "wrong retry deadline after reimport for {}", account.id);
            }
            for (id, credential) in &expected {
                assert_eq!(&committed.credentials[*id], credential, "wrong sign-in after handover for {id}");
            }
        }
    }

    async fn last_renewal(read_first: bool) {
        let dir = crate::test_dir::new("pool-");
        let path = dir.path().join("pool.vault");
        let disk = Store::with_key(path.clone(), [7; 32]);
        let expires = now() + 3600;
        let credential = |name: &str, seconds: i64| Credential {
            access: name.into(), refresh: Some(format!("r-{name}")), expires_at: Some(expires + seconds), account_id: None,
        };
        let mut saved = Saved::default();
        for id in ["a", "b", "c", "d"] {
            let mut row = Account::new(id.into(), id.into(), Provider::Claude);
            row.login = 1;
            if id == "d" {
                row.email = Some(if read_first { "new@example.invalid" } else { "old@example.invalid" }.into());
                row.org = Some("previous".into());
                row.cooldown_until = Some(expires);
            }
            saved.accounts.push(row);
            saved.credentials.insert(id.into(), credential(id, 0));
        }
        let mut work = Account::new("work".into(), "Work".into(), Provider::Codex);
        work.email = Some("work@example.invalid".into());
        work.login = 1;
        let mut sign_in = credential("shared", 0);
        sign_in.account_id = Some("first".into());
        saved.accounts.push(work.clone());
        saved.credentials.insert("work".into(), sign_in.clone());
        disk.save(&saved).unwrap();
        let old = crate::drain::Drain::default();
        let next = Shared::new(saved.clone(), Some(Store::with_key(path, [7; 32])), Upstreams::fake("http://127.0.0.1:0"), || {});
        next.drain.took_over_from(old.finishing().unwrap());
        old.retire();
        // The successor has a new sign-in for C. The predecessor
        // rotates A and B, with the same expiry on B, then exits.
        {
            let mut p = next.pool.lock().unwrap();
            p.account_mut("c").unwrap().login = 2;
            p.saved.credentials.insert("c".into(), credential("c-new", 0));
        }
        for (id, extra) in [("a", 3600), ("b", 0), ("c", 7200)] {
            assert!(disk.put_credential(id, &saved.credentials[id], &credential(&format!("{id}-renewed"), extra), 1).unwrap());
        }
        // A previous version also wrote a new sign-in for D before it
        // exited. Its new account already had a claim awaiting a reply.
        let mut newer = disk.read().unwrap();
        let mut row = Account::new("d".into(), "d".into(), Provider::Claude);
        row.login = 2;
        row.email = Some("new@example.invalid".into());
        row.org = Some("org-d".into());
        let grant = crate::model::ResetCredit { id: "grant-d".into(), remaining: 1, usable: true, clears: vec!["five_hour".into()], ..Default::default() };
        row.start_claim(&grant, "request-d");
        row.credits.push(grant);
        *newer.accounts.iter_mut().find(|a| a.id == "d").unwrap() = row.clone();
        newer.credentials.insert("d".into(), credential("d-new", 0));
        // Codex can use the same tokens and email in two workspaces.
        // Only the second workspace has asked for this reset.
        work.login = 2;
        work.start_claim(&crate::model::ResetCredit::default(), "work-reset");
        sign_in.account_id = Some("second".into());
        *newer.accounts.iter_mut().find(|a| a.id == "work").unwrap() = work.clone();
        newer.credentials.insert("work".into(), sign_in);
        let sent_before = now_ms() - 1_000;
        disk.save(&newer).unwrap();
        old.finished();
        // A status request can notice the end before the next save.
        assert!(!next.drain.overlapping());
        if read_first {
            let first = next.renewed("a", Provider::Claude).await.unwrap();
            assert_eq!(first.access, "a-renewed");
        }
        next.keep(HANG_GUARD).unwrap();
        // The first save merges the two copies. The next uses the
        // successor's account alone.
        next.keep(HANG_GUARD).unwrap();
        let reopened = disk.read().unwrap();
        assert!(reopened.accounts.iter().find(|a| a.id == "d") == Some(&row), "a save discarded the new sign-in's own request or kept the prior account's hold");
        // An old request can still report a refusal after the save.
        for id in ["d", "work"] {
            next.book_late(Late::Seen { id: id.into(), at: sent_before, windows: vec![], cooldown: Some(expires), model_cooldown: None, paid: None, bucket: None });
            let live = next.snapshot();
            assert_eq!(schedule::blocked_until(live.account(id).unwrap(), "model", now()), None, "a late refusal blocked the new workspace for {id}");
        }
        for snapshot in [reopened, next.snapshot().saved] {
            assert_eq!(snapshot.credentials["work"].account_id.as_deref(), Some("second"));
            assert_eq!(snapshot.accounts.iter().find(|a| a.id == "work").unwrap().redeeming, work.redeeming);
            assert_eq!(snapshot.credentials["d"].access, "d-new");
            assert_eq!(snapshot.credentials["a"].access, "a-renewed");
            assert_eq!(snapshot.credentials["b"].refresh.as_deref(), Some("r-b-renewed"));
            assert_eq!(snapshot.credentials["c"].access, "c-new");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_first_save_after_handoff_keeps_the_predecessors_last_renewal() {
        last_renewal(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_first_request_after_handoff_uses_the_predecessors_last_renewal() {
        last_renewal(true).await;
    }

    /// A save while another copy works beside this one takes the file's
    /// newer sign-in for an account only while this copy's is still the one
    /// its save holds (one signed in anew here as the file was read is never
    /// written over), and a sign-in made since with its whole row, never the
    /// old row's meters beside it (Astra's and Neon's third reviews,
    /// 2026-11-29, #10 and #4).
    #[test]
    fn an_overlapping_save_takes_a_newer_sign_in_only_over_its_own_and_whole() {
        let cred = |t: &str, lasts: i64| Credential { access: t.into(), refresh: Some(format!("r-{t}")), expires_at: Some(now() + lasts), account_id: None };
        let mut saved = Saved::default();
        for id in ["a", "b"] {
            let mut a = Account::new(id.into(), id.into(), Provider::Claude);
            a.login = 1;
            a.windows.push(crate::model::Window { name: "five_hour".into(), label: String::new(), used: 90.0, resets_at: Some(now() + 3600), models: vec![] });
            saved.accounts.push(a);
            saved.credentials.insert(id.into(), cred(&format!("{id}-old"), 600));
        }
        let s = Shared::new(saved.clone(), None, Upstreams::fake("http://127.0.0.1:9"), || {});
        let mut snapshot = saved.clone();
        // On disk: A renewed by the other copy; B signed in anew there (its
        // row the new sign-in's, its meters not yet read).
        let mut disk = saved.clone();
        disk.credentials.insert("a".into(), cred("a-renewed", 3600));
        disk.credentials.insert("b".into(), cred("b-new", 3600));
        let b = disk.accounts.iter_mut().find(|a| a.id == "b").unwrap();
        (b.login, b.email, b.windows) = (2, Some("pat@example.com".into()), Vec::new());
        // Meanwhile A was signed in anew here.
        s.pool.lock().unwrap().saved.credentials.insert("a".into(), cred("a-mine", 7200));
        s.adopt_newer(&disk, &mut snapshot);
        let p = s.pool.lock().unwrap();
        assert_eq!(p.saved.credentials["a"].access, "a-mine", "a sign-in made here written over by the file's");
        assert_eq!(snapshot.credentials["b"].access, "b-new");
        let row = snapshot.accounts.iter().find(|a| a.id == "b").unwrap();
        assert_eq!((row.login, row.email.as_deref(), row.windows.len()), (2, Some("pat@example.com"), 0), "the old sign-in's row written beside the new one");
        assert_eq!(p.account("b").unwrap().windows.len(), 0, "this copy kept the old sign-in's meters on the new one");
    }

    /// The same sign-in taken in twice with no email and no account named
    /// (in the vault as an upgrade handed it over, taken again by the next
    /// copy) is one account, never two sharing its refresh token (Astra's
    /// second review, 2026-11-28, #30).
    #[test]
    fn a_sign_in_taken_twice_is_one_account() {
        let s = Shared::new(Saved::default(), None, Upstreams::fake("http://127.0.0.1:9"), || {});
        let cred = Credential { access: "a".into(), refresh: Some("r".into()), expires_at: Some(now() + 3600), account_id: None };
        let said = || SignedInAs { email: None, plan: None, org: None, separate: true };
        let (first, ..) = s.take_sign_in(None, Account::new("n1".into(), "New".into(), Provider::Codex), cred.clone(), said(), |_| true).unwrap().unwrap();
        let until = now() + 600;
        s.pool.lock().unwrap().account_mut(&first).unwrap().refuse_all(until);
        let (second, _, again) = s.take_sign_in(None, Account::new("n2".into(), "New".into(), Provider::Codex), cred, said(), |_| true).unwrap().unwrap();
        assert_eq!(schedule::blocked_until(s.snapshot().account(&second).unwrap(), "codex", now()), Some(until), "the duplicate sign-in erased a refusal");
        assert_eq!((second, again), (first, true), "taken twice as two accounts");
        assert_eq!(s.snapshot().saved.accounts.len(), 1);
    }
}
