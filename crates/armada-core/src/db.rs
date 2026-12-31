//! Owner-only SQLite (WAL) durable store for Olo Agent Armada.
//!
//! Stores project-owned trees, agent manifests & live states, monotonic event
//! log, role-bound watch cursors, per-agent durable inboxes (with pinned items),
//! status boards, daemon jobs, resource slots, per-user view profiles, offline
//! notification queues, audit records, Token Manager accounts, and remote screens.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use olo_armada_proto::activity::{ActivityFind, act, activity_of};
use olo_armada_proto::{
    AgentManifest, AgentState, AgentView, ArmadaEvent, BoardEntry, BoardSection, DeliveryRoad, EventKind, InboxItem, InboxKind, JobRecord, KeptBecause, MessageEnvelope, QueuedNotification,
    RemoteScreenInfo, ResourceStats, SessionLineage, SlotInfo, TreeManifest, TreeSummary, UsageStats, UserIdentity, UserProfile, VaultItemSummary, WaitState, new_id, now_ms,
};
use olo_sync::Mutex;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use zeroize::Zeroizing;

#[path = "quota.rs"]
#[cfg_attr(not(test), expect(dead_code, reason = "Only fixtures select a managed run until Account Pool is available."))]
pub(crate) mod quota;

#[path = "handoff.rs"]
#[cfg_attr(not(test), expect(dead_code, reason = "Only private fixtures request an Account Pool handoff."))]
pub(crate) mod handoff;

use crate::vault::{KEY_FILE, VaultCrypto};
use crate::vault_store::{MoveReceipt, VaultError, snapshot_of};

pub mod pin_board;
pub mod replies;

/// How long a write waits for another connection's write to end (SQLite's busy timeout)
/// before it is refused, [`DbError::Busy`]: a bound the daemon keeps.
const BUSY_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("sqlite error: {0}")]
    Sql(#[source] rusqlite::Error),
    /// Another connection held the database's write lock longer than [`BUSY_WAIT`]
    /// (SQLite's `SQLITE_BUSY`): nothing was changed, and asking again will do. Refused as
    /// `busy` ([`DbError::refusal`]).
    #[error("Olo Agent Armada’s state on this host was held by another program for over {} s, and nothing was changed: try again", BUSY_WAIT.as_secs())]
    Busy,
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("already there: {0}")]
    Exists(String),
    #[error("The project changed. Export the manifest again before editing it.")]
    ProjectChanged,
    /// A comment's words given to an agent after the comment was edited or deleted: nothing was
    /// kept for the agent ([`EntryOf::comment`]).
    #[error("The comment was edited or deleted before it could be sent.")]
    CommentChanged,
    /// Something for an agent, or of its own, that has left the project since it was looked up.
    /// Nothing was kept, for it or for another agent of its name ([`EntryOf::for_agent`]).
    /// Refused as `agent_left`.
    #[error("The agent has left the project.")]
    AgentLeft,
    /// A comment on a pin has receipts, and isn't among the pin's comments as they are read: its
    /// row is damaged. A thread without it is never given as the whole one.
    #[error("Comment {0} can’t be read.")]
    CommentUnread(u64),
    #[error("Change the harness of {tree}/{handle} with `oa agent harness {tree} {handle} --cli {cli}` or Change Harness or Model… in the app")]
    HarnessChange { tree: String, handle: String, cli: &'static str },
}

impl From<rusqlite::Error> for DbError {
    fn from(e: rusqlite::Error) -> Self {
        match e.sqlite_error_code() {
            Some(rusqlite::ErrorCode::DatabaseBusy) => DbError::Busy,
            _ => DbError::Sql(e),
        }
    }
}

impl DbError {
    /// This error as a request's refusal, its code and its words: `busy` where another
    /// connection held the write lock too long ([`DbError::Busy`]: asking again will do),
    /// else `db_error`. (No app nor `oa`, of this build or before, reads `db_error` apart
    /// from any other code: each says the words, `oa` ending 1. An older one says `busy`
    /// as it says `db_error`.)
    pub fn refusal(&self) -> (String, String) {
        let code = match self {
            Self::Busy => "busy",
            Self::HarnessChange { .. } => "use_harness_change",
            Self::AgentLeft => "agent_left",
            _ => "db_error",
        };
        (code.to_owned(), self.to_string())
    }

    /// This error as the refusal of a request that had kept its change already, met since: as
    /// what is there now was read to answer with, or what became of it was to be kept too. It
    /// says so, and never `busy`, whose words are that nothing was changed and to ask again.
    pub fn refusal_once_kept(&self) -> (String, String) {
        let why = match self {
            Self::Busy => format!("Olo Agent Armada’s state on this host was held by another program for over {} s", BUSY_WAIT.as_secs()),
            e => e.to_string(),
        };
        ("db_error".to_owned(), format!("The change was made, but an error followed it: {why}"))
    }
}

#[cfg(test)]
thread_local! {
    /// How many of this thread's next reads of one agent fail, as a held database's do.
    pub(crate) static AGENT_READS_FAIL: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn check_harness_change(previous: &AgentManifest, new: &AgentManifest) -> Result<(), DbError> {
    if previous.cli == new.cli {
        return Ok(());
    }
    Err(DbError::HarnessChange { tree: new.tree_id.clone(), handle: new.handle.clone(), cli: new.cli.as_str() })
}

/// A job archived, and one not, as the jobs' indexes and their queries say it (the same
/// words, or SQLite uses neither index).
const JOB_ARCHIVED: &str = "json_valid(record_json) AND json_extract(record_json, '$.archived_at') IS NOT NULL";
const JOB_NOT_ARCHIVED: &str = "json_valid(record_json) AND json_extract(record_json, '$.archived_at') IS NULL";

/// The one way a transaction of the crate begins (`every_transaction_begins_through_write_tx`
/// reads the source for it): IMMEDIATE, the write lock taken as it begins, waited for up to
/// [`BUSY_WAIT`] where another connection holds it. Begun DEFERRED, as rusqlite's
/// `transaction()` begins one, a transaction that read and then wrote was refused at its
/// first write whenever another connection was writing, or had committed since its read
/// (`SQLITE_BUSY`, `SQLITE_BUSY_SNAPSHOT`): SQLite never waits to make a read a write, and
/// the busy timeout doesn't apply. (The old tree of terminals stayed "terminals" so.)
/// Nothing but the database's own work is done inside one: no file, no process, no event
/// told.
pub(crate) fn write_tx(c: &Connection) -> rusqlite::Result<Transaction<'_>> {
    Transaction::new_unchecked(c, TransactionBehavior::Immediate)
}

/// Something done of a pin, to be written ([`Db::append_pin_events`]).
pub struct PinEvent {
    pub kind: EventKind,
    pub agent_id: Option<String>,
    pub handle: Option<String>,
    pub summary: String,
    pub payload: serde_json::Value,
    /// Its number ([`PinCounted::to`](olo_armada_proto::activity::PinCounted::to)), one the pin
    /// has not had. What is done of its source says the pin's last instead, and this one only
    /// where no event of the pin is left that says one.
    pub to: u64,
    /// Each person's marks on it.
    pub marks: Vec<PinMark>,
}

/// A person's marks on what was done of a pin, kept with it till it is written: seen or not,
/// archived or not, kept unread or not, where given ([`Db::mark_activity`]); and whether they
/// looked at it on a row they keep unread ([`LOOKED`]).
#[derive(Clone, Debug, Default)]
pub struct PinMark {
    pub person: String,
    pub seen: Option<bool>,
    pub archived: Option<bool>,
    pub unread: Option<bool>,
    pub looked: bool,
}

/// `activity_marks.unread` where the person keeps an item unread and has looked at it since. It
/// is 1 till they look: the item is new either way, and its pin is only till then.
const LOOKED: i64 = 2;

/// Look, lock, look again: what `look` reads with no lock decides only whether the write
/// lock is taken ([`write_tx`]); where it is, `look` reads again under it, and what that
/// finds is what is done, whatever another connection wrote between. None where either
/// finds nothing to do: a read never waits on the write lock, nor holds it. (The
/// transaction, where one was begun, is rolled back as it is dropped.)
fn look_lock_look<T>(c: &Connection, look: impl Fn(&Connection) -> Result<Option<T>, DbError>) -> Result<Option<(Transaction<'_>, T)>, DbError> {
    if look(c)?.is_none() {
        return Ok(None);
    }
    let tx = write_tx(c)?;
    Ok(look(&tx)?.map(|found| (tx, found)))
}

/// What [`Db::settle_old_terminals`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OldTerminals {
    /// There was none as the app made it, or it is a project of its own already.
    None,
    /// It held terminals (or what a person keeps), and is named "Terminals" now.
    Named,
    /// It held nothing and is gone: its record and `cursors` cursors; the events and queued
    /// notices it had are left where they are, for retention to take.
    Gone { cursors: usize, events_left: i64, notices_left: i64 },
}

/// How archiving jobs went ([`Db::archive_jobs`]): each job as it is after and whether it
/// changed, or the first that can't be (its id, and its record where there is one).
pub type Archiving = Result<Vec<(JobRecord, bool)>, (String, Option<JobRecord>)>;

/// Pool of read-only SQLite WAL connections allowing concurrent reads while the single
/// writer connection executes writes.
struct ReaderPool {
    conns: Vec<Mutex<Connection>>,
    next: std::sync::atomic::AtomicUsize,
}

impl ReaderPool {
    fn open(path: &Path) -> Self {
        let mut conns = Vec::new();
        if path != Path::new(":memory:") && !path.as_os_str().is_empty() {
            let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
            for _ in 0..4 {
                let Ok(conn) = Connection::open_with_flags(path, flags) else { break };
                let _ = conn.busy_timeout(BUSY_WAIT);
                let _ = conn.pragma_update(None, "query_only", "ON");
                let _ = conn.pragma_update(None, "cache_size", -32000i64);
                let _ = conn.pragma_update(None, "temp_store", "MEMORY");
                let _ = conn.pragma_update(None, "mmap_size", 67_108_864i64);
                conns.push(Mutex::new(conn));
            }
        }
        Self { conns, next: std::sync::atomic::AtomicUsize::new(0) }
    }

    fn acquire(&self) -> Option<olo_sync::MutexGuard<'_, Connection>> {
        let len = self.conns.len();
        if len == 0 {
            return None;
        }
        let start = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % len;
        // Prefer an uncontended reader connection before blocking.
        for offset in 0..len {
            let idx = (start + offset) % len;
            if let Ok(guard) = self.conns[idx].try_lock() {
                return Some(guard);
            }
        }
        Some(self.conns[start].lock().unwrap_or_else(|e| e.into_inner()))
    }
}

pub struct Db {
    path: PathBuf,
    conn: Mutex<Connection>,
    /// IDs reserved for replies still being written, grouped by recipient.
    notifying: Mutex<HashMap<String, HashSet<i64>>>,
    /// Concurrent WAL read-only connections (declared before `open` so every SQLite handle
    /// closes before `open_dbs::Open` drops in tests).
    readers: ReaderPool,
    /// In-memory pinned inbox counts keyed by `(tree_id, handle)`, kept in sync on every
    /// pinned inbox mutation so `to_agent_view` never runs an N+1 COUNT query.
    pinned_inbox: Mutex<HashMap<(String, String), usize>>,
    /// Monotonic generation bumped on every inbox mutation for monitor fast-skip checks.
    inbox_gen: std::sync::atomic::AtomicU64,
    /// Monotonic generation bumped on every tree or agent structural mutation (for HelmPreview
    /// tile authorization caching).
    tree_version: std::sync::atomic::AtomicU64,
    /// The next answer or push of pins' threads, taken under `conn`'s lock
    /// ([`Db::pin_threads`]).
    threads_said: std::sync::atomic::AtomicU64,
    /// Monotonic per-agent version bumped on every agent record write.
    agent_version_seq: std::sync::atomic::AtomicU64,
    agent_versions: Mutex<HashMap<(String, String), u64>>,
    /// In-memory map of agents currently in `AgentState::WaitingApproval(b)` -> `b.approval_id`,
    /// kept in sync on every agent write so `PtyInput` skips DB queries in steady state.
    standing_approvals: Mutex<HashMap<(String, String), String>>,
    /// In-memory set of `daemon_meta` keys matching `codex_filter_handover/*` so `PtyInput`
    /// skips DB queries when no Codex content-filter handover episode is active.
    codex_filter_keys: Mutex<HashSet<String>>,
    /// In-memory set of `daemon_meta` keys matching `keep_going/*` so `PtyInput` skips DB
    /// queries even on the first keystroke to an agent without persisted Keep It Going state.
    keep_going_keys: Mutex<HashSet<String>>,
    #[cfg(test)]
    force_writer_reads: std::sync::atomic::AtomicBool,
    /// The time the last agent was saved at: each save's is later than the last (two in one
    /// millisecond had one time, and which was newer couldn't be told).
    last_saved: std::sync::atomic::AtomicI64,
    account_holds: std::sync::OnceLock<()>,
    /// Where an older database's one reading for Activity stands ([`Db::fill_activity_step`]):
    /// the first event it read, the next to read, and the last there was as its columns were
    /// made. All 0 where there is none to read (a new database, or one read whole).
    fill_first: std::sync::atomic::AtomicI64,
    fill_next: std::sync::atomic::AtomicI64,
    fill_end: std::sync::atomic::AtomicI64,
    /// The events still to be given their words for a search of Activity
    /// ([`Db::fill_activity_text_step`]): ranges of seqs, newest first, as kept in
    /// `daemon_meta`; and how many seqs they spanned when they were begun ([`TEXT_OF`]: how
    /// far the filling has come is said against it).
    text_todo: std::sync::Mutex<Vec<(i64, i64)>>,
    /// Counts of the events past a list's reach ([`Db::activity_older`]).
    older: std::sync::Mutex<Older>,
    text_of: std::sync::atomic::AtomicI64,
    /// Told of every event appended (its tree and agent) once it is written and the
    /// database's lock let go: the waits and watches it may be news to are woken by it,
    /// whatever road made it (an agent's look, a job, a pin's change). ARMADA-HOST-5: a job's
    /// end and a pin's change, appended where `emit` wasn't, woke no `oa watch`.
    appended: std::sync::OnceLock<Appended>,
    /// What each tree's retention takes its events in.
    retention: std::sync::OnceLock<Retention>,
    /// In a test, this database counted open till its connection has closed (the last field:
    /// dropped after `conn`). [`open_dbs`].
    #[cfg(test)]
    open: open_dbs::Open,
}

/// A socket reply holds at most 200 IDs. The rows stay unread on disk
/// until the app confirms receipt, or the reply reaches a legacy
/// client socket. No database lock spans the exchange.
pub(crate) struct NoticeBatch<'a> {
    db: &'a Db,
    user: String,
    ids: Vec<i64>,
}

impl NoticeBatch<'_> {
    pub(crate) fn reserve(&mut self, user: &str) -> Result<Vec<QueuedNotification>, DbError> {
        // Serialize selection and reservation with the other readers and
        // delivery marks. Another request can take the next page meanwhile.
        let c = self.db.conn.lock().unwrap();
        let busy = self.db.notifying.lock().unwrap().get(user).map(serde_json::to_string).transpose()?;
        let mut stmt = c.prepare_cached(
            "SELECT id, ts, tree_id, handle, title, body, urgent FROM notifications
             WHERE user_handle = ?1 AND delivered = 0 AND id NOT IN (SELECT value FROM json_each(?2))
             ORDER BY id ASC LIMIT 200",
        )?;
        let items = stmt
            .query_map(params![user, busy], |r| {
                Ok(QueuedNotification { id: r.get::<_, i64>(0)? as u64, ts: r.get(1)?, tree_id: r.get(2)?, handle: r.get(3)?, title: r.get(4)?, body: r.get(5)?, urgent: r.get::<_, i64>(6)? != 0 })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        if !items.is_empty() {
            self.user = user.to_owned();
            self.ids = items.iter().map(|n| n.id as i64).collect();
            self.db.notifying.lock().unwrap().entry(self.user.clone()).or_default().extend(self.ids.iter().copied());
        }
        Ok(items)
    }

    pub(crate) fn matches(&self, items: &[QueuedNotification]) -> bool {
        !self.ids.is_empty() && self.ids.iter().copied().eq(items.iter().map(|item| item.id as i64))
    }

    pub(crate) fn received_by(&self, user: &str, ids: &[u64]) -> bool {
        self.user == user && !self.ids.is_empty() && self.ids.iter().map(|id| *id as u64).eq(ids.iter().copied())
    }

    pub(crate) fn delivered(self) -> Result<(), DbError> {
        if !self.ids.is_empty() {
            // An earlier page can still be in flight or have failed.
            let ids = serde_json::to_string(&self.ids)?;
            self.db
                .conn
                .lock()
                .unwrap()
                .execute("UPDATE notifications SET delivered = 1 WHERE user_handle = ?1 AND delivered = 0 AND id IN (SELECT value FROM json_each(?2))", params![self.user, ids])?;
        }
        Ok(())
    }
}

impl Drop for NoticeBatch<'_> {
    fn drop(&mut self) {
        if self.ids.is_empty() {
            return;
        }
        let mut pending = self.db.notifying.lock().unwrap();
        if let Some(held) = pending.get_mut(&self.user) {
            for id in &self.ids {
                held.remove(id);
            }
            if held.is_empty() {
                pending.remove(&self.user);
            }
        }
    }
}

/// The databases open in a test's process, each till its connection has closed: what a test
/// that opens a state again after an engine on it ends waits for (`engine::tests::ended`).
/// An engine's last hold is often let go on a thread of its own, which then closes its
/// database: a test that opened the next engine on the same file as that close ran stopped
/// the whole process, every database in it waiting for good. SQLite 3.51.1 takes its two
/// locks of a file in two orders: its last connection's close holds the file's lock and asks
/// the process's (`unixLock`, by `unixIsSharingShmNode`), and an open of the same file holds
/// the process's and asks the file's (`findReusableFd`). 1 run of the core's suite in 18
/// beside another, 2026-12-09. The daemon opens its database once, so only tests meet it.
#[cfg(test)]
pub(crate) mod open_dbs {
    use std::collections::HashSet;
    use std::sync::Mutex;

    static OPEN: Mutex<Option<HashSet<u64>>> = Mutex::new(None);

    /// One database's place in [`OPEN`], let go as it drops.
    pub(crate) struct Open(pub(crate) u64);

    impl Open {
        pub(super) fn new() -> Open {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            OPEN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().insert(id);
            Open(id)
        }
    }

    impl Drop for Open {
        fn drop(&mut self) {
            if let Some(open) = OPEN.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                open.remove(&self.0);
            }
        }
    }

    /// Whether database `id` ([`super::Db::open_id`]) has yet to close its connection.
    pub(crate) fn is_open(id: u64) -> bool {
        OPEN.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|open| open.contains(&id))
    }
}

/// What is told of every event appended ([`Db::on_appended`]): its tree and its agent.
type Appended = Box<dyn Fn(&str, Option<&str>) + Send + Sync>;
/// What a tree's retention takes its events in ([`Db::on_retention`]): told the tree, and given
/// what takes them, to do once. That says whether any went.
type Retention = Box<dyn Fn(&str, &mut dyn FnMut() -> bool) + Send + Sync>;
/// `daemon_meta`'s key, before a handle, that says the account's Activity marks were
/// carried over to that person of this computer ([`Db::carry_marks`]).
const MARKS_CARRIED: &str = "activity_marks_carried:";

/// Where agent `handle` of `tree_id` keeps its asks for the person with a pin
/// (`daemon_meta`): the times of its latest, on the engine's clock, apart from its pins, so
/// that a pin removed and set again doesn't begin its count again (`pin_asks_often`). They
/// go with the agent ([`forget_agent`]).
pub(crate) fn pin_asks_key(tree_id: &str, handle: &str) -> String {
    format!("pin-asks/{tree_id}/{handle}")
}

pub(crate) fn clear_choice_key(agent_id: &str) -> String {
    format!("claude-clear/{agent_id}")
}

/// `daemon_meta`'s keys for an older database's reading for Activity ([`Db::fill_activity_step`]):
/// a database whose `FILL_NEXT` is there is not yet read whole, never listed as if it were.
const FILL_FIRST: &str = "activity_fill_first";
const FILL_NEXT: &str = "activity_fill_next";
const FILL_END: &str = "activity_fill_end";
/// The first event a host that predates the writer flag appended since the last
/// check. Its sequence still orders the events when the clock has changed.
const FILL_LATE: &str = "activity_fill_late";

/// Events read for Activity in one of the reading's steps ([`Db::fill_activity_step`]): one
/// transaction, the database's lock held for it alone.
pub const FILL_BATCH: u64 = 2_000;

/// `daemon_meta`'s keys for the words a search of Activity reads (`activity_text`,
/// [`Db::activity_find_step`]): the ranges of events still to be given theirs, newest
/// first, as JSON ([`Db::fill_activity_text_step`]); and the newest event there was as a
/// build that writes them last opened the database. Every listed event that build writes
/// after it has its words, so what is between it and the newest at the next opening was
/// written by a build before (an update undone, then made again) and is filled then.
const TEXT_TODO: &str = "activity_text_todo";
const TEXT_CHECKED: &str = "activity_text_checked";
/// How many seqs the ranges to do spanned when they were begun ([`TEXT_TODO`]): how far
/// the filling has come is said against it, from one start to the next.
const TEXT_OF: &str = "activity_text_of";

/// How many items there are of an act, of an agent, by a who that isn't one (the name the
/// words stored for searching have; empty where they have none, or an agent's handle is it).
/// Keep each writer's ID in the key across changes of agent.
pub type ActCounts = HashMap<(String, Option<String>, String, Option<String>), u32>;

/// What [`Db::count_activity_older`] counted, of each tree, for everyone and of what each
/// person archived: up to which seq, and how many. Kept till one of the events counted changes
/// ([`Db::forget_older`]); what is written since is newer than all of them, and is added.
#[derive(Default)]
struct Older {
    of: HashMap<OlderOf, (u64, ActCounts)>,
    /// The counts under way, each by a number of its own.
    under_way: HashMap<u64, OlderCount>,
    last: u64,
    /// What is being counted now by a thread, by the tree and the person it is for.
    counting: std::collections::HashSet<OlderOf>,
}

/// Whose older items are counted: a tree's, all of them or those a person archived.
type OlderOf = (String, Option<String>);

/// A count of older items under way: whose, up to which seq it has read (or is reading), and
/// whether one of those changed since. What changes past there is read as it is by then.
struct OlderCount {
    of: OlderOf,
    to: u64,
    spoiled: bool,
}

/// Listed events one read of [`Db::count_older`] counts, its connection given back between.
const OLDER_STEP: i64 = 10_000;

/// The acts a list of Activity reaches ([`LISTED`]), each.
const LISTED_ACTS: [&str; 6] = [act::FILE, act::PIN, act::WANTS, act::AGENT, act::JOB, act::PEOPLE];

/// How many seqs `ranges` span.
fn spanned(ranges: &[(i64, i64)]) -> i64 {
    ranges.iter().map(|(lo, hi)| (hi - lo + 1).max(0)).sum()
}

/// Before December 7, a terminal could save its last screen lines in
/// an exit event without saying what kind of process had ended. Record
/// only the Activity classification while the original terminal ID
/// still exists. Watch keeps the original event and its words.
const TERMINAL_EXIT: &str = "terminal_exit";

fn classify_terminal_exits(c: &Connection) -> rusqlite::Result<()> {
    let mut terminals = c.prepare(
        "SELECT tree_id, agent_id FROM agents
         WHERE agent_id <> '' AND json_valid(manifest_json) AND json_valid(lineage_json) AND json_type(lineage_json) = 'object'
           AND json_extract(manifest_json, '$.role') = ?1
           AND json_extract(manifest_json, '$.cli') = 'command'
           AND coalesce(json_type(lineage_json, '$.opened_by_person'), 'true') = 'true'",
    )?;
    let mut mark = c.prepare(
        "UPDATE events INDEXED BY idx_events_agent_seq SET act = ?4, act_key = NULL
         WHERE tree_id = ?1 AND agent_id = ?2 AND kind = ?3
           AND (act IS NULL OR act = 'agent') AND json_valid(payload_json)
           AND json_type(payload_json,'$.terminal') IS NULL",
    )?;
    let exit = serde_json::to_string(&EventKind::AgentExited).unwrap_or_default();
    for pair in terminals.query_map(params![olo_armada_proto::TERMINAL_ROLE], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (tree, id) = pair?;
        mark.execute(params![tree, id, exit, TERMINAL_EXIT])?;
    }
    Ok(())
}

/// The table of the words a search of Activity reads, made where there is none, and the
/// events still to be given theirs ([`TEXT_TODO`]): every event of a database made before it
/// (newest first, by a thread once the daemon answers: [`Db::fill_activity_text_step`]), and
/// those written since this build last opened it by a build before (none of a new one); and
/// how many seqs they spanned when they were begun ([`TEXT_OF`]).
fn init_activity_text(c: &Connection) -> Result<(Vec<(i64, i64)>, i64), DbError> {
    let made = !c.prepare("SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'activity_text'")?.exists([])?;
    let tx = write_tx(c)?;
    // (Its words go with their event, whatever removes it: a tree's retention, a test. A
    // build before knows no such table, and the trigger takes its words for it too.)
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS activity_text (
            seq INTEGER PRIMARY KEY,
            tree_id TEXT NOT NULL,
            who TEXT NOT NULL,
            who_key TEXT NOT NULL,
            words TEXT NOT NULL
        );
        CREATE TRIGGER IF NOT EXISTS activity_text_go AFTER DELETE ON events
            BEGIN DELETE FROM activity_text WHERE seq = OLD.seq; END;",
    )?;
    let meta = |key: &str| -> rusqlite::Result<Option<String>> { tx.query_row("SELECT value FROM daemon_meta WHERE key = ?1", params![key], |r| r.get(0)).optional() };
    let mut todo: Vec<(i64, i64)> = if made { Vec::new() } else { meta(TEXT_TODO)?.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default() };
    let mut of = if todo.is_empty() { 0 } else { meta(TEXT_OF)?.and_then(|v| v.parse::<i64>().ok()).unwrap_or(0).max(spanned(&todo)) };
    // (Each its own query: as one, SQLite reads a whole index for them.)
    let first: Option<i64> = tx.query_row("SELECT MIN(seq) FROM events", [], |r| r.get(0))?;
    let last: Option<i64> = tx.query_row("SELECT MAX(seq) FROM events", [], |r| r.get(0))?;
    let late = meta(FILL_LATE)?.and_then(|v| v.parse::<i64>().ok());
    if late.is_some() || meta(FILL_NEXT)?.is_some() {
        classify_terminal_exits(&tx)?;
    }
    if late.is_some() {
        tx.execute("DELETE FROM daemon_meta WHERE key = ?1", params![FILL_LATE])?;
    }
    if let (Some(first), Some(last)) = (first, last) {
        let mut checked = if made { None } else { meta(TEXT_CHECKED)?.and_then(|v| v.parse::<i64>().ok()) };
        if let Some(start) = late.map(|seq| seq.max(first)).filter(|&seq| seq <= last) {
            // A previous read may still be in progress. Keep its place and
            // extend its end to cover writes since the interruption.
            for key in [FILL_FIRST, FILL_NEXT] {
                tx.execute("INSERT OR IGNORE INTO daemon_meta(key, value) VALUES(?1, ?2)", params![key, start.to_string()])?;
            }
            tx.execute("INSERT INTO daemon_meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value", params![FILL_END, last.to_string()])?;
            // An intermediate release may have checked for searchable words
            // before the event had a classification. Cover that gap once.
            if checked.is_some_and(|seq| seq >= start) {
                checked = Some(start - 1);
                let before = spanned(&todo);
                todo.retain_mut(|(lo, hi)| {
                    *hi = (*hi).min(start - 1);
                    *lo <= *hi
                });
                of -= before - spanned(&todo);
            }
        }
        let from = checked.map_or(first, |c| c + 1).max(first);
        if from <= last {
            todo.insert(0, (from, last));
            of += last - from + 1;
        }
    }
    tx.execute("INSERT INTO daemon_meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value", params![TEXT_CHECKED, last.unwrap_or(0).to_string()])?;
    for (key, value) in [(TEXT_TODO, serde_json::to_string(&todo)?), (TEXT_OF, of.to_string())] {
        tx.execute("INSERT INTO daemon_meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value", params![key, value])?;
    }
    tx.commit()?;
    Ok((todo, of))
}

/// A pin's run as its newest event leaves it: whether that is a change (else the pin made or
/// removed, which a change after begins a run again), the run's count so far, where it
/// began, and who made its changes alone from where (none where that event's were more
/// than one's).
#[derive(Clone, Debug)]
struct RunStands {
    change: bool,
    n: i64,
    from: i64,
    by: Option<String>,
    by_from: i64,
}

/// What [`RunStands`] is read from, by [`run_stands`].
const RUN_STANDS: &str = "act, COALESCE(act_n, 0), COALESCE(act_from, seq), act_by, COALESCE(act_by_from, seq)";

fn run_stands(r: &rusqlite::Row<'_>) -> rusqlite::Result<RunStands> {
    Ok(RunStands { change: r.get::<_, String>(0)? == act::PIN_CHANGED, n: r.get(1)?, from: r.get(2)?, by: r.get(3)?, by_from: r.get(4)? })
}

/// A pin change of `handle` (or the person its `payload` names) with `payload`, after the run
/// it follows stands as `before`: the run as it leaves it (`from` and `by_from` none where
/// they begin with it).
struct RunAfter {
    n: i64,
    from: Option<i64>,
    by: Option<String>,
    by_from: Option<i64>,
}

fn run_after(before: Option<&RunStands>, handle: Option<&str>, payload: &serde_json::Value) -> RunAfter {
    let count = payload.get("count").and_then(|v| v.as_i64()).unwrap_or(1).max(1);
    let me = handle.or_else(|| payload.get("by_person").and_then(|v| v.as_str())).filter(|w| !w.is_empty());
    let alone = payload.get("by_others_too").and_then(|v| v.as_bool()) != Some(true);
    let by = me.filter(|_| alone).map(str::to_owned);
    match before.filter(|b| b.change) {
        Some(b) => {
            let by_from = (by.is_some() && b.by == by).then_some(b.by_from);
            RunAfter { n: b.n + count, from: Some(b.from), by, by_from }
        }
        None => RunAfter { n: count, from: None, by, by_from: None },
    }
}

/// What a reading for Activity carries from one step to the next: each pin's run as it stands
/// ([`RunStands`]; read from the database where a step finds a pin it hasn't, as in a reading
/// a later start goes on with).
#[derive(Default)]
pub struct FillState {
    runs: HashMap<(String, String), RunStands>,
}

/// Persisted encrypted Passwords Vault item row (metadata + XChaCha20-Poly1305 ciphertext).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct StoredVaultItem {
    pub summary: VaultItemSummary,
    pub sealed_fields: Vec<u8>,
    /// The agent that added it, by its id (none: a person, or a daemon from before this
    /// was kept): it may remove it, as a person may.
    pub created_by_agent: Option<String>,
}

/// Persisted full agent row (manifest + live state + lineage + telemetry).
#[derive(Clone, Debug)]
pub struct StoredAgent {
    pub agent_id: String,
    pub manifest: AgentManifest,
    pub state: AgentState,
    pub wait_state: WaitState,
    pub status_note: Option<String>,
    pub lineage: SessionLineage,
    pub usage: UsageStats,
    pub resources: ResourceStats,
    pub last_message: Option<String>,
    pub updated_at: i64,
    /// What auto mode's check refused it this turn, kept over a daemon's update (its own
    /// column: a build before reads the columns it names, and doesn't know this one).
    /// Written by [`Db::change_refused`] alone: a whole record saved back from a read
    /// made before a refusal came (a look's) would lose it, or bring one cleared back.
    pub refused: Option<olo_armada_proto::AutoModeRefused>,
    pub codex_wait_menu_dismissals: u64,
    pub codex_rate_limit_keeps: u64,
}

impl Db {
    /// Open or create the SQLite WAL database with strict owner-only permissions (`0700`/`0600`).
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DbError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
        let conn = Connection::open(&path)?;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        // (The core's own tests don't wait for the disk: at `NORMAL`, each new database was
        // synced six times. `OFF` comes first because the change to WAL syncs too.)
        if cfg!(test) {
            conn.pragma_update(None, "synchronous", "OFF")?;
        }
        conn.pragma_update(None, "journal_mode", "WAL")?;
        if !cfg!(test) {
            conn.pragma_update(None, "synchronous", "NORMAL")?;
        }
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "cache_size", -32000i64)?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        conn.pragma_update(None, "mmap_size", 67_108_864i64)?;
        conn.busy_timeout(BUSY_WAIT)?;
        init_schema(&conn)?;
        identify_older_logs(&conn)?;
        let (text_todo, text_of) = init_activity_text(&conn)?;
        replies::init_messages(&conn)?;
        // (Where another connection held the write lock past BUSY_WAIT: said in the log, and
        // the start goes on. The next start forgets them, and a name marked so is forgotten
        // as it is used again, `put_agent`: nothing of the old one's is taken up meanwhile.)
        if let Err(e) = forget_marked_pruned(&conn) {
            tracing::warn!(error = %e, "agents a build from before marked pruned weren't forgotten now: the next start forgets them");
        }
        // (From the latest time already saved: a clock set back before the daemon started
        // again gave its first saves times older than what an app was showing.)
        let last_saved: i64 = conn.query_row("SELECT COALESCE(MAX(updated_at), 0) FROM agents", [], |r| r.get(0))?;
        let pinned_inbox = load_pinned_inbox_counts(&conn)?;
        let standing_approvals = load_standing_approvals(&conn)?;
        let codex_filter_keys = load_codex_filter_keys(&conn)?;
        let keep_going_keys = load_keep_going_keys(&conn)?;
        let meta = |key: &str| -> rusqlite::Result<i64> {
            Ok(conn.query_row("SELECT value FROM daemon_meta WHERE key = ?1", params![key], |r| r.get::<_, String>(0)).optional()?.and_then(|v| v.parse().ok()).unwrap_or(0))
        };
        let (fill_first, fill_next, fill_end) = (meta(FILL_FIRST)?, meta(FILL_NEXT)?, meta(FILL_END)?);
        // A project can include programs with no account worker. See
        // existing and newer journals before the first inbox or job.
        let account_holds = std::sync::OnceLock::new();
        if conn.prepare("SELECT 1 FROM sqlite_schema WHERE name GLOB 'account_handoff_v*' OR name GLOB 'account_hold_v*' OR name GLOB 'account_repair_v*'")?.exists([])? {
            let _ = account_holds.set(());
        }
        let readers = ReaderPool::open(&path);
        let at = std::sync::atomic::AtomicI64::new;
        Ok(Self {
            path,
            conn: Mutex::new(conn),
            readers,
            notifying: Mutex::new(HashMap::new()),
            pinned_inbox: Mutex::new(pinned_inbox),
            inbox_gen: std::sync::atomic::AtomicU64::new(1),
            tree_version: std::sync::atomic::AtomicU64::new(1),
            threads_said: std::sync::atomic::AtomicU64::new(1),
            agent_version_seq: std::sync::atomic::AtomicU64::new(1),
            agent_versions: Mutex::new(HashMap::new()),
            standing_approvals: Mutex::new(standing_approvals),
            codex_filter_keys: Mutex::new(codex_filter_keys),
            keep_going_keys: Mutex::new(keep_going_keys),
            #[cfg(test)]
            force_writer_reads: std::sync::atomic::AtomicBool::new(false),
            last_saved: at(last_saved),
            account_holds,
            fill_first: at(fill_first),
            fill_next: at(fill_next),
            fill_end: at(fill_end),
            text_of: at(text_of),
            text_todo: std::sync::Mutex::new(text_todo),
            older: Default::default(),
            appended: std::sync::OnceLock::new(),
            retention: std::sync::OnceLock::new(),
            #[cfg(test)]
            open: open_dbs::Open::new(),
        })
    }

    /// Every connection of the reader pool, kept busy for as long as this is held.
    #[cfg(test)]
    pub(crate) fn hold_readers(&self) -> Vec<olo_sync::MutexGuard<'_, Connection>> {
        self.readers.conns.iter().map(|conn| conn.lock().unwrap()).collect()
    }

    /// Acquires a read-only WAL connection from the reader pool when available, falling back
    /// to the writer connection (or always using the writer after `with_conn` in tests so
    /// SQLite hooks installed on `self.conn` remain observable).
    fn read_conn(&self) -> olo_sync::MutexGuard<'_, Connection> {
        #[cfg(test)]
        if self.force_writer_reads.load(std::sync::atomic::Ordering::Relaxed) {
            return self.conn.lock().unwrap_or_else(|e| e.into_inner());
        }
        self.readers.acquire().unwrap_or_else(|| self.conn.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub(crate) fn inbox_gen(&self) -> u64 {
        self.inbox_gen.load(std::sync::atomic::Ordering::Acquire)
    }

    fn bump_inbox_gen(&self) {
        self.inbox_gen.fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn tree_version(&self) -> u64 {
        self.tree_version.load(std::sync::atomic::Ordering::Acquire)
    }

    fn bump_tree_version(&self) {
        self.tree_version.fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn standing_approval(&self, tree: &str, handle: &str) -> Option<String> {
        self.standing_approvals.lock().unwrap_or_else(|e| e.into_inner()).get(&(tree.to_owned(), handle.to_owned())).cloned()
    }

    fn sync_standing_approval(&self, tree: &str, handle: &str, state: &AgentState) {
        let mut map = self.standing_approvals.lock().unwrap_or_else(|e| e.into_inner());
        let key = (tree.to_owned(), handle.to_owned());
        match state {
            AgentState::WaitingApproval(b) => {
                map.insert(key, b.approval_id.clone());
            }
            _ => {
                map.remove(&key);
            }
        }
    }

    pub(crate) fn has_codex_filter_key(&self, key: &str) -> bool {
        self.codex_filter_keys.lock().unwrap_or_else(|e| e.into_inner()).contains(key)
    }

    pub(crate) fn has_keep_going_key(&self, key: &str) -> bool {
        self.keep_going_keys.lock().unwrap_or_else(|e| e.into_inner()).contains(key)
    }

    pub(crate) fn agent_version(&self, tree: &str, handle: &str) -> u64 {
        self.agent_versions.lock().unwrap_or_else(|e| e.into_inner()).get(&(tree.to_owned(), handle.to_owned())).copied().unwrap_or(0)
    }

    fn bump_agent_version(&self, tree: &str, handle: &str) -> u64 {
        let next = self.agent_version_seq.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.agent_versions.lock().unwrap_or_else(|e| e.into_inner()).insert((tree.to_owned(), handle.to_owned()), next);
        next
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Its place among the databases open in a test's process ([`open_dbs`]).
    #[cfg(test)]
    pub(crate) fn open_id(&self) -> u64 {
        self.open.0
    }

    // ---- Daemon metadata ----

    pub fn get_meta(&self, key: &str) -> Result<Option<String>, DbError> {
        let c = self.read_conn();
        Ok(c.query_row("SELECT value FROM daemon_meta WHERE key = ?1", params![key], |r| r.get(0)).optional()?)
    }

    /// The account's Activity marks (`account`'s) carried over to `handle`, a person of
    /// this computer, the first time their app is used: once, kept in `daemon_meta`, and
    /// only where `handle` has none of its own (a person who came through SSH by that name
    /// has; theirs are kept as they are). Whether any were.
    pub fn carry_marks(&self, account: &str, handle: &str) -> Result<bool, DbError> {
        let key = format!("{MARKS_CARRIED}{handle}");
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        // (Not carried yet: whether `handle` has marks of their own.)
        let look = |c: &Connection| -> Result<Option<bool>, DbError> {
            if c.query_row("SELECT 1 FROM daemon_meta WHERE key = ?1", params![key], |_| Ok(())).optional()?.is_some() {
                return Ok(None);
            }
            Ok(Some(c.query_row("SELECT 1 FROM activity_marks WHERE person = ?1 LIMIT 1", params![handle], |_| Ok(())).optional()?.is_some()))
        };
        let Some((tx, own)) = look_lock_look(&c, look)? else { return Ok(false) };
        let carried = if own {
            0
        } else {
            tx.execute(
                "INSERT OR IGNORE INTO activity_marks(seq, person, tree_id, seen_at, archived, unread) SELECT seq, ?2, tree_id, seen_at, archived, unread FROM activity_marks WHERE person = ?1",
                params![account, handle],
            )?
        };
        tx.execute("INSERT INTO daemon_meta(key, value) VALUES(?1, ?2)", params![key, if own { "own" } else { "carried" }])?;
        tx.commit()?;
        if carried > 0 {
            self.forget_older(0, |_, person| person == Some(handle));
        }
        Ok(carried > 0)
    }

    /// One more than the count kept as `key` (none: 0), and kept before it is given.
    pub fn count_meta(&self, key: &str) -> Result<u64, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = write_tx(&c)?;
        let count: i64 =
            tx.query_row("INSERT INTO daemon_meta(key, value) VALUES(?1, 1) ON CONFLICT(key) DO UPDATE SET value = CAST(value AS INTEGER) + 1 RETURNING CAST(value AS INTEGER)", params![key], |r| {
                r.get(0)
            })?;
        tx.commit()?;
        Ok(count as u64)
    }

    pub(crate) fn set_meta_if_absent(&self, key: &str, value: &str) -> Result<bool, DbError> {
        let c = self.conn.lock().unwrap();
        Ok(c.execute("INSERT INTO daemon_meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO NOTHING", params![key, value])? == 1)
    }

    pub fn set_meta(&self, key: &str, value: Option<&str>) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap();
        match value {
            Some(v) => {
                c.execute("INSERT INTO daemon_meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![key, v])?;
            }
            None => {
                c.execute("DELETE FROM daemon_meta WHERE key = ?1", params![key])?;
            }
        }
        if key.starts_with("codex_filter_handover/") {
            let mut set = self.codex_filter_keys.lock().unwrap_or_else(|e| e.into_inner());
            if value.is_some() {
                set.insert(key.to_owned());
            } else {
                set.remove(key);
            }
        } else if key.starts_with("keep_going/") {
            let mut set = self.keep_going_keys.lock().unwrap_or_else(|e| e.into_inner());
            if value.is_some() {
                set.insert(key.to_owned());
            } else {
                set.remove(key);
            }
        }
        Ok(())
    }

    // ---- Trees ----

    pub fn upsert_tree(&self, manifest: &TreeManifest) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap();
        let res = Self::write_tree(&c, manifest);
        if res.is_ok() {
            self.bump_tree_version();
        }
        res
    }

    /// [`Self::upsert_tree`] for a manifest a person applied, its accent colour as the
    /// manifest asked: `Some(None)` clears it, and where it named none, the project keeps the
    /// colour it has as it is written, read under the same lock. (Read before the manifest
    /// waited for its agents' runs, a colour set or cleared meanwhile from another connection
    /// was written over.)
    pub fn upsert_tree_as_asked(&self, manifest: &TreeManifest, accent: Option<Option<&str>>) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap();
        let accent = match accent {
            Some(asked) => asked.map(str::to_owned),
            None => {
                let stored: Option<String> = c.query_row("SELECT manifest_json FROM trees WHERE tree_id = ?1", params![manifest.tree_id], |r| r.get(0)).optional()?;
                stored.map(|json| serde_json::from_str::<TreeManifest>(&json)).transpose()?.and_then(|tree| tree.accent)
            }
        };
        let res = Self::write_tree(&c, &TreeManifest { accent, ..manifest.clone() });
        if res.is_ok() {
            self.bump_tree_version();
        }
        res
    }

    fn write_tree(c: &Connection, manifest: &TreeManifest) -> Result<(), DbError> {
        let json = serde_json::to_string(manifest)?;
        c.execute(
            "INSERT INTO trees(tree_id, name, root_cwd, manifest_json, updated_at) VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(tree_id) DO UPDATE SET name=excluded.name, root_cwd=excluded.root_cwd, manifest_json=excluded.manifest_json, updated_at=excluded.updated_at",
            params![manifest.tree_id, manifest.name, manifest.root_cwd, json, now_ms()],
        )?;
        Ok(())
    }

    /// A project made, named `name` (as [`olo_armada_proto::project::checked_name`] kept
    /// it) in `root_cwd`, its id made from its name ([`olo_armada_proto::project::project_id`])
    /// among the ids there: looked at and written under one lock, so two made at once can't
    /// take one name or one id. Its accent colour `accent` (as
    /// [`olo_armada_proto::project::accent_after`] kept it). Its id; [`DbError::Exists`] where
    /// another has its name.
    pub fn create_project(&self, name: &str, root_cwd: &str, accent: Option<&str>) -> Result<String, DbError> {
        let now = now_ms();
        let c = self.conn.lock().unwrap();
        let there: Vec<(String, String)> = c.prepare("SELECT tree_id, name FROM trees")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
        let key = olo_armada_proto::project::name_key(name);
        if let Some((_, other)) = there.iter().find(|(_, n)| olo_armada_proto::project::name_key(n) == key) {
            return Err(DbError::Exists(other.clone()));
        }
        // (Nor an id anything still names: a project made with the id of one gone (the old
        // terminals, whose events are kept) would have its history shown as its own.)
        // (Read once, every id named anywhere: an error is said, never taken as every id
        // used, which would look for a free one for good.)
        let tables = [
            "trees",
            "agents",
            "events",
            "notifications",
            "inbox",
            "pins",
            "deliveries",
            "board",
            "jobs",
            "vault_items",
            "vault_grants",
            "vault_became_shared",
            "cursors",
            "activity_marks",
            "replies",
            "left_messages",
        ];
        let mut named = tables.iter().chain(&pin_board::OF_PROJECTS).map(|table| format!("SELECT tree_id FROM {table}")).collect::<Vec<_>>().join(" UNION ");
        named.push_str(" UNION SELECT value FROM daemon_meta WHERE key GLOB 'vault_project:*'");
        let used: std::collections::HashSet<String> = c.prepare(&named)?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        let tree_id = olo_armada_proto::project::project_id(name, |id| used.contains(id));
        let mut manifest: TreeManifest = serde_json::from_value(serde_json::json!({ "tree_id": tree_id, "name": name, "root_cwd": root_cwd }))?;
        manifest.accent = accent.map(str::to_owned);
        c.execute(
            "INSERT INTO trees(tree_id, name, root_cwd, manifest_json, updated_at) VALUES(?1, ?2, ?3, ?4, ?5)",
            params![tree_id, name, root_cwd, serde_json::to_string(&manifest)?, now],
        )?;
        self.bump_tree_version();
        Ok(tree_id)
    }

    pub(crate) fn forwards(&self) -> Result<Vec<olo_armada_proto::ports::Forward>, DbError> {
        let c = self.conn.lock().unwrap();
        Ok(c.prepare("SELECT id, tree_id, person, creator, port, revision FROM port_forwards ORDER BY id")?
            .query_map([], |r| {
                Ok(olo_armada_proto::ports::Forward { id: r.get(0)?, tree_id: r.get(1)?, person: r.get(2)?, creator: r.get(3)?, port: r.get(4)?, revision: r.get::<_, i64>(5)? as u64 })
            })?
            .collect::<Result<_, _>>()?)
    }

    pub(crate) fn forward_port(&self, id: &str, person: &str, revision: u64) -> Result<Option<u16>, DbError> {
        let c = self.conn.lock().unwrap();
        Ok(c.query_row("SELECT port FROM port_forwards WHERE id=?1 AND person=?2 AND revision=?3", params![id, person, revision as i64], |r| r.get(0)).optional()?)
    }

    pub(crate) fn save_forward(&self, f: &olo_armada_proto::ports::Forward, remove: bool) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap();
        if remove {
            c.execute("DELETE FROM port_forwards WHERE id=?1", [&f.id])?;
        } else {
            c.execute(
                "INSERT INTO port_forwards VALUES (?1,?2,?3,?4,?5,?6)
                       ON CONFLICT(id) DO UPDATE SET port=excluded.port, revision=excluded.revision",
                params![f.id, f.tree_id, f.person, f.creator, f.port, f.revision as i64],
            )?;
        }
        Ok(())
    }

    /// Tree `tree_id`'s record changed by `change` (its name, folder, owner), read and written
    /// under one lock: never a manifest read before and saved over what was changed meanwhile.
    /// A name it is given that another tree has is refused ([`DbError::Exists`]), as
    /// [`Self::create_project`] refuses it. Written only where `change` changed it (a colour
    /// given again as it was writes nothing). What it is now.
    pub fn update_tree(&self, tree_id: &str, change: impl FnOnce(&mut TreeManifest)) -> Result<TreeManifest, DbError> {
        self.update_tree_as(tree_id, None, change)
    }

    /// A folder lookup can take long enough for the project to change
    /// hands. Check the caller again in the transaction that saves the edit.
    pub(crate) fn update_tree_as(&self, tree_id: &str, agent: Option<&StoredAgent>, change: impl FnOnce(&mut TreeManifest)) -> Result<TreeManifest, DbError> {
        let now = now_ms();
        let guard = self.conn.lock().unwrap();
        let c = write_tx(&guard)?;
        let json: Option<String> = c.query_row("SELECT manifest_json FROM trees WHERE tree_id = ?1", params![tree_id], |r| r.get(0)).optional()?;
        let mut tree: TreeManifest = serde_json::from_str(&json.ok_or_else(|| DbError::NotFound(format!("tree `{tree_id}`")))?)?;
        if let Some(agent) = agent {
            let handle = &agent.manifest.handle;
            if agent.manifest.tree_id != tree_id || tree.owner_role_handle.as_ref() != Some(handle) {
                return Err(DbError::ProjectChanged);
            }
            let current = match read_agent(&c, tree_id, handle) {
                Err(DbError::NotFound(_)) => return Err(DbError::ProjectChanged),
                result => result?,
            };
            if current.agent_id != agent.agent_id || current.manifest.cli == olo_armada_proto::CliKind::Command || current.lineage.is_fork || current.lineage.read_only_fork {
                return Err(DbError::ProjectChanged);
            }
        }
        let before = tree.clone();
        change(&mut tree);
        tree.tree_id = tree_id.to_owned();
        if tree == before {
            tree.agents.clear();
            return Ok(tree);
        }
        if tree.name != before.name {
            let key = olo_armada_proto::project::name_key(&tree.name);
            let others: Vec<String> = c.prepare("SELECT name FROM trees WHERE tree_id != ?1")?.query_map(params![tree_id], |r| r.get(0))?.collect::<Result<_, _>>()?;
            if let Some(other) = others.into_iter().find(|n| olo_armada_proto::project::name_key(n) == key) {
                return Err(DbError::Exists(other));
            }
        }
        // (Its agents are the agents table's: a manifest read with them, as `get_tree` reads
        // it, is never what is written back.)
        tree.agents.clear();
        c.execute(
            "UPDATE trees SET name = ?2, root_cwd = ?3, manifest_json = ?4, updated_at = ?5 WHERE tree_id = ?1",
            params![tree_id, tree.name, tree.root_cwd, serde_json::to_string(&tree)?, now],
        )?;
        c.commit()?;
        self.bump_tree_version();
        Ok(tree)
    }

    /// A project must keep its old lead if the adopted fork cannot be
    /// made writable. A terminal cannot take the lead and returns false.
    pub(crate) fn adopt_lead(&self, tree_id: &str, handle: &str, from_fork: bool) -> Result<bool, DbError> {
        let db = self.conn.lock().unwrap();
        let tx = write_tx(&db)?;
        let mut tree = Self::tree_on(&tx, tree_id)?;
        let mut lead = read_agent(&tx, tree_id, handle)?;
        if lead.manifest.cli == olo_armada_proto::CliKind::Command {
            return Ok(false);
        }
        let changed = tree.owner_role_handle.as_deref() != Some(handle);
        if changed {
            tree.owner_role_handle = Some(handle.to_owned());
            tree.agents.clear();
            Self::write_tree(&tx, &tree)?;
        }
        let writable = from_fork && lead.lineage.read_only_fork;
        if writable {
            lead.lineage.read_only_fork = false;
            write_agent(&tx, &lead, self.save_time())?;
        }
        tx.commit()?;
        if changed {
            self.bump_tree_version();
        }
        if writable {
            self.sync_standing_approval(tree_id, handle, &lead.state);
            self.bump_agent_version(tree_id, handle);
        }
        Ok(true)
    }

    /// Whether another tree than `tree_id` is named `name` ([`olo_armada_proto::project::name_key`]).
    pub fn tree_name_taken(&self, name: &str, tree_id: &str) -> Result<Option<String>, DbError> {
        let key = olo_armada_proto::project::name_key(name);
        let c = self.conn.lock().unwrap();
        let others: Vec<String> = c.prepare("SELECT name FROM trees WHERE tree_id != ?1")?.query_map(params![tree_id], |r| r.get(0))?.collect::<Result<_, _>>()?;
        Ok(others.into_iter().find(|n| olo_armada_proto::project::name_key(n) == key))
    }

    /// The tree the app made for terminals opened with no project
    /// ([`olo_armada_proto::project::OLD_TERMINALS`]), where it is still as the app made it
    /// (its name unchanged): taken away where it holds nothing (no agent, Vault item, pin,
    /// board line, job or delivery), and then only its own record and its cursors (its events
    /// and queued notices stay in their tables, for retention to take); named "Terminals"
    /// where it holds terminals. Any other tree, or one that holds something, is left as it
    /// is, whoever asks. Under one lock, looked at and changed together.
    pub fn settle_old_terminals(&self, has_service_vault: bool) -> Result<OldTerminals, DbError> {
        use olo_armada_proto::project::{OLD_TERMINALS, OLD_TERMINALS_NAME};
        enum Settle {
            Name,
            Sweep,
        }
        let count = |c: &Connection, table: &str| -> Result<i64, DbError> { Ok(c.query_row(&format!("SELECT COUNT(*) FROM {table} WHERE tree_id = ?1"), params![OLD_TERMINALS], |r| r.get(0))?) };
        // (Named "Terminals" where it holds anything, else swept; nothing where it is already,
        // and holds something, or isn't there: at every start, and as each terminal of it
        // closes, mostly nothing.)
        let look = |c: &Connection| -> Result<Option<Settle>, DbError> {
            let name: Option<String> = c.query_row("SELECT name FROM trees WHERE tree_id = ?1", params![OLD_TERMINALS], |r| r.get(0)).optional()?;
            let Some(name) = name.filter(|n| n == OLD_TERMINALS || n == OLD_TERMINALS_NAME) else { return Ok(None) };
            let held = count(c, "agents")? + count(c, "vault_items")? + count(c, "pins")? + count(c, "board")? + count(c, "jobs")? + count(c, "deliveries")?;
            Ok(match (held > 0 || has_service_vault, name == OLD_TERMINALS_NAME) {
                (true, true) => None,
                (true, false) => Some(Settle::Name),
                (false, _) => Some(Settle::Sweep),
            })
        };
        let c = self.conn.lock().unwrap();
        let Some((tx, settle)) = look_lock_look(&c, look)? else { return Ok(OldTerminals::None) };
        if let Settle::Name = settle {
            let json: String = tx.query_row("SELECT manifest_json FROM trees WHERE tree_id = ?1", params![OLD_TERMINALS], |r| r.get(0))?;
            let mut tree: TreeManifest = serde_json::from_str(&json)?;
            tree.name = OLD_TERMINALS_NAME.to_owned();
            tx.execute("UPDATE trees SET name = ?2, manifest_json = ?3, updated_at = ?4 WHERE tree_id = ?1", params![OLD_TERMINALS, tree.name, serde_json::to_string(&tree)?, now_ms()])?;
            tx.commit()?;
            self.bump_tree_version();
            return Ok(OldTerminals::Named);
        }
        let events_left = count(&tx, "events")?;
        let notices_left = count(&tx, "notifications")?;
        tx.execute("DELETE FROM trees WHERE tree_id = ?1", params![OLD_TERMINALS])?;
        let cursors = tx.execute("DELETE FROM cursors WHERE tree_id = ?1", params![OLD_TERMINALS])?;
        tx.commit()?;
        self.bump_tree_version();
        Ok(OldTerminals::Gone { cursors, events_left, notices_left })
    }

    pub(crate) fn all_skills(&self) -> Result<Vec<olo_armada_proto::integrations::Installed>, DbError> {
        let c = self.conn.lock().unwrap();
        let mut q = c.prepare("SELECT details FROM integration_entries WHERE id IN (SELECT id FROM integration_members WHERE kind='skill')")?;
        q.query_map([], |row| row.get::<_, String>(0))?.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    pub(crate) fn integrations<T: serde::de::DeserializeOwned>(&self, project: &str, kind: &str) -> Result<Vec<T>, DbError> {
        let c = self.conn.lock().unwrap();
        let mut q = c.prepare(
            "SELECT details FROM integration_members JOIN integration_entries USING(id)
            WHERE project=?1 AND kind=?2 ORDER BY name",
        )?;
        q.query_map(params![project, kind], |row| row.get::<_, String>(0))?.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    pub(crate) fn save_integration<T: serde::Serialize>(&self, id: &str, projects: &[String], kind: &str, name: &str, value: Option<&T>) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap();
        let tx = write_tx(&c)?;
        tx.execute("DELETE FROM integration_entries WHERE id=?1", [id])?;
        if let Some(value) = value {
            tx.execute("INSERT INTO integration_entries VALUES(?1,?2)", params![id, serde_json::to_string(value)?])?;
            for project in projects.iter().map(String::as_str).chain(projects.is_empty().then_some("")) {
                if let Err(e) = tx.execute("INSERT INTO integration_members VALUES(?1,?2,?3,?4)", params![id, project, kind, name]) {
                    return Err(if e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) { DbError::Exists("That name is already in use in this scope.".into()) } else { e.into() });
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_tree(&self, tree_id: &str) -> Result<TreeManifest, DbError> {
        // Read tree and agents in a single SELECT so WAL readers never observe a torn snapshot
        // across concurrent apply_lead_manifest updates.
        let (tree_json, agent_jsons) = {
            let c = self.read_conn();
            let mut stmt = c.prepare_cached(
                "SELECT t.manifest_json, a.manifest_json
                 FROM trees t
                 LEFT JOIN agents a ON a.tree_id = t.tree_id AND a.pruned = 0
                 WHERE t.tree_id = ?1
                 ORDER BY a.handle",
            )?;
            let mut rows = stmt.query(params![tree_id])?;
            let mut tree_json: Option<String> = None;
            let mut agent_jsons: Vec<String> = Vec::new();
            while let Some(row) = rows.next()? {
                if tree_json.is_none() {
                    tree_json = Some(row.get(0)?);
                }
                if let Some(agent_json) = row.get::<_, Option<String>>(1)? {
                    agent_jsons.push(agent_json);
                }
            }
            (tree_json, agent_jsons)
        };
        let mut tree: TreeManifest = serde_json::from_str(&tree_json.ok_or_else(|| DbError::NotFound(format!("tree `{tree_id}`")))?)?;
        tree.agents = agent_jsons.into_iter().map(|s| Ok::<_, DbError>(serde_json::from_str(&s)?)).collect::<Result<Vec<_>, _>>()?;
        Ok(tree)
    }

    fn tree_on(c: &Connection, tree_id: &str) -> Result<TreeManifest, DbError> {
        let json: Option<String> = c.query_row("SELECT manifest_json FROM trees WHERE tree_id = ?1", params![tree_id], |r| r.get(0)).optional()?;
        let mut tree: TreeManifest = serde_json::from_str(&json.ok_or_else(|| DbError::NotFound(format!("tree `{tree_id}`")))?)?;
        tree.agents = Self::agents_on(c, Some(tree_id))?.into_iter().map(|agent| agent.manifest).collect();
        Ok(tree)
    }

    /// Commit exactly the project the lead checked. A concurrent edit or handover
    /// requires a new export. A running agent keeps its current state and lineage.
    pub(crate) fn apply_lead_manifest(&self, before: &TreeManifest, next: &TreeManifest, lead_id: &str) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap();
        let tx = write_tx(&c)?;
        let tree = &next.tree_id;
        let lead = read_agent(&tx, tree, before.owner_role_handle.as_deref().unwrap_or_default())?;
        if lead.agent_id != lead_id || lead.lineage.is_fork || lead.lineage.read_only_fork || Self::tree_on(&tx, tree)? != *before {
            return Err(DbError::ProjectChanged);
        }
        if next.name != before.name {
            let key = olo_armada_proto::project::name_key(&next.name);
            let mut names = tx.prepare("SELECT name FROM trees WHERE tree_id != ?1")?;
            for name in names.query_map([tree], |row| row.get::<_, String>(0))? {
                let name = name?;
                if olo_armada_proto::project::name_key(&name) == key {
                    return Err(DbError::Exists(name));
                }
            }
        }
        for agent in &next.agents {
            if let Some(old) = before.agents.iter().find(|old| old.handle == agent.handle) {
                if old == agent {
                    continue;
                }
                let mut stored = read_agent(&tx, tree, &agent.handle)?;
                if stored.lineage.opened_by_person {
                    return Err(DbError::ProjectChanged);
                }
                if let Some(started) = &mut stored.lineage.started_with
                    && (old.env != agent.env || old.policy.deny_tools != agent.policy.deny_tools || old.flags != agent.flags)
                {
                    started.entry_changed = true;
                }
                stored.manifest = agent.clone();
                write_agent(&tx, &stored, self.save_time())?;
            } else {
                self.put_agent_on(&tx, agent, SessionLineage::default(), true)?;
            }
        }
        let mut header = next.clone();
        header.agents.clear();
        tx.execute("UPDATE trees SET name=?2, root_cwd=?3, manifest_json=?4, updated_at=?5 WHERE tree_id=?1",
            params![tree, next.name, next.root_cwd, serde_json::to_string(&header)?, now_ms()])?;
        tx.commit()?;
        self.bump_tree_version();
        for agent in &next.agents {
            self.bump_agent_version(tree, &agent.handle);
        }
        Ok(())
    }

    pub(crate) fn has_tree(&self, tree: &str) -> Result<bool, DbError> {
        let db = self.read_conn();
        Ok(db.query_row("SELECT EXISTS (SELECT 1 FROM trees WHERE tree_id = ?1)", [tree], |row| row.get(0))?)
    }

    pub(crate) fn has_agent(&self, tree: &str, handle: &str) -> Result<bool, DbError> {
        let db = self.read_conn();
        Ok(db.query_row("SELECT EXISTS (SELECT 1 FROM agents WHERE tree_id = ?1 AND handle = ?2 AND pruned = 0)", params![tree, handle], |row| row.get(0))?)
    }

    /// After two desktops propose the same name, try a gap in this
    /// project's terminal numbers. The insert still checks the name.
    pub(crate) fn free_terminal_handle(&self, tree_id: &str) -> Result<String, DbError> {
        let taken = {
            let c = self.read_conn();
            let mut query = c.prepare_cached("SELECT handle FROM agents WHERE tree_id = ?1 AND handle GLOB 'term-[1-9]*' AND pruned = 0")?;
            query.query_map([tree_id], |r| r.get(0))?.collect::<Result<HashSet<String>, _>>()?
        };
        // Among N + 1 names at least one is free.
        for n in 1..=taken.len() {
            let handle = format!("term-{n}");
            if !taken.contains(&handle) {
                return Ok(handle);
            }
        }
        Ok(format!("term-{}", taken.len() + 1))
    }

    /// Lightweight `(tree_count, live_agent_count)` for `DaemonStatus` without loading or
    /// deserializing every tree manifest and agent manifest.
    pub(crate) fn tree_and_live_agent_counts(&self) -> Result<(usize, usize), DbError> {
        let (trees, states): (i64, Vec<String>) = {
            let c = self.read_conn();
            let trees: i64 = c.query_row("SELECT COUNT(*) FROM trees", [], |r| r.get(0))?;
            let mut stmt = c.prepare_cached("SELECT state_json FROM agents WHERE pruned = 0")?;
            let states = stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
            (trees, states)
        };
        let live = states.iter().filter(|s| serde_json::from_str::<AgentState>(s).is_ok_and(|st| st.is_live())).count();
        Ok((trees.max(0) as usize, live))
    }

    pub fn list_trees(&self) -> Result<Vec<TreeSummary>, DbError> {
        let rows: Vec<(String, String, String, String)> = {
            let c = self.read_conn();
            let mut stmt = c.prepare("SELECT tree_id, name, root_cwd, manifest_json FROM trees ORDER BY name")?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<_, _>>()?
        };

        let wanting = self.pins_wanting_by_tree()?;
        // Fetch all live agents once and group by tree_id instead of running N+1 queries.
        let mut by_tree: HashMap<String, Vec<StoredAgent>> = HashMap::with_capacity(rows.len());
        for agent in self.list_stored_agents(None)? {
            by_tree.entry(agent.manifest.tree_id.clone()).or_default().push(agent);
        }
        let mut out = Vec::with_capacity(rows.len());
        for (tree_id, name, root_cwd, mjson) in rows {
            let manifest = serde_json::from_str::<TreeManifest>(&mjson).ok();
            let owner_role_handle = manifest.as_ref().and_then(|t| t.owner_role_handle.clone());
            let agents = by_tree.remove(&tree_id).unwrap_or_default();
            let total_agents = agents.len();
            let live_agents = agents.iter().filter(|a| a.state.is_live()).count();
            let attention_count = agents.iter().filter(|a| a.state.needs_attention()).count();
            let lead = manifest.as_ref().and_then(|t| crate::engine::access::lead_of(t, &agents)).map(|a| a.manifest.handle.clone());
            let pins_wanting = wanting.get(&tree_id).copied().unwrap_or(0);
            let accent = manifest.as_ref().and_then(|t| t.accent.clone());
            out.push(TreeSummary { tree_id, name, root_cwd, owner_role_handle, lead, total_agents, live_agents, attention_count, pins_wanting, accent });
        }
        Ok(out)
    }

    // ---- Agents ----

    pub fn upsert_agent(&self, manifest: &AgentManifest) -> Result<StoredAgent, DbError> {
        self.put_agent(manifest, SessionLineage::default(), false)
    }

    /// [`Self::upsert_agent`], marking it a person's terminal if `persons_terminal` and it is
    /// made now (one already there keeps the mark it was made with), under the one lock.
    pub fn upsert_agent_made(&self, manifest: &AgentManifest, persons_terminal: bool) -> Result<StoredAgent, DbError> {
        self.put_agent(manifest, SessionLineage { opened_by_person: persons_terminal, ..Default::default() }, false)
    }

    /// A new agent only: [`DbError::Exists`] where one of its name is there, looked at under
    /// the lock it is written under (a fork checked, then wrote, over one made between).
    pub fn insert_agent(&self, manifest: &AgentManifest) -> Result<StoredAgent, DbError> {
        self.put_agent(manifest, SessionLineage::default(), true)
    }

    /// [`Self::insert_agent`], made with lineage `lineage` in the same step (a fork, read-only
    /// from the first: made, then marked, it could be started in between as a writer).
    pub fn insert_agent_as(&self, manifest: &AgentManifest, lineage: SessionLineage) -> Result<StoredAgent, DbError> {
        self.put_agent(manifest, lineage, true)
    }

    /// `manifest` written (only where none is there: `only_new`); one made is given lineage
    /// `made`.
    fn put_agent(&self, manifest: &AgentManifest, made: SessionLineage, only_new: bool) -> Result<StoredAgent, DbError> {
        let c = self.conn.lock().unwrap();
        // (A row of its name a build from before marked pruned, left where a start couldn't
        // forget it (`forget_marked_pruned`), is forgotten first: never taken up, nor its id
        // and what was given it with it.)
        let marked = |c: &Connection| -> Result<Option<()>, DbError> {
            Ok(c.query_row("SELECT 1 FROM agents WHERE tree_id = ?1 AND handle = ?2 AND pruned != 0", params![manifest.tree_id, manifest.handle], |_| Ok(())).optional()?)
        };
        if let Some((tx, ())) = look_lock_look(&c, marked)? {
            forget_agent(&tx, &manifest.tree_id, &manifest.handle)?;
            tx.commit()?;
            self.pinned_inbox.lock().unwrap_or_else(|e| e.into_inner()).remove(&(manifest.tree_id.clone(), manifest.handle.clone()));
            self.bump_inbox_gen();
        }
        let stored = self.put_agent_on(&c, manifest, made, only_new)?;
        self.sync_standing_approval(&manifest.tree_id, &manifest.handle, &stored.state);
        self.bump_tree_version();
        self.bump_agent_version(&manifest.tree_id, &manifest.handle);
        Ok(stored)
    }

    fn put_agent_on(&self, c: &Connection, manifest: &AgentManifest, made: SessionLineage, only_new: bool) -> Result<StoredAgent, DbError> {
        let now = self.save_time();
        type ExistingAgentRow = (String, String, String, Option<String>, String, String, String, Option<String>, Option<String>, String, u64, u64);
        let existing: Option<ExistingAgentRow> = c
            .query_row(
                "SELECT agent_id, state_json, wait_state_json, status_note, lineage_json, usage_json, resources_json, last_message, refused_json, manifest_json, codex_wait_menu_dismissals, codex_rate_limit_keeps
                 FROM agents WHERE tree_id = ?1 AND handle = ?2",
                params![manifest.tree_id, manifest.handle],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get::<_, i64>(10)?.max(0) as u64, r.get::<_, i64>(11)?.max(0) as u64)),
            )
            .optional()?;
        if only_new && existing.is_some() {
            return Err(DbError::Exists(format!("agent `{}/{}`", manifest.tree_id, manifest.handle)));
        }
        if let Some(row) = &existing {
            check_harness_change(&serde_json::from_str(&row.9)?, manifest)?;
        }

        let (agent_id, state, wait_state, status_note, mut lineage, usage, resources, last_message, refused, codex_wait_menu_dismissals, codex_rate_limit_keeps) = match existing {
            Some((id, st, ws, note, lin, usg, res, lm, refused, _, count, keeps)) => (
                id,
                serde_json::from_str(&st).unwrap_or_default(),
                serde_json::from_str(&ws).unwrap_or_default(),
                note,
                serde_json::from_str(&lin).unwrap_or_default(),
                serde_json::from_str(&usg).unwrap_or_default(),
                serde_json::from_str(&res).unwrap_or_default(),
                lm,
                refused.and_then(|r| serde_json::from_str(&r).ok()),
                count,
                keeps,
            ),
            None => (
                new_id(),
                AgentState::Stopped,
                WaitState::Working,
                None,
                SessionLineage { conversation_id: made.conversation_id.clone().or_else(|| manifest.conversation_id.clone()), ..made },
                UsageStats::default(),
                ResourceStats::default(),
                None,
                None,
                0,
                0,
            ),
        };
        if lineage.conversation_id.is_none() && manifest.conversation_id.is_some() {
            lineage.conversation_id = manifest.conversation_id.clone();
            // (Begun elsewhere: none of this agent's starts gave it its rules.)
            lineage.begun_with_rules = None;
        }
        c.execute(
            "INSERT INTO agents(tree_id, handle, agent_id, manifest_json, state_json, wait_state_json, status_note, lineage_json, usage_json, resources_json, last_message, updated_at, pruned)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0)
             ON CONFLICT(tree_id, handle) DO UPDATE SET manifest_json=excluded.manifest_json, lineage_json=excluded.lineage_json, updated_at=excluded.updated_at, pruned=0",
            params![
                manifest.tree_id,
                manifest.handle,
                agent_id,
                serde_json::to_string(manifest)?,
                serde_json::to_string(&state)?,
                serde_json::to_string(&wait_state)?,
                status_note,
                serde_json::to_string(&lineage)?,
                serde_json::to_string(&usage)?,
                serde_json::to_string(&resources)?,
                last_message,
                now,
            ],
        )?;
        Ok(StoredAgent {
            agent_id,
            manifest: manifest.clone(),
            state,
            wait_state,
            status_note,
            lineage,
            usage,
            resources,
            last_message,
            updated_at: now,
            refused,
            codex_wait_menu_dismissals,
            codex_rate_limit_keeps,
        })
    }

    /// Replace the entire row of a test fixture. The daemon edits the current row under
    /// the writer with [`Self::update_agent`] or [`Self::update_agent_if`].
    #[cfg(test)]
    pub fn save_agent(&self, agent: &mut StoredAgent) -> Result<(), DbError> {
        let encoded = SerializedAgent::encode(agent)?;
        let c = self.conn.lock().unwrap();
        agent.updated_at = write_agent_serialized(&c, &encoded, self.save_time())?;
        self.sync_standing_approval(&agent.manifest.tree_id, &agent.manifest.handle, &agent.state);
        self.bump_agent_version(&agent.manifest.tree_id, &agent.manifest.handle);
        Ok(())
    }

    /// A time for an agent's save, later than every one before, in this run and the ones
    /// before it. (Asked with the connection held: one save at a time. The daemon alone
    /// writes the database: `oa` asks it.)
    fn save_time(&self) -> i64 {
        use std::sync::atomic::Ordering;
        let at = now_ms().max(self.last_saved.load(Ordering::Relaxed) + 1);
        self.last_saved.store(at, Ordering::Relaxed);
        at
    }

    /// Changes what auto mode refused agent `handle` of `tree_id` this turn, under the
    /// database's lock: its record's column alone ([`StoredAgent::refused`]). Answers what
    /// `change` answers.
    pub fn change_refused<T>(&self, tree_id: &str, handle: &str, change: impl FnOnce(&mut Option<olo_armada_proto::AutoModeRefused>) -> T) -> Result<T, DbError> {
        let c = self.conn.lock().unwrap();
        let held: Option<String> = c.query_row("SELECT refused_json FROM agents WHERE tree_id = ?1 AND handle = ?2", params![tree_id, handle], |r| r.get(0))?;
        let mut refused = held.as_deref().and_then(|s| serde_json::from_str(s).ok());
        let was = refused.clone();
        let out = change(&mut refused);
        if refused != was {
            let json = refused.as_ref().map(serde_json::to_string).transpose()?;
            c.execute("UPDATE agents SET refused_json = ?1, updated_at = ?2 WHERE tree_id = ?3 AND handle = ?4", params![json, now_ms(), tree_id, handle])?;
            self.bump_agent_version(tree_id, handle);
        }
        Ok(out)
    }

    /// Record one confirmed dismissal, independently of saves of the agent's state.
    pub(super) fn record_codex_wait_dismissal(&self, agent_id: &str) -> Result<(u64, i64), DbError> {
        let c = self.conn.lock().unwrap();
        let updated_at = self.save_time();
        let (count, tree, handle): (u64, String, String) = c.query_row(
            "UPDATE agents SET codex_wait_menu_dismissals = codex_wait_menu_dismissals + 1, updated_at = ?2
             WHERE agent_id = ?1 AND pruned = 0 RETURNING codex_wait_menu_dismissals, tree_id, handle",
            params![agent_id, updated_at],
            |row| Ok((row.get::<_, i64>(0)?.max(0) as u64, row.get(1)?, row.get(2)?)),
        )?;
        self.bump_agent_version(&tree, &handle);
        Ok((count, updated_at))
    }

    /// Keep the answer in the agent record and in Activity together.
    pub(super) fn record_codex_rate_limit_keep(&self, agent: &StoredAgent) -> Result<(u64, i64, ArmadaEvent), DbError> {
        let (count, updated_at, event) = {
            let c = self.conn.lock().unwrap();
            let tx = write_tx(&c)?;
            let updated_at = self.save_time();
            let count = tx.query_row(
                "UPDATE agents SET codex_rate_limit_keeps = codex_rate_limit_keeps + 1, updated_at = ?2
                 WHERE agent_id = ?1 AND pruned = 0 RETURNING codex_rate_limit_keeps",
                params![agent.agent_id, updated_at],
                |r| Ok(r.get::<_, i64>(0)?.max(0) as u64),
            )?;
            let event = Self::write_event(
                &tx,
                &agent.manifest.tree_id,
                Some(&agent.agent_id),
                Some(&agent.manifest.handle),
                EventKind::DaemonNotice,
                "Armada kept the model at Codex’s rate-limit menu.".into(),
                serde_json::json!({ "codex_rate_limit_menu": "kept_model" }),
                None,
                None,
            )?;
            tx.commit()?;
            self.bump_agent_version(&agent.manifest.tree_id, &agent.manifest.handle);
            (count, updated_at, event)
        };
        self.event_appended(&event);
        Ok((count, updated_at, event))
    }

    /// Reads an agent, has `change` change it and saves it, as one step: nothing else of
    /// this daemon reads or writes the database in between. (A `get_agent`, work, then a
    /// `save_agent` puts back whatever another thread saved of the agent meanwhile.)
    pub fn update_agent(&self, tree_id: &str, handle: &str, change: impl FnOnce(&mut StoredAgent)) -> Result<StoredAgent, DbError> {
        self.update_agent_if(tree_id, handle, |agent| {
            change(agent);
            true
        }).map(|(agent, _)| agent)
    }

    /// A late reply can leave the agent alone, including its last save time.
    pub(super) fn update_agent_if(&self, tree_id: &str, handle: &str, change: impl FnOnce(&mut StoredAgent) -> bool) -> Result<(StoredAgent, bool), DbError> {
        self.update_agent_choice(tree_id, handle, None, change)
    }

    /// Save the choice and the records it passed over together. A later move
    /// invalidates the choice, even if the agent returns to the same conversation.
    pub(super) fn update_agent_choice(&self, tree_id: &str, handle: &str, clears: Option<&str>, change: impl FnOnce(&mut StoredAgent) -> bool) -> Result<(StoredAgent, bool), DbError> {
        self.update_agent_recording(tree_id, handle, clears, |agent, _| change(agent)).map(|(agent, changed, _)| (agent, changed))
    }

    /// Save a watcher's event and its complete message with the changed
    /// agent. A refused event leaves the previous state for the next look.
    pub(super) fn update_agent_recording(
        &self,
        tree_id: &str,
        handle: &str,
        clears: Option<&str>,
        change: impl FnOnce(&mut StoredAgent, &mut Option<(NewEvent, Option<String>)>) -> bool,
    ) -> Result<(StoredAgent, bool, Option<ArmadaEvent>), DbError> {
        let c = self.conn.lock().unwrap();
        let mut agent = read_agent(&c, tree_id, handle)?;
        let before = agent.lineage.conversation_since_ms;
        let claude = agent.manifest.cli == olo_armada_proto::CliKind::Claude;
        let mut report = None;
        let changed = change(&mut agent, &mut report);
        let mut event = None;
        if changed {
            let clear = claude && (clears.is_some() || before != agent.lineage.conversation_since_ms);
            if clear || report.is_some() {
                let tx = write_tx(&c)?;
                if clear {
                    let key = clear_choice_key(&agent.agent_id);
                    if let (Some(since), Some(records)) = (agent.lineage.conversation_since_ms, clears.filter(|s| !s.is_empty())) {
                        tx.execute("INSERT OR REPLACE INTO daemon_meta(key, value) VALUES(?1, ?2)", params![key, format!("{since}:{records}")])?;
                    } else {
                        tx.execute("DELETE FROM daemon_meta WHERE key = ?1", [key])?;
                    }
                }
                agent.updated_at = write_agent(&tx, &agent, self.save_time())?;
                if let Some((new, words)) = report {
                    event = Some(Self::write_new_event_words(&tx, new, words.as_deref())?);
                }
                tx.commit()?;
            } else {
                agent.updated_at = write_agent(&c, &agent, self.save_time())?;
            }
            self.sync_standing_approval(tree_id, handle, &agent.state);
            self.bump_agent_version(tree_id, handle);
        }
        drop(c);
        if let Some(event) = &event {
            self.event_appended(event);
        }
        Ok((agent, changed, event))
    }

    /// [`Self::update_agent_if`], with the event that tells of the change (`told`: its kind,
    /// its summary and its payload) kept in the same step: where either can't be written,
    /// neither is. The event is the caller's to tell. None where nothing was changed.
    pub(super) fn update_agent_telling(
        &self,
        tree_id: &str,
        handle: &str,
        change: impl FnOnce(&mut StoredAgent) -> bool,
        told: impl FnOnce(&StoredAgent) -> (EventKind, String, serde_json::Value),
    ) -> Result<(StoredAgent, Option<ArmadaEvent>), DbError> {
        let (agent, event) = {
            let c = self.conn.lock().unwrap();
            let tx = write_tx(&c)?;
            let mut agent = read_agent(&tx, tree_id, handle)?;
            if !change(&mut agent) {
                return Ok((agent, None));
            }
            agent.updated_at = write_agent(&tx, &agent, self.save_time())?;
            let (kind, summary, payload) = told(&agent);
            let event = Self::write_event(&tx, tree_id, Some(&agent.agent_id), Some(handle), kind, summary, payload, None, None)?;
            tx.commit()?;
            self.sync_standing_approval(tree_id, handle, &agent.state);
            self.bump_agent_version(tree_id, handle);
            (agent, event)
        };
        self.event_appended(&event);
        Ok((agent, Some(event)))
    }

    pub fn get_agent(&self, tree_id: &str, handle: &str) -> Result<StoredAgent, DbError> {
        #[cfg(test)]
        if AGENT_READS_FAIL.with(|left| left.replace(left.get().saturating_sub(1))) > 0 {
            return Err(DbError::Busy);
        }
        let raw = {
            let c = self.read_conn();
            raw_read_agent(&c, tree_id, handle)?
        };
        decode_stored_agent(raw)
    }

    /// [`Self::get_agent`]: none where the project has no such agent, an error only where it can't
    /// be read.
    pub fn agent_there(&self, tree_id: &str, handle: &str) -> Result<Option<StoredAgent>, DbError> {
        match self.get_agent(tree_id, handle) {
            Err(DbError::NotFound(_)) => Ok(None),
            agent => agent.map(Some),
        }
    }

    /// The id of the agent now named `handle` in `tree_id`, whatever else of it can't be read.
    pub fn agent_id_there(&self, tree_id: &str, handle: &str) -> Result<Option<String>, DbError> {
        agent_id_of(&self.read_conn(), tree_id, handle)
    }

    /// Find an agent across all trees by live harness conversation/session ID (or prior lineage ID).
    pub fn find_agent_by_session(&self, session_id: &str) -> Result<Option<StoredAgent>, DbError> {
        let all = self.list_stored_agents(None)?;
        Ok(all.into_iter().find(|a| {
            a.lineage.conversation_id.as_deref() == Some(session_id) || a.lineage.cli_session_id.as_deref() == Some(session_id) || a.lineage.prior_session_ids.iter().any(|p| p == session_id)
        }))
    }

    pub fn list_stored_agents(&self, tree_id: Option<&str>) -> Result<Vec<StoredAgent>, DbError> {
        let raw = {
            let c = self.read_conn();
            raw_agents_on(&c, tree_id)?
        };
        raw.into_iter().map(decode_stored_agent).collect()
    }

    fn agents_on(c: &Connection, tree_id: Option<&str>) -> Result<Vec<StoredAgent>, DbError> {
        raw_agents_on(c, tree_id)?.into_iter().map(decode_stored_agent).collect()
    }

    /// The agent `agent_id`, if it is still kept.
    pub fn get_agent_by_id(&self, agent_id: &str) -> Result<StoredAgent, DbError> {
        let raw = {
            let c = self.read_conn();
            c.query_row(
                "SELECT agent_id, manifest_json, state_json, wait_state_json, status_note, lineage_json, usage_json, resources_json, last_message, updated_at, refused_json, codex_wait_menu_dismissals, codex_rate_limit_keeps
                 FROM agents WHERE agent_id = ?1 AND pruned = 0",
                params![agent_id],
                raw_agent_row,
            )
            .optional()?
            .ok_or_else(|| DbError::NotFound(format!("agent `{agent_id}`")))?
        };
        decode_stored_agent(raw)
    }

    /// Explicit prune only (`stop` NEVER prunes automatically). The agent is gone for good,
    /// and with it all it was given: what was shared with it is taken back, and a tree it
    /// owned has no owner (an agent made later with the same name is a new one, given
    /// nothing of the old one's).
    pub fn prune_agent(&self, tree_id: &str, handle: &str) -> Result<bool, DbError> {
        let c = self.conn.lock().unwrap();
        let tx = write_tx(&c)?;
        let n = forget_agent(&tx, tree_id, handle)?;
        tx.commit()?;
        if n > 0 {
            self.pinned_inbox.lock().unwrap_or_else(|e| e.into_inner()).remove(&(tree_id.to_owned(), handle.to_owned()));
            self.standing_approvals.lock().unwrap_or_else(|e| e.into_inner()).remove(&(tree_id.to_owned(), handle.to_owned()));
            self.bump_tree_version();
            self.bump_inbox_gen();
            self.bump_agent_version(tree_id, handle);
        }
        Ok(n > 0)
    }

    pub fn to_agent_view(&self, a: &StoredAgent, pty_id: Option<String>, pid: Option<u32>) -> AgentView {
        let pinned_inbox_count = self.count_pinned_inbox(&a.manifest.tree_id, &a.manifest.handle).unwrap_or(0);
        AgentView {
            agent_id: a.agent_id.clone(),
            handle: a.manifest.handle.clone(),
            tree_id: a.manifest.tree_id.clone(),
            parent_handle: a.manifest.parent_handle.clone(),
            role: a.manifest.role.clone(),
            screens: None,
            tags: a.manifest.tags.clone(),
            // (The names alone: a value may be a provider's key.)
            env_names: a.manifest.env.keys().cloned().collect(),
            pi_default_folder: false,
            deny_tools: a.manifest.policy.deny_tools.clone(),
            flags: a.manifest.flags.clone(),
            cli: a.manifest.cli,
            model: a.manifest.model.clone(),
            effort: a.manifest.effort,
            cwd: a.manifest.cwd.clone(),
            account_hold: None,
            provider_account: a.manifest.provider_account.clone(),
            state: a.state.clone(),
            wait_state: a.wait_state.clone(),
            status_note: a.status_note.clone(),
            lineage: a.lineage.clone(),
            usage: a.usage.clone(),
            resources: a.resources.clone(),
            lane: a.manifest.lane.clone(),
            owner_label: a.manifest.owner_label.clone(),
            has_pty: pty_id.is_some(),
            codex_wait_menu_dismissals: a.codex_wait_menu_dismissals,
            codex_rate_limit_keeps: a.codex_rate_limit_keeps,
            pty_id,
            pid,
            screen_id: a.manifest.screen_id.clone(),
            last_message: a.last_message.clone(),
            pinned_inbox_count,
            auto_approve: a.manifest.policy.auto_approve && a.manifest.cli.auto_approve_answers(),
            kept_off: kept_off(a),
            keep_going: a.manifest.policy.keep_going,
            elevation: None,
            full_permissions: a.manifest.policy.full_permissions,
            sandbox: crate::harness::codex_sandbox_of(&a.manifest),
            auto_mode: Some(crate::harness::auto_mode(&a.manifest).is_some()),
            keep_going_message: a.manifest.policy.keep_going_message.clone(),
            keep_going_by: a.manifest.policy.keep_going_by.clone(),
            keep_going_after_minutes: Some(a.manifest.policy.keep_going_after_minutes),
            keep_going_in_a_row: Some(a.manifest.policy.keep_going_in_a_row),
            // (The engine's to say: `view_of`.)
            keep_going_rested: None,
            auto_approve_after_secs: Some(a.manifest.policy.auto_approve_after_secs),
            kept_prompt: Some(a.manifest.policy.kept_prompt),
            auto_answer: None,
            allow_token_pool: a.manifest.policy.allow_token_pool,
            // (Running with other settings for its next start than it started with.)
            restart_pending: pid.is_some() && a.lineage.started_with.as_ref().is_some_and(|s| s.model != a.manifest.model || s.allow_token_pool != a.manifest.policy.allow_token_pool || s.entry_changed),
            // (The engine's word: it knows how its agents are started.)
            delivers_natively: false,
            // (Neither where its own flags keep it from every MCP server.)
            account_mcp: a.manifest.policy.account_mcp && crate::harness::mcp_kept_off_by(&a.manifest).is_none(),
            account_mcp_always: crate::harness::account_mcp_always(&a.manifest),
            // (The engine's word: it holds the starts that wait.)
            start_waits: None,
            // (Said while the run they were refused in runs: its end, however it ends, ends
            // them too; a start clears them in the record.)
            refused: a.refused.clone().filter(|r| pid.is_some() && r.count > 0),
            // (The engine's word: it holds the waits.)
            waiting_on: Vec::new(),
            cut_off: None,
            updated_at: a.updated_at,
            // (The engine's to stamp: `ArmadaEngine::view_of`.)
            view_order: 0,
        }
    }

    // ---- Durable Event Inbox & Role Cursors ----

    /// `tell` told of every event appended from now on ([`Db::append_event`]), outside the
    /// database's lock. One is kept: a second is not.
    pub fn on_appended(&self, tell: impl Fn(&str, Option<&str>) + Send + Sync + 'static) {
        let _ = self.appended.set(Box::new(tell));
    }

    /// Each tree's events taken away by its retention in `within` from now on
    /// ([`Db::purge_retention`]), called outside the database's lock. One is kept, as above.
    pub fn on_retention(&self, within: impl Fn(&str, &mut dyn FnMut() -> bool) + Send + Sync + 'static) {
        let _ = self.retention.set(Box::new(within));
    }

    /// The reset agent `handle`'s running out of quota was last told with, where its harness
    /// said it in words `detail` (its limit's line): what the first look after a restart reads
    /// that line by, its own reckoning lost. None where it was told no reset, or other words.
    pub fn quota_told_reset(&self, tree_id: &str, handle: &str, detail: &str) -> Result<Option<i64>, DbError> {
        let kind = serde_json::to_string(&EventKind::StateChanged)?;
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare_cached("SELECT payload_json FROM events WHERE tree_id = ?1 AND act_key = ?2 AND act = 'agent' AND kind = ?3 ORDER BY seq DESC")?;
        // (Its last state told: a note of the daemon's among them that is no state, a rolling
        // restart's, passed over.)
        let mut rows = stmt.query(params![tree_id, handle, kind])?;
        let mut last = None;
        while let Some(row) = rows.next()? {
            if let Ok(state) = serde_json::from_str::<AgentState>(&row.get::<_, String>(0)?) {
                last = Some(state);
                break;
            }
        }
        let Some(AgentState::QuotaExhausted { reset_at, detail: said, .. }) = last else { return Ok(None) };
        Ok(reset_at.filter(|_| said == detail))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_event(
        &self,
        tree_id: &str,
        agent_id: Option<&str>,
        handle: Option<&str>,
        kind: EventKind,
        summary: impl Into<String>,
        payload: serde_json::Value,
        last_message: Option<String>,
    ) -> Result<ArmadaEvent, DbError> {
        self.append_event_words(tree_id, agent_id, handle, kind, summary.into(), payload, last_message, None)
    }

    /// [`Db::append_event`], a turn's whole `words` kept with it where its `last_message`
    /// keeps them cut: written with the event, before anything is told of it (a wait woken by
    /// it never reads it without them).
    #[allow(clippy::too_many_arguments)]
    pub fn append_event_words(
        &self,
        tree_id: &str,
        agent_id: Option<&str>,
        handle: Option<&str>,
        kind: EventKind,
        summary: String,
        payload: serde_json::Value,
        last_message: Option<String>,
        words: Option<&str>,
    ) -> Result<ArmadaEvent, DbError> {
        let ev = {
            let c = self.conn.lock().unwrap();
            // (The event, its marks and the words a search reads of it: all or none, in one
            // commit.)
            let tx = write_tx(&c)?;
            let ev = Self::write_event(&tx, tree_id, agent_id, handle, kind, summary, payload, last_message, words)?;
            tx.commit()?;
            ev
        };
        self.event_appended(&ev);
        Ok(ev)
    }

    /// `new` written on `c`, in whose transaction it stands or goes. What waits for it is told
    /// once that is committed ([`Self::event_appended`]).
    fn write_new_event(c: &Connection, new: NewEvent) -> Result<ArmadaEvent, DbError> {
        Self::write_new_event_words(c, new, None)
    }

    fn write_new_event_words(c: &Connection, new: NewEvent, words: Option<&str>) -> Result<ArmadaEvent, DbError> {
        Self::write_event(c, &new.tree_id, new.agent_id.as_deref(), new.handle.as_deref(), new.kind, new.summary, new.payload, new.last_message, words)
    }

    /// Record a reminder only while the same approval and live PTY still stand.
    /// The database writer and that terminal's exit lock stay held
    /// until the event is appended. Other terminals remain available.
    pub(super) fn append_approval_reraise(
        &self,
        ptys: &olo_armada_pty::PtyManager,
        agent: &StoredAgent,
        pty_id: &str,
        approval: &olo_armada_proto::ApprovalBox,
    ) -> Result<Option<ArmadaEvent>, DbError> {
        let tree = &agent.manifest.tree_id;
        let handle = &agent.manifest.handle;
        let event = {
            let c = self.conn.lock().unwrap();
            let current = read_agent(&c, tree, handle)?;
            if current.agent_id != agent.agent_id
                || current.manifest.cli != agent.manifest.cli
                || !matches!(&current.state, AgentState::WaitingApproval(box_) if box_.approval_id == approval.approval_id)
            {
                return Ok(None);
            }
            ptys.with_current_live(tree, handle, pty_id, || {
                Self::write_event(
                    &c,
                    tree,
                    Some(&agent.agent_id),
                    Some(handle),
                    EventKind::ApprovalReraised,
                    format!("{handle} still waiting for approval: {}", approval.summary),
                    serde_json::to_value(approval).unwrap_or_default(),
                    None,
                    None,
                )
            })
            .transpose()?
        };
        if let Some(event) = &event {
            self.event_appended(event);
        }
        Ok(event)
    }

    fn event_appended(&self, ev: &ArmadaEvent) {
        // (Asked again, the asking before it is listed no longer.)
        if let Some((act::WANTS, key)) = activity_of(ev.kind, ev.handle.as_deref(), &ev.payload)
            && let Some(before) = self.asked_before(&ev.tree_id, &key, ev.seq).unwrap_or(Some(0))
        {
            self.forget_older(before, |tree, _| tree == ev.tree_id);
        }
        if let Some(tell) = self.appended.get() {
            tell(&ev.tree_id, ev.agent_id.as_deref());
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_event(
        c: &Connection,
        tree_id: &str,
        agent_id: Option<&str>,
        handle: Option<&str>,
        kind: EventKind,
        summary: String,
        payload: serde_json::Value,
        last_message: Option<String>,
        words: Option<&str>,
    ) -> Result<ArmadaEvent, DbError> {
        let ts = now_ms();
        let kind_str = serde_json::to_string(&kind)?;
        let payload_json = serde_json::to_string(&payload)?;
        let of = activity_of(kind, handle, &payload);
        // (A pin's changes in a row, nothing else of that pin between them, are one run: each
        // its count so far, and where the run began. None where it begins: its own seq.)
        // (And who made its changes from where, alone: a row is said to be theirs only where
        // every change it counts is.)
        let (act_n, act_from, act_by, act_by_from) = match &of {
            Some((act::PIN_CHANGED, name)) => {
                let before = c
                    .prepare_cached(&format!("SELECT {RUN_STANDS} FROM events WHERE tree_id = ?1 AND act_key = ?2 AND act IN ('pin', 'pin_changed') ORDER BY seq DESC LIMIT 1"))?
                    .query_row(params![tree_id, name], run_stands)
                    .optional()?;
                let run = run_after(before.as_ref(), handle, &payload);
                (Some(run.n), run.from, run.by, run.by_from)
            }
            // A job normally names its requester only by handle. Record its ID
            // for Watch and Activity while the job still belongs to that
            // agent. Pruning removes both in the same transaction.
            _ if matches!(kind, EventKind::JobStarted | EventKind::JobAsking | EventKind::JobFinished) && agent_id.is_none() && handle.is_some_and(|h| !h.starts_with('@')) => {
                let job = payload.get("job_id").and_then(|id| id.as_str());
                let requester = c
                    .prepare_cached(
                        "SELECT a.agent_id FROM jobs j JOIN agents a ON a.tree_id = j.tree_id AND a.handle = ?3 AND a.pruned = 0
                     WHERE j.tree_id = ?1 AND j.job_id = ?2 AND CASE WHEN json_valid(j.record_json)
                     THEN json_extract(j.record_json, '$.requested_by') = ?3 END",
                    )?
                    .query_row(params![tree_id, job, handle], |r| r.get::<_, String>(0))
                    .optional()?;
                (None, None, requester, None)
            }
            // (Between agents: who wrote it, for the list, whose handle is who it was written to.)
            Some((act::MESSAGE, _)) => (None, None, message_sender(tree_id, &payload), None),
            _ => (None, None, None, None),
        };
        let (act, act_key) = of.map_or((None, None), |(a, k)| (Some(a), Some(k)));
        c.execute(
            "INSERT INTO events(ts, tree_id, agent_id, handle, kind, summary, payload_json, last_message, act, act_key, act_n, act_from, act_by, act_by_from, act_checked)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 1)",
            params![ts, tree_id, agent_id, handle, kind_str, summary, payload_json, last_message, act, act_key, act_n, act_from, act_by, act_by_from],
        )?;
        let seq = c.last_insert_rowid() as u64;
        // (What a person did themselves comes to them seen: a mark written with it. A pin's
        // changes written as one are theirs only where none of them was another's.)
        let others = payload.get("by_others_too").and_then(|v| v.as_bool()) == Some(true);
        if act.is_some()
            && !others
            && let Some(person) = payload.get("by_person").and_then(|v| v.as_str()).filter(|p| !p.is_empty())
        {
            // (A pin's change goes on a row as it stands for them: one they archived stays so,
            // and one that is new to them with what others changed isn't read by it.)
            let (seen, archived) = match act_from {
                None => (true, false),
                Some(_) => c
                    .prepare_cached(
                        "SELECT m.seen_at IS NOT NULL, COALESCE(m.archived, 0) FROM events b LEFT JOIN activity_marks m ON m.seq = b.seq AND m.person = ?4
                         WHERE b.tree_id = ?1 AND b.act_key = ?2 AND b.act = 'pin_changed' AND b.seq < ?3 ORDER BY b.seq DESC LIMIT 1",
                    )?
                    .query_row(params![tree_id, act_key, seq as i64, person], |r| Ok((r.get(0)?, r.get(1)?)))?,
            };
            if seen {
                c.execute("INSERT OR IGNORE INTO activity_marks(seq, person, tree_id, seen_at, archived) VALUES(?1, ?2, ?3, ?4, ?5)", params![seq as i64, person, tree_id, ts, archived])?;
            }
        }
        // (A turn's end told again with its words, written by its record after its screen
        // showed it at rest (`corrects`: the one told before), is that turn's end to a person:
        // each person's marks on the one before are theirs on it, seen, archived and kept
        // unread.)
        if act == Some(act::IDLE)
            && let (Some(key), Some(before)) = (&act_key, payload.get("corrects").and_then(|v| v.as_u64()))
        {
            c.execute(
                "INSERT OR IGNORE INTO activity_marks(seq, person, tree_id, seen_at, archived, unread)
                 SELECT ?1, m.person, m.tree_id, m.seen_at, m.archived, m.unread FROM activity_marks m JOIN events e ON e.seq = m.seq
                 WHERE m.seq = ?2 AND e.tree_id = ?3 AND e.act = 'idle' AND e.act_key = ?4",
                params![seq as i64, before as i64, tree_id, key],
            )?;
        }
        if let Some(words) = words {
            c.execute("INSERT OR REPLACE INTO turn_words(seq, words) VALUES(?1, ?2)", params![seq as i64, words])?;
        }
        let ev = ArmadaEvent { seq, ts, tree_id: tree_id.to_owned(), agent_id: agent_id.map(str::to_owned), handle: handle.map(str::to_owned), kind, summary, payload, last_message };
        replies::message_said(c, seq as i64, tree_id, agent_id, kind, &ev.payload)?;
        // (What a search of Activity reads of it, written with it: a listed event's words.)
        if let (Some(act), Some(key)) = (act.filter(|a| LISTED_ACTS.contains(a) || *a == act::MESSAGE), act_key.as_deref()) {
            let sent = Self::sent_file(c, act, key, tree_id)?;
            let (who, words) = crate::engine::activity::search_text(&ev, act, key, sent.as_ref());
            c.execute(
                "INSERT INTO activity_text(seq, tree_id, who, who_key, words) VALUES(?1, ?2, ?3, ?4, ?5) ON CONFLICT(seq) DO NOTHING",
                params![seq as i64, tree_id, who, who.to_lowercase(), words],
            )?;
        }
        Ok(ev)
    }

    /// The file an event of `act` [`act::FILE`] sent (item `item`), while it is on the host:
    /// its row says its size and note with its name.
    fn sent_file(c: &Connection, act: &str, item: &str, tree_id: &str) -> Result<Option<olo_armada_proto::files::Delivery>, DbError> {
        if act != act::FILE {
            return Ok(None);
        }
        let json: Option<String> = c.prepare_cached("SELECT delivery_json FROM deliveries WHERE item_id = ?1 AND tree_id = ?2")?.query_row(params![item, tree_id], |r| r.get(0)).optional()?;
        Ok(json.and_then(|j| serde_json::from_str(&j).ok()))
    }

    /// The newest `limit` events of `tree_id` a list reaches back through ([`LISTED`]: a pin's
    /// changes and a turn's end apart), newest first, each with `person`'s marks: read by
    /// their own index, never past them, whatever else the tree has done.
    pub fn activity_reach(&self, tree_id: &str, person: &str, limit: usize) -> Result<Vec<ActRow>, DbError> {
        let sql = format!(
            "SELECT {ACT_COLS} FROM events e
             LEFT JOIN activity_marks m ON m.seq = e.seq AND m.person = ?2
             WHERE e.tree_id = ?1 AND e.act IN {LISTED} ORDER BY e.seq DESC LIMIT ?3"
        );
        let c = self.read_conn();
        let mut stmt = c.prepare_cached(&sql)?;
        let rows = stmt.query_map(params![tree_id, person, limit as i64], act_row)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The newest event of `act` about each of `keys` in `tree_id` (what is still asked of a
    /// person, or still on the host, however far back), with `person`'s marks.
    pub fn activity_by_keys(&self, tree_id: &str, person: &str, act: &str, keys: &[&str]) -> Result<Vec<ActRow>, DbError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let c = self.read_conn();
        let mut stmt = c.prepare_cached(&format!(
            "SELECT {ACT_COLS} FROM events e
             LEFT JOIN activity_marks m ON m.seq = e.seq AND m.person = ?2
             WHERE e.tree_id = ?1 AND e.act_key = ?3 AND e.act = ?4 ORDER BY e.seq DESC LIMIT 1"
        ))?;
        let mut out = Vec::new();
        for key in keys {
            if let Some(row) = stmt.query_row(params![tree_id, person, key, act], act_row).optional()? {
                out.push(row);
            }
        }
        Ok(out)
    }

    /// Event `seq` of `tree_id` as Activity reads it, with `person`'s marks, where it is
    /// something to Activity (a pin's change and a turn's end too, which a list says in rows
    /// of their own): what [`crate::activity`]'s `show` says, however far back.
    pub fn activity_row(&self, tree_id: &str, person: &str, seq: u64) -> Result<Option<ActRow>, DbError> {
        let c = self.read_conn();
        Ok(c.prepare_cached(&format!(
            "SELECT {ACT_COLS}, CASE WHEN e.act = '{}' THEN e.act_by END FROM events e
             LEFT JOIN activity_marks m ON m.seq = e.seq AND m.person = ?2
             WHERE e.seq = ?3 AND e.tree_id = ?1 AND e.act IS NOT NULL AND e.act_key IS NOT NULL",
            act::MESSAGE
        ))?
        .query_row(params![tree_id, person, seq as i64], |r| Ok(ActRow { sender: r.get(8)?, ..act_row(r)? }))
        .optional()?)
    }

    /// One step of a search of `tree_id`'s Activity: of the next `batch` events a list
    /// reaches below `below` (newest first, by the list's own index), those `find` matches
    /// by their words and who (`activity_text`, read only where it asks for either: an event
    /// of an older database is found by its kind, when and marks before its words are
    /// stored) and when, of `acts` (none: every listed one) and archived by `person` or not
    /// as `archived` says, with `person`'s marks. Of an
    /// approval or a question asked again, its newest asking alone, as a list has it. One
    /// read on a connection of the readers' ([`Db::read_conn`]), given back between steps, so
    /// a search of a long history keeps none from the others for long.
    /// Where the next step begins, or none after the last. (What it is to the person,
    /// `is:`, is judged after: an archived job's items are seen by everyone.)
    #[allow(clippy::too_many_arguments)]
    pub fn activity_find_step(
        &self,
        tree_id: &str,
        person: &str,
        find: &ActivityFind,
        acts: &[&str],
        within: FindIn,
        archived: bool,
        below: u64,
        batch: usize,
    ) -> Result<(Vec<ActRow>, Option<u64>), DbError> {
        use rusqlite::types::Value;
        let of = within.sql();
        let below = below.min(i64::MAX as u64) as i64;
        let text = if find.reads_words() { "JOIN activity_text t ON t.seq = e.seq" } else { "" };
        let mut sql = format!(
            "SELECT {ACT_COLS}, e.act_by FROM events e
             {text}
             LEFT JOIN activity_marks m ON m.seq = e.seq AND m.person = ?2
             WHERE e.tree_id = ?1 AND {of} AND e.seq < ?3 AND e.seq >= ?4 AND COALESCE(m.archived, 0) = ?5
               AND {NEWEST_ASKING}"
        );
        let mut values: Vec<Value> = vec![Value::Null; 5];
        let mut bind = |sql: &mut String, v: Value| {
            values.push(v);
            sql.push_str(&format!("?{}", values.len()));
        };
        if !acts.is_empty() {
            sql.push_str(" AND e.act IN (");
            for (i, a) in acts.iter().enumerate() {
                if i > 0 {
                    sql.push_str(", ");
                }
                bind(&mut sql, Value::Text((*a).to_owned()));
            }
            sql.push(')');
        }
        if let Some(since) = find.since_ms {
            sql.push_str(" AND e.ts >= ");
            bind(&mut sql, Value::Integer(since));
        }
        if let Some(until) = find.until_ms {
            sql.push_str(" AND e.ts < ");
            bind(&mut sql, Value::Integer(until));
        }
        for term in &find.terms {
            let column = match term.key.as_deref() {
                None => "words",
                Some("by" | "who") => "who",
                _ => continue,
            };
            sql.push_str(if term.not { " AND NOT (" } else { " AND (" });
            for (i, value) in term.any.iter().enumerate() {
                if i > 0 {
                    sql.push_str(" OR ");
                }
                // (Words anywhere in an item's, ignoring case: both lower-cased, as
                // `ActivityFind::matches` has them; who whole.)
                if column == "words" {
                    sql.push_str("instr(t.words, ");
                    bind(&mut sql, Value::Text(value.to_lowercase()));
                    sql.push_str(") > 0");
                } else {
                    sql.push_str("t.who_key = ");
                    bind(&mut sql, Value::Text(value.to_lowercase()));
                }
            }
            sql.push(')');
        }
        sql.push_str(" ORDER BY e.seq DESC");
        let c = self.read_conn();
        // (Where the step ends: the `batch`th listed event below it, read by the index alone.)
        let floor: Option<i64> = c
            .prepare_cached(&format!("SELECT e.seq FROM events e WHERE e.tree_id = ?1 AND {of} AND e.seq < ?2 ORDER BY e.seq DESC LIMIT 1 OFFSET ?3"))?
            .query_row(params![tree_id, below, batch.max(1) as i64 - 1], |r| r.get(0))
            .optional()?;
        values[0] = Value::Text(tree_id.to_owned());
        values[1] = Value::Text(person.to_owned());
        values[2] = Value::Integer(below);
        values[3] = Value::Integer(floor.unwrap_or(0));
        values[4] = Value::Integer(i64::from(archived));
        let rows = c
            .prepare_cached(&sql)?
            .query_map(rusqlite::params_from_iter(values), |r| {
                let row = act_row(r)?;
                Ok(ActRow { sender: r.get::<_, Option<String>>(8)?.filter(|_| row.act == act::MESSAGE), ..row })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok((rows, floor.filter(|f| *f > 0).map(|f| f as u64)))
    }

    /// The events below `below` that `person` keeps unread, of those a list of `tree_id`
    /// reaches back through: listed however far back they are, as what is still asked of them
    /// is. Read by the marks that keep them, few whatever the history.
    pub fn activity_kept_unread(&self, tree_id: &str, person: &str, below: u64) -> Result<Vec<ActRow>, DbError> {
        let c = self.read_conn();
        let mut stmt = c.prepare_cached(&format!(
            "SELECT {ACT_COLS} FROM activity_marks m JOIN events e ON e.seq = m.seq
             WHERE m.tree_id = ?1 AND m.person = ?2 AND m.unread > 0 AND m.seq < ?3 AND m.seen_at IS NULL AND m.archived = 0
               AND e.act IN {LISTED} AND {NEWEST_ASKING} ORDER BY m.seq DESC"
        ))?;
        let rows = stmt.query_map(params![tree_id, person, below.min(i64::MAX as u64) as i64], act_row)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// How many items of `tree_id` there are below `below`, a list's oldest, as a search of
    /// its whole history would find them: all of them, or those `archived_by` a person. By
    /// what [`Db::count_activity_older`] keeps and what has come below since, which is added
    /// to it, one step of it at most. None where nothing is kept, or more than that has come:
    /// [`Db::count_activity_older`] is to count it first, on a thread, as a list waits for this.
    pub fn activity_older(&self, tree_id: &str, archived_by: Option<&str>, below: u64) -> Result<Option<ActCounts>, DbError> {
        let of = (tree_id.to_owned(), archived_by.map(str::to_owned));
        let to = match self.older.lock().unwrap_or_else(|e| e.into_inner()).of.get(&of) {
            Some((to, counts)) if *to == below => return Ok(Some(counts.clone())),
            Some((to, _)) if *to < below => *to,
            _ => return Ok(None),
        };
        if self.older_step(tree_id, to as i64, below.min(i64::MAX as u64) as i64)?.is_some() {
            return Ok(None);
        }
        // (Forgotten since: to be counted whole, not here.)
        self.count_older(of, below, Some(to))
    }

    /// Counts what [`Db::activity_older`] says of `tree_id`, to be kept: on from what is kept
    /// already, or whole. Read from the disk, a long history takes seconds.
    pub fn count_activity_older(&self, tree_id: &str, archived_by: Option<&str>, below: u64) -> Result<(), DbError> {
        self.count_older((tree_id.to_owned(), archived_by.map(str::to_owned)), below, None).map(|_| ())
    }

    /// The listed event of `tree_id` a step past `from`, where there is one before `below`.
    fn older_step(&self, tree_id: &str, from: i64, below: i64) -> Result<Option<i64>, DbError> {
        Ok(self
            .read_conn()
            .prepare_cached(&format!("SELECT seq FROM events WHERE tree_id = ?1 AND act IN {LISTED} AND seq >= ?2 AND seq < ?3 ORDER BY seq LIMIT 1 OFFSET ?4"))?
            .query_row(params![tree_id, from, below, OLDER_STEP], |r| r.get(0))
            .optional()?)
    }

    /// The items below `below` counted, on from what is kept of them, and kept, unless one
    /// already read changed meanwhile. `only_from`: only where they are kept up to there or
    /// further, else none are counted.
    fn count_older(&self, of: OlderOf, below: u64, only_from: Option<u64>) -> Result<Option<ActCounts>, DbError> {
        // (Taken up in one hold with what it goes on from: a change after is told of it.)
        let (id, from, counts) = {
            let mut older = self.older.lock().unwrap_or_else(|e| e.into_inner());
            let (from, counts) = match older.of.get(&of) {
                Some((to, counts)) if *to <= below && only_from.is_none_or(|from| *to >= from) => (*to, counts.clone()),
                _ if only_from.is_some() => return Ok(None),
                _ => (0, ActCounts::new()),
            };
            older.last += 1;
            let id = older.last;
            older.under_way.insert(id, OlderCount { of: of.clone(), to: from, spoiled: false });
            (id, from, counts)
        };
        let counted = self.count_older_steps(id, &of, from, below, counts);
        let mut older = self.older.lock().unwrap_or_else(|e| e.into_inner());
        let spoiled = older.under_way.remove(&id).is_none_or(|c| c.spoiled);
        let counts = counted?;
        if !spoiled {
            older.of.insert(of, (below, counts.clone()));
        }
        Ok(Some(counts))
    }

    /// `counts` with the items from `from` up to `below` added, a step at a time, by count
    /// `id` of those under way.
    fn count_older_steps(&self, id: u64, (tree_id, archived_by): &OlderOf, from: u64, below: u64, mut counts: ActCounts) -> Result<ActCounts, DbError> {
        let (mut from, below) = (from as i64, below.min(i64::MAX as u64) as i64);
        let of = match archived_by {
            None => "events e",
            Some(_) => "activity_marks m CROSS JOIN events e ON e.seq = m.seq AND m.tree_id = ?1 AND m.person = ?4 AND m.archived = 1 AND m.seq >= ?2 AND m.seq < ?3",
        };
        // (An agent's handle says who; the words stored for the rest do.)
        let named = "(e.act = 'people' OR e.handle IS NULL OR substr(e.handle, 1, 1) = '@')";
        let as_what = counted_as();
        let sql = format!(
            "SELECT {as_what}, e.handle, COALESCE(t.who, ''), {ACTIVITY_WRITER}, COUNT(*) FROM {of}
             LEFT JOIN activity_text t ON t.seq = e.seq AND {named}
             WHERE e.tree_id = ?1 AND e.act IN {LISTED} AND e.seq >= ?2 AND e.seq < ?3 AND ?4 IS ?4 AND {NEWEST_ASKING} GROUP BY 1, 2, 3, 4"
        );
        while from < below {
            let to = self.older_step(tree_id, from, below)?.unwrap_or(below);
            // (Said before it is read: one of these changed as it is read may be counted as
            // it was.)
            if let Some(count) = self.older.lock().unwrap_or_else(|e| e.into_inner()).under_way.get_mut(&id) {
                count.to = to as u64;
            }
            let c = self.read_conn();
            let mut stmt = c.prepare_cached(&sql)?;
            let mut rows = stmt.query(params![tree_id, from, to, archived_by])?;
            while let Some(r) = rows.next()? {
                *counts.entry((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)).or_default() += r.get::<_, i64>(4)?.max(0) as u32;
            }
            from = to;
        }
        Ok(counts)
    }

    /// Whether the older items of `tree_id`, and those `person` archived, are to be counted by
    /// who asks: not where another counts them already, till [`Db::older_counted`].
    pub fn older_to_count(&self, tree_id: &str, person: Option<&str>) -> bool {
        self.older.lock().unwrap_or_else(|e| e.into_inner()).counting.insert((tree_id.to_owned(), person.map(str::to_owned)))
    }

    pub fn older_counted(&self, tree_id: &str, person: Option<&str>) {
        self.older.lock().unwrap_or_else(|e| e.into_inner()).counting.remove(&(tree_id.to_owned(), person.map(str::to_owned)));
    }

    /// Event `oldest`, and maybe later ones, changed in what [`Db::activity_older`] counts
    /// them by, once that is committed: what it keeps of each tree and person `of` names is
    /// counted again, where that event is in it, and so is a count of theirs under way that
    /// has read it.
    fn forget_older(&self, oldest: u64, of: impl Fn(&str, Option<&str>) -> bool) {
        let mut older = self.older.lock().unwrap_or_else(|e| e.into_inner());
        for count in older.under_way.values_mut().filter(|c| c.to > oldest && of(&c.of.0, c.of.1.as_deref())) {
            count.spoiled = true;
        }
        older.of.retain(|(tree, person), (to, _)| *to <= oldest || !of(tree, person.as_deref()));
    }

    /// The asking before event `seq` of what `key` of `tree_id` is about.
    fn asked_before(&self, tree_id: &str, key: &str, seq: u64) -> Result<Option<u64>, DbError> {
        let c = self.read_conn();
        let last: Option<i64> =
            c.prepare_cached("SELECT MAX(seq) FROM events WHERE tree_id = ?1 AND act_key = ?2 AND act = 'wants' AND seq < ?3")?.query_row(params![tree_id, key, seq as i64], |r| r.get(0))?;
        Ok(last.map(|s| s as u64))
    }

    /// Permanent IDs for the file, job and pin events on this page.
    /// Only readers restricted to part of a project need this extra read.
    pub(crate) fn activity_writers(&self, tree: &str, seqs: &[u64]) -> Result<HashMap<u64, String>, DbError> {
        if seqs.is_empty() {
            return Ok(HashMap::new());
        }
        let c = self.read_conn();
        let mut stmt = c.prepare_cached(&format!("SELECT e.seq, {ACTIVITY_WRITER} FROM json_each(?2) j CROSS JOIN events e ON e.seq = j.value WHERE e.tree_id = ?1"))?;
        let rows = stmt.query_map(params![tree, serde_json::to_string(seqs)?], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, Option<String>>(1)?)))?;
        let mut writers = HashMap::new();
        for row in rows {
            let (seq, writer) = row?;
            if let Some(id) = writer {
                writers.insert(seq, id);
            }
        }
        Ok(writers)
    }

    /// Who each of events `seqs` is of, as a list's Who column says it (an agent's handle, a
    /// person's name), where its words for a search are stored: what a list's counts by who
    /// read for the items no agent's handle says (what people did).
    pub fn activity_whos(&self, seqs: &[u64]) -> Result<HashMap<u64, String>, DbError> {
        if seqs.is_empty() {
            return Ok(HashMap::new());
        }
        let c = self.read_conn();
        let mut stmt = c.prepare_cached("SELECT t.seq, t.who FROM json_each(?1) j JOIN activity_text t ON t.seq = j.value WHERE t.who <> ''")?;
        let whos = stmt.query_map(params![serde_json::to_string(seqs)?], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, String>(1)?)))?.collect::<Result<_, _>>()?;
        Ok(whos)
    }

    /// How far the words a search of Activity reads have been stored for an older
    /// database's events ([`Db::fill_activity_text_step`]): seqs gone through, of how many.
    /// None where every event has its words.
    pub fn activity_text_reading(&self) -> Option<(u64, u64)> {
        let todo = self.text_todo.lock().unwrap_or_else(|e| e.into_inner());
        if todo.is_empty() {
            return None;
        }
        let of = self.text_of.load(std::sync::atomic::Ordering::Acquire).max(1);
        let left = spanned(&todo).min(of);
        Some(((of - left) as u64, of as u64))
    }

    /// One step of storing the words a search of Activity reads, for events written before
    /// a build that writes them with each (newest first, so a search finds the newest at
    /// once): the next `batch` seqs of the newest range still to do, each listed event among
    /// them without its words given them, and where the filling stands kept with them, in
    /// one transaction. Their words are made between two holds of the lock, never under it.
    /// Whether more is left.
    pub fn fill_activity_text_step(&self, batch: u64) -> Result<bool, DbError> {
        type Raw = (i64, String, Option<String>, Option<String>, String, String, String, Option<String>, i64, String, String, Option<String>);
        let Some((lo, hi)) = self.text_todo.lock().unwrap_or_else(|e| e.into_inner()).first().copied() else { return Ok(false) };
        let from = (hi - batch.max(1) as i64 + 1).max(lo);
        let raw: Vec<Raw> = {
            let c = self.read_conn();
            let mut stmt = c.prepare_cached(&format!(
                "SELECT e.seq, e.tree_id, e.agent_id, e.handle, e.kind, e.summary, e.payload_json, e.last_message, e.ts, e.act, COALESCE(e.act_key, ''),
                        CASE WHEN e.act = 'file' THEN (SELECT d.delivery_json FROM deliveries d WHERE d.item_id = e.act_key AND d.tree_id = e.tree_id) END
                 FROM events e LEFT JOIN activity_text t ON t.seq = e.seq
                 WHERE e.seq BETWEEN ?1 AND ?2 AND e.act IN {LISTED} AND t.seq IS NULL"
            ))?;
            stmt.query_map(params![from, hi], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?)))?
                .collect::<Result<_, _>>()?
        };
        let said: Vec<(i64, String, String)> = raw
            .into_iter()
            .map(|(seq, tree_id, agent_id, handle, kind, summary, payload, last_message, ts, act, key, sent)| {
                let kind: EventKind = serde_json::from_str(&kind).unwrap_or(EventKind::Unknown);
                let payload = serde_json::from_str(&payload).unwrap_or(serde_json::Value::Null);
                let ev = ArmadaEvent { seq: seq as u64, ts, tree_id, agent_id, handle, kind, summary, payload, last_message };
                let sent: Option<olo_armada_proto::files::Delivery> = sent.and_then(|j| serde_json::from_str(&j).ok());
                let (who, words) = crate::engine::activity::search_text(&ev, &act, &key, sent.as_ref());
                (seq, who, words)
            })
            .collect();
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut todo = self.text_todo.lock().unwrap_or_else(|e| e.into_inner());
        let tx = write_tx(&c)?;
        {
            // (Only where its event is still there: one a retention took meanwhile leaves
            // none behind.)
            let mut put = tx.prepare_cached("INSERT INTO activity_text(seq, tree_id, who, who_key, words) SELECT seq, tree_id, ?2, ?3, ?4 FROM events WHERE seq = ?1 ON CONFLICT(seq) DO NOTHING")?;
            for (seq, who, words) in &said {
                put.execute(params![seq, who, who.to_lowercase(), words])?;
            }
        }
        let mut left = todo.clone();
        if from <= lo {
            left.remove(0);
        } else {
            left[0].1 = from - 1;
        }
        tx.execute("INSERT INTO daemon_meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value", params![TEXT_TODO, serde_json::to_string(&left)?])?;
        if left.is_empty() {
            tx.execute("DELETE FROM daemon_meta WHERE key = ?1", params![TEXT_OF])?;
        }
        tx.commit()?;
        *todo = left;
        // (Every item has its who now.)
        if todo.is_empty() {
            self.forget_older(0, |_, _| true);
        }
        Ok(!todo.is_empty())
    }

    /// Pin `name`'s changes in a row, where its newest event is one of them: the newest, how
    /// many changes the run has, and of them those after the newest `person` has seen (and
    /// where those begin).
    pub fn pin_run(&self, tree_id: &str, person: &str, name: &str) -> Result<Option<PinRun>, DbError> {
        self.pin_run_to(tree_id, person, name, i64::MAX as u64)
    }

    /// [`Db::pin_run`] as it was when event `to` was the pin's newest.
    pub fn pin_run_to(&self, tree_id: &str, person: &str, name: &str, to: u64) -> Result<Option<PinRun>, DbError> {
        let c = self.read_conn();
        let head = c
            .prepare_cached(&format!(
                "SELECT {ACT_COLS}, COALESCE(e.act_n, 1), COALESCE(e.act_from, e.seq), e.act_by, COALESCE(e.act_by_from, e.seq),
                     CASE WHEN e.handle IS NULL THEN json_extract(e.payload_json, '$.by_person') END,
                     CASE e.act WHEN 'pin_changed' THEN json_extract(e.payload_json, '$.counted_to') END FROM events e
                 LEFT JOIN activity_marks m ON m.seq = e.seq AND m.person = ?2
                 WHERE e.tree_id = ?1 AND e.act_key = ?3 AND e.act IN ('pin', 'pin_changed') AND e.seq <= ?4 ORDER BY e.seq DESC LIMIT 1"
            ))?
            .query_row(params![tree_id, person, name, to as i64], |r| {
                Ok((act_row(r)?, r.get::<_, i64>(8)?, r.get::<_, i64>(9)?, r.get::<_, Option<String>>(10)?, r.get::<_, i64>(11)?, r.get::<_, Option<String>>(12)?, r.get::<_, Option<i64>>(13)?))
            })
            .optional()?;
        let Some((head, total, from, by, by_from, by_person, number)) = head.filter(|(h, ..)| h.act == act::PIN_CHANGED) else { return Ok(None) };
        // act_n is cumulative. The first surviving event tells us how
        // many changes expired before it, including grouped changes.
        let (from, expired): (i64, i64) = c
            .prepare_cached(
                "SELECT seq, CASE WHEN seq = ?3 THEN 0 ELSE MAX(0, COALESCE(act_n, 1) - COALESCE(json_extract(payload_json, '$.count'), 1)) END
             FROM events WHERE tree_id = ?1 AND act_key = ?2 AND act = 'pin_changed' AND seq BETWEEN ?3 AND ?4 ORDER BY seq LIMIT 1",
            )?
            .query_row(params![tree_id, name, from, head.seq as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
        // (Seen up to its newest seen: what came after is news, however many.)
        let seen: Option<(i64, i64)> = c
            .prepare_cached(
                "SELECT e.seq, COALESCE(e.act_n, 1) FROM events e JOIN activity_marks m ON m.seq = e.seq AND m.person = ?2 AND m.seen_at IS NOT NULL
                 WHERE e.tree_id = ?1 AND e.act_key = ?3 AND e.act = 'pin_changed' AND e.seq BETWEEN ?4 AND ?5 ORDER BY e.seq DESC LIMIT 1",
            )?
            .query_row(params![tree_id, person, name, from, to as i64], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let (seen_seq, seen_n) = seen.unwrap_or((from - 1, expired));
        let unseen_from: Option<i64> = if seen_seq >= head.seq as i64 {
            None
        } else if seen_seq < from {
            Some(from)
        } else {
            c.prepare_cached("SELECT seq FROM events WHERE tree_id = ?1 AND act_key = ?2 AND act = 'pin_changed' AND seq > ?3 ORDER BY seq LIMIT 1")?.query_row(params![tree_id, name, seen_seq], |r| r.get(0)).optional()?
        };
        Ok(Some(PinRun {
            head,
            by_person,
            total: (total - expired).max(1) as u64,
            from: from as u64,
            by,
            by_from: by_from as u64,
            to: number.map(|to| to as u64),
            unseen: (total - seen_n).max(0) as u64,
            unseen_from: unseen_from.map(|s| s as u64),
        }))
    }

    /// The last of pin `name`'s changes written straight after event `seq` that a person was
    /// given on its row while they were counted, where any were: as their events say
    /// (`shown_on`), or are still to (`unsaid`).
    pub fn pin_changes_shown_on(&self, tree_id: &str, name: &str, seq: u64, unsaid: &HashSet<u64>) -> Result<Option<u64>, DbError> {
        let c = self.read_conn();
        let mut after = c.prepare_cached(
            "SELECT e.seq, EXISTS(SELECT 1 FROM json_each(e.payload_json, '$.shown_on') WHERE value = ?3) FROM events e
             WHERE e.tree_id = ?1 AND e.act_key = ?2 AND e.act IN ('pin', 'pin_changed') AND e.seq > ?3 ORDER BY e.seq",
        )?;
        let mut after = after.query(params![tree_id, name, seq as i64])?;
        let mut last = None;
        while let Some(r) = after.next()? {
            let change = r.get::<_, i64>(0)? as u64;
            if !r.get::<_, bool>(1)? && !unsaid.contains(&change) {
                break;
            }
            last = Some(change);
        }
        Ok(last)
    }

    /// Pins' changes that a person was given on another event's row, said so only once they were
    /// written: that event, and each one's own (`shown_on`, [`Db::pin_changes_shown_on`]). One
    /// that is refused leaves the rest written: those refused, and why.
    pub fn pin_changes_were_on(&self, shown: &[(u64, u64)]) -> Result<HashMap<(u64, u64), DbError>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = write_tx(&c)?;
        let mut refused = HashMap::new();
        for (on, seq) in shown {
            let said = tx
                .prepare_cached(
                    "UPDATE events SET payload_json = json_set(payload_json, '$.shown_on', json_insert(COALESCE(json_extract(payload_json, '$.shown_on'), '[]'), '$[#]', ?2))
                     WHERE seq = ?1 AND NOT EXISTS(SELECT 1 FROM json_each(payload_json, '$.shown_on') WHERE value = ?2)",
                )?
                .execute(params![*seq as i64, *on as i64]);
            if let Err(e) = said {
                // (A full disk, say, ends the whole transaction: none of them is written.)
                if tx.is_autocommit() {
                    return Err(e.into());
                }
                refused.insert((*on, *seq), e.into());
            }
        }
        tx.commit()?;
        Ok(refused)
    }

    /// How far an older database's reading for Activity has come, where one is under way:
    /// events read, of how many. `None` where its events are all read (or it had none to).
    pub fn activity_filling(&self) -> Option<(u64, u64)> {
        use std::sync::atomic::Ordering::Acquire;
        let end = self.fill_end.load(Acquire);
        if end == 0 {
            return None;
        }
        let (first, next) = (self.fill_first.load(Acquire), self.fill_next.load(Acquire));
        Some(((next - first).max(0) as u64, (end - first + 1).max(1) as u64))
    }

    /// One step of an older database's reading for Activity: the next `batch` events made
    /// what they are to it, and where the reading stands kept with them, in one transaction
    /// (so a daemon ended between two goes on from the last, never from nothing and never
    /// past what it read). After the last, the pin changes written meanwhile are counted into
    /// their runs again and the reading is said done. Whether more is left.
    pub fn fill_activity_step(&self, state: &mut FillState, batch: u64) -> Result<bool, DbError> {
        use std::sync::atomic::Ordering::{Acquire, Release};
        let (next, end) = (self.fill_next.load(Acquire), self.fill_end.load(Acquire));
        if end == 0 {
            return Ok(false);
        }
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let hi = (next + batch.max(1) as i64 - 1).min(end);
        let tx = write_tx(&c)?;
        fill_batch(&tx, state, next, hi)?;
        let done = hi >= end;
        if done {
            fill_runs_after(&tx, end)?;
            tx.execute("DELETE FROM daemon_meta WHERE key IN (?1, ?2, ?3)", params![FILL_FIRST, FILL_NEXT, FILL_END])?;
        } else {
            tx.execute("UPDATE daemon_meta SET value = ?2 WHERE key = ?1", params![FILL_NEXT, (hi + 1).to_string()])?;
        }
        tx.commit()?;
        if done {
            self.fill_end.store(0, Release);
            self.fill_next.store(0, Release);
            self.fill_first.store(0, Release);
        } else {
            self.fill_next.store(hi + 1, Release);
        }
        Ok(!done)
    }

    pub(crate) fn was_terminal_exit(&self, tree: &str, seq: u64) -> Result<bool, DbError> {
        let c = self.read_conn();
        Ok(c.prepare_cached("SELECT 1 FROM events WHERE tree_id = ?1 AND seq = ?2 AND act = ?3")?.exists(params![tree, seq as i64, TERMINAL_EXIT])?)
    }

    /// Events `seqs` of `tree_id`, whole (what a page shows of them). Read under the lock,
    /// made into events after it.
    pub fn events_by_seqs(&self, tree_id: &str, seqs: &[u64]) -> Result<Vec<ArmadaEvent>, DbError> {
        type Raw = (i64, i64, String, Option<String>, Option<String>, String, String, String, Option<String>);
        let raw: Vec<Raw> = {
            let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            let mut stmt = c.prepare_cached("SELECT seq, ts, tree_id, agent_id, handle, kind, summary, payload_json, last_message FROM events WHERE seq = ?1 AND tree_id = ?2")?;
            let mut out = Vec::with_capacity(seqs.len());
            for seq in seqs {
                if let Some(row) = stmt.query_row(params![*seq as i64, tree_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?))).optional()? {
                    out.push(row);
                }
            }
            out
        };
        Ok(raw
            .into_iter()
            .map(|(seq, ts, tree_id, agent_id, handle, kind, summary, payload, last_message)| ArmadaEvent {
                seq: seq as u64,
                ts,
                tree_id,
                agent_id,
                handle,
                kind: serde_json::from_str(&kind).unwrap_or(EventKind::Unknown),
                summary,
                payload: serde_json::from_str(&payload).unwrap_or(serde_json::Value::Null),
                last_message,
            })
            .collect())
    }

    /// The `approval_resolved` event for `approval_id` after `after_seq` (Auto Approve,
    /// allow rule, or an agent's answer, which has no `act_key` of a person's). Uses
    /// `idx_events_agent_seq` where `agent_id` is present, else `idx_events_tree_seq`,
    /// bounded to the next 50 events so it never scans a large history.
    pub fn approval_resolution(&self, tree_id: &str, agent_id: Option<&str>, after_seq: u64, approval_id: &str) -> Result<Option<ArmadaEvent>, DbError> {
        let kind = serde_json::to_string(&EventKind::ApprovalResolved).unwrap_or_else(|_| "\"approval_resolved\"".into());
        let rows: Vec<ArmadaEvent> = {
            let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(aid) = agent_id {
                let mut stmt = c.prepare_cached(
                    "SELECT seq, ts, tree_id, agent_id, handle, kind, summary, payload_json, last_message FROM events
                     WHERE agent_id = ?1 AND seq > ?2 ORDER BY seq ASC LIMIT 50",
                )?;
                stmt.query_map(params![aid, after_seq as i64], event_of)?.collect::<Result<Vec<_>, _>>()?
            } else {
                let mut stmt = c.prepare_cached(
                    "SELECT seq, ts, tree_id, agent_id, handle, kind, summary, payload_json, last_message FROM events
                     WHERE tree_id = ?1 AND seq > ?2 AND kind = ?3 ORDER BY seq ASC LIMIT 50",
                )?;
                stmt.query_map(params![tree_id, after_seq as i64, kind], event_of)?.collect::<Result<Vec<_>, _>>()?
            }
        };
        Ok(rows.into_iter().find(|ev| ev.tree_id == tree_id && ev.kind == EventKind::ApprovalResolved && ev.payload.get("approval_id").and_then(|v| v.as_str()) == Some(approval_id)))
    }

    /// The tree's agents as a list of what happened needs them: each one's handle, its lead,
    /// its role, its state, what it waits for, its last words; never its whole record.
    pub fn agents_now(&self, tree_id: &str) -> Result<Vec<AgentNow>, DbError> {
        type Raw = (String, String, Option<String>, Option<String>, String, String, Option<String>, Option<i64>, Option<String>);
        let raw: Vec<Raw> = {
            let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            let mut stmt = c.prepare_cached(
                "SELECT agent_id, handle, json_extract(manifest_json, '$.parent_handle'), json_extract(manifest_json, '$.role'), state_json, wait_state_json, last_message,
                        json_extract(lineage_json, '$.unsure.at_ms'), json_extract(lineage_json, '$.unsure.reported')
                 FROM agents WHERE tree_id = ?1 AND pruned = 0",
            )?;
            stmt.query_map(params![tree_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)))?.collect::<Result<Vec<_>, _>>()?
        };
        Ok(raw
            .into_iter()
            .map(|(agent_id, handle, parent, role, state, wait, last_message, unsure_at_ms, unsure_reported)| AgentNow {
                agent_id,
                handle,
                parent,
                role,
                state: serde_json::from_str(&state).unwrap_or_default(),
                wait_state: serde_json::from_str(&wait).unwrap_or_default(),
                last_message,
                unsure_at_ms,
                unsure_reported,
            })
            .collect())
    }

    /// The ids of `tree_id`'s entries under the Status Board's Decisions for Owner.
    pub fn decision_ids(&self, tree_id: &str) -> Result<std::collections::HashSet<String>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = c.prepare_cached("SELECT id FROM board WHERE tree_id = ?1 AND section = ?2")?;
        let ids = stmt.query_map(params![tree_id, BoardSection::DecisionsForOwner.as_str()], |r| r.get::<_, String>(0))?.collect::<Result<_, _>>()?;
        Ok(ids)
    }

    /// The ids of the files of `tree_id` still on the host.
    pub fn delivery_ids_of(&self, tree_id: &str) -> Result<std::collections::HashSet<String>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = c.prepare_cached("SELECT item_id FROM deliveries WHERE tree_id = ?1")?;
        let ids = stmt.query_map(params![tree_id], |r| r.get::<_, String>(0))?.collect::<Result<_, _>>()?;
        Ok(ids)
    }

    /// The names of `tree_id`'s pins.
    pub fn pin_names(&self, tree_id: &str) -> Result<std::collections::HashSet<String>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = c.prepare_cached("SELECT name FROM pins WHERE tree_id = ?1")?;
        let names = stmt.query_map(params![tree_id], |r| r.get::<_, String>(0))?.collect::<Result<_, _>>()?;
        Ok(names)
    }

    /// The asks of `tree_id`'s pins that stand now, each `ask_id` with its why as it is now
    /// (asked again, the words changed): read from inside each pin, never the pin whole.
    pub fn pin_asks(&self, tree_id: &str) -> Result<HashMap<String, String>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = c.prepare_cached(
            "SELECT json_extract(pin_json, '$.attention.ask_id'), json_extract(pin_json, '$.attention.why') FROM pins WHERE tree_id = ?1 AND json_extract(pin_json, '$.attention.ask_id') IS NOT NULL",
        )?;
        let asking: Vec<(String, String)> = stmt.query_map(params![tree_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default())))?.collect::<Result<_, _>>()?;
        // (And each that told the person what a pin waits on, while one of those still
        // waits: its words the event's. An ask its agent's `--attention` took over is said
        // in the ask's words, which come after.)
        let mut told = c.prepare_cached("SELECT DISTINCT t.value FROM pins, json_each(pins.pin_json, '$.waits.told') AS t WHERE pins.tree_id = ?1 AND t.value != ''")?;
        let mut asks: HashMap<String, String> = told.query_map(params![tree_id], |r| r.get::<_, String>(0))?.map(|id| id.map(|id| (id, String::new()))).collect::<Result<_, _>>()?;
        asks.extend(asking);
        Ok(asks)
    }

    /// Pins of `kinds` that say nothing of what they wait on ([`olo_armada_proto::PinInfo::waits`]):
    /// kept by a daemon from before it was counted, or waiting on nothing.
    pub fn pins_of_kinds_uncounted(&self, kinds: &[&str]) -> Result<Vec<olo_armada_proto::PinInfo>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = c.prepare("SELECT pin_json FROM pins WHERE json_extract(pin_json, '$.waits') IS NULL AND json_extract(pin_json, '$.kind') IN (SELECT value FROM json_each(?1))")?;
        let rows = stmt.query_map(params![serde_json::to_string(kinds)?], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows.iter().filter_map(|json| serde_json::from_str(json).ok()).collect())
    }

    /// Pins with a press on one of their items (a grid's row, a tick) that says nothing of
    /// whether its item was acted on (`PinPress::acted`), every project's: read as the
    /// daemon starts.
    pub fn pins_with_items_unacted(&self) -> Result<Vec<olo_armada_proto::PinInfo>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = c.prepare(
            "SELECT pin_json FROM pins WHERE EXISTS (SELECT 1 FROM json_each(pin_json, '$.presses') AS p \
             WHERE (json_extract(p.value, '$.row') IS NOT NULL OR json_extract(p.value, '$.ticked') IS NOT NULL) AND json_extract(p.value, '$.acted') IS NULL)",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows.iter().filter_map(|json| serde_json::from_str(json).ok()).collect())
    }

    /// Pins that wait on the person ([`olo_armada_proto::PinInfo::waits`]), every project's.
    pub fn pins_waiting(&self) -> Result<Vec<olo_armada_proto::PinInfo>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = c.prepare("SELECT pin_json FROM pins WHERE json_extract(pin_json, '$.waits') IS NOT NULL")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows.iter().filter_map(|json| serde_json::from_str(json).ok()).collect())
    }

    /// How many pins of each project want the person ([`olo_armada_proto::PinInfo::wants_person`]):
    /// its agent asks, or it waits on them.
    pub fn pins_wanting_by_tree(&self) -> Result<HashMap<String, usize>, DbError> {
        let c = self.read_conn();
        let mut stmt = c.prepare_cached(
            "SELECT tree_id, COUNT(*) FROM pins WHERE json_extract(pin_json, '$.attention') IS NOT NULL OR json_extract(pin_json, '$.waits') IS NOT NULL GROUP BY tree_id",
        )?;
        let counts = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?.map(|r| r.map(|(t, n)| (t, usize::try_from(n).unwrap_or(0)))).collect::<Result<_, _>>()?;
        Ok(counts)
    }

    /// The number each of pins `names`' newest event gives it ([`PinCounted::to`]): 0 where it
    /// has no event, or one an older build wrote.
    ///
    /// [`PinCounted::to`]: olo_armada_proto::activity::PinCounted::to
    pub fn pin_numbers(&self, tree_id: &str, names: &[String]) -> Result<HashMap<String, u64>, DbError> {
        Self::pin_numbers_in(&self.read_conn(), tree_id, names)
    }

    fn pin_numbers_in(c: &Connection, tree_id: &str, names: &[String]) -> Result<HashMap<String, u64>, DbError> {
        let mut newest = c.prepare_cached(
            "SELECT j.value, (SELECT json_extract(e.payload_json, '$.counted_to') FROM events e
             WHERE e.tree_id = ?1 AND e.act_key = j.value AND e.act IN ('pin', 'pin_changed') ORDER BY e.seq DESC LIMIT 1) FROM json_each(?2) j",
        )?;
        let numbers = newest.query_map(params![tree_id, serde_json::to_string(names)?], |r| Ok((r.get(0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0) as u64)))?.collect::<Result<_, _>>()?;
        Ok(numbers)
    }

    /// The events a mark of `person`'s on `seqs` takes, as it says how far the person had been
    /// shown each pin's changes (`counted_to`); those of a pin it names none of are taken as
    /// given. Of a pin it names, in order, those they were shown (the event's number,
    /// `counted_to`, no later than that) and those that add nothing but what they did themselves
    /// (its last `own_last` changes): never one past the first that isn't so. A change of a pin
    /// they had not been shown is left out though it is given, and one written since the mark
    /// was made is in though it isn't, to where the pin was removed, made again or given a
    /// source. What was done of its source has the number the pin had then: given by a mark from
    /// before the pin was made again, it is left out with the pin. An older build's events have
    /// no number: they are taken as given. And, by pin, the first change after those it takes,
    /// where there is one ([`Self::mark_activity_before`]'s `past`).
    pub fn pin_events_shown(&self, tree_id: &str, person: &str, seqs: &[u64], counted_to: &[olo_armada_proto::activity::PinCounted]) -> Result<(Vec<u64>, HashMap<String, u64>), DbError> {
        struct Of {
            seq: i64,
            change: bool,
            to: Option<u64>,
            /// How many of its last changes are the person's own, and whether all are.
            own: u64,
            all_own: bool,
        }
        let c = self.read_conn();
        let mut given: HashMap<String, Vec<i64>> = HashMap::new();
        let mut of_pins = c.prepare_cached("SELECT e.act_key, e.seq FROM json_each(?1) j CROSS JOIN events e ON e.seq = j.value WHERE e.tree_id = ?2 AND e.act IN ('pin', 'pin_changed')")?;
        for of in of_pins.query_map(params![serde_json::to_string(seqs)?, tree_id], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))? {
            let (name, seq) = of?;
            given.entry(name).or_default().push(seq);
        }
        const OF: &str =
            "SELECT seq, act = 'pin_changed', json_extract(payload_json, '$.counted_to'), COALESCE(json_extract(payload_json, '$.own_last'), 1), COALESCE(json_extract(payload_json, '$.count'), 1),
             COALESCE(json_extract(payload_json, '$.by_person'), '') = ?4 FROM events WHERE tree_id = ?1 AND act_key = ?2 AND act IN ('pin', 'pin_changed')";
        let of = |r: &rusqlite::Row| {
            let own = if r.get(5)? { r.get::<_, i64>(3)? } else { 0 };
            Ok(Of { seq: r.get(0)?, change: r.get(1)?, to: r.get::<_, Option<i64>>(2)?.map(|to| to as u64), own: own as u64, all_own: own >= r.get(4)? })
        };
        let mut back = c.prepare_cached(&format!("{OF} AND seq <= ?3 ORDER BY seq DESC"))?;
        let mut on = c.prepare_cached(&format!("{OF} AND seq > ?3 ORDER BY seq"))?;
        let mut taken: BTreeSet<u64> = seqs.iter().copied().collect();
        let mut past = HashMap::new();
        for counted in counted_to {
            let Some(given) = given.get(&counted.name) else { continue };
            let newest = given.iter().copied().max().unwrap_or(0);
            // (Back from the newest given to the last they were surely shown, then on from that.)
            let mut before = Vec::new();
            for e in back.query_map(params![tree_id, counted.name, newest, person], of)? {
                let e = e?;
                let shown = e.to.is_none_or(|to| to <= counted.to);
                before.push(e);
                if shown {
                    break;
                }
            }
            let (mut seen, mut last, mut next) = (counted.to, 0, None);
            let mut takes = |e: &Of| {
                let shown = e.to.is_none_or(|to| e.all_own || to.saturating_sub(e.own) <= seen);
                if shown {
                    (seen, last) = (seen.max(e.to.unwrap_or(0)), e.seq);
                    if e.change {
                        taken.insert(e.seq as u64);
                    }
                } else if e.change {
                    next = Some(e.seq as u64);
                }
                shown
            };
            if before.iter().rev().all(&mut takes) {
                for e in on.query_map(params![tree_id, counted.name, newest, person], of)? {
                    let e = e?;
                    if !e.change || e.to.is_none() || !takes(&e) {
                        break;
                    }
                }
            }
            // Reconsider only this pin's rows. A mark can name thousands of pins.
            for &seq in given {
                if seq > last {
                    taken.remove(&(seq as u64));
                }
            }
            past.extend(next.map(|next| (counted.name.clone(), next)));
        }
        Ok((taken.into_iter().collect(), past))
    }

    /// What was done of pin `name` of `tree_id` written, in its order, each with the marks people
    /// have on it: all of it or none, so what came after one of them never stands without it.
    /// Each says its number (`counted_to`: [`PinEvent::to`]).
    pub fn append_pin_events(&self, tree_id: &str, name: &str, events: Vec<PinEvent>) -> Result<Vec<ArmadaEvent>, DbError> {
        let mut written = Vec::with_capacity(events.len());
        {
            let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            let tx = write_tx(&c)?;
            for PinEvent { kind, agent_id, handle, summary, mut payload, to, marks } in events {
                // (The pin's last, where a retention sweep has left one: 0 is a number every mark
                // is past, one from before the pin was made again too.)
                let of_source = matches!(kind, EventKind::PinSourceSet | EventKind::PinSourceOff);
                let last = if of_source { Self::pin_numbers_in(&tx, tree_id, &[name.to_owned()])?.get(name).copied().filter(|&last| last > 0) } else { None };
                payload["counted_to"] = last.unwrap_or(to).into();
                let ev = Self::write_event(&tx, tree_id, agent_id.as_deref(), handle.as_deref(), kind, summary, payload, None, None)?;
                let mut looked = Vec::new();
                for mark in marks {
                    Self::mark_in(&tx, tree_id, &mark.person, &[ev.seq], mark.seen, mark.archived, mark.unread, &HashMap::new())?;
                    looked.extend(mark.looked.then_some(mark.person));
                }
                // (What they did or looked at while it was counted reads nothing they keep
                // unread.)
                Self::keep_pin_run_unread(&tx, ev.seq)?;
                for person in looked {
                    Self::looked_at(&tx, tree_id, &person, ev.seq)?;
                }
                written.push(ev);
            }
            tx.commit()?;
        }
        written.iter().for_each(|ev| self.event_appended(ev));
        Ok(written)
    }

    /// `person`'s marks put on events `seqs` of `tree_id` (any of another tree's left alone):
    /// seen or not, archived or not, kept unread or not, where given. Kept unread, an event
    /// is marked seen only where `unread` says it is read (false): an app's marks as the
    /// person looks give none. Archived, it is seen and kept unread no longer, whatever else
    /// is asked with it; and one archived already is neither made unseen nor kept unread
    /// unless it is brought back with that. What people did is never kept unread. The events
    /// marked: `seqs`, but for those left alone, and what is one item with them.
    pub fn mark_activity(&self, tree_id: &str, person: &str, seqs: &[u64], seen: Option<bool>, archived: Option<bool>, unread: Option<bool>) -> Result<Vec<u64>, DbError> {
        self.mark_activity_before(tree_id, person, seqs, seen, archived, unread, &HashMap::new())
    }

    /// [`Self::mark_activity`], of marks that waited: `past` is, by pin, the first event of
    /// the changes made after they came. Read or archived, none from there on is.
    #[allow(clippy::too_many_arguments)]
    pub fn mark_activity_before(
        &self,
        tree_id: &str,
        person: &str,
        seqs: &[u64],
        seen: Option<bool>,
        archived: Option<bool>,
        unread: Option<bool>,
        past: &HashMap<String, u64>,
    ) -> Result<Vec<u64>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = write_tx(&c)?;
        let marked = Self::mark_in(&tx, tree_id, person, seqs, seen, archived, unread, past)?;
        tx.commit()?;
        // (Nothing marked, no count is of anything else.)
        if let Some(oldest) = marked.iter().copied().min().filter(|_| archived.is_some()) {
            self.forget_older(oldest, |tree, by| tree == tree_id && by == Some(person));
        }
        Ok(marked)
    }

    #[allow(clippy::too_many_arguments)]
    fn mark_in(tx: &Connection, tree_id: &str, person: &str, seqs: &[u64], seen: Option<bool>, archived: Option<bool>, unread: Option<bool>, past: &HashMap<String, u64>) -> Result<Vec<u64>, DbError> {
        let now = now_ms();
        let (seen, unread) = if archived == Some(true) { (Some(true), Some(false)) } else { (seen, unread) };
        let anew = seen == Some(false) || unread == Some(true);
        // (By the marks as they stand now, whatever the app listed them as. The events asked
        // for lead each read here, CROSS JOIN: SQLite may else go through the tree's, and
        // through those asked for again for each.)
        let mut seqs: Vec<u64> = tx
            .prepare_cached(
                "SELECT DISTINCT e.seq FROM json_each(?1) j CROSS JOIN events e ON e.seq = j.value AND e.tree_id = ?2
                 LEFT JOIN activity_marks m ON m.seq = e.seq AND m.person = ?3 WHERE ?4 OR COALESCE(m.archived, 0) = 0",
            )?
            .query_map(params![serde_json::to_string(seqs)?, tree_id, person, !anew || archived == Some(false)], |r| r.get::<_, i64>(0))?
            .map(|s| s.map(|s| s as u64))
            .collect::<Result<_, _>>()?;
        // (A pin's changes in a row are one item, marked on its newest: made new again, the
        // whole run is, with what was written of it since the app listed it. Its newest
        // archived meanwhile, the item is. Those of the run archived before stay seen.
        // Read or archived, so is what was written since and is kept unread, by the mark
        // before this one or as the next of what was kept so. Seen in any way, so are the
        // person's own since, no news to them, up to anyone else's. What nobody marked is news
        // still, and what came after a mark that waited is, kept unread no longer. And brought
        // back, what was archived since is.)
        let (read, back, sees) = (unread == Some(false), archived == Some(false), seen == Some(true) && !anew);
        let mut news: Vec<u64> = Vec::new();
        if anew || read || back || sees {
            let mut runs = tx.prepare_cached(
                "SELECT e.act_key, COALESCE(e.act_from, e.seq), MIN(e.seq), MAX(e.seq) FROM json_each(?1) j CROSS JOIN events e ON e.seq = j.value AND e.tree_id = ?2
                 WHERE e.act = 'pin_changed' GROUP BY 1, 2",
            )?;
            // (A run ends where the pin's next event isn't of it: read no further.)
            let mut changes = tx.prepare_cached(
                "SELECT r.seq, r.act = 'pin_changed' AND COALESCE(r.act_from, r.seq) = ?4, COALESCE(m.archived, 0), COALESCE(m.unread, 0), r.handle IS NULL AND r.act_by IS ?3 FROM events r
                 LEFT JOIN activity_marks m ON m.seq = r.seq AND m.person = ?3
                 WHERE r.tree_id = ?1 AND r.act_key = ?2 AND r.act IN ('pin', 'pin_changed') AND r.seq >= ?5 ORDER BY r.seq",
            )?;
            // (Each run once, however many of its changes are asked for: whole to make it new,
            // from the first of them on to read it, and for a look only what came after them.)
            let looks = sees && !read && !back;
            let runs = runs
                .query_map(params![serde_json::to_string(&seqs)?, tree_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(if looks { 3 } else { 2 })?)))?
                .collect::<Result<Vec<_>, _>>()?;
            let mut items: BTreeSet<u64> = seqs.iter().copied().collect();
            for (key, from, first) in runs {
                let mut run: Vec<(i64, bool, bool, bool)> = Vec::new();
                let mut rows = changes.query(params![tree_id, key, person, from, if anew || read { from } else { first }])?;
                while let Some(r) = rows.next()? {
                    if !r.get::<_, bool>(1)? {
                        break;
                    }
                    run.push((r.get(0)?, r.get(2)?, r.get(3)?, r.get(4)?));
                }
                let gone = run.last().is_some_and(|(_, archived, ..)| *archived);
                // (Their own as far as nobody else's news comes between.)
                let mut next = true;
                for (seq, archived, kept, own) in run {
                    if read && seq < first {
                        if kept {
                            items.insert(seq as u64);
                        }
                        continue;
                    }
                    let before = past.get(&key).is_none_or(|past| (seq as u64) < *past);
                    let marked = if anew { back || !(gone || archived) } else { seq > first && (before && (read && kept || sees && own && next) || back && archived) };
                    next = marked || items.contains(&(seq as u64)) || next && archived;
                    if marked {
                        items.insert(seq as u64);
                    } else if anew {
                        items.remove(&(seq as u64));
                    } else if read && kept && !before {
                        news.push(seq as u64);
                    }
                }
            }
            seqs = items.into_iter().collect();
        }
        for seq in news {
            tx.execute("UPDATE activity_marks SET unread = 0 WHERE seq = ?1 AND person = ?2 AND tree_id = ?3", params![seq as i64, person, tree_id])?;
        }
        // (A turn's end told again (`corrects`) is that turn's end: a mark put on the one
        // before, by an app that listed it before the second came, is put on the second too,
        // and on one that corrects that; not made new where that one is archived. The second
        // is its agent's next turn's end, so each marked is looked past once, by its key's
        // index, in one statement.)
        {
            let mut again = tx.prepare_cached(
                "SELECT c.seq FROM json_each(?1) j CROSS JOIN events h ON h.seq = j.value AND h.tree_id = ?2 AND h.act = 'idle'
                 JOIN events c ON c.seq = (SELECT MIN(n.seq) FROM events n WHERE n.tree_id = h.tree_id AND n.act_key = h.act_key AND n.seq > h.seq AND n.act = 'idle')
                 WHERE json_extract(c.payload_json, '$.corrects') = h.seq
                   AND (?4 OR NOT EXISTS (SELECT 1 FROM activity_marks m WHERE m.seq = c.seq AND m.person = ?3 AND m.archived = 1))",
            )?;
            let mut asked = seqs.clone();
            let mut marked: HashSet<u64> = seqs.iter().copied().collect();
            while !asked.is_empty() {
                let found: Vec<u64> =
                    again.query_map(params![serde_json::to_string(&asked)?, tree_id, person, !anew || archived == Some(false)], |r| r.get::<_, i64>(0).map(|s| s as u64))?.collect::<Result<_, _>>()?;
                asked = found.into_iter().filter(|s| marked.insert(*s)).collect();
                seqs.extend(&asked);
            }
        }
        for seq in &seqs {
            tx.execute(
                "INSERT INTO activity_marks(seq, person, tree_id, seen_at, archived)
                 SELECT seq, ?2, tree_id, NULL, 0 FROM events WHERE seq = ?1 AND tree_id = ?3
                 ON CONFLICT(seq, person) DO NOTHING",
                params![*seq as i64, person, tree_id],
            )?;
            let seq = *seq as i64;
            if unread == Some(false) {
                tx.execute("UPDATE activity_marks SET unread = 0 WHERE seq = ?1 AND person = ?2 AND tree_id = ?3", params![seq, person, tree_id])?;
            }
            if unread == Some(true) {
                tx.execute(
                    "UPDATE activity_marks SET unread = 1, seen_at = NULL WHERE seq = ?1 AND person = ?2 AND tree_id = ?3 AND (SELECT act NOT IN ('people', 'message') OR act_key = 'reply:' || ?2 FROM events WHERE seq = ?1)",
                    params![seq, person, tree_id],
                )?;
            }
            if let Some(seen) = seen.filter(|_| unread != Some(true)) {
                // (Seen as the person looks: not where they keep it unread. Unseen always.)
                tx.execute(
                    "UPDATE activity_marks SET seen_at = ?3 WHERE seq = ?1 AND person = ?2 AND tree_id = ?4 AND (?3 IS NULL OR unread = 0 OR seen_at IS NOT NULL)",
                    params![seq, person, seen.then_some(now), tree_id],
                )?;
                if seen && unread.is_none() {
                    Self::looked_at(tx, tree_id, person, seq as u64)?;
                }
            }
            if let Some(archived) = archived {
                tx.execute("UPDATE activity_marks SET archived = ?3 WHERE seq = ?1 AND person = ?2 AND tree_id = ?4", params![seq, person, archived as i64, tree_id])?;
            }
        }
        Ok(seqs)
    }

    /// The pins whose changes are among events `seqs` of `tree_id`, by name.
    pub fn pins_changed_in(&self, tree_id: &str, seqs: &[u64]) -> Result<Vec<String>, DbError> {
        let c = self.read_conn();
        let mut stmt = c.prepare_cached("SELECT DISTINCT e.act_key FROM json_each(?1) j CROSS JOIN events e ON e.seq = j.value AND e.tree_id = ?2 WHERE e.act = 'pin_changed'")?;
        Ok(stmt.query_map(params![serde_json::to_string(seqs)?, tree_id], |r| r.get(0))?.collect::<Result<_, _>>()?)
    }

    /// Who has archived event `seq`.
    pub fn archived_by(&self, seq: u64) -> Result<HashSet<String>, DbError> {
        let c = self.read_conn();
        let mut stmt = c.prepare_cached("SELECT person FROM activity_marks WHERE seq = ?1 AND archived = 1")?;
        Ok(stmt.query_map(params![seq as i64], |r| r.get(0))?.collect::<Result<_, _>>()?)
    }

    /// `person` looked at event `seq`: where they keep it unread it stays so, and says they did.
    fn looked_at(c: &Connection, tree_id: &str, person: &str, seq: u64) -> Result<(), DbError> {
        c.prepare_cached("UPDATE activity_marks SET unread = ?4 WHERE seq = ?1 AND person = ?2 AND tree_id = ?3 AND unread > 0 AND seen_at IS NULL")?
            .execute(params![seq as i64, person, tree_id, LOOKED])?;
        Ok(())
    }

    /// Event `seq`, a pin's changes just written, kept unread by each person who keeps the
    /// changes before it in the same run so: a run is one item, marked on its newest. (Not by
    /// one who has archived it since.) They haven't looked at it yet, but where they made it
    /// themselves and had looked at what came before.
    fn keep_pin_run_unread(c: &Connection, seq: u64) -> Result<(), DbError> {
        c.prepare_cached(
            "INSERT INTO activity_marks(seq, person, tree_id, seen_at, archived, unread)
             SELECT e.seq, m.person, m.tree_id, NULL, 0, CASE WHEN e.handle IS NULL AND e.act_by IS m.person THEN m.unread ELSE 1 END FROM events e JOIN activity_marks m
                 ON m.seq = (SELECT MAX(b.seq) FROM events b WHERE b.tree_id = e.tree_id AND b.act_key = e.act_key AND b.act = 'pin_changed' AND b.seq < e.seq AND b.seq >= COALESCE(e.act_from, e.seq))
             WHERE e.seq = ?1 AND e.act = 'pin_changed' AND m.unread > 0 AND m.seen_at IS NULL
             ON CONFLICT(seq, person) DO UPDATE SET unread = excluded.unread, seen_at = NULL WHERE archived = 0",
        )?
        .execute(params![seq as i64])?;
        Ok(())
    }

    pub fn list_events_since(&self, tree_id: &str, since_seq: u64, kinds: &[EventKind], limit: usize) -> Result<Vec<ArmadaEvent>, DbError> {
        type RawEvent = (i64, i64, String, Option<String>, Option<String>, String, String, String, Option<String>);
        let limit = if limit == 0 { 200 } else { limit.min(1000) } as i64;
        let raw_rows: Vec<RawEvent> = if kinds.is_empty() {
            let c = self.read_conn();
            let mut stmt = c.prepare_cached(
                "SELECT seq, ts, tree_id, agent_id, handle, kind, summary, payload_json, last_message
                 FROM events WHERE tree_id = ?1 AND seq > ?2 ORDER BY seq ASC LIMIT ?3",
            )?;
            stmt.query_map(params![tree_id, since_seq as i64, limit], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)))?
                .collect::<Result<Vec<_>, _>>()?
        } else {
            // Filter `kinds` directly inside SQL BEFORE LIMIT so cursor progression can never stall.
            let mut kind_strs: Vec<String> = Vec::with_capacity(kinds.len());
            for k in kinds {
                kind_strs.push(serde_json::to_string(k)?);
            }
            let placeholders: Vec<String> = (0..kind_strs.len()).map(|i| format!("?{}", i + 3)).collect();
            let limit_idx = kind_strs.len() + 3;
            let sql = format!(
                "SELECT seq, ts, tree_id, agent_id, handle, kind, summary, payload_json, last_message
                 FROM events WHERE tree_id = ?1 AND seq > ?2 AND kind IN ({}) ORDER BY seq ASC LIMIT ?{limit_idx}",
                placeholders.join(",")
            );
            let mut param_vals: Vec<rusqlite::types::Value> = Vec::with_capacity(kind_strs.len() + 3);
            param_vals.push(rusqlite::types::Value::Text(tree_id.to_owned()));
            param_vals.push(rusqlite::types::Value::Integer(since_seq as i64));
            for ks in kind_strs {
                param_vals.push(rusqlite::types::Value::Text(ks));
            }
            param_vals.push(rusqlite::types::Value::Integer(limit));
            let c = self.read_conn();
            let mut stmt = c.prepare(&sql)?;
            stmt.query_map(rusqlite::params_from_iter(param_vals), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)))?
                .collect::<Result<Vec<_>, _>>()?
        };
        Ok(raw_rows
            .into_iter()
            .map(|(seq, ts, tree_id, agent_id, handle, kind_s, summary, payload_s, last_message)| ArmadaEvent {
                seq: seq as u64,
                ts,
                tree_id,
                agent_id,
                handle,
                kind: serde_json::from_str(&kind_s).unwrap_or(EventKind::DaemonNotice),
                summary,
                payload: serde_json::from_str(&payload_s).unwrap_or(serde_json::Value::Null),
                last_message,
            })
            .collect())
    }

    pub fn latest_seq(&self, tree_id: &str) -> Result<u64, DbError> {
        let c = self.conn.lock().unwrap();
        let seq: Option<i64> = c.query_row("SELECT MAX(seq) FROM events WHERE tree_id = ?1", params![tree_id], |r| r.get(0)).optional()?.flatten();
        Ok(seq.unwrap_or(0) as u64)
    }

    pub fn get_role_cursor(&self, tree_id: &str, role: &str) -> Result<u64, DbError> {
        let c = self.conn.lock().unwrap();
        let seq: Option<i64> = c.query_row("SELECT last_seq FROM cursors WHERE tree_id = ?1 AND role = ?2", params![tree_id, role], |r| r.get(0)).optional()?;
        Ok(seq.unwrap_or(0) as u64)
    }

    /// An explicit acknowledgment can repair a cursor saved by an older
    /// host before it checked the number. Retention can remove a project's
    /// last event. Only a number outside the range SQLite has ever issued
    /// for events is known to be unusable.
    pub(super) fn acknowledge_watch(&self, tree_id: &str, role: &str, seq: u64) -> Result<bool, DbError> {
        let c = self.conn.lock().unwrap();
        let (old, issued, last): (i64, i64, i64) = c.query_row(
            "SELECT COALESCE((SELECT last_seq FROM cursors WHERE tree_id=?1 AND role=?2),0),
                    COALESCE((SELECT seq FROM sqlite_sequence WHERE name='events'),0),
                    COALESCE((SELECT MAX(seq) FROM events WHERE tree_id=?1),0)",
            params![tree_id, role],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let valid = (0..=issued).contains(&old);
        if valid && seq <= old as u64 {
            return Ok(true);
        }
        if seq > last as u64 {
            return Ok(false);
        }
        Self::record_cursor(&c, tree_id, role, seq, (!valid).then_some(old))?;
        Ok(true)
    }

    pub fn set_role_cursor(&self, tree_id: &str, role: &str, seq: u64) -> Result<(), DbError> {
        Self::record_cursor(&self.conn.lock().unwrap(), tree_id, role, seq, None)
    }

    // A replay or a watch that finishes late must not rewind another
    // reader's acknowledgment. Only replace the broken value we read.
    fn record_cursor(c: &Connection, tree_id: &str, role: &str, seq: u64, repair: Option<i64>) -> Result<(), DbError> {
        let seq = i64::try_from(seq).map_err(|why| rusqlite::Error::ToSqlConversionFailure(Box::new(why)))?;
        c.execute(
            "INSERT INTO cursors(tree_id, role, last_seq, updated_at) VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(tree_id, role) DO UPDATE SET last_seq=excluded.last_seq, updated_at=excluded.updated_at
             WHERE (cursors.last_seq >= 0 AND cursors.last_seq < excluded.last_seq) OR cursors.last_seq = ?5",
            params![tree_id, role, seq, now_ms(), repair],
        )?;
        Ok(())
    }

    // ---- Per-Agent Durable Inbox (with Pinned Items) ----

    /// An inbox entry of `kind` for an agent, kept; or, `given`, given now by that road
    /// (whoever adds it is giving it now).
    #[allow(clippy::too_many_arguments)]
    pub fn add_inbox_entry(&self, tree_id: &str, handle: &str, body: &str, envelope: &MessageEnvelope, pinned: bool, kind: InboxKind, given: Option<DeliveryRoad>) -> Result<InboxItem, DbError> {
        self.add_entry_of(tree_id, handle, body, envelope, pinned, kind, given, &EntryOf::default())
    }

    /// [`Db::add_inbox_entry`], with what an entry that isn't a plain message is ([`EntryOf`]).
    #[allow(clippy::too_many_arguments)]
    pub fn add_entry_of(
        &self,
        tree_id: &str,
        handle: &str,
        body: &str,
        envelope: &MessageEnvelope,
        pinned: bool,
        kind: InboxKind,
        given: Option<DeliveryRoad>,
        of: &EntryOf,
    ) -> Result<InboxItem, DbError> {
        Ok(self.add_entry_told(tree_id, handle, body, envelope, pinned, kind, given, of, &|_| Vec::new())?.0)
    }

    /// [`Db::add_entry_of`], with the events `told` makes of the entry: all are kept or none
    /// is, and no road has the entry before its events are in the project's order. The events,
    /// for the apps to be told of.
    #[allow(clippy::too_many_arguments)]
    pub fn add_entry_told(
        &self,
        tree_id: &str,
        handle: &str,
        body: &str,
        envelope: &MessageEnvelope,
        pinned: bool,
        kind: InboxKind,
        given: Option<DeliveryRoad>,
        of: &EntryOf,
        told: &dyn Fn(&InboxItem) -> Vec<NewEvent>,
    ) -> Result<(InboxItem, Vec<ArmadaEvent>), DbError> {
        let (item, events) = {
            let c = self.conn.lock().unwrap();
            let tx = write_tx(&c)?;
            // (Mail is kept by name: the next agent of the name would get it.)
            if let Some(agent_id) = &of.for_agent {
                still_there(&tx, tree_id, handle, agent_id)?;
            }
            let item = Self::add_entry_in(&tx, tree_id, handle, body, envelope, pinned, kind, given, of)?;
            // A person's follow-up also has a reply_to. Only a reply by
            // the receiving agent takes the original out of its queue.
            if let (Some(id), Some(writer)) = (&of.reply_to, &of.writer) {
                replies::consume_answered(&tx, id, writer, item.created_at)?;
            }
            // (Before it can be given: an agent that took it at once left no word that it had,
            // where the others' roads were still being tried. Nothing where the comment has
            // other words now, or none: those would reach the agent after the newer ones.)
            if let Some(comment) = of.comment
                && !pin_board::put_receipt(&tx, comment, handle, Some(&item.id), None)?
            {
                return Err(DbError::CommentChanged);
            }
            let events = told(&item).into_iter().map(|new| Self::write_new_event(&tx, new)).collect::<Result<Vec<_>, _>>()?;
            tx.commit()?;
            (item, events)
        };
        events.iter().for_each(|ev| self.event_appended(ev));
        if pinned {
            *self.pinned_inbox.lock().unwrap_or_else(|e| e.into_inner()).entry((tree_id.to_owned(), handle.to_owned())).or_insert(0) += 1;
        }
        self.bump_inbox_gen();
        Ok((item, events))
    }

    #[allow(clippy::too_many_arguments)]
    fn add_entry_in(c: &Connection, tree_id: &str, handle: &str, body: &str, envelope: &MessageEnvelope, pinned: bool, kind: InboxKind, given: Option<DeliveryRoad>, of: &EntryOf) -> Result<InboxItem, DbError> {
        let created_at = now_ms();
        let item = InboxItem {
            id: of.account_notice.as_ref().or(of.screen_reload_notice.as_ref()).cloned().unwrap_or_else(new_id),
            tree_id: tree_id.to_owned(),
            agent_handle: handle.to_owned(),
            pinned,
            body: body.to_owned(),
            envelope: envelope.clone(),
            created_at,
            delivered_at: (given.is_some() || of.kept_only).then_some(created_at),
            consumed_at: None,
            last_given_at: None,
            edited_at: None,
            kind,
            via: given,
            kept_because: None,
            reminder_of: of.reminder_of.clone(),
            after_compaction: of.after_compaction,
            words_by: of.words_by.clone(),
            files: of.files.clone(),
            about: of.about.clone(),
            reply_to: of.reply_to.clone(),
            thread: of.thread.clone(),
            asks_reply: of.asks_reply,
        };
        let person = of.person(kind, envelope, pinned);
        let owes = if of.asks_reply && person.is_some() { replies::OWES } else { 0 };
        // (Its place in the queue is its row's: entries made in one millisecond keep the
        // order they were made in, `ORDER BY created_at, rowid`.)
        c.execute(
            "INSERT INTO inbox(id, tree_id, agent_handle, pinned, body, envelope_json, created_at, delivered_at, consumed_at, kind, via, reminder_of, after_compaction, words_by, files, about, from_bar, drain_notice, reply_to, thread, asks_reply, owes, person, writer)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)",
            params![
                item.id,
                item.tree_id,
                item.agent_handle,
                if pinned { 1 } else { 0 },
                item.body,
                serde_json::to_string(&item.envelope)?,
                item.created_at,
                item.delivered_at,
                inbox_kind_str(kind),
                given.map(DeliveryRoad::as_str),
                item.reminder_of,
                if item.after_compaction { 1 } else { 0 },
                item.words_by.as_ref().map(serde_json::to_string).transpose()?,
                (!item.files.is_empty()).then(|| serde_json::to_string(&item.files)).transpose()?,
                item.about,
                of.from_bar,
                of.drain_notice,
                item.reply_to,
                item.thread,
                item.asks_reply,
                owes,
                person,
                of.writer
            ],
        )?;
        Ok(item)
    }

    /// Keep the daemon's request in history with no delivery road, as for
    /// a reminder kept without Give Now. A typed line still awaiting
    /// confirmation must not put the request back after the run ends.
    pub(super) fn retire_drain_notice(&self, tree: &str, handle: &str) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap();
        let changed = c.execute(
            "UPDATE inbox SET delivered_at = ?3, via = NULL, handing = 0
             WHERE tree_id = ?1 AND agent_handle = ?2 AND drain_notice = 1 AND (delivered_at IS NULL OR handing = 1)",
            params![tree, handle, now_ms()],
        )?;
        if changed > 0 {
            self.bump_inbox_gen();
        }
        Ok(())
    }

    /// Save the replacement and its first message together. Standing reminders the
    /// message includes stay pinned. Their old queue entries are kept for reference
    /// and stop waiting to be given separately.
    pub(super) fn commit_handover(
        &self,
        agent: &StoredAgent,
        envelope: &MessageEnvelope,
        body: impl FnOnce(&[&InboxItem]) -> String,
        replace: impl FnOnce(&mut StoredAgent),
    ) -> Result<(StoredAgent, InboxItem), DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = write_tx(&c)?;
        let (tree, handle) = (agent.manifest.tree_id.as_str(), agent.manifest.handle.as_str());
        let mut now = read_agent(&tx, tree, handle)?;
        if now.agent_id != agent.agent_id || now.manifest != agent.manifest || now.lineage.conversation_id != agent.lineage.conversation_id || now.lineage.unsure != agent.lineage.unsure {
            return Err(DbError::Exists("the agent’s entry or conversation changed while it stopped. Review it and try again".into()));
        }
        let reminders = read_inbox(&tx, tree, handle, true)?;
        let reminders: Vec<_> = reminders.iter().filter(|item| item.kind == InboxKind::Reminder).collect();
        let body = body(&reminders);
        let item = Self::add_entry_in(&tx, tree, handle, &body, envelope, false, InboxKind::HarnessHandover, None, &EntryOf::default())?;
        for reminder in reminders {
            tx.execute(
                "UPDATE inbox SET delivered_at = ?1 WHERE tree_id = ?2 AND agent_handle = ?3 AND kind = 'reminder' AND delivered_at IS NULL AND (id = ?4 OR reminder_of = ?4)",
                params![item.created_at, tree, handle, reminder.id],
            )?;
        }
        // Older project imports duplicated the agents table in the manifest.
        // Drop that stale copy in the same transaction as the replacement.
        tx.execute(
            "UPDATE trees SET manifest_json = json_remove(manifest_json, '$.agents')
             WHERE tree_id = ?1 AND json_array_length(manifest_json, '$.agents') > 0",
            [tree],
        )?;
        replace(&mut now);
        if agent.manifest.cli == olo_armada_proto::CliKind::Claude && (now.manifest.cli != agent.manifest.cli || now.lineage.conversation_id != agent.lineage.conversation_id) {
            tx.execute("DELETE FROM daemon_meta WHERE key = ?1", [clear_choice_key(&agent.agent_id)])?;
        }
        now.updated_at = write_agent(&tx, &now, self.save_time())?;
        tx.commit()?;
        self.sync_standing_approval(tree, handle, &now.state);
        self.bump_tree_version();
        self.bump_inbox_gen();
        self.bump_agent_version(tree, handle);
        Ok((now, item))
    }

    pub(super) fn handover_pending(&self, tree: &str, handle: &str) -> Result<bool, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(c.prepare_cached("SELECT 1 FROM inbox WHERE tree_id = ?1 AND agent_handle = ?2 AND kind = 'harness_handover' AND (delivered_at IS NULL OR handing = 1)")?.exists(params![tree, handle])?)
    }

    pub(super) fn return_stopped_handover(&self, tree: &str, handle: &str, id: &str) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if c.execute(
            "UPDATE inbox SET delivered_at = NULL, via = NULL, handing = 0
             WHERE tree_id = ?1 AND agent_handle = ?2 AND id = ?3 AND via = ?4 AND kind = 'harness_handover' AND handing = 1",
            params![tree, handle, id, DeliveryRoad::Typed.as_str()],
        )? != 0
        {
            self.bump_inbox_gen();
        }
        Ok(())
    }

    /// Record a road that passed over the queue without marking any message as given.
    pub(super) fn note_inbox_deferral(&self, tree_id: &str, handle: &str, reason: KeptBecause) -> Result<(), DbError> {
        let reason = serde_json::to_string(&reason)?;
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        c.execute("UPDATE inbox SET kept_because = ?3 WHERE tree_id = ?1 AND agent_handle = ?2 AND delivered_at IS NULL AND kept_because IS NOT ?3", params![tree_id, handle, reason])?;
        Ok(())
    }

    /// What a road takes from the head of `handle`'s queue, marked as given by it in the
    /// same transaction: every entry kept, in the order sent, as far as `may(entry)` allows
    /// (an entry the road can't give stops it there: nothing behind it goes first). Two
    /// roads asking at once take each entry once.
    pub fn take_kept(&self, tree_id: &str, handle: &str, road: DeliveryRoad, may: impl Fn(&InboxItem) -> bool) -> Result<Vec<InboxItem>, DbError> {
        self.take_kept_of(tree_id, handle, road, |_| true, may)
    }

    /// [`Self::take_kept`] of the entries `of` picks: the others are passed over, kept where
    /// they are, in their order (a person's own messages given at an agent's out-of-quota
    /// line, what else waits left waiting).
    pub fn take_kept_of(&self, tree_id: &str, handle: &str, road: DeliveryRoad, of: impl Fn(&InboxItem) -> bool, may: impl Fn(&InboxItem) -> bool) -> Result<Vec<InboxItem>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        // (What is kept for it, where `of` picks any: at every turn's end and every hook's
        // wait mostly nothing is. `may` is asked under the lock alone: it counts what it
        // allows.)
        let look = |c: &Connection| -> Result<Option<Vec<InboxItem>>, DbError> {
            let mut kept = self.deliverable(c, tree_id, handle)?;
            if let Some(first) = kept.first().filter(|first| first.kind == InboxKind::HarnessHandover) {
                // Its own turn. Another road must wait until the first has
                // handed it over, or has put it back for another try.
                if first.delivered_at.is_some() {
                    return Ok(None);
                }
                kept.truncate(1);
            }
            Ok(kept.iter().any(&of).then_some(kept))
        };
        let Some((tx, kept)) = look_lock_look(&c, look)? else { return Ok(Vec::new()) };
        let now = now_ms();
        let mut taken = Vec::new();
        for mut item in kept {
            if !of(&item) {
                continue;
            }
            if !may(&item) {
                break;
            }
            tx.execute("UPDATE inbox SET delivered_at = ?1, via = ?2, handing = 1 WHERE id = ?3", params![now, road.as_str(), item.id])?;
            item.delivered_at = Some(now);
            item.via = Some(road);
            taken.push(item);
        }
        tx.commit()?;
        if !taken.is_empty() {
            self.bump_inbox_gen();
        }
        Ok(taken)
    }

    /// Return a failed handoff to its place in the queue. A message
    /// answered in the meantime keeps its reply time and loses the
    /// failed route, including when a daemon restart returns it.
    pub fn put_back(&self, ids: &[String]) -> Result<(), DbError> {
        if ids.is_empty() {
            return Ok(());
        }
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = write_tx(&c)?;
        let mut stmt = tx.prepare_cached("UPDATE inbox SET delivered_at = consumed_at, via = NULL, handing = 0 WHERE id = ?1 AND (drain_notice = 0 OR handing = 1)")?;
        let mut receipt = tx.prepare_cached("UPDATE pin_comment_receipts SET delivered_at = NULL WHERE msg_id = ?1")?;
        for id in ids {
            if stmt.execute(params![id])? > 0 {
                receipt.execute(params![id])?;
            }
        }
        drop((stmt, receipt));
        replies::retract_stale_reminders(&tx)?;
        tx.commit()?;
        self.bump_inbox_gen();
        Ok(())
    }

    /// Entries a road took known given ([`Self::take_kept`]): no longer put back by a daemon
    /// that starts after this one ends. A reminder of messages without a reply counts as given
    /// for those it names in the same transaction: kept apart, a daemon that ended between the
    /// two left them owed a reply for good. The receipts of the pins' comments among them say so
    /// from now on: returns the pins those are on, and the number as of which their threads say
    /// it ([`Db::pin_threads`]: one read under a later number does too).
    pub fn confirm_given(&self, ids: &[String]) -> Result<(u64, BTreeSet<String>), DbError> {
        let mut pins = BTreeSet::new();
        if ids.is_empty() {
            return Ok((0, pins));
        }
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = write_tx(&c)?;
        let mut stmt = tx.prepare_cached("UPDATE inbox SET handing = 0 WHERE id = ?1")?;
        let now = now_ms();
        for id in ids {
            stmt.execute(params![id])?;
            replies::reminder_given(&tx, id)?;
            pin_board::receipt_given(&tx, id, now, &mut pins)?;
        }
        drop(stmt);
        tx.commit()?;
        // (Before a thread can be read again: one that is says these were given, under a later
        // number.)
        let as_of = self.said_under(&c);
        self.bump_inbox_gen();
        Ok((as_of, pins))
    }

    /// What a road had taken and an earlier daemon never knew given (it ended between: a
    /// hook's answer not yet written, a line typed and not yet seen taken), put back in the
    /// queue where it was: the agents it was for, each once.
    pub fn put_back_unconfirmed(&self) -> Result<Vec<(String, String)>, DbError> {
        self.put_back_unconfirmed_except(&[])
    }

    /// A paste still in an adopted composer keeps its place until Return.
    pub(crate) fn put_back_unconfirmed_except(&self, drafts: &[String]) -> Result<Vec<(String, String)>, DbError> {
        let drafts = serde_json::to_string(drafts)?;
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = write_tx(&c)?;
        let agents = {
            let mut stmt = tx.prepare("SELECT DISTINCT tree_id, agent_handle FROM inbox WHERE handing = 1 AND id NOT IN (SELECT value FROM json_each(?1))")?;
            stmt.query_map([&drafts], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?.collect::<Result<Vec<_>, _>>()?
        };
        tx.execute("UPDATE inbox SET delivered_at = consumed_at, via = NULL, handing = 0 WHERE handing = 1 AND id NOT IN (SELECT value FROM json_each(?1))", [&drafts])?;
        replies::retract_stale_reminders(&tx)?;
        tx.commit()?;
        if !agents.is_empty() {
            self.bump_inbox_gen();
        }
        Ok(agents)
    }

    /// Check every id in an adopted Return before confirming any of
    /// them. An entry still waiting for its first paste cannot belong.
    pub(crate) fn adopted_return(&self, tree: &str, handle: &str, ids: &[String]) -> Result<Option<Vec<InboxItem>>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = c.prepare(&format!("SELECT {INBOX_COLUMNS}, handing FROM inbox WHERE id = ?1 AND tree_id = ?2 AND agent_handle = ?3 AND delivered_at IS NOT NULL AND via = 'typed'"))?;
        let mut pending = Vec::new();
        for id in ids {
            let Some((item, handing)) = stmt.query_row(params![id, tree, handle], |r| Ok((inbox_row(r, unknown_sender)?, r.get::<_, bool>("handing")?))).optional()? else {
                return Ok(None);
            };
            if handing {
                pending.push(item);
            }
        }
        Ok(Some(pending))
    }

    /// The entries of these ids, as they are now, in the queue's order.
    pub fn list_inbox_ids(&self, ids: &[String]) -> Result<Vec<InboxItem>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = c.prepare(&format!("SELECT {INBOX_COLUMNS} FROM inbox WHERE id = ?1"))?;
        let mut found = Vec::new();
        for id in ids {
            if let Some(item) = stmt.query_row(params![id], |r| inbox_row(r, unknown_sender)).optional()? {
                found.push(item);
            }
        }
        found.sort_by_key(|i| i.created_at);
        Ok(found)
    }

    /// The recipient replied while the sender was waiting for a delivery receipt.
    pub(crate) fn answered_in_queue(&self, id: &str) -> Result<bool, DbError> {
        Ok(self.read_conn().prepare_cached("SELECT 1 FROM inbox WHERE id = ?1 AND consumed_at IS NOT NULL AND via IS NULL")?.exists([id])?)
    }

    /// Of `ids`, those still in `inbox` and not yet delivered or consumed.
    pub fn undelivered_inbox_ids(&self, ids: &[String]) -> Result<std::collections::HashSet<String>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = c.prepare_cached("SELECT 1 FROM inbox WHERE id = ?1 AND delivered_at IS NULL AND consumed_at IS NULL")?;
        let mut kept = std::collections::HashSet::new();
        for id in ids {
            if stmt.query_row(params![id], |_| Ok(())).optional()?.is_some() {
                kept.insert(id.clone());
            }
        }
        Ok(kept)
    }

    /// Latest event sequence number for each `agent_id` among events showing the agent moved
    /// past a stall (delivery, state change, turn end, box, exit, restart, or a newer
    /// unknown-screen stall). Scans `idx_events_agent_seq` in descending order.
    pub fn latest_agent_move_seqs(&self, agent_ids: &[String]) -> Result<HashMap<String, u64>, DbError> {
        const KINDS: &[EventKind] = &[
            EventKind::MessageGiven,
            EventKind::MessageConsumed,
            EventKind::AgentStarted,
            EventKind::AgentExited,
            EventKind::StateChanged,
            EventKind::AgentIdle,
            EventKind::AgentDone,
            EventKind::ApprovalNeeded,
            EventKind::QuestionNeeded,
            EventKind::ResumeMismatch,
            EventKind::CutOff,
        ];
        let kind_json: Vec<String> = KINDS.iter().map(serde_json::to_string).collect::<Result<_, _>>()?;
        let daemon_notice = serde_json::to_string(&EventKind::DaemonNotice)?;
        let marks: Vec<String> = (0..kind_json.len()).map(|i| format!("?{}", i + 2)).collect();
        let dn_idx = kind_json.len() + 2;
        let sql = format!(
            "SELECT seq FROM events WHERE agent_id = ?1 \
             AND (kind IN ({}) OR (kind = ?{dn_idx} AND json_extract(payload_json, '$.unknown_screen_hold') = 1)) \
             ORDER BY seq DESC LIMIT 1",
            marks.join(",")
        );
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = c.prepare_cached(&sql)?;
        let mut out = HashMap::new();
        for agent_id in agent_ids {
            let mut values: Vec<rusqlite::types::Value> = Vec::with_capacity(kind_json.len() + 2);
            values.push(agent_id.clone().into());
            values.extend(kind_json.iter().cloned().map(rusqlite::types::Value::from));
            values.push(daemon_notice.clone().into());
            if let Some(seq) = stmt.query_row(rusqlite::params_from_iter(values), |r| r.get::<_, i64>(0)).optional()? {
                out.insert(agent_id.clone(), seq as u64);
            }
        }
        Ok(out)
    }

    fn deliverable(&self, c: &Connection, tree: &str, handle: &str) -> Result<Vec<InboxItem>, DbError> {
        let mut rows = queued_inbox(c, tree, handle)?;
        if !rows.is_empty() && self.account_holds.get().is_some() {
            let agent = read_agent(c, tree, handle)?;
            if handoff::blocked(c, &agent)? {
                rows.retain(|item| item.id.starts_with("account-"));
            }
        }
        Ok(rows)
    }

    pub(crate) fn command_blocked(&self, tree: &str, holder: &str) -> bool {
        if self.account_holds.get().is_none() { return false }
        let Some((handle, _)) = holder.strip_prefix(tree).and_then(|s| s.strip_prefix('/')).and_then(|s| s.rsplit_once(':')) else { return true };
        let c = self.conn.lock().unwrap();
        read_agent(&c, tree, handle).and_then(|agent| handoff::blocked(&c, &agent)).unwrap_or(true)
    }

    pub(crate) fn account_blocked(&self, agent: &StoredAgent) -> bool {
        self.account_holds.get().is_some() && handoff::blocked(&self.conn.lock().unwrap(), agent).unwrap_or(true)
    }

    pub fn list_undelivered_inbox(&self, tree_id: &str, handle: &str) -> Result<Vec<InboxItem>, DbError> {
        let c = self.read_conn();
        // Keep the other rows visible for the inbox and the receipt. A road
        // taking items still waits at a handover that is being given.
        let mut rows = self.deliverable(&c, tree_id, handle)?;
        if rows.first().is_some_and(|item| item.delivered_at.is_some()) {
            rows.remove(0);
        }
        Ok(rows)
    }

    pub fn get_job(&self, job_id: &str) -> Result<Option<JobRecord>, DbError> {
        let raw: Option<String> = {
            let c = self.read_conn();
            c.query_row("SELECT record_json FROM jobs WHERE job_id = ?1", params![job_id], |r| r.get(0)).optional()?
        };
        Ok(raw.as_deref().map(serde_json::from_str).transpose()?)
    }

    pub fn list_inbox(&self, tree_id: &str, handle: &str, pinned_only: bool) -> Result<Vec<InboxItem>, DbError> {
        read_inbox(&self.read_conn(), tree_id, handle, pinned_only)
    }

    /// Past messages sent by `sender` from `place` in `tree_id` (for
    /// [`olo_armada_proto::MessageBarPlace::Agent`], to `handle`), oldest first, up to `limit`
    /// (clamped to [`olo_armada_proto::MESSAGE_HISTORY_MAX`]). Pin button presses
    /// (`from_bar = 'pin_press'`, or legacy untagged rows carrying the daemon's press wording)
    /// and empty file-only bodies are excluded, and consecutive identical texts collapse to
    /// the newest entry.
    pub fn list_message_history(
        &self,
        tree_id: &str,
        place: olo_armada_proto::MessageBarPlace,
        handle: Option<&str>,
        sender: &str,
        limit: usize,
    ) -> Result<Vec<olo_armada_proto::SentMessage>, DbError> {
        let limit = limit.clamp(1, olo_armada_proto::MESSAGE_HISTORY_MAX);
        if sender.trim().is_empty() {
            return Ok(Vec::new());
        }
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<olo_armada_proto::SentMessage> = Vec::new();
        let mut push_row = |body: String, files: Option<String>| -> bool {
            if body.trim().is_empty() {
                return false;
            }
            if out.last().is_some_and(|prev| prev.text == body) {
                return false;
            }
            let files_count = files.and_then(|s| serde_json::from_str::<Vec<olo_armada_proto::EntryFile>>(&s).ok()).map_or(0, |v| u32::try_from(v.len()).unwrap_or(u32::MAX));
            out.push(olo_armada_proto::SentMessage { text: body, files: files_count });
            out.len() >= limit
        };
        match place {
            olo_armada_proto::MessageBarPlace::Agent => {
                let Some(handle) = handle.filter(|h| !h.is_empty()) else { return Ok(Vec::new()) };
                let mut stmt = c.prepare(
                    "SELECT body, files FROM inbox \
                     WHERE tree_id = ?1 AND agent_handle = ?2 AND kind = 'message' \
                       AND json_extract(envelope_json, '$.envelope') = 'human' \
                       AND json_extract(envelope_json, '$.user.handle') = ?3 \
                       AND (from_bar = ?4 OR (from_bar IS NULL AND json_extract(envelope_json, '$.place') = ?5)) \
                     ORDER BY created_at DESC, rowid DESC",
                )?;
                let mut rows = stmt.query(params![tree_id, handle, sender, place.as_str(), olo_armada_proto::PLACE_AGENT_TAB])?;
                while let Some(row) = rows.next()? {
                    if push_row(row.get(0)?, row.get(1)?) {
                        break;
                    }
                }
            }
            olo_armada_proto::MessageBarPlace::Status => {
                let status_like = format!("{}%", olo_armada_proto::PLACE_STATUS_TAB_PREFIX);
                let mut stmt = c.prepare(
                    "SELECT body, files FROM inbox \
                     WHERE tree_id = ?1 AND kind = 'message' \
                       AND json_extract(envelope_json, '$.envelope') = 'human' \
                       AND json_extract(envelope_json, '$.user.handle') = ?2 \
                       AND (from_bar = ?3 OR (from_bar IS NULL AND ( \
                           json_extract(envelope_json, '$.place') = ?4 \
                           OR json_extract(envelope_json, '$.place') LIKE ?5 \
                       ))) \
                     ORDER BY created_at DESC, rowid DESC",
                )?;
                let mut rows = stmt.query(params![tree_id, sender, place.as_str(), olo_armada_proto::PLACE_STATUS_TAB, status_like])?;
                while let Some(row) = rows.next()? {
                    if push_row(row.get(0)?, row.get(1)?) {
                        break;
                    }
                }
            }
            olo_armada_proto::MessageBarPlace::Pins => {
                let press_start = format!("{PIN_PRESS_PREFIX}%");
                let press_waiting = format!("%{PIN_PRESS_WAITING}%");
                let press_legacy_hint = format!("%{PIN_PRESS_LEGACY_HINT}%)");
                let mut stmt = c.prepare(
                    "SELECT body, files FROM inbox \
                     WHERE tree_id = ?1 AND kind = 'message' \
                       AND json_extract(envelope_json, '$.envelope') = 'human' \
                       AND json_extract(envelope_json, '$.user.handle') = ?2 \
                       AND (from_bar = ?3 OR (from_bar IS NULL \
                           AND json_extract(envelope_json, '$.place') = ?4 \
                           AND NOT (body LIKE ?5 AND (body LIKE ?6 OR body LIKE ?7)) \
                       )) \
                     ORDER BY created_at DESC, rowid DESC",
                )?;
                let mut rows = stmt.query(params![tree_id, sender, place.as_str(), olo_armada_proto::PLACE_PINS_TAB, press_start, press_waiting, press_legacy_hint])?;
                while let Some(row) = rows.next()? {
                    if push_row(row.get(0)?, row.get(1)?) {
                        break;
                    }
                }
            }
        }
        out.reverse();
        Ok(out)
    }

    /// A reminder no longer one; and a copy of it waiting in the queue, given again and not
    /// yet taken by any road, taken back with it (a person's Remove after a compaction gave
    /// its words still).
    pub fn unpin_inbox(&self, tree_id: &str, handle: &str, item_id: &str) -> Result<bool, DbError> {
        let c = self.conn.lock().unwrap();
        let tx = write_tx(&c)?;
        let n = tx.execute("UPDATE inbox SET pinned = 0 WHERE tree_id = ?1 AND agent_handle = ?2 AND id = ?3 AND pinned = 1", params![tree_id, handle, item_id])?;
        if n > 0 {
            tx.execute(
                "DELETE FROM inbox WHERE tree_id = ?1 AND agent_handle = ?2 AND reminder_of = ?3 AND delivered_at IS NULL AND handing = 0",
                params![tree_id, handle, item_id],
            )?;
        }
        tx.commit()?;
        if n > 0 {
            let mut map = self.pinned_inbox.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(count) = map.get_mut(&(tree_id.to_owned(), handle.to_owned())) {
                *count = count.saturating_sub(n);
                if *count == 0 {
                    map.remove(&(tree_id.to_owned(), handle.to_owned()));
                }
            }
            self.bump_inbox_gen();
        }
        Ok(n > 0)
    }

    /// Agent `handle`'s reminder `item_id` (a kept inbox item), if it has one by that id.
    pub fn get_reminder(&self, tree_id: &str, handle: &str, item_id: &str) -> Result<Option<InboxItem>, DbError> {
        let c = self.read_conn();
        Ok(c.query_row(
            &format!("SELECT {INBOX_COLUMNS} FROM inbox WHERE tree_id = ?1 AND agent_handle = ?2 AND id = ?3 AND pinned = 1"),
            params![tree_id, handle, item_id],
            |r| inbox_row(r, unknown_sender),
        )
        .optional()?)
    }

    /// A reminder's words changed, by `envelope`'s sender, whose they are now (whether
    /// there was one by that id).
    pub fn edit_reminder(&self, tree_id: &str, handle: &str, item_id: &str, body: &str, envelope: &MessageEnvelope) -> Result<bool, DbError> {
        let env = serde_json::to_string(envelope)?;
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let n = c.execute(
            "UPDATE inbox SET body = ?4, envelope_json = ?5, edited_at = ?6 WHERE tree_id = ?1 AND agent_handle = ?2 AND id = ?3 AND pinned = 1",
            params![tree_id, handle, item_id, body, env, now_ms()],
        )?;
        Ok(n > 0)
    }

    /// Entry `item_id`'s words made `body`, where no road has taken it yet: whether none had
    /// (under the lock a road takes it under, so never words half handed over).
    pub fn amend_kept(&self, item_id: &str, body: &str) -> Result<bool, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let ok = c.execute("UPDATE inbox SET body = ?2 WHERE id = ?1 AND delivered_at IS NULL", params![item_id, body])? > 0;
        if ok {
            self.bump_inbox_gen();
        }
        Ok(ok)
    }

    /// Reminders `ids` were given again now.
    pub fn mark_reminders_given(&self, ids: &[String]) -> Result<(), DbError> {
        if ids.is_empty() {
            return Ok(());
        }
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = write_tx(&c)?;
        let now = now_ms();
        let mut stmt = tx.prepare_cached("UPDATE inbox SET last_given_at = ?2 WHERE id = ?1")?;
        for id in ids {
            stmt.execute(params![id, now])?;
        }
        drop(stmt);
        tx.commit()?;
        Ok(())
    }

    fn count_pinned_inbox(&self, tree_id: &str, handle: &str) -> Result<usize, DbError> {
        Ok(self.pinned_inbox.lock().unwrap_or_else(|e| e.into_inner()).get(&(tree_id.to_owned(), handle.to_owned())).copied().unwrap_or(0))
    }

    // ---- Tree Status Board ----

    pub fn list_board(&self, tree_id: &str) -> Result<Vec<BoardEntry>, DbError> {
        let c = self.read_conn();
        let mut stmt = c.prepare_cached(&format!("SELECT {BOARD_COLUMNS} FROM board WHERE tree_id = ?1 ORDER BY updated_at DESC"))?;
        let rows = stmt.query_map(params![tree_id], board_row)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn add_board_entry(&self, tree_id: &str, section: BoardSection, text: &str, owner: Option<&str>, by: &BoardBy<'_>) -> Result<BoardEntry, DbError> {
        let entry = BoardEntry {
            id: new_id(),
            tree_id: tree_id.to_owned(),
            section,
            text: text.to_owned(),
            owner: owner.map(str::to_owned),
            updated_by: by.name.to_owned(),
            updated_at: now_ms(),
            updated_by_person: Some(by.person.is_some()),
            updated_by_known: by.person,
        };
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO board(id, tree_id, section, text, owner, updated_by, updated_at, updated_by_person, updated_by_known) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![entry.id, entry.tree_id, entry.section.as_str(), entry.text, entry.owner, entry.updated_by, entry.updated_at, by.person.is_some(), by.known_said()],
        )?;
        Ok(entry)
    }

    /// The entry removed, where there was one (of its tree only: an entry's id is no leave to
    /// remove another tree's). Removed twice at once, one of the two removed it.
    pub fn remove_board_entry(&self, tree_id: &str, entry_id: &str) -> Result<Option<BoardEntry>, DbError> {
        let c = self.conn.lock().unwrap();
        Ok(c.query_row(&format!("DELETE FROM board WHERE id = ?1 AND tree_id = ?2 RETURNING {BOARD_COLUMNS}"), params![entry_id, tree_id], board_row).optional()?)
    }

    /// An entry of `tree_id` put in `section`, and given `owner` where one is said.
    pub fn move_board_entry(&self, tree_id: &str, entry_id: &str, section: BoardSection, owner: Option<Option<&str>>, by: &BoardBy<'_>) -> Result<bool, DbError> {
        let c = self.conn.lock().unwrap();
        let n = match owner {
            Some(owner) => c.execute(
                "UPDATE board SET section = ?1, owner = ?2, updated_by = ?3, updated_at = ?4, updated_by_person = ?5, updated_by_known = ?6 WHERE id = ?7 AND tree_id = ?8",
                params![section.as_str(), owner, by.name, now_ms(), by.person.is_some(), by.known_said(), entry_id, tree_id],
            )?,
            None => c.execute(
                "UPDATE board SET section = ?1, updated_by = ?2, updated_at = ?3, updated_by_person = ?4, updated_by_known = ?5 WHERE id = ?6 AND tree_id = ?7",
                params![section.as_str(), by.name, now_ms(), by.person.is_some(), by.known_said(), entry_id, tree_id],
            )?,
        };
        Ok(n > 0)
    }

    // ---- Agent Pins ----

    /// A tree's pins, newest first, each with what is kept beside it (each person's folds,
    /// its thread: [`pin_board::fill`]).
    pub fn list_pins(&self, tree_id: &str) -> Result<Vec<olo_armada_proto::PinInfo>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = c.prepare("SELECT pin_json FROM pins WHERE tree_id = ?1 ORDER BY created_at DESC, name")?;
        let mut pins = Vec::new();
        for row in stmt.query_map(params![tree_id], |r| r.get::<_, String>(0))? {
            pins.push(serde_json::from_str(&row?)?);
        }
        pin_board::fill(&c, tree_id, None, &mut pins)?;
        Ok(pins)
    }

    /// Every project's pins that have a source (`pin_source`), read as the daemon starts.
    pub fn pins_with_sources(&self) -> Result<Vec<olo_armada_proto::PinInfo>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = c.prepare("SELECT pin_json FROM pins WHERE pin_json LIKE '%\"source\":{%' ORDER BY tree_id, created_at, name")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows.iter().filter_map(|json| serde_json::from_str::<olo_armada_proto::PinInfo>(json).ok()).filter(|p| p.source.is_some()).collect())
    }

    /// Whether `tree_id` has a pin `name`, whatever else of its pins can't be read.
    pub fn has_pin(&self, tree_id: &str, name: &str) -> Result<bool, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM pins WHERE tree_id = ?1 AND name = ?2)", params![tree_id, name], |r| r.get(0))?)
    }

    /// Pin `name` of `tree_id` with what is kept beside it, whatever else of its pins can't be
    /// read.
    pub fn get_pin(&self, tree_id: &str, name: &str) -> Result<Option<olo_armada_proto::PinInfo>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = c.prepare("SELECT pin_json FROM pins WHERE tree_id = ?1 AND name = ?2")?;
        let mut rows = stmt.query_map(params![tree_id, name], |r| r.get::<_, String>(0))?;
        let mut pin: Option<olo_armada_proto::PinInfo> = match rows.next() {
            Some(json) => Some(serde_json::from_str(&json?)?),
            None => None,
        };
        if let Some(pin) = pin.as_mut() {
            pin_board::fill(&c, tree_id, Some(name), std::slice::from_mut(pin))?;
        }
        Ok(pin)
    }

    /// `pin` kept, without what is kept beside it ([`pin_board::kept_json`]).
    pub fn save_pin(&self, pin: &olo_armada_proto::PinInfo) -> Result<(), DbError> {
        self.save_pins(std::slice::from_ref(pin))
    }

    /// Pin `name` removed, with what is kept beside it: its thread, each person's folds. Whether
    /// a thread went with it.
    pub fn remove_pin(&self, tree_id: &str, name: &str) -> Result<bool, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = write_tx(&c)?;
        tx.execute("DELETE FROM pins WHERE tree_id = ?1 AND name = ?2", params![tree_id, name])?;
        let thread = pin_board::forget_pin(&tx, tree_id, name)?;
        tx.commit()?;
        Ok(thread)
    }

    // ---- What agents sent the people of their tree (`crate::files`) ----

    pub fn save_delivery(&self, d: &olo_armada_proto::files::Delivery) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        c.execute(
            "INSERT INTO deliveries(item_id, tree_id, at_ms, size, delivery_json) VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(item_id) DO UPDATE SET delivery_json = excluded.delivery_json",
            params![d.item_id, d.tree_id, d.at_ms, d.size as i64, serde_json::to_string(d)?],
        )?;
        Ok(())
    }

    /// A tree's items, newest first; every tree's where `tree_id` is none.
    pub fn list_deliveries(&self, tree_id: Option<&str>) -> Result<Vec<olo_armada_proto::files::Delivery>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let rows = match tree_id {
            Some(tree_id) => {
                let mut stmt = c.prepare("SELECT delivery_json FROM deliveries WHERE tree_id = ?1 ORDER BY at_ms DESC, item_id DESC")?;
                stmt.query_map(params![tree_id], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?
            }
            None => {
                let mut stmt = c.prepare("SELECT delivery_json FROM deliveries ORDER BY at_ms DESC, item_id DESC")?;
                stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?
            }
        };
        Ok(rows.iter().filter_map(|json| serde_json::from_str(json).ok()).collect())
    }

    /// Whether item `item_id` has a row, whether this build reads it or not (one of a newer
    /// build's is still an item: its bytes are kept).
    pub fn delivery_kept(&self, item_id: &str) -> Result<bool, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(c.query_row("SELECT 1 FROM deliveries WHERE item_id = ?1", params![item_id], |_| Ok(())).optional()?.is_some())
    }

    /// Every item's id and tree, whether this build reads its row or not.
    pub fn delivery_ids(&self) -> Result<Vec<(String, String)>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = c.prepare("SELECT item_id, tree_id FROM deliveries")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// How many items a tree has, and their bytes, every row counted (a newer build's too).
    pub fn delivery_room(&self, tree_id: &str) -> Result<(usize, u64), DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let (n, bytes): (i64, i64) = c.query_row("SELECT COUNT(*), COALESCE(SUM(size), 0) FROM deliveries WHERE tree_id = ?1", params![tree_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok((usize::try_from(n).unwrap_or(0), u64::try_from(bytes).unwrap_or(0)))
    }

    /// The tree of agent `agent_id` where it is kept (not pruned); none where it isn't.
    pub fn agent_tree(&self, agent_id: &str) -> Result<Option<String>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(c.query_row("SELECT tree_id FROM agents WHERE agent_id = ?1 AND pruned = 0", params![agent_id], |r| r.get(0)).optional()?)
    }

    pub fn get_delivery(&self, tree_id: &str, item_id: &str) -> Result<Option<olo_armada_proto::files::Delivery>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = c.prepare("SELECT delivery_json FROM deliveries WHERE tree_id = ?1 AND item_id = ?2")?;
        let mut rows = stmt.query_map(params![tree_id, item_id], |r| r.get::<_, String>(0))?;
        Ok(match rows.next() {
            Some(json) => serde_json::from_str(&json?).ok(),
            None => None,
        })
    }

    pub fn remove_delivery(&self, item_id: &str) -> Result<bool, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(c.execute("DELETE FROM deliveries WHERE item_id = ?1", params![item_id])? > 0)
    }

    // ---- Jobs & Resource Slots ----

    /// NULL identifies a job from an older build, an empty key a new
    /// job whose file has yet to be opened. Keep this out of the wire record.
    pub(crate) fn job_log_key(&self, id: &str) -> Result<Option<String>, DbError> {
        Ok(self.conn.lock().unwrap().query_row("SELECT log_file FROM jobs WHERE job_id = ?1", params![id], |r| r.get(0))?)
    }

    pub(crate) fn owner_of_log(&self, key: &str) -> Result<Option<JobRecord>, DbError> {
        let raw = self.conn.lock().unwrap().query_row("SELECT record_json FROM jobs WHERE log_file = ?1", params![key], |r| r.get::<_, String>(0)).optional()?;
        Ok(raw.map(|raw| serde_json::from_str(&raw)).transpose()?)
    }

    /// Copy Log Path must not offer a name taken by a new job.
    pub(crate) fn retire_log_name(&self, key: &str) -> Result<(), DbError> {
        self.conn
            .lock()
            .unwrap()
            .execute("UPDATE jobs SET log_file = 'unavailable', record_json = json_remove(record_json, '$.output_path', '$.output_path_bytes') WHERE log_file = ?1", params![key])?;
        Ok(())
    }

    pub(crate) fn bind_job_log(&self, id: &str, key: &str) -> Result<bool, DbError> {
        Ok(self.conn.lock().unwrap().execute("UPDATE jobs SET log_file = ?2 WHERE job_id = ?1 AND (log_file IS NULL OR log_file = '' OR log_file = ?2)", params![id, key])? == 1)
    }

    /// An update must not overwrite the job's other state, such as a
    /// cancellation saved while the terminal was handing over.
    pub(crate) fn save_log_name(&self, job: &JobRecord) -> Result<(), DbError> {
        self.conn.lock().unwrap().execute(
            "UPDATE jobs SET record_json = json_set(record_json, '$.output_path', ?2, '$.output_path_bytes', json(?3)) WHERE job_id = ?1",
            params![job.job_id, job.output_path, serde_json::to_string(&job.output_path_bytes)?],
        )?;
        Ok(())
    }

    fn remove_job_records(tx: &Transaction<'_>, ended: &[JobRecord]) -> Result<Vec<Option<String>>, DbError> {
        let mut del = tx.prepare_cached("DELETE FROM jobs WHERE job_id = ?1 RETURNING log_file")?;
        Ok(ended.iter().map(|job| del.query_row(params![job.job_id], |r| r.get(0))).collect::<rusqlite::Result<_>>()?)
    }

    pub fn save_job(&self, job: &JobRecord) -> Result<(), DbError> {
        let record_json = serde_json::to_string(job)?;
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO jobs(job_id, tree_id, record_json, updated_at, log_file) VALUES(?1, ?2, ?3, ?4, CASE WHEN json_extract(?3, '$.status') = 'queued' THEN '' END)
             ON CONFLICT(job_id) DO UPDATE SET record_json = CASE WHEN jobs.log_file = 'unavailable'
                THEN json_remove(excluded.record_json, '$.output_path', '$.output_path_bytes') ELSE excluded.record_json END, updated_at=excluded.updated_at",
            params![job.job_id, job.tree_id, record_json, now_ms()],
        )?;
        Ok(())
    }

    /// A cancel asked of job `job_id` kept in its record (`cancel_asked`, and who asked, `by`,
    /// where said), only while the record says it waits or runs: one statement, so a job's
    /// end saved as the cancel is asked stands, whichever of the two comes first. (Read and
    /// written back whole, a cancel saved its copy over the end saved between: "running"
    /// for good, no code, its waiters waiting out their time.) Whether it was kept.
    pub fn ask_cancel(&self, job_id: &str, by: Option<&str>) -> Result<bool, DbError> {
        let c = self.conn.lock().unwrap();
        let kept = c.execute(
            "UPDATE jobs SET record_json = CASE WHEN ?2 IS NULL THEN json_set(record_json, '$.cancel_asked', json('true'))
                                               ELSE json_set(record_json, '$.cancel_asked', json('true'), '$.cancelled_by', ?2) END,
                             updated_at = ?3
              WHERE job_id = ?1 AND json_extract(record_json, '$.status') IN ('queued', 'running')",
            params![job_id, by, now_ms()],
        )?;
        Ok(kept > 0)
    }

    /// Running job `job_id` said to be asking (`JobRecord::asking`), or no longer: its record
    /// as it is now. None where it isn't running (it ended meanwhile, its end saved whole by
    /// its own thread: never written over by this).
    pub fn set_job_asking(&self, job_id: &str, asking: bool) -> Result<Option<JobRecord>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let raw: Option<String> = c
            .query_row(
                "UPDATE jobs SET record_json = CASE WHEN ?2 THEN json_set(record_json, '$.asking', json('true')) ELSE json_remove(record_json, '$.asking') END
                  WHERE job_id = ?1 AND json_extract(record_json, '$.status') = 'running'
                  RETURNING record_json",
                params![job_id, asking],
                |r| r.get(0),
            )
            .optional()?;
        Ok(raw.and_then(|s| serde_json::from_str(&s).ok()))
    }

    // The index on (tree_id, updated_at) breaks ties by rowid. Unlike a
    // page offset, this boundary stays put when a new run arrives or a
    // job changes archive state. A job update also invalidates the listing.
    pub(crate) fn job_history(&self, tree_id: &str, before: Option<(i64, i64)>) -> Result<olo_armada_proto::helm::HistoryPage, DbError> {
        use olo_armada_proto::helm::{HISTORY_PAGE, HistoryPage, Run};
        let (at, id) = before.unwrap_or((i64::MAX, i64::MAX));
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare_cached(
            "SELECT record_json, updated_at, rowid FROM jobs WHERE tree_id = ?1 AND (updated_at, rowid) < (?2, ?3)
             ORDER BY updated_at DESC, rowid DESC LIMIT ?4",
        )?;
        let mut rows = stmt.query(params![tree_id, at, id, HISTORY_PAGE as i64 + 1])?;
        let mut runs = Vec::with_capacity(HISTORY_PAGE);
        let mut last = None;
        while let Some(row) = rows.next()? {
            if runs.len() == HISTORY_PAGE {
                return Ok(HistoryPage { runs, before: last });
            }
            let job: JobRecord = serde_json::from_str(&row.get::<_, String>(0)?)?;
            runs.push(Run::from(job));
            last = Some((row.get(1)?, row.get(2)?));
        }
        Ok(HistoryPage { runs, before: None })
    }

    /// Tree `tree_id`'s jobs, newest first: every one not ended, and the newest 200 besides
    /// of those `listed` asks for (the newest 200 of each, where both). (Its newest 200 alone
    /// left out a long build under 200 quick ones: running, it was in neither the app's Jobs
    /// view nor `oa job list --running`.) Each part by an index of its own (`init_schema`),
    /// each part's words its index's: asked at every job's change, it read every job's record.
    /// A job not ended is never archived ([`Self::archive_jobs`]).
    pub fn list_jobs(&self, tree_id: &str, listed: olo_armada_proto::JobsListed) -> Result<Vec<JobRecord>, DbError> {
        use olo_armada_proto::JobsListed;
        const NOT_ENDED: &str =
            "SELECT record_json, updated_at, rowid AS r FROM jobs WHERE tree_id = ?1 AND json_valid(record_json) AND json_extract(record_json, '$.status') IN ('queued', 'running')";
        let newest = |archived: bool| {
            let mark = if archived { JOB_ARCHIVED } else { JOB_NOT_ARCHIVED };
            format!("SELECT * FROM (SELECT record_json, updated_at, rowid AS r FROM jobs WHERE tree_id = ?1 AND {mark} ORDER BY updated_at DESC, rowid DESC LIMIT {})", olo_armada_proto::JOBS_LISTED)
        };
        let parts = match listed {
            JobsListed::NotArchived => vec![NOT_ENDED.to_owned(), newest(false)],
            JobsListed::Archived => vec![newest(true)],
            JobsListed::Both => vec![NOT_ENDED.to_owned(), newest(false), newest(true)],
        };
        let raw: Vec<String> = {
            let c = self.read_conn();
            let mut stmt = c.prepare_cached(&format!("SELECT record_json FROM ({}) ORDER BY updated_at DESC, r DESC", parts.join(" UNION ")))?;
            stmt.query_map(params![tree_id], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?
        };
        Ok(raw.into_iter().filter_map(|s| serde_json::from_str::<JobRecord>(&s).ok()).collect())
    }

    /// Jobs `ids` archived at `at` by `by` (`archived`: `Some((at, by))`), or put back
    /// (`None`), in one transaction: all or none. Each as it is after, and whether this
    /// changed it (one already as asked is left as it was: its first archiving's who and
    /// when kept). `Err`, nothing changed,
    /// with the first that can't be: one not there (`None`, its id), or one that hasn't ended
    /// (its record). Nothing else of a record changes, its `updated_at` neither: where it
    /// stands among the newest is where it stood.
    pub fn archive_jobs(&self, ids: &[String], archived: Option<(i64, &str)>) -> Result<Archiving, DbError> {
        let c = self.conn.lock().unwrap();
        let tx = write_tx(&c)?;
        let mut now = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(raw) = tx.query_row("SELECT record_json FROM jobs WHERE job_id = ?1", params![id], |r| r.get::<_, String>(0)).optional()? else {
                return Ok(Err((id.clone(), None)));
            };
            let Ok(job) = serde_json::from_str::<JobRecord>(&raw) else { return Ok(Err((id.clone(), None))) };
            if matches!(job.status, olo_armada_proto::JobStatus::Queued | olo_armada_proto::JobStatus::Running) {
                return Ok(Err((id.clone(), Some(job))));
            }
            let changed = job.archived_at.is_some() != archived.is_some();
            let raw = match archived {
                _ if !changed => raw,
                Some((at, by)) => tx.query_row(
                    "UPDATE jobs SET record_json = json_set(record_json, '$.archived_at', ?2, '$.archived_by', ?3) WHERE job_id = ?1 RETURNING record_json",
                    params![id, at, by],
                    |r| r.get::<_, String>(0),
                )?,
                None => tx.query_row("UPDATE jobs SET record_json = json_remove(record_json, '$.archived_at', '$.archived_by') WHERE job_id = ?1 RETURNING record_json", params![id], |r| r.get::<_, String>(0))?,
            };
            if let Ok(job) = serde_json::from_str::<JobRecord>(&raw) {
                now.push((job, changed));
            }
        }
        tx.commit()?;
        Ok(Ok(now))
    }

    /// Tree `tree_id`'s ended jobs not archived, however old.
    pub fn ended_jobs_not_archived(&self, tree_id: &str) -> Result<Vec<JobRecord>, DbError> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare(&format!("SELECT record_json FROM jobs WHERE tree_id = ?1 AND {JOB_NOT_ARCHIVED} AND json_extract(record_json, '$.status') NOT IN ('queued', 'running')"))?;
        let rows = stmt.query_map(params![tree_id], |r| r.get::<_, String>(0))?.filter_map(|r| r.ok().and_then(|s| serde_json::from_str::<JobRecord>(&s).ok())).collect();
        Ok(rows)
    }

    /// The ids of tree `tree_id`'s archived jobs, by their index.
    pub fn archived_job_ids(&self, tree_id: &str) -> Result<HashSet<String>, DbError> {
        let c = self.read_conn();
        let mut stmt = c.prepare_cached(&format!("SELECT job_id FROM jobs WHERE tree_id = ?1 AND {JOB_ARCHIVED}"))?;
        let ids = stmt.query_map(params![tree_id], |r| r.get::<_, String>(0))?.collect::<Result<HashSet<_>, _>>()?;
        Ok(ids)
    }

    /// The jobs not ended: queued or running, using `idx_jobs_not_ended`.
    pub fn list_unfinished_jobs(&self) -> Result<Vec<JobRecord>, DbError> {
        let raw: Vec<String> = {
            let c = self.read_conn();
            let mut stmt = c.prepare_cached("SELECT record_json FROM jobs WHERE json_valid(record_json) AND json_extract(record_json, '$.status') IN ('queued', 'running')")?;
            stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?
        };
        Ok(raw
            .into_iter()
            .filter_map(|s| serde_json::from_str::<JobRecord>(&s).ok())
            .filter(|j| matches!(j.status, olo_armada_proto::JobStatus::Queued | olo_armada_proto::JobStatus::Running))
            .collect())
    }

    /// Tree `tree_id`'s jobs that ended before `cutoff` (ms), removed: their records, returned
    /// (their logs are the caller's to remove). One not ended is never.
    pub fn purge_jobs(&self, tree_id: &str, cutoff: i64) -> Result<Vec<JobRecord>, DbError> {
        let c = self.conn.lock().unwrap();
        let tx = write_tx(&c)?;
        let raw: Vec<String> = {
            let mut stmt = tx.prepare_cached("SELECT record_json FROM jobs WHERE tree_id = ?1")?;
            stmt.query_map(params![tree_id], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?
        };
        let mut ended: Vec<JobRecord> = raw
            .into_iter()
            .filter_map(|s| serde_json::from_str::<JobRecord>(&s).ok())
            .filter(|j| j.finished_at.is_some_and(|at| at < cutoff) && !matches!(j.status, olo_armada_proto::JobStatus::Queued | olo_armada_proto::JobStatus::Running))
            .collect();
        let keys = Self::remove_job_records(&tx, &ended)?;
        tx.commit()?;
        drop(c);
        crate::jobs::keep_matching_logs(&mut ended, keys);
        Ok(ended)
    }

    pub fn remove_slot(&self, name: &str) -> Result<(), DbError> {
        self.conn.lock().unwrap().execute("DELETE FROM slots WHERE name = ?1", params![name])?;
        Ok(())
    }

    /// Every job agent `handle` of tree `tree_id` asked for, however old (`list_jobs` gives
    /// the newest 200 of the tree's).
    pub fn jobs_of(&self, tree_id: &str, handle: &str) -> Result<Vec<JobRecord>, DbError> {
        let raw: Vec<String> = {
            let c = self.read_conn();
            let mut stmt = c.prepare_cached("SELECT record_json FROM jobs WHERE tree_id = ?1")?;
            stmt.query_map(params![tree_id], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?
        };
        Ok(raw.into_iter().filter_map(|s| serde_json::from_str::<JobRecord>(&s).ok()).filter(|j| j.requested_by.as_deref() == Some(handle)).collect())
    }

    // A missing or corrupt row must not pass verification by being
    // omitted from the list. Check the table key before using its ID.
    pub(crate) fn account_jobs(&self, tree: &str, handle: &str) -> Result<Vec<JobRecord>, DbError> {
        let raw: Vec<(String, String)> = {
            let c = self.read_conn();
            let mut stmt = c.prepare_cached("SELECT job_id, record_json FROM jobs WHERE tree_id = ?1")?;
            stmt.query_map([tree], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?.collect::<Result<Vec<_>, _>>()?
        };
        let mut jobs = Vec::new();
        for (job_id, json) in raw {
            let job: JobRecord = serde_json::from_str(&json)?;
            if job.tree_id != tree || job.job_id != job_id {
                return Err(DbError::NotFound("verified job owner".into()));
            }
            if job.requested_by.as_deref() == Some(handle) {
                jobs.push(job);
            }
        }
        Ok(jobs)
    }

    /// Agent `handle` of tree `tree_id` pruned (`oa prune`), as [`Self::prune_agent`] does,
    /// with the jobs it asked for that have ended, in one transaction: their records returned
    /// (their logs are the caller's to remove). Where a job of its is queued or running as
    /// they are read here, under the write lock, nothing is removed, and those are returned
    /// as `Err`: a job saved for it after the caller looked is one of them, and one asked for
    /// it after this finds no agent ([`Self::insert_agents_job`]). (Two transactions, the
    /// second's failure left the record gone and nothing to prune its folders by.)
    pub fn prune_agent_and_ended_jobs(&self, tree_id: &str, handle: &str) -> Result<Result<Vec<JobRecord>, Vec<JobRecord>>, DbError> {
        let c = self.conn.lock().unwrap();
        let tx = write_tx(&c)?;
        let (open, mut ended): (Vec<JobRecord>, Vec<JobRecord>) =
            jobs_asked_by(&tx, tree_id, handle)?.into_iter().partition(|j| matches!(j.status, olo_armada_proto::JobStatus::Queued | olo_armada_proto::JobStatus::Running));
        if !open.is_empty() {
            return Ok(Err(open));
        }
        let keys = Self::remove_job_records(&tx, &ended)?;
        forget_agent(&tx, tree_id, handle)?;
        tx.commit()?;
        drop(c);
        crate::jobs::keep_matching_logs(&mut ended, keys);
        self.pinned_inbox.lock().unwrap_or_else(|e| e.into_inner()).remove(&(tree_id.to_owned(), handle.to_owned()));
        self.standing_approvals.lock().unwrap_or_else(|e| e.into_inner()).remove(&(tree_id.to_owned(), handle.to_owned()));
        self.bump_tree_version();
        self.bump_inbox_gen();
        self.bump_agent_version(tree_id, handle);
        Ok(Ok(ended))
    }

    /// Job `job`, new, of agent `handle`'s, saved only while the agent's record is there, in
    /// one statement: false, and nothing saved, where it is gone (pruned since it asked:
    /// [`Self::prune_agent_and_ended_jobs`]).
    pub fn insert_agents_job(&self, job: &JobRecord, handle: &str) -> Result<bool, DbError> {
        let c = self.conn.lock().unwrap();
        if self.account_holds.get().is_some() && handoff::blocked(&c, &read_agent(&c, &job.tree_id, handle)?)? {
            return Ok(false);
        }
        let n = c.execute(
            "INSERT INTO jobs(job_id, tree_id, record_json, updated_at, log_file)
             SELECT ?1, ?2, ?3, ?4, '' WHERE EXISTS (SELECT 1 FROM agents WHERE tree_id = ?2 AND handle = ?5)",
            params![job.job_id, job.tree_id, serde_json::to_string(job)?, now_ms(), handle],
        )?;
        Ok(n > 0)
    }

    pub fn save_slot(&self, slot: &SlotInfo) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO slots(name, capacity, held_json, queued_json) VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(name) DO UPDATE SET capacity=excluded.capacity, held_json=excluded.held_json, queued_json=excluded.queued_json",
            params![slot.name, slot.capacity as i64, serde_json::to_string(&slot.held_by)?, serde_json::to_string(&slot.queued)?],
        )?;
        Ok(())
    }

    pub fn list_slots(&self) -> Result<Vec<SlotInfo>, DbError> {
        let c = self.read_conn();
        let mut stmt = c.prepare("SELECT name, capacity, held_json, queued_json FROM slots ORDER BY name")?;
        let rows = stmt
            .query_map([], |r| {
                let held_s: String = r.get(2)?;
                let q_s: String = r.get(3)?;
                Ok(SlotInfo {
                    name: r.get(0)?,
                    capacity: r.get::<_, i64>(1)? as u32,
                    held_by: serde_json::from_str(&held_s).unwrap_or_default(),
                    queued: serde_json::from_str(&q_s).unwrap_or_default(),
                    holders: Vec::new(),
                    waiting: Vec::new(),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // ---- Multi-User Profiles & Offline Notifications ----

    pub fn get_or_create_profile(&self, user: &UserIdentity) -> Result<UserProfile, DbError> {
        let c = self.conn.lock().unwrap();
        if let Some(json) = c.query_row("SELECT profile_json FROM user_profiles WHERE handle = ?1", params![user.handle], |r| r.get::<_, String>(0)).optional()?
            && let Ok(p) = serde_json::from_str::<UserProfile>(&json)
        {
            return Ok(p);
        }
        drop(c);
        let profile = UserProfile {
            handle: user.handle.clone(),
            email: user.email.clone(),
            display_name: if user.display_name.is_empty() { user.handle.clone() } else { user.display_name.clone() },
            layout_mode: "split".into(),
            updated_at: now_ms(),
            ..Default::default()
        };
        self.save_profile(&profile)?;
        Ok(profile)
    }

    pub fn get_profile(&self, handle: &str) -> Result<Option<UserProfile>, DbError> {
        let json: Option<String> = {
            let c = self.read_conn();
            c.query_row("SELECT profile_json FROM user_profiles WHERE handle = ?1", params![handle], |r| r.get(0)).optional()?
        };
        Ok(json.and_then(|s| serde_json::from_str(&s).ok()))
    }

    pub fn save_profile(&self, profile: &UserProfile) -> Result<(), DbError> {
        let mut p = profile.clone();
        p.updated_at = now_ms();
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO user_profiles(handle, profile_json, updated_at) VALUES(?1, ?2, ?3)
             ON CONFLICT(handle) DO UPDATE SET profile_json=excluded.profile_json, updated_at=excluded.updated_at",
            params![p.handle, serde_json::to_string(&p)?, p.updated_at],
        )?;
        Ok(())
    }

    pub fn list_known_user_handles(&self) -> Result<Vec<String>, DbError> {
        let c = self.read_conn();
        let mut stmt = c.prepare("SELECT handle FROM user_profiles ORDER BY handle")?;
        let rows = stmt.query_map([], |r| r.get(0))?.collect::<Result<Vec<String>, _>>()?;
        Ok(rows)
    }

    pub fn queue_notification(&self, user_handle: &str, tree_id: &str, handle: Option<&str>, title: &str, body: &str, urgent: bool) -> Result<QueuedNotification, DbError> {
        let ts = now_ms();
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO notifications(user_handle, ts, tree_id, handle, title, body, urgent, delivered) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
            params![user_handle, ts, tree_id, handle, title, body, if urgent { 1 } else { 0 }],
        )?;
        let id = c.last_insert_rowid() as u64;
        Ok(QueuedNotification { id, ts, tree_id: tree_id.to_owned(), handle: handle.map(str::to_owned), title: title.to_owned(), body: body.to_owned(), urgent })
    }

    pub(crate) fn notice_batch(&self) -> NoticeBatch<'_> {
        NoticeBatch { db: self, user: String::new(), ids: Vec::new() }
    }

    pub fn drain_notifications(&self, user_handle: &str) -> Result<Vec<QueuedNotification>, DbError> {
        let mut batch = self.notice_batch();
        let items = batch.reserve(user_handle)?;
        batch.delivered()?;
        Ok(items)
    }

    // ---- Audit Log ----

    /// The connection, for a test that writes what no part of the daemon writes so fast
    /// (a million events of a tree).
    #[cfg(test)]
    pub fn with_conn<R>(&self, f: impl FnOnce(&mut Connection) -> R) -> R {
        self.force_writer_reads.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut c = self.conn.lock().unwrap();
        let out = f(&mut c);
        if let Ok(counts) = load_pinned_inbox_counts(&c) {
            *self.pinned_inbox.lock().unwrap_or_else(|e| e.into_inner()) = counts;
        }
        if let Ok(approvals) = load_standing_approvals(&c) {
            *self.standing_approvals.lock().unwrap_or_else(|e| e.into_inner()) = approvals;
        }
        if let Ok(keys) = load_codex_filter_keys(&c) {
            *self.codex_filter_keys.lock().unwrap_or_else(|e| e.into_inner()) = keys;
        }
        if let Ok(keys) = load_keep_going_keys(&c) {
            *self.keep_going_keys.lock().unwrap_or_else(|e| e.into_inner()) = keys;
        }
        self.bump_tree_version();
        self.bump_inbox_gen();
        out
    }

    /// What the audit kept of each `action`, oldest first (as a person reading it has it).
    #[cfg(test)]
    pub fn audit_details(&self, action: &str) -> Vec<serde_json::Value> {
        let c = self.read_conn();
        let mut st = c.prepare("SELECT detail_json FROM audit_log WHERE action = ?1 ORDER BY rowid").unwrap();
        st.query_map(params![action], |r| r.get::<_, String>(0)).unwrap().filter_map(|r| serde_json::from_str(&r.ok()?).ok()).collect()
    }

    pub fn record_audit(&self, actor: Option<&UserIdentity>, action: &str, target: &str, detail: serde_json::Value) -> Result<(), DbError> {
        let actor_json = serde_json::to_string(&actor)?;
        let detail_json = serde_json::to_string(&detail)?;
        let c = self.conn.lock().unwrap();
        c.execute("INSERT INTO audit_log(ts, actor_json, action, target, detail_json) VALUES(?1, ?2, ?3, ?4, ?5)", params![now_ms(), actor_json, action, target, detail_json])?;
        Ok(())
    }

    /// Removes audit log entries older than `cutoff` (ms since epoch) so the table does not
    /// grow without bound.
    pub fn purge_audit_log(&self, cutoff: i64) -> Result<usize, DbError> {
        let c = self.conn.lock().unwrap();
        Ok(c.execute("DELETE FROM audit_log WHERE ts < ?1", params![cutoff])?)
    }

    // ---- Remote Screens ----

    /// The daemon has retired the incompatible runs. Detach their
    /// screens and record completion in the same transaction. A rejected
    /// write leaves both the assignments and the migration retryable.
    pub fn finish_legacy_runs(&self, version: u32) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap();
        let tx = write_tx(&c)?;
        tx.execute(
            "UPDATE screens SET info_json = json_set(info_json, '$.assigned_agent', NULL), updated_at = ?1
             WHERE json_extract(info_json, '$.assigned_agent') IS NOT NULL
               AND json_extract(info_json, '$.runtime') IS NULL AND json_extract(info_json, '$.tree_id') IS NULL",
            [now_ms()],
        )?;
        tx.execute("INSERT INTO daemon_meta(key, value) VALUES('sandbox_version', ?1) ON CONFLICT(key) DO UPDATE SET value = excluded.value", [version.to_string()])?;
        tx.commit()?;
        Ok(())
    }

    pub fn upsert_screen(&self, info: &RemoteScreenInfo) -> Result<(), DbError> {
        // Only the current listing can tell us how the last launch ended.
        let saved = info.restart_limit_reached.then(|| RemoteScreenInfo { restart_limit_reached: false, ..info.clone() });
        let info = saved.as_ref().unwrap_or(info);
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO screens(screen_id, info_json, updated_at) VALUES(?1, ?2, ?3)
             ON CONFLICT(screen_id) DO UPDATE SET info_json=excluded.info_json, updated_at=excluded.updated_at",
            params![info.screen_id, serde_json::to_string(info)?, now_ms()],
        )?;
        Ok(())
    }

    pub fn list_screens(&self) -> Result<Vec<RemoteScreenInfo>, DbError> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT info_json FROM screens ORDER BY updated_at DESC")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?.filter_map(|r| r.ok().and_then(|s| serde_json::from_str(&s).ok())).collect();
        Ok(rows)
    }

    pub fn remove_screen(&self, screen_id: &str) -> Result<bool, DbError> {
        let c = self.conn.lock().unwrap();
        Ok(c.execute("DELETE FROM screens WHERE screen_id = ?1", params![screen_id])? > 0)
    }

    // ---- A project's Vault: what every agent of the project can read and use ----

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_vault_item(
        &self,
        item_id: &str,
        tree_id: &str,
        title: &str,
        category: &str,
        url: Option<&str>,
        username: Option<&str>,
        source_op_ref: Option<&str>,
        field_keys: &[String],
        sealed_fields: &[u8],
        (created_by, created_by_agent): (&str, Option<&str>),
    ) -> Result<VaultItemSummary, DbError> {
        let now = now_ms();
        let keys_json = serde_json::to_string(field_keys)?;
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO vault_items(item_id, tree_id, title, category, url, username, source_op_ref, field_keys_json, enc_fields, created_by, created_at, updated_at, created_by_agent)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11, ?12)
             ON CONFLICT(item_id) DO UPDATE SET
               title=excluded.title, category=excluded.category, url=excluded.url,
               username=excluded.username, source_op_ref=excluded.source_op_ref,
               field_keys_json=excluded.field_keys_json, enc_fields=excluded.enc_fields,
               updated_at=excluded.updated_at",
            params![item_id, tree_id, title, category, url, username, source_op_ref, keys_json, sealed_fields, created_by, now, created_by_agent],
        )?;
        drop(c);
        self.get_vault_item(tree_id, item_id).map(|s| s.summary)
    }

    pub fn get_vault_item(&self, tree_id: &str, item_id: &str) -> Result<StoredVaultItem, DbError> {
        let c = self.conn.lock().unwrap();
        let row: Option<StoredVaultItem> = c
            .query_row(
                "SELECT item_id, tree_id, title, category, url, username, source_op_ref, field_keys_json, created_by, created_at, updated_at, enc_fields, created_by_agent
                 FROM vault_items WHERE tree_id = ?1 AND item_id = ?2",
                params![tree_id, item_id],
                |r| Ok(StoredVaultItem { summary: vault_item_of(r)?, sealed_fields: r.get(11)?, created_by_agent: r.get(12)? }),
            )
            .optional()?;
        row.ok_or_else(|| DbError::NotFound(format!("vault item `{tree_id}/{item_id}`")))
    }

    pub fn list_vault_items(&self, tree_id: &str) -> Result<Vec<VaultItemSummary>, DbError> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare(
            "SELECT item_id, tree_id, title, category, url, username, source_op_ref, field_keys_json, created_by, created_at, updated_at, created_by_agent
             FROM vault_items WHERE tree_id = ?1 ORDER BY updated_at DESC, title ASC",
        )?;
        let rows = stmt.query_map(params![tree_id], vault_item_of)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Move the old store over the service connection supplied by the caller. The daemon must
    /// stop serving the old Vault before calling this and must keep it stopped during cleanup.
    /// The legacy key and rows stay in place until the service verifies and commits the move.
    pub fn move_legacy_vault(&self, submit: impl FnOnce(Zeroizing<[u8; 32]>, &[StoredVaultItem]) -> Result<MoveReceipt, VaultError>) -> Result<(), VaultError> {
        const CLEANUP: &str = "vault_service_cutover";
        let dir = self.path.parent().ok_or(VaultError::Invalid("The old Vault has no state directory."))?;
        let (rows, cleanup_pending) = {
            let db = self.conn.lock().unwrap();
            let pending: bool = db.query_row("SELECT EXISTS (SELECT 1 FROM daemon_meta WHERE key = ?1)", [CLEANUP], |row| row.get(0))?;
            (legacy_vault_rows(&db)?, pending)
        };
        let key = match VaultCrypto::load_key(dir) {
            Ok(key) => Some(key),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && rows.is_empty() => None,
            Err(e) => return Err(e.into()),
        };
        if let Some(key) = key {
            if !cleanup_pending || !rows.is_empty() {
                let expected = snapshot_of(&key, &rows)?;
                let receipt = submit(key, &rows)?;
                if receipt != expected {
                    return Err(VaultError::Invalid("The Vault service did not confirm the old items. The old Vault is intact."));
                }
                // Keep the move's durability settings local to this connection.
                let db = Connection::open(&self.path)?;
                db.busy_timeout(BUSY_WAIT)?;
                db.pragma_update(None, "secure_delete", "ON")?;
                db.pragma_update(None, "synchronous", "FULL")?;
                let tx = write_tx(&db)?;
                let current_key = VaultCrypto::load_key(dir)?;
                let current = snapshot_of(&current_key, &legacy_vault_rows(&tx)?)?;
                if current != receipt {
                    return Err(VaultError::Invalid("The old Vault changed during the move. The old Vault is intact."));
                }
                // Keep those project IDs reserved even after their Vault rows are removed.
                tx.execute("INSERT OR IGNORE INTO daemon_meta (key, value) SELECT 'vault_project:' || tree_id, tree_id FROM vault_items", [])?;
                tx.execute("DELETE FROM vault_grants", [])?;
                tx.execute("DELETE FROM vault_items", [])?;
                tx.execute("INSERT OR REPLACE INTO daemon_meta (key, value) VALUES (?1, '1')", [CLEANUP])?;
                tx.commit()?;
            }
            let db = Connection::open(&self.path)?;
            db.busy_timeout(BUSY_WAIT)?;
            db.pragma_update(None, "secure_delete", "ON")?;
            db.pragma_update(None, "synchronous", "FULL")?;
            if !legacy_vault_rows(&db)?.is_empty() {
                return Err(VaultError::Invalid("The old Vault changed during cleanup. The old key was kept."));
            }
            // secure_delete overwrote the deleted records. Truncate the WAL without
            // holding up other writers to repack the entire event history.
            checkpoint_vault_move(&db)?;
            if let Err(e) = std::fs::remove_file(dir.join(KEY_FILE))
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e.into());
            }
        } else if !cleanup_pending {
            self.set_meta(CLEANUP, Some("1"))?;
        }
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    }

    pub(crate) fn vault_was_moved(&self) -> Result<bool, DbError> {
        Ok(self.get_meta("vault_service_cutover")?.is_some())
    }

    pub(crate) fn remove_vault_items(&self, tree: &str, items: &[String], creator: Option<(&str, &str)>) -> Result<(), (String, String)> {
        let db = self.conn.lock().unwrap();
        let dbe = |e: rusqlite::Error| DbError::from(e).refusal();
        let tx = write_tx(&db).map_err(dbe)?;
        for item in items {
            let (title, by, by_agent): (String, String, Option<String>) = tx
                .query_row("SELECT title, created_by, created_by_agent FROM vault_items WHERE tree_id = ?1 AND item_id = ?2", [tree, item], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional().map_err(dbe)?.ok_or_else(|| ("not_found".into(), format!("This project’s Vault has no item `{item}`.")))?;
            if let Some((id, handle)) = creator && by_agent.as_deref() != Some(id) {
                return Err(("vault_forbidden".into(), format!("`{handle}` may remove only what it added. {by} added “{title}”.")));
            }
            tx.execute("DELETE FROM vault_grants WHERE tree_id = ?1 AND item_id = ?2", [tree, item]).map_err(dbe)?;
            tx.execute("DELETE FROM vault_items WHERE tree_id = ?1 AND item_id = ?2", [tree, item]).map_err(dbe)?;
        }
        tx.commit().map_err(dbe)
    }

    /// Whether the update that made every project's Vault its agents' has been made here
    /// ([`Self::record_vault_shared`]): once, at the first start of a build since.
    pub fn vault_sharing_recorded(&self) -> Result<bool, DbError> {
        Ok(self.get_meta(VAULT_SHARED_AT)?.is_some())
    }

    /// Every item kept, as (project, item), and whether only its project's lead could use it
    /// before the Vault was the whole project's: no agent had a share of it then that was
    /// still in force. (The shares themselves are kept as they were, and never read again
    /// but for this: a daemon of before, put back, finds them.)
    pub fn vault_items_before_sharing(&self) -> Result<Vec<(String, String, bool)>, DbError> {
        let now = now_ms();
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare(
            "SELECT i.tree_id, i.item_id, NOT EXISTS (SELECT 1 FROM vault_grants g WHERE g.tree_id = i.tree_id AND g.item_id = i.item_id AND g.revoked_at IS NULL AND (g.expires_at IS NULL OR g.expires_at > ?1))
             FROM vault_items i ORDER BY i.tree_id",
        )?;
        let rows = stmt.query_map(params![now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The update made, at `at`: for each project that had items then, how many only its
    /// lead could use and how many of those were SSH keys. All at once, with the mark that
    /// it was made, so it is made once.
    pub fn record_vault_shared(&self, at: i64, projects: &[(String, u32, u32)]) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap();
        let tx = write_tx(&c)?;
        for (tree_id, items, keys) in projects {
            tx.execute("INSERT OR IGNORE INTO vault_became_shared(tree_id, items, keys, at) VALUES(?1, ?2, ?3, ?4)", params![tree_id, items, keys, at])?;
        }
        tx.execute("INSERT INTO daemon_meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO NOTHING", params![VAULT_SHARED_AT, at.to_string()])?;
        tx.commit()?;
        Ok(())
    }

    /// What the update changed for `tree_id`, where it had items then.
    pub fn vault_became_shared(&self, tree_id: &str) -> Result<Option<olo_armada_proto::BecameShared>, DbError> {
        let c = self.conn.lock().unwrap();
        Ok(c.query_row("SELECT items, keys, at, shell_told FROM vault_became_shared WHERE tree_id = ?1", params![tree_id], became_shared_of).optional()?)
    }

    /// [`Self::vault_became_shared`] for a person's `oa vault list`, which says it once: as
    /// it was (`shell_told`: said before), and from now on said.
    pub fn vault_became_shared_for_shell(&self, tree_id: &str) -> Result<Option<olo_armada_proto::BecameShared>, DbError> {
        let c = self.conn.lock().unwrap();
        let was = c.query_row("SELECT items, keys, at, shell_told FROM vault_became_shared WHERE tree_id = ?1", params![tree_id], became_shared_of).optional()?;
        if was.as_ref().is_some_and(|b| !b.shell_told) {
            c.execute("UPDATE vault_became_shared SET shell_told = 1 WHERE tree_id = ?1", params![tree_id])?;
        }
        Ok(was)
    }

    /// The projects whose event for the update hasn't been raised yet.
    pub fn vault_became_shared_unannounced(&self) -> Result<Vec<(String, olo_armada_proto::BecameShared)>, DbError> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT items, keys, at, shell_told, tree_id FROM vault_became_shared WHERE announced = 0 ORDER BY tree_id")?;
        let rows = stmt.query_map([], |r| Ok((r.get(4)?, became_shared_of(r)?)))?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The update's event raised for `tree_id`.
    pub fn vault_became_shared_announced(&self, tree_id: &str) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap();
        c.execute("UPDATE vault_became_shared SET announced = 1 WHERE tree_id = ?1", params![tree_id])?;
        Ok(())
    }

    /// Tree `tree_id`'s events, and its delivered notifications, from before `cutoff` (ms)
    /// removed: how many of each.
    /// What `tree_id` keeps from before `cutoff` taken away, as its retention says: its events
    /// (their Activity marks with them), the notifications given, and the messages given
    /// (their sender's words, kept since ARMADA-HOST-1 D as a queue: given ones were never
    /// taken away). Never a message not yet given, nor a reminder (a pinned entry: a standing
    /// instruction, given again after each compaction). What a removed agent left goes with its
    /// events, given or not. How many of each: events, notifications, messages.
    pub fn purge_retention(&self, tree_id: &str, cutoff: i64) -> Result<(usize, usize, usize), DbError> {
        let mut events = Ok(0);
        let mut take = || {
            events = self.purge_events(tree_id, cutoff);
            matches!(events, Ok(gone) if gone > 0)
        };
        match self.retention.get() {
            Some(within) => within(tree_id, &mut take),
            None => _ = take(),
        }
        let events = events?;
        let c = self.conn.lock().unwrap();
        let notices = c.execute("DELETE FROM notifications WHERE tree_id = ?1 AND delivered = 1 AND ts < ?2", params![tree_id, cutoff])?;
        let messages = c.execute("DELETE FROM inbox WHERE tree_id = ?1 AND pinned = 0 AND delivered_at IS NOT NULL AND delivered_at < ?2", params![tree_id, cutoff])?;
        c.execute("DELETE FROM replies WHERE tree_id = ?1 AND created_at < ?2", params![tree_id, cutoff])?;
        let left = replies::purge_left(&c, tree_id, cutoff)?;
        Ok((events, notices, messages + left))
    }

    /// Its events. Where the host's clock was set back between a pin's changes, a later one goes
    /// before an earlier one does. The earlier is then the newest of their row, and has the marks
    /// people put on it. And while a change from before a pin was last made or removed stays, so
    /// does the event that says that: without it, the pin's next changes would be on the row of an
    /// earlier pin by its name.
    fn purge_events(&self, tree_id: &str, cutoff: i64) -> Result<usize, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = write_tx(&c)?;
        {
            // (Each run of changes with one that goes: the newest that does, and the newest
            // before that which stays. `+ts`: found by the pin, never through all the tree's.)
            let mut runs = tx.prepare_cached(
                "SELECT g.act_key, g.first, g.newest, (SELECT MAX(e.seq) FROM events e WHERE e.tree_id = ?1 AND e.act_key = g.act_key AND e.act = 'pin_changed' AND e.seq BETWEEN g.first AND g.newest AND +e.ts >= ?2)
                 FROM (SELECT act_key, COALESCE(act_from, seq) AS first, MAX(seq) AS newest FROM events WHERE tree_id = ?1 AND ts < ?2 AND act = 'pin_changed' GROUP BY 1, 2) g",
            )?;
            // (Each mark in its turn, the newest last: seen up to it, archived or kept unread as
            // it says.)
            let mut marks = tx.prepare_cached(
                "INSERT INTO activity_marks(seq, person, tree_id, seen_at, archived, unread)
                 SELECT ?3, m.person, m.tree_id, m.seen_at, m.archived, m.unread FROM events e JOIN activity_marks m ON m.seq = e.seq
                 WHERE e.tree_id = ?1 AND e.act_key = ?2 AND e.act = 'pin_changed' AND e.seq > ?3 AND e.seq <= ?4 ORDER BY e.seq
                 ON CONFLICT(seq, person) DO UPDATE SET seen_at = CASE WHEN excluded.unread = 0 THEN COALESCE(excluded.seen_at, seen_at) END,
                     archived = excluded.archived, unread = excluded.unread",
            )?;
            let runs = runs.query_map(params![tree_id, cutoff], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<Vec<(String, i64, i64, Option<i64>)>, _>>()?;
            for (pin, first, goes, stays) in runs {
                if let Some(stays) = stays {
                    marks.execute(params![tree_id, pin, stays, goes])?;
                    recount_after_gap(&tx, tree_id, &pin, first, goes, cutoff)?;
                }
            }
        }
        let events = tx.execute(
            "DELETE FROM events WHERE tree_id = ?1 AND ts < ?2 AND NOT (act IS 'pin'
                 AND seq = (SELECT MAX(p.seq) FROM events p WHERE p.tree_id = ?1 AND p.act_key = events.act_key AND p.act = 'pin')
                 AND EXISTS (SELECT 1 FROM events e WHERE e.tree_id = ?1 AND e.act_key = events.act_key AND e.act = 'pin_changed' AND e.seq < events.seq AND +e.ts >= ?2))",
            params![tree_id, cutoff],
        )?;
        tx.commit()?;
        if events > 0 {
            self.forget_older(0, |tree, _| tree == tree_id);
        }
        Ok(events)
    }
}

/// Only a clock rollback can expire a change after an earlier one survives.
/// Recount the surviving changes after the first such gap. The prefix still
/// has its original counts, which pin_run uses to subtract earlier expirations.
fn recount_after_gap(c: &Connection, tree: &str, pin: &str, first: i64, last_expired: i64, cutoff: i64) -> rusqlite::Result<()> {
    let mut at: i64 = c
        .prepare_cached(
            "SELECT MIN(seq) FROM events WHERE tree_id = ?1 AND act_key = ?2 AND act = 'pin_changed' AND +ts < ?5 AND seq <= ?4
         AND seq > (SELECT MIN(seq) FROM events WHERE tree_id = ?1 AND act_key = ?2 AND act = 'pin_changed' AND seq BETWEEN ?3 AND ?4 AND +ts >= ?5)",
        )?
        .query_row(params![tree, pin, first, last_expired, cutoff], |r| r.get(0))?;
    let mut before = run_before(c, tree, pin, at)?;
    let mut next = c.prepare_cached(
        "SELECT seq, COALESCE(act_from, seq), handle, payload_json FROM events WHERE tree_id = ?1 AND act_key = ?2
         AND act = 'pin_changed' AND seq > ?3 AND +ts >= ?4 ORDER BY seq LIMIT 1",
    )?;
    let mut update = c.prepare_cached("UPDATE events SET act_n = ?2, act_by_from = ?3 WHERE seq = ?1")?;
    loop {
        let row = next.query_row(params![tree, pin, at, cutoff], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, String>(3)?))).optional()?;
        let Some((seq, run, handle, payload)) = row else { break };
        if run != first {
            break;
        }
        let payload = serde_json::from_str(&payload).unwrap_or(serde_json::Value::Null);
        let after = run_after(before.as_ref(), handle.as_deref(), &payload);
        update.execute(params![seq, after.n, after.by_from])?;
        before = Some(RunStands { change: true, n: after.n, from: first, by: after.by, by_from: after.by_from.unwrap_or(seq) });
        at = seq;
    }
    Ok(())
}

/// The meta key that says the update making every project's Vault its agents' was made.
const VAULT_SHARED_AT: &str = "vault_shared_with_project_at";

/// An item as listed, from a row whose first eleven columns are
/// `item_id, tree_id, title, category, url, username, source_op_ref, field_keys_json,
/// created_by, created_at, updated_at`, and which has `created_by_agent`.
fn legacy_vault_rows(db: &Connection) -> Result<Vec<StoredVaultItem>, rusqlite::Error> {
    let mut query = db.prepare(
        "SELECT item_id, tree_id, title, category, url, username, source_op_ref, field_keys_json, created_by, created_at, updated_at, enc_fields, created_by_agent FROM vault_items ORDER BY tree_id, item_id",
    )?;
    query.query_map([], |row| Ok(StoredVaultItem { summary: vault_item_of(row)?, sealed_fields: row.get(11)?, created_by_agent: row.get(12)? }))?.collect()
}

fn checkpoint_vault_move(db: &Connection) -> Result<(), VaultError> {
    let busy: i64 = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
    if busy == 0 { Ok(()) } else { Err(VaultError::Invalid("Another program held the old Vault database open. Cleanup will resume when the daemon starts again.")) }
}

fn vault_item_of(r: &rusqlite::Row<'_>) -> rusqlite::Result<VaultItemSummary> {
    let keys_s: String = r.get(7)?;
    Ok(VaultItemSummary {
        item_id: r.get(0)?,
        tree_id: r.get(1)?,
        title: r.get(2)?,
        category: r.get(3)?,
        url: r.get(4)?,
        username: r.get(5)?,
        source_op_ref: r.get(6)?,
        field_keys: serde_json::from_str(&keys_s).unwrap_or_default(),
        tags: Vec::new(), key_use: None, ask_before_signing: None,
        created_by: r.get(8)?,
        created_at: r.get(9)?,
        updated_at: r.get(10)?,
        added_by_agent: r.get::<_, Option<String>>("created_by_agent")?.is_some(),
        share: Default::default(),
    })
}

/// What the update changed for a project, from `items, keys, at, shell_told`.
fn became_shared_of(r: &rusqlite::Row<'_>) -> rusqlite::Result<olo_armada_proto::BecameShared> {
    Ok(olo_armada_proto::BecameShared { items: r.get(0)?, keys: r.get(1)?, at: r.get(2)?, shell_told: r.get(3)? })
}

struct SerializedAgent<'a> {
    agent_id: &'a str,
    manifest: String,
    state: String,
    wait_state: String,
    status_note: &'a Option<String>,
    lineage: String,
    usage: String,
    resources: String,
    last_message: &'a Option<String>,
    tree_id: &'a str,
    handle: &'a str,
}

impl<'a> SerializedAgent<'a> {
    fn encode(agent: &'a StoredAgent) -> Result<Self, DbError> {
        Ok(Self {
            agent_id: &agent.agent_id,
            manifest: serde_json::to_string(&agent.manifest)?,
            state: serde_json::to_string(&agent.state)?,
            wait_state: serde_json::to_string(&agent.wait_state)?,
            status_note: &agent.status_note,
            lineage: serde_json::to_string(&agent.lineage)?,
            usage: serde_json::to_string(&agent.usage)?,
            resources: serde_json::to_string(&agent.resources)?,
            last_message: &agent.last_message,
            tree_id: &agent.manifest.tree_id,
            handle: &agent.manifest.handle,
        })
    }
}

type RawAgentRow = (String, String, String, String, Option<String>, String, String, String, Option<String>, i64, Option<String>, i64, i64);

fn raw_agent_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawAgentRow> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?, r.get(12)?))
}

fn raw_read_agent(c: &Connection, tree_id: &str, handle: &str) -> Result<RawAgentRow, DbError> {
    c.query_row(
        "SELECT agent_id, manifest_json, state_json, wait_state_json, status_note, lineage_json, usage_json, resources_json, last_message, updated_at, refused_json, codex_wait_menu_dismissals, codex_rate_limit_keeps
         FROM agents WHERE tree_id = ?1 AND handle = ?2 AND pruned = 0",
        params![tree_id, handle],
        raw_agent_row,
    )
    .optional()?
    .ok_or_else(|| DbError::NotFound(format!("agent `{tree_id}/{handle}`")))
}

fn agent_id_of(c: &Connection, tree_id: &str, handle: &str) -> Result<Option<String>, DbError> {
    Ok(c.query_row("SELECT agent_id FROM agents WHERE tree_id = ?1 AND handle = ?2 AND pruned = 0", params![tree_id, handle], |r| r.get(0)).optional()?)
}

/// Refused where the agent now named `handle` in `tree_id` isn't `agent_id`, or none is.
fn still_there(c: &Connection, tree_id: &str, handle: &str, agent_id: &str) -> Result<(), DbError> {
    if agent_id_of(c, tree_id, handle)?.as_deref() == Some(agent_id) { Ok(()) } else { Err(DbError::AgentLeft) }
}

fn raw_agents_on(c: &Connection, tree_id: Option<&str>) -> Result<Vec<RawAgentRow>, DbError> {
    let sql = match tree_id {
        Some(_) => {
            "SELECT agent_id, manifest_json, state_json, wait_state_json, status_note, lineage_json, usage_json, resources_json, last_message, updated_at, refused_json, codex_wait_menu_dismissals, codex_rate_limit_keeps
             FROM agents WHERE tree_id = ?1 AND pruned = 0 ORDER BY handle"
        }
        None => {
            "SELECT agent_id, manifest_json, state_json, wait_state_json, status_note, lineage_json, usage_json, resources_json, last_message, updated_at, refused_json, codex_wait_menu_dismissals, codex_rate_limit_keeps
             FROM agents WHERE pruned = 0 ORDER BY tree_id, handle"
        }
    };
    let mut stmt = c.prepare_cached(sql)?;
    let rows = match tree_id {
        Some(tid) => stmt.query_map(params![tid], raw_agent_row)?.collect::<Result<Vec<_>, _>>()?,
        None => stmt.query_map([], raw_agent_row)?.collect::<Result<Vec<_>, _>>()?,
    };
    Ok(rows)
}

fn decode_stored_agent(row: RawAgentRow) -> Result<StoredAgent, DbError> {
    let (agent_id, manifest_s, state_s, ws_s, status_note, lin_s, usg_s, res_s, last_message, updated_at, refused_s, dismissals, keeps) = row;
    Ok(StoredAgent {
        agent_id,
        manifest: serde_json::from_str(&manifest_s)?,
        state: serde_json::from_str(&state_s).unwrap_or_default(),
        wait_state: serde_json::from_str(&ws_s).unwrap_or_default(),
        status_note,
        lineage: serde_json::from_str(&lin_s).unwrap_or_default(),
        usage: serde_json::from_str(&usg_s).unwrap_or_default(),
        resources: serde_json::from_str(&res_s).unwrap_or_default(),
        last_message,
        updated_at,
        refused: refused_s.and_then(|s| serde_json::from_str(&s).ok()),
        codex_wait_menu_dismissals: dismissals.max(0) as u64,
        codex_rate_limit_keeps: keeps.max(0) as u64,
    })
}

fn load_pinned_inbox_counts(c: &Connection) -> Result<HashMap<(String, String), usize>, DbError> {
    let mut stmt = c.prepare("SELECT tree_id, agent_handle, COUNT(*) FROM inbox WHERE pinned = 1 GROUP BY tree_id, agent_handle")?;
    let mut counts = HashMap::new();
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?.max(0) as usize)))?;
    for row in rows {
        let (tree, handle, n) = row?;
        if n > 0 {
            counts.insert((tree, handle), n);
        }
    }
    Ok(counts)
}

fn load_standing_approvals(c: &Connection) -> Result<HashMap<(String, String), String>, DbError> {
    let mut stmt = c.prepare("SELECT tree_id, handle, state_json FROM agents WHERE pruned = 0")?;
    let mut out = HashMap::new();
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?;
    for row in rows {
        let (tree, handle, state_s) = row?;
        if let Ok(AgentState::WaitingApproval(b)) = serde_json::from_str::<AgentState>(&state_s) {
            out.insert((tree, handle), b.approval_id);
        }
    }
    Ok(out)
}

fn load_codex_filter_keys(c: &Connection) -> Result<HashSet<String>, DbError> {
    let mut stmt = c.prepare("SELECT key FROM daemon_meta WHERE key GLOB 'codex_filter_handover/*'")?;
    let mut out = HashSet::new();
    for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
        out.insert(row?);
    }
    Ok(out)
}

fn load_keep_going_keys(c: &Connection) -> Result<HashSet<String>, DbError> {
    let mut stmt = c.prepare("SELECT key FROM daemon_meta WHERE key GLOB 'keep_going/*'")?;
    let mut out = HashSet::new();
    for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
        out.insert(row?);
    }
    Ok(out)
}

fn read_agent(c: &Connection, tree_id: &str, handle: &str) -> Result<StoredAgent, DbError> {
    decode_stored_agent(raw_read_agent(c, tree_id, handle)?)
}

fn write_agent_serialized(c: &Connection, agent: &SerializedAgent<'_>, now: i64) -> Result<i64, DbError> {
    let changed = c.execute(
        "UPDATE agents SET manifest_json=?1, state_json=?2, wait_state_json=?3, status_note=?4, lineage_json=?5, usage_json=?6, resources_json=?7, last_message=?8, updated_at=?9
         WHERE tree_id=?10 AND handle=?11 AND agent_id=?12 AND pruned=0",
        params![agent.manifest, agent.state, agent.wait_state, agent.status_note, agent.lineage, agent.usage, agent.resources, agent.last_message, now, agent.tree_id, agent.handle, agent.agent_id],
    )?;
    if changed != 1 {
        return Err(DbError::AgentLeft);
    }
    Ok(now)
}

/// `agent` saved, at time `now`, which it returns.
fn write_agent(c: &Connection, agent: &StoredAgent, now: i64) -> Result<i64, DbError> {
    let encoded = SerializedAgent::encode(agent)?;
    write_agent_serialized(c, &encoded, now)
}

/// Agent `handle` of `tree_id` gone for good, with all it was given ([`Db::prune_agent`]):
/// how many rows of it went. (What it added to the Vault stays: that is the project's, and
/// a person removes it.)
fn forget_agent(tx: &rusqlite::Transaction<'_>, tree_id: &str, handle: &str) -> Result<usize, DbError> {
    let now = now_ms();
    let removed = tx.query_row("DELETE FROM agents WHERE tree_id = ?1 AND handle = ?2 RETURNING agent_id", params![tree_id, handle], |r| r.get::<_, String>(0)).optional()?;
    // The source runs as its owner. Never leave a command for a
    // replacement agent if a pin can't be read or updated.
    if let Some(id) = &removed {
        tx.execute("DELETE FROM daemon_meta WHERE key = ?1", [clear_choice_key(id)])?;
        pin_board::agent_left(tx, tree_id, id)?;
        tx.execute(
            "UPDATE pins SET pin_json = json_remove(pin_json, '$.source', '$.source_state')
             WHERE tree_id = ?1 AND json_extract(pin_json, '$.source.set_by') = ?2",
            params![tree_id, handle],
        )?;
    }
    // (Its mail goes with it: kept by the name, a message queued while it was stopped was
    // the next one's of that name, a person's terminal's too, and typed into its shell. What
    // of it is a message, or a reply of its own, stays in Activity, no agent's.)
    replies::leave_messages(tx, tree_id, handle)?;
    // (Its asks for the person with a pin go with it: kept by the name, a new agent of
    // that name was refused its first asks for the old one's.)
    tx.execute("DELETE FROM daemon_meta WHERE key = ?1", params![pin_asks_key(tree_id, handle)])?;
    let manifest: Option<String> = tx.query_row("SELECT manifest_json FROM trees WHERE tree_id = ?1", params![tree_id], |r| r.get(0)).optional()?;
    if let Some(json) = manifest
        && let Ok(mut tree) = serde_json::from_str::<TreeManifest>(&json)
        && tree.owner_role_handle.as_deref() == Some(handle)
    {
        tree.owner_role_handle = None;
        tx.execute("UPDATE trees SET manifest_json = ?2, updated_at = ?3 WHERE tree_id = ?1", params![tree_id, serde_json::to_string(&tree)?, now])?;
    }
    Ok(usize::from(removed.is_some()))
}

/// The jobs of tree `tree_id` that `handle` asked for ([`JobRecord::requested_by`]).
fn jobs_asked_by(c: &Connection, tree_id: &str, handle: &str) -> Result<Vec<JobRecord>, DbError> {
    let mut stmt = c.prepare("SELECT record_json FROM jobs WHERE tree_id = ?1")?;
    let jobs = stmt
        .query_map(params![tree_id], |r| r.get::<_, String>(0))?
        .filter_map(|r| r.ok().and_then(|s| serde_json::from_str::<JobRecord>(&s).ok()))
        .filter(|j| j.requested_by.as_deref() == Some(handle))
        .collect();
    Ok(jobs)
}

/// Agents a build from before pruned by marking them only: gone for good as a prune is now,
/// before any request is taken. (Kept, an agent made with the name took up the old one's
/// id, and what was shared with it: `put_agent` forgets one of a name used again, where a
/// start couldn't.)
fn forget_marked_pruned(c: &Connection) -> Result<(), DbError> {
    // (At every open, mostly none.)
    let look = |c: &Connection| -> Result<Option<Vec<(String, String)>>, DbError> {
        let mut stmt = c.prepare("SELECT tree_id, handle FROM agents WHERE pruned != 0")?;
        let marked: Vec<(String, String)> = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
        Ok((!marked.is_empty()).then_some(marked))
    };
    let Some((tx, marked)) = look_lock_look(c, look)? else { return Ok(()) };
    for (tree, handle) in &marked {
        forget_agent(&tx, tree, handle)?;
    }
    tx.commit()?;
    Ok(())
}

/// `inbox.from_bar` tag for pin button presses so they never appear in Agent Pins bar history.
pub(crate) const PIN_PRESS_FROM_BAR: &str = "pin_press";
/// Leading text of a daemon-generated pin press message (`Request::PinAction`).
pub(crate) const PIN_PRESS_PREFIX: &str = "Your pin “";
/// Current instruction sentence of a daemon-generated pin press message (`Request::PinAction`).
pub(crate) const PIN_PRESS_WAITING: &str = " The person sees it waiting at the button.";
/// Pre-pin-feedback trailing hint prefix of legacy untagged pin press messages.
pub(crate) const PIN_PRESS_LEGACY_HINT: &str = " (Set what it shows with: oa pin data ";

/// What an entry that isn't a plain message is, as its line says it
/// (`deliver::sender_line`): the reminder it gives again and why, whose words Keep It
/// Going's nudge is in; or a reminder set and kept, never handed over of itself.
#[derive(Clone, Debug, Default)]
pub struct EntryOf {
    /// A reminder given again: the reminder (a kept, pinned item's id).
    pub reminder_of: Option<String>,
    /// Given again after a compaction (else now, by Give Now).
    pub after_compaction: bool,
    /// Keep It Going's: whose words, as recorded.
    pub words_by: Option<olo_armada_proto::SetBy>,
    /// Kept and never handed over of itself: a reminder set without Give Now.
    pub kept_only: bool,
    /// The daemon asked for a safe point. A caller's own --message stays an ordinary message.
    pub drain_notice: bool,
    pub account_notice: Option<String>,
    pub screen_reload_notice: Option<String>,
    /// A person's files sent with it.
    pub files: Vec<olo_armada_proto::EntryFile>,
    /// A person's message: the daemon's line of what was selected where they sent it from
    /// (`InboxItem::about`).
    pub about: Option<String>,
    /// Which message bar sent this entry (`"agent"`, `"status"`, `"pins"`, `"pin_press"`, or
    /// none for CLI/agent messages), for [`Db::list_message_history`].
    pub from_bar: Option<String>,
    /// The comment on a pin it carries, by its id and revision: its receipt is kept with it.
    pub comment: Option<(u64, u64)>,
    /// The agent it is for, by its id: kept only while that agent is there
    /// ([`DbError::AgentLeft`]).
    pub for_agent: Option<String>,
    /// The id of the agent that wrote it, and the person who did as Activity knows them: from
    /// who asked, never read again from a name.
    pub writer: Option<String>,
    pub person: Option<String>,
    /// The message it answers, and the one its conversation began with.
    pub reply_to: Option<String>,
    pub thread: Option<String>,
    /// Its sender expects an answer (`InboxItem::asks_reply`).
    pub asks_reply: bool,
}

impl EntryOf {
    /// The person whose message an entry of `kind` from `envelope` is; none where it is an
    /// agent's, a press or a comment on a pin (which have answers of their own), a reminder
    /// or the daemon's own notice.
    fn person<'a>(&'a self, kind: InboxKind, envelope: &'a MessageEnvelope, pinned: bool) -> Option<&'a str> {
        let MessageEnvelope::Human { user, .. } = envelope else { return None };
        let message = kind == InboxKind::Message && !pinned && !self.drain_notice && self.account_notice.is_none() && self.screen_reload_notice.is_none();
        (message && !matches!(self.from_bar.as_deref(), Some(PIN_PRESS_FROM_BAR | "pin_comment"))).then(|| self.person.as_deref().unwrap_or(&user.handle))
    }
}

/// An event about to be written with what it says ([`Db::add_entry_told`]).
#[derive(Clone, Debug)]
pub struct NewEvent {
    pub tree_id: String,
    pub agent_id: Option<String>,
    pub handle: Option<String>,
    pub kind: EventKind,
    pub summary: String,
    pub payload: serde_json::Value,
    pub last_message: Option<String>,
}

impl NewEvent {
    /// One of agent `ag`, in its project.
    pub fn of(ag: &StoredAgent, kind: EventKind, summary: String, payload: serde_json::Value, last_message: Option<String>) -> NewEvent {
        let m = &ag.manifest;
        NewEvent { tree_id: m.tree_id.clone(), agent_id: Some(ag.agent_id.clone()), handle: Some(m.handle.clone()), kind, summary, payload, last_message }
    }
}

/// The board's columns as [`board_row`] reads them.
const BOARD_COLUMNS: &str = "id, tree_id, section, text, owner, updated_by, updated_at, updated_by_person, updated_by_known";

fn board_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<BoardEntry> {
    let sec_s: String = r.get(2)?;
    let known: Option<String> = r.get(8)?;
    Ok(BoardEntry {
        id: r.get(0)?,
        tree_id: r.get(1)?,
        section: BoardSection::parse(&sec_s).unwrap_or(BoardSection::Doing),
        text: r.get(3)?,
        owner: r.get(4)?,
        updated_by: r.get(5)?,
        updated_at: r.get(6)?,
        updated_by_person: r.get::<_, Option<i64>>(7)?.map(|p| p != 0),
        updated_by_known: known.and_then(|k| serde_json::from_value(serde_json::Value::String(k)).ok()),
    })
}

/// The inbox's columns as [`inbox_row`] reads them.
const INBOX_COLUMNS: &str = "id, tree_id, agent_handle, pinned, body, envelope_json, created_at, delivered_at, consumed_at, last_given_at, edited_at, kind, via, reminder_of, after_compaction, words_by, files, about, kept_because, reply_to, thread, asks_reply";

fn read_inbox(c: &Connection, tree: &str, handle: &str, pinned_only: bool) -> Result<Vec<InboxItem>, DbError> {
    let sql = if pinned_only {
        format!("SELECT {INBOX_COLUMNS} FROM inbox WHERE tree_id = ?1 AND agent_handle = ?2 AND pinned = 1 ORDER BY created_at ASC, rowid ASC")
    } else {
        format!("SELECT {INBOX_COLUMNS} FROM inbox WHERE tree_id = ?1 AND agent_handle = ?2 ORDER BY pinned DESC, created_at DESC, rowid DESC LIMIT 200")
    };
    let mut stmt = c.prepare(&sql)?;
    Ok(stmt.query_map(params![tree, handle], |r| inbox_row(r, unknown_sender))?.collect::<Result<Vec<_>, _>>()?)
}

fn queued_inbox(c: &Connection, tree: &str, handle: &str) -> Result<Vec<InboxItem>, DbError> {
    let sql = format!(
        "SELECT {INBOX_COLUMNS} FROM inbox WHERE tree_id = ?1 AND agent_handle = ?2
           AND (delivered_at IS NULL OR (kind = 'harness_handover' AND handing = 1))
           ORDER BY created_at ASC, rowid ASC"
    );
    let mut stmt = c.prepare_cached(&sql)?;
    let mut items = stmt.query_map(params![tree, handle], |r| inbox_row(r, unknown_sender))?.collect::<Result<Vec<_>, _>>()?;
    if let Some(at) = items.iter().position(|item| item.kind == InboxKind::HarnessHandover) {
        items[..=at].rotate_right(1);
    }
    Ok(items)
}

fn inbox_kind_str(kind: InboxKind) -> &'static str {
    match kind {
        InboxKind::Message | InboxKind::Unknown => "message",
        InboxKind::HarnessHandover => "harness_handover",
        InboxKind::Reminder => "reminder",
        InboxKind::KeepGoing => "keep_going",
        InboxKind::JobEnded => "job_ended",
        InboxKind::PinSourceFailed => "pin_source_failed",
        InboxKind::BoardDismissed => "board_dismissed",
        InboxKind::JobAsking => "job_asking",
        InboxKind::PressUnanswered => "press_unanswered",
        InboxKind::AgentScreenStalled => "agent_screen_stalled",
        InboxKind::AgentQuestion => "agent_question",
        InboxKind::Elevation => "elevation",
        InboxKind::ReplyUnanswered => "reply_unanswered",
    }
}

/// Older builds saved only the name. Before the first new job can
/// reuse it, identify the existing file for the last job to write it.
/// Finish reading SQLite before looking up files or starting a write.
fn identify_older_logs(c: &Connection) -> Result<(), DbError> {
    let older = {
        let mut stmt = c.prepare("SELECT record_json FROM jobs WHERE log_file IS NULL OR log_file = 'deferred'")?;
        stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if older.is_empty() {
        return Ok(());
    }
    use olo_armada_proto::JobStatus;
    let mut keys = Vec::<(String, String)>::new();
    let mut latest = HashMap::<String, (usize, Option<i64>)>::new();
    for json in older {
        let Ok(job) = serde_json::from_str::<JobRecord>(&json) else { continue };
        let pending = job.status == JobStatus::Queued || job.status == JobStatus::Running && job.pid.is_none() && job.end_unknown.is_none() && job.retries == 0;
        let cancelled = job.status == JobStatus::Cancelled && job.started_at.is_none();
        let mut key = if pending { String::new() } else { "unavailable".to_owned() };
        if !pending
            && !cancelled
            && let Some(path) = crate::jobs::log_file_of(&job)
        {
            let Ok(meta) = path.symlink_metadata() else {
                // Keep the name for another start if the volume is away.
                keys.push((job.job_id, "deferred".to_owned()));
                continue;
            };
            if !meta.is_file() {
                keys.push((job.job_id, key));
                continue;
            }
            let candidate = crate::jobs::log_key(&meta);
            let index = keys.len();
            let (winner, start) = latest.entry(candidate.clone()).or_insert((index, job.started_at));
            if *winner == index || job.started_at.zip(*start).is_some_and(|(a, b)| a > b) {
                if *winner != index {
                    keys[*winner].1 = "unavailable".to_owned();
                    *winner = index;
                    *start = job.started_at;
                }
                key = candidate;
            } else if job.started_at.zip(*start).is_none_or(|(a, b)| a == b) {
                // Without a clear last writer, neither record owns the name.
                keys[*winner].1 = "unavailable".to_owned();
                if job.started_at.is_none() {
                    *start = None;
                }
            }
        }
        keys.push((job.job_id, key));
    }
    let tx = write_tx(c)?;
    for (id, mut key) in keys {
        if key.contains(':') && tx.prepare_cached("SELECT 1 FROM jobs WHERE log_file = ?1")?.exists(params![key])? {
            key = "unavailable".to_owned();
        }
        tx.execute(
            "UPDATE jobs SET log_file = ?2, record_json = CASE WHEN ?2 = 'unavailable' THEN json_remove(record_json, '$.output_path', '$.output_path_bytes') ELSE record_json END
                    WHERE job_id = ?1 AND (log_file IS NULL OR log_file = 'deferred')",
            params![id, key],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn init_schema(c: &Connection) -> Result<(), rusqlite::Error> {
    init_tables(c)?;
    if !c.prepare("SELECT 1 FROM pragma_table_info('jobs') WHERE name = 'log_file'")?.exists([])? {
        c.execute_batch("ALTER TABLE jobs ADD COLUMN log_file TEXT")?;
    }
    c.execute_batch("CREATE INDEX IF NOT EXISTS jobs_by_log_file ON jobs(log_file)")?;
    // (Agent Pins' board and comments, kept beside the pins: a store from before has none.)
    pin_board::init(c)?;
    // An empty project key has always meant every project. Keep the original
    // IDs, revisions and copy records until the skill files are safe.
    if c.prepare("SELECT 1 FROM integrations LIMIT 1")?.exists([])? {
        let tx = write_tx(c)?;
        tx.execute_batch(
            "INSERT INTO integration_entries
            SELECT json_extract(details,'$.id'), CASE project WHEN '' THEN details
            ELSE json_set(details,'$.projects',json_array(project)) END FROM integrations;
            INSERT INTO integration_members SELECT json_extract(details,'$.id'), project, kind, name FROM integrations;
            DELETE FROM integrations;",
        )?;
        tx.commit()?;
    }
    // (Added by ARMADA-HOST-1 D to an inbox an earlier build made: what an entry is, and
    // the road it was given by.)
    let has = |column: &str| -> rusqlite::Result<bool> {
        let mut stmt = c.prepare("SELECT 1 FROM pragma_table_info('inbox') WHERE name = ?1")?;
        stmt.exists(params![column])
    };
    if !has("kind")? {
        c.execute_batch("ALTER TABLE inbox ADD COLUMN kind TEXT NOT NULL DEFAULT 'message'")?;
    }
    if !has("via")? {
        c.execute_batch("ALTER TABLE inbox ADD COLUMN via TEXT")?;
    }
    // (Taken by a road and not yet known given: put back by the next daemon where this one
    // ended first. See `Db::put_back_unconfirmed`.)
    if !has("handing")? {
        c.execute_batch("ALTER TABLE inbox ADD COLUMN handing INTEGER NOT NULL DEFAULT 0")?;
    }
    // (What an entry that isn't a plain message is: the reminder it gives again and why,
    // whose words a nudge is in. See `EntryOf`.)
    if !has("reminder_of")? {
        c.execute_batch("ALTER TABLE inbox ADD COLUMN reminder_of TEXT")?;
    }
    if !has("after_compaction")? {
        c.execute_batch("ALTER TABLE inbox ADD COLUMN after_compaction INTEGER NOT NULL DEFAULT 0")?;
    }
    if !has("words_by")? {
        c.execute_batch("ALTER TABLE inbox ADD COLUMN words_by TEXT")?;
    }
    // (A person's files sent with a message, as JSON: ARMADA-HOST-2 B.)
    if !has("files")? {
        c.execute_batch("ALTER TABLE inbox ADD COLUMN files TEXT")?;
    }
    // (What was selected where a person sent a message from, as the daemon said it then:
    // ARMADA-HOST-3 B2. A daemon from before reads none and writes none.)
    if !has("about")? {
        c.execute_batch("ALTER TABLE inbox ADD COLUMN about TEXT")?;
    }
    // (Which message bar sent an entry: `"agent"`, `"status"`, `"pins"`, `"pin_press"`, or
    // NULL for CLI/older rows; request 115.)
    if !has("from_bar")? {
        c.execute_batch("ALTER TABLE inbox ADD COLUMN from_bar TEXT")?;
    }
    if !has("drain_notice")? {
        c.execute_batch("ALTER TABLE inbox ADD COLUMN drain_notice INTEGER NOT NULL DEFAULT 0")?;
    }
    c.execute_batch("CREATE INDEX IF NOT EXISTS idx_drain_notice ON inbox(tree_id, agent_handle) WHERE drain_notice = 1 AND (delivered_at IS NULL OR handing = 1)")?;
    if !has("kept_because")? {
        c.execute_batch("ALTER TABLE inbox ADD COLUMN kept_because TEXT")?;
    }
    replies::init(c)?;
    c.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_inbox_agent_created ON inbox(tree_id, agent_handle, created_at DESC) WHERE kind = 'message';
         CREATE INDEX IF NOT EXISTS idx_inbox_tree_created ON inbox(tree_id, created_at DESC) WHERE kind = 'message';
         CREATE INDEX IF NOT EXISTS idx_inbox_queued ON inbox(tree_id, agent_handle, created_at) WHERE delivered_at IS NULL OR (kind = 'harness_handover' AND handing = 1);
         CREATE INDEX IF NOT EXISTS idx_board_tree_updated ON board(tree_id, updated_at DESC);
         CREATE INDEX IF NOT EXISTS idx_notifications_undelivered ON notifications(user_handle, id) WHERE delivered = 0;
         CREATE INDEX IF NOT EXISTS idx_events_tree_ts ON events(tree_id, ts);
         CREATE INDEX IF NOT EXISTS idx_audit_log_ts ON audit_log(ts);",
    )?;
    // (What each event is to a tree's Activity, written with it: ARMADA-HOST-2 B. An older
    // database's events are read for it once, after the daemon has started answering, a step
    // at a time (`Db::fill_activity_step`): here only the columns are made and where that
    // reading is to begin and end is kept, in the one transaction.)
    let events_has = c.prepare("SELECT 1 FROM pragma_table_info('events') WHERE name = 'act'")?.exists([])?;
    if !events_has {
        let tx = write_tx(c)?;
        tx.execute_batch("ALTER TABLE events ADD COLUMN act TEXT; ALTER TABLE events ADD COLUMN act_key TEXT; ALTER TABLE events ADD COLUMN act_n INTEGER; ALTER TABLE events ADD COLUMN act_from INTEGER; ALTER TABLE events ADD COLUMN act_by TEXT; ALTER TABLE events ADD COLUMN act_by_from INTEGER;")?;
        // The first release with Activity also held each job at its start gate
        // until its PID was saved. An older running job may already have run.
        // Keep that distinction through a restart before the runner takes over.
        tx.execute(
            "UPDATE jobs SET record_json = json_set(record_json, '$.end_unknown', ?1)
             WHERE CASE WHEN json_valid(record_json) THEN json_extract(record_json, '$.status') = 'running'
               AND json_extract(record_json, '$.pid') IS NULL
               AND json_extract(record_json, '$.end_unknown') IS NULL END",
            ["without a recorded result. Check what ran before trying again"],
        )?;
        // (Each its own: as one query, `MIN(seq), MAX(seq)`, SQLite read a whole index of the
        // events, 2 s on 1.35M; alone, each is a lookup.)
        let (first, end): (Option<i64>, Option<i64>) = tx.query_row("SELECT (SELECT MIN(seq) FROM events), (SELECT MAX(seq) FROM events)", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if let (Some(first), Some(end)) = (first, end) {
            for (key, value) in [(FILL_FIRST, first), (FILL_NEXT, first), (FILL_END, end)] {
                tx.execute("INSERT INTO daemon_meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value", params![key, value.to_string()])?;
            }
        }
        tx.commit()?;
    } else if !c.prepare("SELECT 1 FROM pragma_table_info('events') WHERE name = 'act_by'")?.exists([])? {
        // (A database a build of this before `act_by` made: its runs said by no one alone.)
        c.execute_batch("ALTER TABLE events ADD COLUMN act_by TEXT; ALTER TABLE events ADD COLUMN act_by_from INTEGER;")?;
    }
    // (Which agent wrote the message an event says, by its id: `replies::message_said`.)
    if !c.prepare("SELECT 1 FROM pragma_table_info('events') WHERE name = 'act_by_id'")?.exists([])? {
        c.execute_batch("ALTER TABLE events ADD COLUMN act_by_id TEXT")?;
    }
    // An unlisted event can have a null classification even when the
    // writer checked it. Only a writer that omits the new column needs a
    // later pass. On installation, check the existing history once in the
    // background. The first sequence is an index lookup.
    if !c.prepare("SELECT 1 FROM pragma_table_info('events') WHERE name = 'act_checked'")?.exists([])? {
        let tx = write_tx(c)?;
        tx.execute_batch(&format!(
            "ALTER TABLE events ADD COLUMN act_checked INTEGER;
             CREATE TRIGGER activity_late AFTER INSERT ON events WHEN NEW.act_checked IS NULL
             BEGIN
                 INSERT OR IGNORE INTO daemon_meta(key, value) VALUES('{FILL_LATE}', NEW.seq);
             END;
             INSERT OR IGNORE INTO daemon_meta(key, value) SELECT '{FILL_LATE}', seq FROM events ORDER BY seq LIMIT 1;"
        ))?;
        tx.commit()?;
    }
    // (Who changed a Status Board entry, a person or not, and how the host knew them:
    // ARMADA-HOST-7 part 2. An entry not changed since is said by no one's word.)
    if !c.prepare("SELECT 1 FROM pragma_table_info('board') WHERE name = 'updated_by_person'")?.exists([])? {
        c.execute_batch("ALTER TABLE board ADD COLUMN updated_by_person INTEGER; ALTER TABLE board ADD COLUMN updated_by_known TEXT;")?;
    }
    // (Made here, before the daemon listens, though each reads every event, the columns
    // all empty or not: about 1.4 s on this host's 1.35M, 1.9 s cold, refused meanwhile as
    // at every start. Made by the reading after it listened, a request that took the lock
    // between them waited for both, 2.9 s, past a hook's 1.5 s.)
    // (Under a name of its own for each list it covers, ARMADA-HOST-7 part 2's with what
    // people did: SQLite takes a partial index only for a query whose list is the index's
    // own, so the list of before, `idx_events_act`, is dropped once, the new one made in its
    // place. An older build on this database again makes its own again, and this one drops
    // it again as it starts.)
    c.execute_batch(&format!(
        "DROP INDEX IF EXISTS idx_events_act;
         CREATE INDEX IF NOT EXISTS idx_events_listed ON events(tree_id, seq, act, act_key, handle, ts) WHERE act IN {LISTED};
         CREATE INDEX IF NOT EXISTS idx_events_act_key ON events(tree_id, act_key, seq) WHERE act_key IS NOT NULL;"
    ))?;
    // (A tree's jobs as `list_jobs` asks for them, at each job's change: those not ended,
    // their list the query's own, and the newest by when each changed. With neither, a
    // listing read every job's record: 210 ms a listing with 100,000 ended and 3 running,
    // 1.2 ms with them (median of 21, dev build, 2026-12-09).)
    c.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_jobs_tree_updated ON jobs(tree_id, updated_at);
         CREATE INDEX IF NOT EXISTS idx_jobs_not_ended ON jobs(tree_id) WHERE json_valid(record_json) AND json_extract(record_json, '$.status') IN ('queued', 'running');",
    )?;
    // (The archived and the rest, each the newest first by an index of its own, its words
    // `list_jobs`'s: archived first, the rest's newest 200 were read past every one.)
    c.execute_batch(&format!(
        "CREATE INDEX IF NOT EXISTS idx_jobs_archived ON jobs(tree_id, updated_at) WHERE {JOB_ARCHIVED};
         CREATE INDEX IF NOT EXISTS idx_jobs_not_archived ON jobs(tree_id, updated_at) WHERE {JOB_NOT_ARCHIVED};"
    ))?;
    // (An Activity item a person keeps unread till they read it, #191: a column of its own,
    // which a build from before neither reads nor writes. A seen mark it puts on one says
    // the person has read it: `ACT_COLS`.)
    if !c.prepare("SELECT 1 FROM pragma_table_info('activity_marks') WHERE name = 'unread'")?.exists([])? {
        c.execute_batch("ALTER TABLE activity_marks ADD COLUMN unread INTEGER NOT NULL DEFAULT 0")?;
    }
    // (What a person keeps unread, or archived, past a list's reach: a few of their marks,
    // found without reading the rest.)
    c.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_activity_marks_kept ON activity_marks(tree_id, person, seq) WHERE unread > 0;
         CREATE INDEX IF NOT EXISTS idx_activity_marks_archived ON activity_marks(tree_id, person, seq) WHERE archived = 1;",
    )?;
    // (What waits keep, after Activity's step (ARMADA-HOST-5 after 2 B). Its index of each
    // agent's events is made once, at the first start after an update: 1.2 s on 1.35M
    // events, measured on a database of this host's size; 0.05 ms at a start after.)
    init_waits(c)?;
    Ok(())
}

/// What `a`'s record keeps switched on that does nothing for it, and why
/// ([`AgentView::kept_off`]): a command's or Pi's Auto Approve or allow rules from before,
/// which the watch never acts on (`ArmadaEngine::refuse_box_answers`).
fn kept_off(a: &StoredAgent) -> Option<String> {
    let policy = &a.manifest.policy;
    let cli = a.manifest.cli;
    if cli.auto_approve_answers() || (!policy.auto_approve && policy.auto_allow.is_empty()) {
        return None;
    }
    let what = match (policy.auto_approve, policy.auto_allow.is_empty()) {
        (true, true) => "Auto Approve",
        (true, false) => "Auto Approve and its allow rules",
        (false, _) => "its allow rules",
    };
    let why = if cli == olo_armada_proto::CliKind::Command {
        format!("{} shows no box of a harness’s to answer", if a.lineage.opened_by_person { "a terminal" } else { "a command" })
    } else {
        format!("no hook of {}’s own reports a box for {} to answer", cli.display_name(), if policy.auto_allow.is_empty() { "it" } else { "them" })
    };
    Some(format!("{what}, kept on from before: off, as {why}"))
}

/// The events an older database's reading for Activity reads, from `?1` to `?2`: those
/// [`activity_of`] may make something of (a state's change only where it says a quota, a
/// job's end only where it says it failed), oldest first.
fn fill_candidates() -> String {
    let k = |kind: EventKind| serde_json::to_string(&kind).unwrap_or_default();
    let plain: Vec<String> = [
        EventKind::FileSent,
        EventKind::PinAdded,
        EventKind::PinRemoved,
        EventKind::PinChanged,
        EventKind::DecisionAsked,
        EventKind::ApprovalNeeded,
        EventKind::QuestionNeeded,
        EventKind::AgentExited,
        EventKind::AgentIdle,
    ]
    .into_iter()
    .map(|kind| format!("'{}'", k(kind)))
    .collect();
    // (And what a person did, where its event says so.)
    let people: Vec<String> = [EventKind::PersonActed, EventKind::PeerMessage, EventKind::AgentStarted, EventKind::DrainRequested, EventKind::ApprovalResolved, EventKind::BoardUpdated]
        .into_iter()
        .map(|kind| format!("'{}'", k(kind)))
        .collect();
    format!(
        "SELECT seq, tree_id, handle, kind, payload_json, ts, act IS NOT NULL FROM events
         WHERE seq BETWEEN ?1 AND ?2 AND (act IN ('pin', 'pin_changed') OR (act IS NULL AND (kind IN ({}) OR (kind = '{}' AND payload_json LIKE '%quota_exhausted%') OR (kind = '{}' AND payload_json LIKE '%failed%') OR (kind IN ({}) AND payload_json LIKE '%\"by_person\"%')))) ORDER BY seq",
        plain.join(", "),
        k(EventKind::StateChanged),
        k(EventKind::JobFinished),
        people.join(", ")
    )
}

/// Pin `name`'s run of `tree` as its newest event before `seq` leaves it.
fn run_before(c: &Connection, tree: &str, name: &str, seq: i64) -> rusqlite::Result<Option<RunStands>> {
    c.prepare_cached(&format!("SELECT {RUN_STANDS} FROM events WHERE tree_id = ?1 AND act_key = ?2 AND act IN ('pin', 'pin_changed') AND seq < ?3 ORDER BY seq DESC LIMIT 1"))?
        .query_row(params![tree, name, seq], run_stands)
        .optional()
}

/// Events `lo` to `hi` of an older database made what they are to Activity, by
/// [`activity_of`] as a new one's are; a pin's changes counted into their runs, and what a
/// person did themselves marked seen; a message knows its event, as a new one does. A
/// terminal's recorded exit was classified before the older records were removed.
fn fill_batch(c: &Connection, state: &mut FillState, lo: i64, hi: i64) -> rusqlite::Result<()> {
    type Raw = (i64, String, Option<String>, String, String, i64, bool);
    let rows: Vec<Raw> =
        c.prepare_cached(&fill_candidates())?.query_map(params![lo, hi], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?.collect::<Result<_, _>>()?;
    // A recovered pin change can extend a later run. Keep existing marks,
    // including an explicit decision to leave one's own update unread.
    let mut write = c.prepare_cached(
        "UPDATE events SET act = ?2, act_key = ?3, act_n = ?4, act_from = ?5, act_by = ?6, act_by_from = ?7
        WHERE seq = ?1 AND (act IS NULL OR act_n IS NOT ?4 OR act_from IS NOT ?5 OR act_by IS NOT ?6 OR act_by_from IS NOT ?7)",
    )?;
    let mut seen = c.prepare_cached("INSERT OR IGNORE INTO activity_marks(seq, person, tree_id, seen_at, archived) VALUES(?1, ?2, ?3, ?4, 0)")?;
    for (seq, tree, handle, kind, payload, ts, classified) in rows {
        let Ok(kind) = serde_json::from_str::<EventKind>(&kind) else { continue };
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap_or(serde_json::Value::Null);
        let Some((act, key)) = activity_of(kind, handle.as_deref(), &payload) else { continue };
        let after = if act == act::PIN_CHANGED || act == act::PIN {
            let run = (tree.clone(), key.clone());
            let before = match state.runs.get(&run) {
                Some(stands) => Some(stands.clone()),
                None => run_before(c, &tree, &key, seq)?,
            };
            if act == act::PIN_CHANGED {
                let after = run_after(before.as_ref(), handle.as_deref(), &payload);
                state.runs.insert(run, RunStands { change: true, n: after.n, from: after.from.unwrap_or(seq), by: after.by.clone(), by_from: after.by_from.unwrap_or(seq) });
                Some(after)
            } else {
                state.runs.insert(run, RunStands { change: false, n: 0, from: seq, by: None, by_from: seq });
                None
            }
        } else {
            None
        };
        let (n, from, by, by_from) = after.map_or((None, None, None, None), |a| (Some(a.n), a.from, a.by, a.by_from));
        write.execute(params![seq, act, key, n, from, by, by_from])?;
        if classified {
            continue;
        }
        // (A person's: those between agents are read after, `Db::fill_messages_step`.)
        replies::message_said(c, seq, &tree, None, kind, &payload)?;
        if let Some(person) = payload.get("by_person").and_then(|v| v.as_str()).filter(|p| !p.is_empty())
            && payload.get("by_others_too").and_then(|v| v.as_bool()) != Some(true)
        {
            seen.execute(params![seq, person, tree, ts])?;
        }
    }
    Ok(())
}

/// Pin changes written after an older database's events while they were being read (`end`
/// the last of those): each counted into its run again, now that what came before it is read.
fn fill_runs_after(c: &Connection, end: i64) -> rusqlite::Result<()> {
    let later: Vec<(i64, String, String, Option<String>, String)> = c
        .prepare("SELECT seq, tree_id, act_key, handle, payload_json FROM events WHERE seq > ?1 AND act = 'pin_changed' ORDER BY seq")?
        .query_map(params![end], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
        .collect::<Result<_, _>>()?;
    for (seq, tree, name, handle, payload) in later {
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap_or(serde_json::Value::Null);
        let after = run_after(run_before(c, &tree, &name, seq)?.as_ref(), handle.as_deref(), &payload);
        c.execute("UPDATE events SET act_n = ?2, act_from = ?3, act_by = ?4, act_by_from = ?5 WHERE seq = ?1", params![seq, after.n, after.from, after.by, after.by_from])?;
    }
    Ok(())
}

/// Who changed a Status Board entry: an agent's handle (or "system"), or a person's name,
/// with how the host knew them.
pub struct BoardBy<'a> {
    pub name: &'a str,
    pub person: Option<olo_armada_proto::KnownBy>,
}

impl BoardBy<'_> {
    fn known_said(&self) -> Option<String> {
        self.person.and_then(|k| serde_json::to_value(k).ok()).and_then(|v| v.as_str().map(str::to_owned))
    }
}

/// What a list reaches back through, newest first, as SQL (a pin's changes and a turn's end
/// apart: a pin's run is read by pin, a turn's end by agent; a person's doings, ARMADA-HOST-7).
pub const LISTED: &str = "('file', 'pin', 'wants', 'agent', 'job', 'people')";

/// File and pin events name their agent directly. Older sent files
/// can also identify the sender by the delivery. Jobs keep the
/// requester's ID in their Activity column, including job events
/// that only Watch shows (no Activity category).
const ACTIVITY_WRITER: &str = "CASE
    WHEN e.act = 'job' OR e.act IS NULL THEN COALESCE(e.agent_id, e.act_by)
    WHEN e.act = 'file' THEN COALESCE(e.agent_id, (
        SELECT CASE WHEN json_valid(d.delivery_json) THEN json_extract(d.delivery_json, '$.from_agent_id') END
        FROM deliveries d WHERE d.tree_id = e.tree_id AND d.item_id = e.act_key))
    WHEN e.act IN ('pin','pin_changed') OR (e.act = 'wants' AND e.act_key GLOB 'pin-ask:*') THEN e.agent_id END";

/// Of an approval, a question or a decision asked again, its newest asking alone, as a list
/// has it: as SQL, of an event `e`.
const NEWEST_ASKING: &str = "(e.act <> 'wants' OR e.seq = (SELECT MAX(n.seq) FROM events n WHERE n.tree_id = e.tree_id AND n.act_key = e.act_key AND n.act = 'wants'))";

/// An event as a tree's Activity first reads it, before its words: where and whose it is,
/// what it is to Activity and about, and the asking person's marks on it.
#[derive(Clone, Debug)]
pub struct ActRow {
    pub seq: u64,
    pub ts: i64,
    pub handle: Option<String>,
    pub act: String,
    pub key: String,
    pub seen: bool,
    pub archived: bool,
    /// The person keeps it unread ([`Db::mark_activity`]'s `unread`).
    pub kept_unread: bool,
    /// They have looked at it since ([`LOOKED`]).
    pub looked: bool,
    /// Of a message between agents ([`act::MESSAGE`]): who wrote it.
    pub sender: Option<String>,
}

/// What [`act_row`] reads, of an event `e` and the person's marks on it `m`. Kept unread
/// where it is marked so and no seen mark was put on it since (an older build's, which
/// knows no such mark, says the person has read it).
const ACT_COLS: &str = "e.seq, e.ts, e.handle, e.act, e.act_key, m.seen_at IS NOT NULL, COALESCE(m.archived, 0), CASE WHEN m.seen_at IS NULL THEN COALESCE(m.unread, 0) ELSE 0 END";

fn act_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ActRow> {
    let unread = r.get::<_, i64>(7)?;
    Ok(ActRow {
        seq: r.get::<_, i64>(0)? as u64,
        ts: r.get(1)?,
        handle: r.get(2)?,
        act: r.get(3)?,
        key: r.get(4)?,
        seen: r.get::<_, i64>(5)? != 0,
        archived: r.get::<_, i64>(6)? != 0,
        kept_unread: unread != 0,
        looked: unread == LOOKED,
        sender: None,
    })
}

/// Who wrote a message between agents, by its event's `payload`: its handle, or
/// `TREE/HANDLE` where it is another project's than `tree_id`.
pub(crate) fn message_sender(tree_id: &str, payload: &serde_json::Value) -> Option<String> {
    match serde_json::from_value(payload.get("envelope")?.clone()).ok()? {
        MessageEnvelope::Peer { sender_agent, sender_tree, .. } if sender_tree == tree_id => Some(sender_agent),
        MessageEnvelope::Peer { sender_agent, sender_tree, .. } => Some(format!("{sender_tree}/{sender_agent}")),
        MessageEnvelope::Relayed { via_agent, .. } => Some(via_agent),
        MessageEnvelope::Human { .. } => None,
    }
}

/// Which of the events of an Activity a search goes through ([`Db::activity_find_step`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FindIn {
    /// Those a list reaches ([`LISTED`]).
    Listed,
    /// The messages between agents.
    AgentsMessages,
}

impl FindIn {
    /// As a condition on events `e`.
    fn sql(self) -> String {
        match self {
            FindIn::Listed => format!("e.act IN {LISTED}"),
            FindIn::AgentsMessages => format!("e.act_key = '{}'", act::AGENTS_MESSAGES),
        }
    }
}

/// Keep messages and replies separate from other actions by people.
/// Pin requests have different readers from other requests for attention.
fn counted_as() -> String {
    format!(
        "CASE WHEN e.act = 'people' AND e.act_key = '{}' THEN '{COUNT_WROTE}' WHEN e.act = 'people' AND substr(e.act_key, 1, {}) = '{}' THEN '{COUNT_REPLIED}'
         WHEN e.act = 'wants' AND e.act_key GLOB 'pin-ask:*' THEN '{COUNT_PIN_ASK}' ELSE e.act END",
        act::PERSONS_MESSAGE,
        act::REPLY_TO.len(),
        act::REPLY_TO
    )
}

/// A person's message to an agent, and an agent's reply to a person, in [`ActCounts`].
pub const COUNT_WROTE: &str = "wrote";
pub const COUNT_REPLIED: &str = "replied";
pub const COUNT_PIN_ASK: &str = "pin_ask";

/// A pin's changes in a row ([`Db::pin_run`]).
#[derive(Clone, Debug)]
pub struct PinRun {
    /// The newest, with the person's marks.
    pub head: ActRow,
    /// The person who made the newest, where one did.
    pub by_person: Option<String>,
    /// Changes in the run, and where it began.
    pub total: u64,
    pub from: u64,
    /// Who made the newest of them alone, and from which on (each of those theirs alone).
    pub by: Option<String>,
    pub by_from: u64,
    /// The number of the newest ([`Db::pin_numbers`]). None where an older build wrote it.
    pub to: Option<u64>,
    /// Of them, those after the newest the person has seen, and the first of those.
    pub unseen: u64,
    pub unseen_from: Option<u64>,
}

/// An agent as a list of what happened needs it ([`Db::agents_now`]).
#[derive(Clone, Debug)]
pub struct AgentNow {
    pub agent_id: String,
    pub handle: String,
    pub parent: Option<String>,
    pub role: Option<String>,
    pub state: AgentState,
    pub wait_state: WaitState,
    pub last_message: Option<String>,
    /// When its conversation was marked unsure, while it is (ARMADA-HOST-20).
    pub unsure_at_ms: Option<i64>,
    pub unsure_reported: Option<String>,
}

fn init_tables(c: &Connection) -> Result<(), rusqlite::Error> {
    c.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS daemon_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS trees (
            tree_id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            root_cwd TEXT NOT NULL,
            manifest_json TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS integrations (
            project TEXT NOT NULL,
            kind TEXT NOT NULL,
            name TEXT NOT NULL,
            details TEXT NOT NULL,
            PRIMARY KEY(project,kind,name)
        );
        CREATE TABLE IF NOT EXISTS integration_entries (
            id TEXT PRIMARY KEY,
            details TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS integration_members (
            id TEXT NOT NULL REFERENCES integration_entries(id) ON DELETE CASCADE,
            project TEXT NOT NULL,
            kind TEXT NOT NULL,
            name TEXT NOT NULL,
            PRIMARY KEY(project, kind, name)
        );
        CREATE INDEX IF NOT EXISTS integration_by_id ON integration_members(id);
        CREATE TABLE IF NOT EXISTS port_forwards (
            id TEXT PRIMARY KEY,
            tree_id TEXT NOT NULL REFERENCES trees(tree_id) ON DELETE CASCADE,
            person TEXT NOT NULL,
            creator TEXT NOT NULL,
            port INTEGER NOT NULL,
            revision INTEGER NOT NULL,
            UNIQUE(tree_id, person, port)
        );
        CREATE TABLE IF NOT EXISTS agents (
            tree_id TEXT NOT NULL,
            handle TEXT NOT NULL,
            agent_id TEXT NOT NULL UNIQUE,
            manifest_json TEXT NOT NULL,
            state_json TEXT NOT NULL,
            wait_state_json TEXT NOT NULL,
            status_note TEXT,
            lineage_json TEXT NOT NULL,
            usage_json TEXT NOT NULL,
            resources_json TEXT NOT NULL,
            last_message TEXT,
            updated_at INTEGER NOT NULL,
            pruned INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (tree_id, handle)
        );
        CREATE TABLE IF NOT EXISTS events (
            seq INTEGER PRIMARY KEY AUTOINCREMENT,
            ts INTEGER NOT NULL,
            tree_id TEXT NOT NULL,
            agent_id TEXT,
            handle TEXT,
            kind TEXT NOT NULL,
            summary TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            last_message TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_events_tree_seq ON events(tree_id, seq);
        -- (A person's marks on a tree's Activity, by its events: gone with their event,
        -- whatever removes it.)
        CREATE TABLE IF NOT EXISTS activity_marks (
            seq INTEGER NOT NULL,
            person TEXT NOT NULL,
            tree_id TEXT NOT NULL,
            seen_at INTEGER,
            archived INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (seq, person)
        );
        CREATE INDEX IF NOT EXISTS idx_activity_marks_tree ON activity_marks(tree_id, person);
        CREATE TRIGGER IF NOT EXISTS activity_marks_go AFTER DELETE ON events
            BEGIN DELETE FROM activity_marks WHERE seq = OLD.seq; END;
        CREATE TABLE IF NOT EXISTS cursors (
            tree_id TEXT NOT NULL,
            role TEXT NOT NULL,
            last_seq INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (tree_id, role)
        );
        CREATE TABLE IF NOT EXISTS inbox (
            id TEXT PRIMARY KEY,
            tree_id TEXT NOT NULL,
            agent_handle TEXT NOT NULL,
            pinned INTEGER NOT NULL DEFAULT 0,
            body TEXT NOT NULL,
            envelope_json TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            delivered_at INTEGER,
            consumed_at INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_inbox_agent ON inbox(tree_id, agent_handle, pinned);
        CREATE TABLE IF NOT EXISTS pins (
            tree_id TEXT NOT NULL,
            name TEXT NOT NULL,
            pin_json TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (tree_id, name)
        );
        CREATE TABLE IF NOT EXISTS deliveries (
            item_id TEXT PRIMARY KEY,
            tree_id TEXT NOT NULL,
            at_ms INTEGER NOT NULL,
            size INTEGER NOT NULL,
            delivery_json TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_deliveries_tree ON deliveries(tree_id, at_ms);
        CREATE TABLE IF NOT EXISTS board (
            id TEXT PRIMARY KEY,
            tree_id TEXT NOT NULL,
            section TEXT NOT NULL,
            text TEXT NOT NULL,
            owner TEXT,
            updated_by TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS jobs (
            job_id TEXT PRIMARY KEY,
            log_file TEXT,
            tree_id TEXT NOT NULL,
            record_json TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS slots (
            name TEXT PRIMARY KEY,
            capacity INTEGER NOT NULL,
            held_json TEXT NOT NULL,
            queued_json TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS user_profiles (
            handle TEXT PRIMARY KEY,
            profile_json TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS notifications (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            user_handle TEXT NOT NULL,
            ts INTEGER NOT NULL,
            tree_id TEXT NOT NULL,
            handle TEXT,
            title TEXT NOT NULL,
            body TEXT NOT NULL,
            urgent INTEGER NOT NULL DEFAULT 0,
            delivered INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS audit_log (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts INTEGER NOT NULL,
            actor_json TEXT NOT NULL,
            action TEXT NOT NULL,
            target TEXT NOT NULL,
            detail_json TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS screens (
            screen_id TEXT PRIMARY KEY,
            info_json TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS vault_items (
            item_id TEXT PRIMARY KEY,
            tree_id TEXT NOT NULL,
            title TEXT NOT NULL,
            category TEXT NOT NULL,
            url TEXT,
            username TEXT,
            source_op_ref TEXT,
            field_keys_json TEXT NOT NULL,
            enc_fields BLOB NOT NULL,
            created_by TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_vault_items_tree ON vault_items(tree_id);
        CREATE TABLE IF NOT EXISTS vault_grants (
            grant_id TEXT PRIMARY KEY,
            tree_id TEXT NOT NULL,
            item_id TEXT NOT NULL,
            grantee_handle TEXT NOT NULL,
            granted_by TEXT NOT NULL,
            allowed_fields_json TEXT NOT NULL,
            granted_at INTEGER NOT NULL,
            expires_at INTEGER,
            note TEXT,
            revoked_at INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_vault_grants_lookup ON vault_grants(tree_id, grantee_handle, item_id);
        CREATE TABLE IF NOT EXISTS vault_became_shared (
            tree_id TEXT PRIMARY KEY,
            items INTEGER NOT NULL,
            keys INTEGER NOT NULL,
            at INTEGER NOT NULL,
            announced INTEGER NOT NULL DEFAULT 0,
            shell_told INTEGER NOT NULL DEFAULT 0
        );
        ",
    )?;
    // (Columns a table has gained since it was made: added to an older database, its rows
    // read as none. A Vault item's `created_by_agent`, the agent that added it by its id: a
    // daemon of before reads past it. An agent's `refused_json`, what auto mode refused it
    // this turn: the same.)
    for (table, column, kind) in [
        ("inbox", "last_given_at", "INTEGER"),
        ("inbox", "edited_at", "INTEGER"),
        ("vault_items", "created_by_agent", "TEXT"),
        ("agents", "refused_json", "TEXT"),
        ("agents", "codex_wait_menu_dismissals", "INTEGER NOT NULL DEFAULT 0"),
        ("agents", "codex_rate_limit_keeps", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        let has: bool = c.prepare(&format!("SELECT 1 FROM pragma_table_info('{table}') WHERE name = ?1"))?.exists(params![column])?;
        if !has {
            c.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"))?;
        }
    }
    Ok(())
}

/// An inbox row as read by every query of it (their columns in [`inbox_row`]'s order);
/// `unreadable`, its sender where the row's can't be read.
fn inbox_row(r: &rusqlite::Row<'_>, unreadable: impl FnOnce() -> MessageEnvelope) -> rusqlite::Result<InboxItem> {
    let env_s: String = r.get(5)?;
    let kind: String = r.get(11)?;
    let via: Option<String> = r.get(12)?;
    let words_by: Option<String> = r.get(15)?;
    let files: Option<String> = r.get(16)?;
    let kept_because: Option<String> = r.get(18)?;
    Ok(InboxItem {
        id: r.get(0)?,
        tree_id: r.get(1)?,
        agent_handle: r.get(2)?,
        pinned: r.get::<_, i64>(3)? != 0,
        body: r.get(4)?,
        envelope: serde_json::from_str(&env_s).unwrap_or_else(|_| unreadable()),
        created_at: r.get(6)?,
        delivered_at: r.get(7)?,
        consumed_at: r.get(8)?,
        last_given_at: r.get(9)?,
        edited_at: r.get(10)?,
        kind: serde_json::from_value(serde_json::Value::String(kind)).unwrap_or(InboxKind::Unknown),
        via: via.and_then(|v| serde_json::from_value(serde_json::Value::String(v)).ok()),
        kept_because: kept_because.and_then(|why| serde_json::from_str(&why).ok()),
        reminder_of: r.get(13)?,
        after_compaction: r.get::<_, i64>(14)? != 0,
        words_by: words_by.and_then(|w| serde_json::from_str(&w).ok()),
        files: files.and_then(|f| serde_json::from_str(&f).ok()).unwrap_or_default(),
        about: r.get(17)?,
        reply_to: r.get(19)?,
        thread: r.get(20)?,
        asks_reply: r.get(21)?,
    })
}

pub(crate) fn unknown_sender() -> MessageEnvelope {
    MessageEnvelope::Relayed { original_person: "unknown".into(), via_agent: "unknown".into(), via_session_id: String::new() }
}

// ---- Waits (`oa wait`, ARMADA-HOST-5) ----

/// What waits keep, made where a database hasn't it yet. A daemon of before opens it as it
/// is, these unknown to it: its retention's purge of events and its prune of an agent still
/// take their rows, by the triggers, which are the database's own whatever build runs.
/// - `turn_words`: a turn's last words whole, by its event, only where its event keeps
///   only their first 4096 characters.
/// - `wait_cursors`: by whom (an agent's id, or `@` and a person's handle) and of which
///   agent, the last of its events given to them.
/// - An index of each agent's events, which a wait reads.
fn init_waits(c: &Connection) -> Result<(), rusqlite::Error> {
    c.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS turn_words (
            seq INTEGER PRIMARY KEY,
            words TEXT NOT NULL
        );
        CREATE TRIGGER IF NOT EXISTS turn_words_go AFTER DELETE ON events BEGIN
            DELETE FROM turn_words WHERE seq = OLD.seq;
        END;
        CREATE TABLE IF NOT EXISTS wait_cursors (
            caller TEXT NOT NULL,
            agent_id TEXT NOT NULL,
            tree_id TEXT NOT NULL,
            last_seq INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (caller, agent_id)
        );
        CREATE TRIGGER IF NOT EXISTS wait_cursors_go AFTER DELETE ON agents BEGIN
            DELETE FROM wait_cursors WHERE agent_id = OLD.agent_id OR caller = OLD.agent_id;
        END;
        CREATE INDEX IF NOT EXISTS idx_events_agent_seq ON events(agent_id, seq) WHERE agent_id IS NOT NULL;
        ",
    )
}

/// An event from a row of `seq, ts, tree_id, agent_id, handle, kind, summary, payload_json,
/// last_message`.
fn event_of(r: &rusqlite::Row<'_>) -> rusqlite::Result<ArmadaEvent> {
    let kind_s: String = r.get(5)?;
    let payload_s: String = r.get(7)?;
    Ok(ArmadaEvent {
        seq: r.get::<_, i64>(0)? as u64,
        ts: r.get(1)?,
        tree_id: r.get(2)?,
        agent_id: r.get(3)?,
        handle: r.get(4)?,
        kind: serde_json::from_str(&kind_s).unwrap_or(EventKind::Unknown),
        summary: r.get(6)?,
        payload: serde_json::from_str(&payload_s).unwrap_or(serde_json::Value::Null),
        last_message: r.get(8)?,
    })
}

const EVENT_COLUMNS: &str = "seq, ts, tree_id, agent_id, handle, kind, summary, payload_json, last_message";

impl Db {
    /// The whole words kept of these events', by event.
    pub fn turn_words_of(&self, seqs: &[u64]) -> Result<std::collections::HashMap<u64, String>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = c.prepare_cached("SELECT words FROM turn_words WHERE seq = ?1")?;
        let mut out = std::collections::HashMap::new();
        for seq in seqs {
            if let Some(words) = stmt.query_row(params![*seq as i64], |r| r.get::<_, String>(0)).optional()? {
                out.insert(*seq, words);
            }
        }
        Ok(out)
    }

    /// Agent `agent_id`'s events after `since` of `kinds`, oldest first, `limit` at most.
    pub fn agent_events_since(&self, agent_id: &str, since: u64, kinds: &[EventKind], limit: usize) -> Result<Vec<ArmadaEvent>, DbError> {
        self.agent_events(agent_id, since, kinds, limit, false)
    }

    /// Agent `agent_id`'s latest events of `kinds`, newest first, `limit` at most.
    pub fn agent_events_latest(&self, agent_id: &str, kinds: &[EventKind], limit: usize) -> Result<Vec<ArmadaEvent>, DbError> {
        self.agent_events(agent_id, 0, kinds, limit, true)
    }

    fn agent_events(&self, agent_id: &str, since: u64, kinds: &[EventKind], limit: usize, newest_first: bool) -> Result<Vec<ArmadaEvent>, DbError> {
        let mut values: Vec<rusqlite::types::Value> = vec![agent_id.to_owned().into(), (since as i64).into()];
        for kind in kinds {
            values.push(serde_json::to_string(kind)?.into());
        }
        values.push((limit.max(1) as i64).into());
        let marks: Vec<String> = (0..kinds.len()).map(|i| format!("?{}", i + 3)).collect();
        let sql = format!(
            "SELECT {EVENT_COLUMNS} FROM events WHERE agent_id = ?1 AND seq > ?2 AND kind IN ({}) ORDER BY seq {} LIMIT ?{}",
            marks.join(","),
            if newest_first { "DESC" } else { "ASC" },
            kinds.len() + 3
        );
        let c = self.read_conn();
        let mut stmt = c.prepare_cached(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(values), event_of)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The tree's events after `since` of `kinds` (none: all) of agents `handles` (none:
    /// all, and the tree's own), oldest first, `limit` at most (0: 200; 1000 at most).
    pub fn list_events_of(&self, tree_id: &str, since: u64, kinds: &[EventKind], handles: &[String], limit: usize) -> Result<Vec<ArmadaEvent>, DbError> {
        if handles.is_empty() {
            return self.list_events_since(tree_id, since, kinds, limit);
        }
        let mut values: Vec<rusqlite::types::Value> = vec![tree_id.to_owned().into(), (since as i64).into()];
        let mut sql = format!("SELECT {EVENT_COLUMNS} FROM events WHERE tree_id = ?1 AND seq > ?2");
        let marks = |values: &mut Vec<rusqlite::types::Value>, said: Vec<String>| {
            let from = values.len() + 1;
            let n = said.len();
            values.extend(said.into_iter().map(rusqlite::types::Value::from));
            (from..from + n).map(|i| format!("?{i}")).collect::<Vec<_>>().join(",")
        };
        let kinds_said = kinds.iter().map(serde_json::to_string).collect::<Result<Vec<_>, _>>()?;
        if !kinds_said.is_empty() {
            sql += &format!(" AND kind IN ({})", marks(&mut values, kinds_said));
        }
        sql += &format!(" AND handle IN ({})", marks(&mut values, handles.to_vec()));
        values.push((if limit == 0 { 200 } else { limit.min(1000) } as i64).into());
        sql += &format!(" ORDER BY seq ASC LIMIT ?{}", values.len());
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = c.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(values), event_of)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The last of agent `agent_id`'s events given to `caller` by its waits, if any.
    pub fn wait_cursor(&self, caller: &str, agent_id: &str) -> Result<Option<u64>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let seq: Option<i64> = c.query_row("SELECT last_seq FROM wait_cursors WHERE caller = ?1 AND agent_id = ?2", params![caller, agent_id], |r| r.get(0)).optional()?;
        Ok(seq.map(|s| s as u64))
    }

    /// `caller` given agent `agent_id`'s events up to `seq`: its cursor moved there, never
    /// back. `first`: only where it has none yet.
    pub fn set_wait_cursor(&self, caller: &str, agent_id: &str, tree_id: &str, seq: u64, first: bool) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let sql = if first {
            "INSERT INTO wait_cursors(caller, agent_id, tree_id, last_seq, updated_at) VALUES(?1, ?2, ?3, ?4, ?5) ON CONFLICT(caller, agent_id) DO NOTHING"
        } else {
            "INSERT INTO wait_cursors(caller, agent_id, tree_id, last_seq, updated_at) VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(caller, agent_id) DO UPDATE SET last_seq = MAX(last_seq, excluded.last_seq), updated_at = excluded.updated_at"
        };
        c.execute(sql, params![caller, agent_id, tree_id, seq as i64, now_ms()])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_legacy_screen_change_and_its_version_commit_together() {
        let dir = crate::engine::tests::short_test_dir("legacy-screens");
        let db = Db::open(dir.join("state.db")).unwrap();
        let screen: RemoteScreenInfo = serde_json::from_value(serde_json::json!({
            "screen_id":"desk","name":"Workspace","width":1280,"height":800,"scale_pct":100,
            "running":false,"created_at":1,"assigned_agent":"builder"
        }))
        .unwrap();
        db.upsert_screen(&screen).unwrap();
        let current = RemoteScreenInfo { screen_id: "current".into(), runtime: Some("/run/private".into()), tree_id: Some("shop".into()), ..screen };
        db.upsert_screen(&current).unwrap();
        let owner = |id: &str| db.list_screens().unwrap().into_iter().find(|s| s.screen_id == id).unwrap().assigned_agent;
        db.with_conn(|c| {
            c.execute_batch(
                "CREATE TRIGGER reject_mark BEFORE INSERT ON daemon_meta WHEN NEW.key='sandbox_version'
             BEGIN SELECT RAISE(ABORT,'refused'); END;",
            )
        })
        .unwrap();
        assert!(db.finish_legacy_runs(3).is_err());
        assert_eq!(db.get_meta("sandbox_version").unwrap(), None);
        assert_eq!(owner("desk").as_deref(), Some("builder"));
        db.with_conn(|c| c.execute_batch("DROP TRIGGER reject_mark")).unwrap();
        db.finish_legacy_runs(3).unwrap();
        assert_eq!(db.get_meta("sandbox_version").unwrap().as_deref(), Some("3"));
        assert!(owner("desk").is_none());
        assert_eq!(owner("current").as_deref(), Some("builder"));
    }

    /// Looking at a pin or identifying the writer of its change should cost
    /// the same with a long unrelated history in the same project.
    #[test]
    fn a_pin_mark_and_its_writer_skip_unrelated_events() {
        use olo_armada_proto::activity::PinCounted;
        use std::sync::{
            Arc,
            atomic::{AtomicU64, Ordering::Relaxed},
        };

        let dir = crate::engine::tests::short_test_dir("pin-lookup");
        let db = Db::open(dir.join("marks.db")).unwrap();
        let append = |name: &str, n: u64| {
            let events = (1..=n)
                .map(|to| PinEvent {
                    kind: EventKind::PinChanged,
                    agent_id: Some("writer".into()),
                    handle: Some("builder".into()),
                    summary: name.into(),
                    payload: serde_json::json!({"name": name, "title": name, "count": 1}),
                    to,
                    marks: Vec::new(),
                })
                .collect();
            db.append_pin_events("site", name, events).unwrap()
        };
        let seq = append("build", 1)[0].seq;
        let steps = Arc::new(AtomicU64::new(0));
        let counter = steps.clone();
        db.with_conn(|c| {
            c.progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, Relaxed);
                    false
                }),
            )
            .unwrap()
        });
        let cost = || {
            steps.store(0, Relaxed);
            let (seen, next) = db.pin_events_shown("site", "reader", &[seq], &[PinCounted { name: "build".into(), to: 1 }]).unwrap();
            assert_eq!(seen, [seq]);
            assert!(next.is_empty());
            let mark = steps.swap(0, Relaxed);
            assert_eq!(db.activity_writers("site", &[seq]).unwrap()[&seq], "writer");
            (mark, steps.load(Relaxed))
        };
        let before = cost();
        append("other", 500);
        let after = cost();
        assert!(after.0 <= 2 * before.0 + 100 && after.1 <= 2 * before.1 + 100, "SQLite steps for the mark and its writer grew from {before:?} to {after:?}");
    }

    /// Every transaction of the crate begins through [`write_tx`], IMMEDIATE: one begun any
    /// other way (DEFERRED, as rusqlite's `transaction()` begins one) is refused at its first
    /// write, at once, while another connection writes, as the settle of the old tree of
    /// terminals was. Read in the crate's source, each file's tests apart, so a change that
    /// begins one otherwise is told here and not by a refusal under load.
    #[test]
    fn every_transaction_begins_through_write_tx() {
        let begins = ["transaction(", "transaction_with_behavior(", "Transaction::new", "savepoint(", "execute_batch(\"BEGIN", "execute(\"BEGIN"];
        let mut dirs = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
        let mut found = Vec::new();
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                if path.extension().is_none_or(|e| e != "rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                // (To the file's tests, `mod tests` or `pub(crate) mod tests`: theirs are apart.)
                for line in text.lines().map(str::trim).take_while(|l| !l.ends_with("mod tests {")).filter(|l| !l.starts_with("//")) {
                    if begins.iter().any(|b| line.contains(b)) {
                        found.push(format!("{}: {line}", path.strip_prefix(env!("CARGO_MANIFEST_DIR")).unwrap().display()));
                    }
                }
            }
        }
        assert_eq!(found, ["src/db.rs: Transaction::new_unchecked(c, TransactionBehavior::Immediate)"], "a transaction begun other than by `write_tx`");
    }

    /// Another connection's write, begun now and holding the write lock, `sql` done in it
    /// and committed after 300 ms: what it changed is seen only then. (The connection is the
    /// thread's: closed as it ends, however the test does. Its commit waits on no disk,
    /// `synchronous = OFF`: at SQLite's own `FULL` it waited on one, and on a computer
    /// writing hard it held the lock past the writer's 5 s, which said `Busy`, as it should.)
    fn written_meanwhile(path: &Path, sql: &str) -> std::thread::JoinHandle<()> {
        let other = Connection::open(path).unwrap();
        other.execute_batch(&format!("PRAGMA synchronous = OFF; BEGIN IMMEDIATE; {sql}")).unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            other.execute_batch("COMMIT").unwrap();
        })
    }

    /// Each that looks before it takes the write lock waits for another connection's write,
    /// and does what it reads under the lock, never what it saw first: the settle of the old
    /// tree of terminals (it held a terminal, then held nothing: swept, not named), the
    /// forgetting of agents marked pruned (a second marked meanwhile: both go), what is kept
    /// for an agent (one given meanwhile: the other alone taken) and a person's marks
    /// carried (carried meanwhile: not again); and a mark, which looks at nothing before the
    /// lock (an event moved into the project meanwhile: marked). Begun DEFERRED, each was
    /// refused.
    #[test]
    fn each_writer_does_what_it_reads_under_the_lock() {
        let dir = crate::engine::tests::short_test_dir("db-test");
        let path = dir.join("armada.db");
        let db = Db::open(&path).unwrap();
        let old = olo_armada_proto::project::OLD_TERMINALS;
        db.upsert_tree(&serde_json::from_value(serde_json::json!({ "tree_id": old, "name": old, "root_cwd": "/var/tmp" })).unwrap()).unwrap();
        db.upsert_agent(&AgentManifest::minimal(old, "term-1", olo_armada_proto::CliKind::Command, "/var/tmp")).unwrap();
        let meanwhile = written_meanwhile(&path, &format!("DELETE FROM agents WHERE tree_id = '{old}'"));
        let settled = db.settle_old_terminals(false);
        meanwhile.join().unwrap();
        assert!(matches!(settled, Ok(OldTerminals::Gone { .. })), "{settled:?}");

        for handle in ["a", "b"] {
            db.upsert_agent(&AgentManifest::minimal("site", handle, olo_armada_proto::CliKind::Command, "/var/tmp")).unwrap();
        }
        db.conn.lock().unwrap().execute("UPDATE agents SET pruned = 1 WHERE handle = 'a'", []).unwrap();
        let meanwhile = written_meanwhile(&path, "UPDATE agents SET pruned = 1 WHERE handle = 'b'");
        let forgot = forget_marked_pruned(&db.conn.lock().unwrap());
        meanwhile.join().unwrap();
        forgot.unwrap();
        let left: i64 = db.conn.lock().unwrap().query_row("SELECT COUNT(*) FROM agents WHERE tree_id = 'site'", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0, "an agent marked pruned meanwhile was kept");

        let person = MessageEnvelope::Human { user: olo_armada_proto::UserIdentity { handle: "sam".into(), email: String::new(), display_name: "Sam".into(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } }, place: None };
        let kept = |body: &str| db.add_inbox_entry("site", "c", body, &person, false, InboxKind::Message, None).unwrap().id;
        let (given, waiting) = (kept("given meanwhile"), kept("still kept"));
        let meanwhile = written_meanwhile(&path, &format!("UPDATE inbox SET delivered_at = 1, via = 'typed' WHERE id = '{given}'"));
        let taken = db.take_kept("site", "c", DeliveryRoad::Typed, |_| true);
        meanwhile.join().unwrap();
        assert_eq!(taken.unwrap().into_iter().map(|i| i.id).collect::<Vec<_>>(), [waiting], "an entry given meanwhile was taken again");

        let seq = db.append_event("elsewhere", None, None, EventKind::DaemonNotice, "noticed", serde_json::Value::Null, None).unwrap().seq;
        let meanwhile = written_meanwhile(&path, &format!("UPDATE events SET tree_id = 'site' WHERE seq = {seq}"));
        let marked = db.mark_activity("site", "acct", &[seq], Some(true), None, None);
        meanwhile.join().unwrap();
        assert_eq!(marked.unwrap(), [seq], "an event moved into the project meanwhile wasn't marked");
        let meanwhile = written_meanwhile(&path, &format!("INSERT INTO daemon_meta(key, value) VALUES('{MARKS_CARRIED}sam', 'carried')"));
        let carried = db.carry_marks("acct", "sam");
        meanwhile.join().unwrap();
        assert!(!carried.unwrap(), "marks carried meanwhile were carried again");
        let sams: i64 = db.conn.lock().unwrap().query_row("SELECT COUNT(*) FROM activity_marks WHERE person = 'sam'", [], |r| r.get(0)).unwrap();
        assert_eq!(sams, 0);
    }

    /// An agent of a name a build from before marked pruned, left where a start couldn't
    /// forget it (another connection held the write lock), is a new one: never the old
    /// one's id, nor what was kept for it.
    #[test]
    fn a_name_marked_pruned_is_never_taken_up() {
        let dir = crate::engine::tests::short_test_dir("db-test");
        let db = Db::open(dir.join("armada.db")).unwrap();
        let manifest = AgentManifest::minimal("site", "qa", olo_armada_proto::CliKind::Command, "/var/tmp");
        let before = db.upsert_agent(&manifest).unwrap();
        let person = MessageEnvelope::Human { user: olo_armada_proto::UserIdentity { handle: "sam".into(), email: String::new(), display_name: "Sam".into(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } }, place: None };
        db.add_inbox_entry("site", "qa", "for the one before", &person, false, InboxKind::Message, None).unwrap();
        db.conn.lock().unwrap().execute("UPDATE agents SET pruned = 1 WHERE handle = 'qa'", []).unwrap();
        let after = db.upsert_agent(&manifest).unwrap();
        assert_ne!(after.agent_id, before.agent_id, "the old one's id was taken up");
        assert!(db.list_inbox("site", "qa", false).unwrap().is_empty(), "what was kept for the old one was the new one's");
    }

    /// A second writer can be an older daemon on a different socket. A
    /// request already editing the old row must get no saved view to publish.
    #[test]
    fn a_late_change_cannot_follow_a_pruned_agents_name() {
        let dir = crate::engine::tests::short_test_dir("db-test");
        let path = dir.join("armada.db");
        let first = Db::open(&path).unwrap();
        let other = Db::open(&path).unwrap();
        let manifest = AgentManifest::minimal("site", "qa", olo_armada_proto::CliKind::Command, "/");
        for replace in [false, true] {
            let before = other.upsert_agent(&manifest).unwrap();
            let mut replacement = None;
            let result = first.update_agent("site", "qa", |agent| {
                assert_eq!(agent.agent_id, before.agent_id);
                agent.status_note = Some("from the old run".into());
                assert!(other.prune_agent("site", "qa").unwrap());
                if replace {
                    replacement = Some(other.upsert_agent(&manifest).unwrap());
                }
            });
            assert!(matches!(result, Err(DbError::AgentLeft)), "a stale change was reported as saved");
            if let Some(new) = replacement {
                let kept = other.get_agent("site", "qa").unwrap();
                assert_ne!(kept.agent_id, before.agent_id);
                assert_eq!((kept.agent_id, kept.status_note, kept.updated_at), (new.agent_id, new.status_note, new.updated_at));
            } else {
                assert!(matches!(other.get_agent("site", "qa"), Err(DbError::NotFound(_))));
            }
        }
    }

    /// An agent's saves are told with times each later than every one before, in this run
    /// and the ones before it, and each record handed back carries the time it was saved at:
    /// what an app keeps of an agent is the newest it was told. (A save's record kept the
    /// time it was read at, so what was told from it looked no newer than a list read before
    /// the change; and a clock set back before the daemon started again gave its first saves
    /// times older than what apps were showing.)
    #[test]
    fn each_save_of_an_agent_is_later_than_every_one_before_it_across_runs() {
        let dir = crate::engine::tests::short_test_dir("db-test");
        let path = dir.join("armada.db");
        let db = Db::open(&path).unwrap();
        db.upsert_agent(&AgentManifest::minimal("website", "term", olo_armada_proto::CliKind::Command, "/")).unwrap();
        // (Saved a day ahead of this clock, as by a clock since set back a day.)
        let ahead = now_ms() + 86_400_000;
        db.conn.lock().unwrap().execute("UPDATE agents SET updated_at = ?1", params![ahead]).unwrap();
        drop(db);
        let db = Db::open(&path).unwrap();
        let mut agent = db.get_agent("website", "term").unwrap();
        let mut told = vec![agent.updated_at];
        for note in ["one", "two"] {
            agent.status_note = Some(note.into());
            db.save_agent(&mut agent).unwrap();
            told.push(agent.updated_at);
            assert_eq!(db.get_agent("website", "term").unwrap().updated_at, agent.updated_at, "a save's record was handed back with another time than it was saved at");
        }
        let changed = db.update_agent("website", "term", |a| a.status_note = Some("three".into())).unwrap();
        told.push(changed.updated_at);
        assert!(told.windows(2).all(|w| w[1] > w[0]), "an agent's saves weren't each later than the one before: {told:?}");
    }
    /// A tree's retention takes away the messages it gave before then, as it does its events:
    /// never one not yet given, however old (it is still to be given), nor a reminder, nor
    /// one given since. (Since ARMADA-HOST-1 D every message is kept as a queue's entry, and
    /// given ones were never taken away: they piled up for good.)
    #[test]
    fn retention_takes_the_messages_given_before_it_and_keeps_the_rest() {
        let dir = crate::engine::tests::TestDir::make("olo-db-", "", usize::MAX, None);
        let db = Db::open(dir.join("armada.db")).unwrap();
        let person = MessageEnvelope::Human { user: olo_armada_proto::UserIdentity { handle: "sam".into(), email: String::new(), display_name: "Sam".into(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 1 } }, place: None };
        let entry = |body: &str, pinned: bool, given: bool| {
            db.add_inbox_entry("site", "b-1", body, &person, pinned, if pinned { InboxKind::Reminder } else { InboxKind::Message }, given.then_some(DeliveryRoad::Typed)).unwrap().id
        };
        let (old_given, old_waiting, old_reminder, new_given) = (entry("given long ago", false, true), entry("still to give", false, false), entry("a standing rule", true, true), entry("given now", false, true));
        let (now, day) = (now_ms(), 86_400_000);
        for id in [&old_given, &old_waiting, &old_reminder] {
            db.conn.lock().unwrap().execute("UPDATE inbox SET created_at = ?1, delivered_at = CASE WHEN delivered_at IS NULL THEN NULL ELSE ?1 END WHERE id = ?2", params![now - 3 * day, id]).unwrap();
        }
        let (_, _, messages) = db.purge_retention("site", now - day).unwrap();
        let left: Vec<String> = db.list_inbox("site", "b-1", false).unwrap().into_iter().map(|i| i.id).collect();
        assert_eq!(messages, 1);
        assert!(!left.contains(&old_given), "a message given before the retention was kept");
        for (kept, what) in [(&old_waiting, "a message not yet given"), (&old_reminder, "a reminder"), (&new_given, "a message given since")] {
            assert!(left.contains(kept), "{what} was taken away");
        }
    }
}
