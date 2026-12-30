//! Messages, the replies to them and the conversations they make, as the store keeps them.
//!
//! A message to an agent is its inbox's entry, a reply to an agent too. A reply to a person is
//! a row of `replies`: that person's apps read it, and no terminal is ever typed in for it. So
//! is what stands in for a reply that never came, the last words of the agent's turn. Both
//! name the message they answer and the one their conversation began with (`thread`, the id of
//! that message; an entry that names none began one).
//!
//! An agent removed leaves its messages in `left_messages`, for Activity: those it was sent,
//! given to it or not, and its replies. No agent made later is given them, whatever its name,
//! and each goes with its event, by the project's retention.

use olo_armada_proto::pin_board::ReceiptState;
use olo_armada_proto::replies::{Party, ThreadMessage};
use olo_armada_proto::{EventKind, MessageEnvelope};
use rusqlite::{Connection, OptionalExtension, params};

use super::{Db, DbError, act, now_ms, write_tx};

/// `inbox.owes`: what the agent owes the person whose message an entry is. (NULL: an earlier
/// build, which knows no such column, wrote the entry, and [`Db::take_in_older`] hasn't yet
/// read who wrote it.)
///
/// Nothing: answered, given up on, or never asked.
const OWES_NOTHING: i64 = 0;
/// A reply.
pub(super) const OWES: i64 = 1;
/// A reply, and the daemon's reminder is on its way to it.
const REMINDED: i64 = 2;
/// A reply, and it has been given the reminder.
const REMINDER_GIVEN: i64 = 3;

/// Which entries are messages, a person's or an agent's: no press on a pin, comment on one or
/// notice of the daemon's, each kept under the same kind.
const IS_MESSAGE: &str = "kind = 'message' AND pinned = 0 AND drain_notice = 0 AND COALESCE(from_bar, '') NOT IN ('pin_press', 'pin_comment')
    AND id NOT GLOB 'account-*' AND id NOT GLOB 'screen-reload-*'";

const TABLES: &str = "
    CREATE TABLE IF NOT EXISTS replies (
        id TEXT PRIMARY KEY,
        tree_id TEXT NOT NULL,
        agent_handle TEXT NOT NULL,
        agent_id TEXT NOT NULL,
        person TEXT NOT NULL,
        reply_to TEXT NOT NULL,
        thread TEXT NOT NULL,
        body TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        last_words INTEGER NOT NULL DEFAULT 0,
        event_seq INTEGER
    );
    CREATE INDEX IF NOT EXISTS idx_replies_thread ON replies(thread);
    CREATE INDEX IF NOT EXISTS idx_replies_tree ON replies(tree_id, created_at);
    CREATE TABLE IF NOT EXISTS left_messages (
        id TEXT PRIMARY KEY,
        tree_id TEXT NOT NULL,
        agent_handle TEXT NOT NULL,
        thread TEXT NOT NULL,
        reply_to TEXT,
        envelope_json TEXT,
        person TEXT,
        writer TEXT,
        body TEXT NOT NULL,
        files TEXT,
        created_at INTEGER NOT NULL,
        delivered_at INTEGER,
        event_seq INTEGER,
        last_words INTEGER NOT NULL DEFAULT 0,
        sender_seq INTEGER
    );
    CREATE INDEX IF NOT EXISTS idx_left_messages_thread ON left_messages(thread);
    CREATE INDEX IF NOT EXISTS idx_left_messages_tree ON left_messages(tree_id, created_at);
";

/// The tables, and what an inbox made by an earlier build hasn't: the message an entry answers
/// and its conversation, whether its sender expects an answer, what is owed for it, its event
/// (and the one its sender's own project has, where that is another), the person who wrote it,
/// or the id of the agent that did, and the reminder that names it.
pub(super) fn init(c: &Connection) -> rusqlite::Result<()> {
    c.execute_batch(TABLES)?;
    if !c.prepare("SELECT 1 FROM pragma_table_info('inbox') WHERE name = 'person'")?.exists([])? {
        let tx = write_tx(c)?;
        tx.execute_batch(
            "ALTER TABLE inbox ADD COLUMN reply_to TEXT;
             ALTER TABLE inbox ADD COLUMN thread TEXT;
             ALTER TABLE inbox ADD COLUMN asks_reply INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE inbox ADD COLUMN owes INTEGER;
             ALTER TABLE inbox ADD COLUMN event_seq INTEGER;
             ALTER TABLE inbox ADD COLUMN sender_seq INTEGER;
             ALTER TABLE inbox ADD COLUMN person TEXT;
             ALTER TABLE inbox ADD COLUMN writer TEXT;
             ALTER TABLE inbox ADD COLUMN reminded_by TEXT;",
        )?;
        tx.commit()?;
    }
    c.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_inbox_thread ON inbox(thread) WHERE thread IS NOT NULL;
         CREATE INDEX IF NOT EXISTS idx_inbox_people ON inbox(tree_id, agent_handle, created_at) WHERE person IS NOT NULL;
         CREATE INDEX IF NOT EXISTS idx_inbox_owes ON inbox(tree_id, agent_handle) WHERE owes > 0;
         CREATE INDEX IF NOT EXISTS idx_inbox_older ON inbox(id) WHERE owes IS NULL;
         CREATE INDEX IF NOT EXISTS idx_inbox_pending ON inbox(tree_id, agent_handle) WHERE delivered_at IS NULL OR handing = 1;
         CREATE INDEX IF NOT EXISTS idx_inbox_reminded ON inbox(reminded_by) WHERE reminded_by IS NOT NULL;",
    )
}

/// The id of the agent `handle` of `tree_id` that wrote message `id`: the one there now, where
/// it was made before the message (ids are in the order they were made in, and a name is one
/// agent's at a time). None where the agent there now was made since, or none is: who wrote it
/// isn't known.
fn wrote_then(c: &Connection, tree_id: &str, handle: &str, id: &str) -> rusqlite::Result<Option<String>> {
    c.prepare_cached(&format!("SELECT a.agent_id FROM agents a WHERE a.tree_id = ?1 AND a.handle = ?2 AND a.pruned = 0 AND {}", made_before("a.agent_id", "?3")))?
        .query_row(params![tree_id, handle, id], |r| r.get(0))
        .optional()
}

/// As SQL: id `first` was made before id `then`, both of the kind that is in order (UUIDv7).
fn made_before(first: &str, then: &str) -> String {
    format!("{first} < {then} AND substr({first}, 15, 1) = '7' AND substr({then}, 15, 1) = '7'")
}

/// A message as it is kept, before it is said to anyone.
#[derive(Clone, Debug)]
pub struct Kept {
    pub id: String,
    /// The project and the agent whose it is: the one it was sent to, or the one that replied.
    pub tree_id: String,
    pub handle: String,
    pub thread: String,
    pub reply_to: Option<String>,
    pub from: Party,
    pub to: Party,
    /// To an agent, from a person: who, as Activity knows them.
    pub person: Option<String>,
    /// The id of the agent that wrote it, where one did and it is known: another of its name
    /// since is not it.
    pub writer: Option<String>,
    /// The id of the agent it was sent to, where one was that hasn't been removed.
    pub to_id: Option<String>,
    pub relayed_from: Option<String>,
    pub body: String,
    pub files: Vec<String>,
    pub at: i64,
    /// Its event in its project, and in its sender's where that is another: none where it has
    /// none, or the project's retention has taken it.
    pub seq: Option<u64>,
    pub sender_seq: Option<u64>,
    pub last_words: bool,
    /// To an agent: since when it has it, none while it is kept.
    pub given_at: Option<i64>,
    /// The person it was asked for has not seen it.
    pub new: bool,
    /// Its agent (`handle`) has been removed: no agent of that name now is the one it was to
    /// or from.
    pub left: bool,
}

impl Kept {
    /// Whether it is between a person and an agent.
    pub fn with_a_person(&self) -> bool {
        self.from.is_person() || self.to.is_person()
    }

    /// The agents at its two ends, by id: whose it is to read. A person, and an agent that
    /// isn't known, are none.
    pub fn ends(&self) -> [Option<&str>; 2] {
        [self.to_id.as_deref(), self.writer.as_deref()]
    }

    /// As it is told in project `tree`: where it stands, if it went to an agent, and whether
    /// the agents at its two ends have been removed. Its event is that project's own.
    pub fn told(self, tree: &str, state: Option<ReceiptState>, from_gone: bool, to_gone: bool) -> ThreadMessage {
        let seq = match &self.from {
            _ if self.tree_id == tree => self.seq,
            Party::Agent { tree: from, .. } if from == tree => self.sender_seq,
            _ => None,
        };
        ThreadMessage {
            state_at: self.given_at.filter(|_| state == Some(ReceiptState::Delivered)),
            state,
            id: self.id,
            thread: self.thread,
            reply_to: self.reply_to,
            from: self.from,
            to: self.to,
            relayed_from: self.relayed_from,
            text: self.body,
            files: self.files,
            at: self.at,
            seq,
            last_words: self.last_words,
            new: self.new,
            from_gone,
            to_gone,
        }
    }
}

/// People's messages to an agent (`true`), by the person's name, or its replies to them, by the
/// agent's: whose, and how many.
pub type CountedOf = (bool, String, u32);

/// A person's message its agent owes a reply to.
#[derive(Clone, Debug)]
pub struct OwedReply {
    pub id: String,
    pub thread: String,
    pub person: String,
    pub body: String,
    /// It has been reminded of it, and has had a turn since.
    pub reminded: bool,
}

/// A message left without a reply for good as its agent's turn ended: the last words of that
/// turn stand in for one, where there were any.
#[derive(Clone, Debug)]
pub struct StoodIn {
    of: OwedReply,
    /// The words that stand in, by id: none where the turn had none yet.
    words: Option<String>,
    ended_at: i64,
}

const ENTRY: &str = "id, tree_id, agent_handle, COALESCE(thread, id), reply_to, envelope_json, body, files, created_at, (SELECT e.seq FROM events e WHERE e.seq = event_seq), CASE WHEN handing = 0 THEN delivered_at ELSE consumed_at END, writer,
    (SELECT e.seq FROM events e WHERE e.seq = sender_seq), (SELECT a.agent_id FROM agents a WHERE a.tree_id = inbox.tree_id AND a.handle = inbox.agent_handle AND a.pruned = 0), person";

fn entry(r: &rusqlite::Row<'_>) -> rusqlite::Result<Kept> {
    let (tree_id, handle): (String, String) = (r.get(1)?, r.get(2)?);
    let envelope: String = r.get(5)?;
    let envelope = serde_json::from_str(&envelope).unwrap_or_else(|_| super::unknown_sender());
    let files: Option<String> = r.get(7)?;
    let files: Vec<olo_armada_proto::EntryFile> = files.and_then(|f| serde_json::from_str(&f).ok()).unwrap_or_default();
    let (from, relayed_from) = match envelope {
        MessageEnvelope::Human { user, .. } => (Party::Person { name: user.handle, known_by: Some((&user.auth_level).into()) }, None),
        MessageEnvelope::Peer { sender_agent, sender_tree, .. } => (Party::Agent { tree: sender_tree, handle: sender_agent }, None),
        MessageEnvelope::Relayed { original_person, via_agent, .. } => (Party::Agent { tree: tree_id.clone(), handle: via_agent }, Some(original_person)),
    };
    Ok(Kept {
        id: r.get(0)?,
        to: Party::Agent { tree: tree_id.clone(), handle: handle.clone() },
        tree_id,
        handle,
        thread: r.get(3)?,
        reply_to: r.get(4)?,
        from,
        relayed_from,
        body: r.get(6)?,
        files: files.iter().map(|f| f.path.rsplit('/').next().unwrap_or(&f.path).to_owned()).collect(),
        at: r.get(8)?,
        seq: r.get::<_, Option<i64>>(9)?.map(|s| s as u64),
        sender_seq: r.get::<_, Option<i64>>(12)?.map(|s| s as u64),
        last_words: false,
        given_at: r.get(10)?,
        writer: r.get(11)?,
        to_id: r.get(13)?,
        person: r.get(14)?,
        new: false,
        left: false,
    })
}

/// Whether reply `r` is new to person `?1`, by their marks.
const NEW: &str = "r.last_words = 0 AND r.person = ?1 AND EXISTS (SELECT 1 FROM events e WHERE e.seq = r.event_seq)
    AND NOT EXISTS (SELECT 1 FROM activity_marks m WHERE m.seq = r.event_seq AND m.person = ?1 AND (m.seen_at IS NOT NULL OR m.archived = 1))";
/// A reply's columns, of `replies r`, before [`NEW`].
const REPLY: &str = "r.id, r.tree_id, r.agent_handle, r.thread, r.reply_to, r.person, r.body, r.created_at, (SELECT e.seq FROM events e WHERE e.seq = r.event_seq), r.last_words, r.agent_id";
/// The columns of a message a removed agent left, of `left_messages r`, before [`NEW`]: an
/// entry's first, then what only a reply to a person has.
const LEFT: &str =
    "r.id, r.tree_id, r.agent_handle, r.thread, r.reply_to, r.envelope_json, r.body, r.files, r.created_at, (SELECT e.seq FROM events e WHERE e.seq = r.event_seq), r.delivered_at, r.writer,
    (SELECT e.seq FROM events e WHERE e.seq = r.sender_seq), NULL, r.person, r.last_words";

fn reply(r: &rusqlite::Row<'_>) -> rusqlite::Result<Kept> {
    let (tree_id, handle): (String, String) = (r.get(1)?, r.get(2)?);
    Ok(Kept {
        id: r.get(0)?,
        from: Party::Agent { tree: tree_id.clone(), handle: handle.clone() },
        to: Party::Person { name: r.get(5)?, known_by: None },
        tree_id,
        handle,
        thread: r.get(3)?,
        reply_to: r.get(4)?,
        relayed_from: None,
        body: r.get(6)?,
        files: Vec::new(),
        at: r.get(7)?,
        seq: r.get::<_, Option<i64>>(8)?.map(|s| s as u64),
        sender_seq: None,
        person: None,
        last_words: r.get(9)?,
        writer: r.get(10)?,
        to_id: None,
        given_at: None,
        new: r.get(11)?,
        left: false,
    })
}

/// A message a removed agent left: one it was sent, which has its sender's envelope, or a
/// reply of its own to a person.
fn left(r: &rusqlite::Row<'_>) -> rusqlite::Result<Kept> {
    if r.get_ref(5)? != rusqlite::types::ValueRef::Null {
        return Ok(Kept { left: true, ..entry(r)? });
    }
    let (tree_id, handle): (String, String) = (r.get(1)?, r.get(2)?);
    Ok(Kept {
        id: r.get(0)?,
        from: Party::Agent { tree: tree_id.clone(), handle: handle.clone() },
        to: Party::Person { name: r.get(14)?, known_by: None },
        tree_id,
        handle,
        thread: r.get(3)?,
        reply_to: r.get(4)?,
        writer: r.get(11)?,
        to_id: None,
        person: None,
        relayed_from: None,
        body: r.get(6)?,
        files: Vec::new(),
        at: r.get(8)?,
        seq: r.get::<_, Option<i64>>(9)?.map(|s| s as u64),
        sender_seq: None,
        last_words: r.get(15)?,
        given_at: None,
        new: r.get(16)?,
        left: true,
    })
}

/// Which agent wrote a message, by its project and name: none where a person did.
pub(super) fn writer_of<'a>(envelope: &'a MessageEnvelope, tree_id: &'a str) -> Option<(&'a str, &'a str)> {
    match envelope {
        MessageEnvelope::Human { .. } => None,
        MessageEnvelope::Peer { sender_agent, sender_tree, .. } => Some((sender_tree, sender_agent)),
        MessageEnvelope::Relayed { via_agent, .. } => Some((tree_id, via_agent)),
    }
}

/// Agent `handle` of `tree_id` is being removed: its messages and its replies to people are
/// kept for Activity, apart from any agent's mail, and all else that waited for it goes.
pub(super) fn leave_messages(tx: &Connection, tree_id: &str, handle: &str) -> rusqlite::Result<()> {
    tx.execute(
        &format!(
            "INSERT OR IGNORE INTO left_messages(id, tree_id, agent_handle, thread, reply_to, envelope_json, writer, body, files, created_at, delivered_at, event_seq, sender_seq)
             SELECT id, tree_id, agent_handle, COALESCE(thread, id), reply_to, envelope_json, writer, body, files, created_at, CASE WHEN handing = 0 THEN delivered_at ELSE consumed_at END, event_seq, sender_seq
             FROM inbox WHERE tree_id = ?1 AND agent_handle = ?2 AND {IS_MESSAGE}"
        ),
        params![tree_id, handle],
    )?;
    tx.execute("DELETE FROM inbox WHERE tree_id = ?1 AND agent_handle = ?2", params![tree_id, handle])?;
    leave_replies(tx, "tree_id = ?1 AND agent_handle = ?2", params![tree_id, handle])
}

/// The rows of `replies` that `which` names are a removed agent's: kept with what it left.
fn leave_replies(tx: &Connection, which: &str, of: &[&dyn rusqlite::ToSql]) -> rusqlite::Result<()> {
    tx.execute(
        &format!(
            "INSERT OR IGNORE INTO left_messages(id, tree_id, agent_handle, thread, reply_to, person, writer, body, created_at, event_seq, last_words)
             SELECT id, tree_id, agent_handle, thread, reply_to, person, agent_id, body, created_at, event_seq, last_words FROM replies WHERE {which}"
        ),
        of,
    )?;
    tx.execute(&format!("DELETE FROM replies WHERE {which}"), of)?;
    Ok(())
}

/// The messages removed agents of `tree_id` left, those whose event the project's retention
/// has just taken: each goes with its event, and an agent's last words with the message they
/// stood under. One whose event isn't known goes by its own time. How many went.
pub(super) fn purge_left(c: &Connection, tree_id: &str, cutoff: i64) -> rusqlite::Result<usize> {
    let tx = write_tx(c)?;
    let gone = tx.execute(
        "DELETE FROM left_messages WHERE tree_id = ?1 AND CASE WHEN event_seq IS NULL THEN created_at < ?2 ELSE NOT EXISTS (SELECT 1 FROM events e WHERE e.seq = event_seq) END",
        params![tree_id, cutoff],
    )?;
    let words = tx.execute("DELETE FROM left_messages WHERE tree_id = ?1 AND last_words = 1 AND NOT EXISTS (SELECT 1 FROM left_messages m WHERE m.id = left_messages.reply_to)", params![tree_id])?;
    tx.commit()?;
    Ok(gone + words)
}

/// Event `seq` of `tree_id`, of agent `agent_id`, just written or read again: where it says a
/// message, the message knows its event, wherever it is by now, its agent having been removed
/// since; of two events that say it, the newer. And the event knows, by id, the agent that
/// wrote the message. (A message to another project has an event in each: its sender's says
/// which project it went to.)
pub(super) fn message_said(c: &Connection, seq: i64, tree_id: &str, agent_id: Option<&str>, kind: EventKind, payload: &serde_json::Value) -> rusqlite::Result<()> {
    let reply = kind == EventKind::MessageReplied;
    if !reply && !matches!(kind, EventKind::PeerMessage | EventKind::RelayedMessage) {
        return Ok(());
    }
    let Some(id) = payload.get("msg_id").and_then(|v| v.as_str()) else { return Ok(()) };
    let to_project = payload.get("to_project").and_then(|v| v.as_str());
    let (column, tree) = to_project.map_or(("event_seq", tree_id), |to| ("sender_seq", to));
    for of in [if reply { "replies" } else { "inbox" }, "left_messages"] {
        if c.prepare_cached(&format!("UPDATE {of} SET {column} = ?1 WHERE id = ?2 AND tree_id = ?3 AND ({column} IS NULL OR {column} < ?1)"))?.execute(params![seq, id, tree])? > 0 {
            break;
        }
    }
    let writer = said_by(c, tree_id, agent_id, kind, payload)?;
    if writer.is_some() {
        c.prepare_cached("UPDATE events SET act_by_id = ?2 WHERE seq = ?1")?.execute(params![seq, writer])?;
    }
    Ok(())
}

/// The id of the agent that wrote the message an event of `tree_id`, of agent `agent_id`,
/// says: none for a person's, and where it isn't known.
fn said_by(c: &Connection, tree_id: &str, agent_id: Option<&str>, kind: EventKind, payload: &serde_json::Value) -> rusqlite::Result<Option<String>> {
    if kind == EventKind::MessageReplied || payload.get("to_project").is_some_and(|v| v.is_string()) {
        return Ok(agent_id.map(str::to_owned));
    }
    let Some(id) = payload.get("msg_id").and_then(|v| v.as_str()) else { return Ok(None) };
    let kept = c
        .prepare_cached("SELECT writer FROM inbox WHERE id = ?1 AND writer IS NOT NULL UNION ALL SELECT writer FROM left_messages WHERE id = ?1 AND writer IS NOT NULL LIMIT 1")?
        .query_row(params![id], |r| r.get(0))
        .optional()?;
    if kept.is_some() {
        return Ok(kept);
    }
    let envelope = payload.get("envelope").and_then(|v| serde_json::from_value::<MessageEnvelope>(v.clone()).ok());
    match envelope.as_ref().and_then(|e| writer_of(e, tree_id)) {
        Some((tree, handle)) => wrote_then(c, tree, handle, id),
        None => Ok(None),
    }
}

/// The first id after every one that begins with `prefix`: ids are ASCII.
fn after(prefix: &str) -> String {
    format!("{prefix}\u{7f}")
}

/// The daemon's reminders `which` names, taken back where they are on their way and not yet
/// handed over: the messages they named are owed a reply as before.
fn take_back_reminders(tx: &Connection, which: &[String]) -> rusqlite::Result<()> {
    for id in which {
        if tx.execute("DELETE FROM inbox WHERE id = ?1 AND kind = 'reply_unanswered' AND delivered_at IS NULL AND handing = 0", [id])? > 0 {
            tx.execute(&format!("UPDATE inbox SET owes = {OWES} WHERE reminded_by = ?1 AND owes = {REMINDED}"), [id])?;
        }
    }
    Ok(())
}

/// A reminder in a failed hook can name a message answered while the
/// hook was writing. The next turn can remind the agent about the rest.
pub(super) fn retract_stale_reminders(tx: &Connection) -> rusqlite::Result<()> {
    let stale = tx
        .prepare_cached(
            "SELECT r.id FROM inbox r WHERE r.kind = 'reply_unanswered' AND r.delivered_at IS NULL
             AND EXISTS (SELECT 1 FROM inbox q WHERE q.reminded_by = r.id AND q.owes = ?1)",
        )?
        .query_map([OWES_NOTHING], |r| r.get(0))?
        .collect::<Result<Vec<String>, _>>()?;
    take_back_reminders(tx, &stale)
}

/// Entry `id` was given to its agent, in the transaction that keeps that. Where it is a
/// reminder, the agent has had it of the messages it names, and of no other: its next turn's
/// end says whether it replied.
pub(super) fn reminder_given(tx: &Connection, id: &str) -> rusqlite::Result<()> {
    tx.prepare_cached(&format!("UPDATE inbox SET owes = {REMINDER_GIVEN} WHERE reminded_by = ?1 AND owes = {REMINDED}"))?.execute([id])?;
    Ok(())
}

/// `agent`'s last `words` kept in the place of a reply to `of`, as of its turn's end `at`.
/// Their id.
fn stand_in(tx: &Connection, agent: &super::StoredAgent, of: &OwedReply, words: &str, at: i64) -> rusqlite::Result<String> {
    let id = super::new_id();
    tx.execute(
        "INSERT INTO replies(id, tree_id, agent_handle, agent_id, person, reply_to, thread, body, created_at, last_words) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1)",
        params![id, agent.manifest.tree_id, agent.manifest.handle, agent.agent_id, of.person, of.id, of.thread, words, at],
    )?;
    Ok(id)
}

/// An answer can arrive through `oa reply` before a hook or the terminal
/// takes the message. Keep any pending handoff intact. If it fails, the
/// reply time takes the place of the provisional delivery time.
pub(super) fn consume_answered(tx: &Connection, id: &str, writer: &str, at: i64) -> Result<(), DbError> {
    let columns = super::INBOX_COLUMNS;
    let mut find = tx.prepare_cached(&format!("SELECT {columns} FROM inbox WHERE id = ?1 AND consumed_at IS NULL AND (delivered_at IS NULL OR handing = 1) AND {IS_MESSAGE}"))?;
    let Some(item) = find.query_row([id], |r| super::inbox_row(r, super::unknown_sender)).optional()? else { return Ok(()) };
    super::still_there(tx, &item.tree_id, &item.agent_handle, writer)?;
    // A reply cannot run a person's command. Only the typed route can.
    if item.body.starts_with('/') && crate::engine::deliver::given_as_command(&item, super::read_agent(tx, &item.tree_id, &item.agent_handle)?.manifest.cli) {
        return Ok(());
    }
    tx.prepare_cached("UPDATE inbox SET consumed_at = ?2, delivered_at = COALESCE(delivered_at, ?2) WHERE id = ?1")?.execute(params![id, at])?;
    Ok(())
}

/// An older daemon could keep an answer and leave the original queued.
/// Read each pending thread once, including replies from removed agents.
/// Without a forced index, a new database can scan the entire inbox.
fn older_answers(c: &Connection) -> rusqlite::Result<Vec<(String, String, i64)>> {
    let mut find = c.prepare(
        "WITH pending AS MATERIALIZED (
             SELECT q.id, a.agent_id, COALESCE(q.thread, q.id) AS thread
             FROM inbox q INDEXED BY idx_inbox_pending
             JOIN agents a ON a.tree_id = q.tree_id AND a.handle = q.agent_handle AND a.pruned = 0
             WHERE q.consumed_at IS NULL AND (q.delivered_at IS NULL OR q.handing = 1) AND q.kind = 'message'
         ), answers AS (
             SELECT reply_to, agent_id AS writer, thread, created_at FROM replies WHERE last_words = 0 AND thread IN (SELECT thread FROM pending)
             UNION ALL SELECT reply_to, writer, thread, created_at FROM inbox WHERE writer IS NOT NULL AND thread IN (SELECT thread FROM pending)
             UNION ALL SELECT reply_to, writer, thread, created_at FROM left_messages WHERE last_words = 0 AND thread IN (SELECT thread FROM pending)
         )
         SELECT p.id, p.agent_id, MIN(r.created_at) FROM answers r
         JOIN pending p ON p.id = r.reply_to AND p.agent_id = r.writer AND p.thread = r.thread
         GROUP BY p.id",
    )?;
    find.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?.collect()
}

impl Db {
    /// As the daemon starts, before it answers: what an earlier build wrote since this one last
    /// ran, or before it ever did. Each entry's person, or the agent that wrote it where that
    /// is known; it owes nothing. One who gave that build no name is `account`, the account's
    /// own person. And the replies of the agents that build removed are kept as what they left.
    pub fn take_in_older(&self, account: &str) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let older = |c: &Connection| c.prepare("SELECT 1 FROM inbox WHERE owes IS NULL LIMIT 1")?.exists([]);
        let gone = "NOT EXISTS (SELECT 1 FROM agents a WHERE a.agent_id = replies.agent_id AND a.pruned = 0)";
        let left = |c: &Connection| c.prepare(&format!("SELECT 1 FROM replies WHERE {gone} LIMIT 1"))?.exists([]);
        let answers = older_answers(&c)?;
        if answers.is_empty() && !older(&c)? && !left(&c)? {
            return Ok(());
        }
        let tx = write_tx(&c)?;
        for (id, writer, at) in answers {
            consume_answered(&tx, &id, &writer, at)?;
        }
        // (Read as JSON only where it is: a `CASE` goes no further than it has to.)
        let of = |kinds: &str, what: &str| {
            format!("CASE WHEN {IS_MESSAGE} THEN CASE WHEN json_valid(envelope_json) THEN CASE WHEN json_extract(envelope_json, '$.envelope') IN ({kinds}) THEN {what} END END END")
        };
        let person = of("'human'", "CASE json_extract(envelope_json, '$.user.handle') WHEN 'operator' THEN ?1 ELSE json_extract(envelope_json, '$.user.handle') END");
        let writer = of(
            "'peer', 'relayed'",
            &format!(
                "(SELECT a.agent_id FROM agents a WHERE a.tree_id = COALESCE(json_extract(envelope_json, '$.sender_tree'), inbox.tree_id)
                     AND a.handle = COALESCE(json_extract(envelope_json, '$.sender_agent'), json_extract(envelope_json, '$.via_agent')) AND a.pruned = 0 AND {})",
                made_before("a.agent_id", "inbox.id")
            ),
        );
        tx.execute(&format!("UPDATE inbox SET owes = {OWES_NOTHING}, person = {person}, writer = {writer} WHERE owes IS NULL"), params![account])?;
        leave_replies(&tx, gone, &[])?;
        tx.commit()?;
        Ok(())
    }

    /// The messages whose id begins with `prefix`: at most `most`, a person's messages, agents'
    /// and replies alike, whoever may see them. Not the last words that stand in for a reply,
    /// unless `stand_ins`.
    pub fn messages_named(&self, prefix: &str, most: usize, stand_ins: bool) -> Result<Vec<Kept>, DbError> {
        if prefix.is_empty() {
            return Ok(Vec::new());
        }
        let c = self.read_conn();
        let (end, most) = (after(prefix), most as i64);
        let mut found = c
            .prepare_cached(&format!("SELECT {ENTRY} FROM inbox WHERE id >= ?1 AND id < ?2 AND {IS_MESSAGE} ORDER BY id LIMIT ?3"))?
            .query_map(params![prefix, end, most], entry)?
            .collect::<Result<Vec<_>, _>>()?;
        found.extend(
            c.prepare_cached(&format!("SELECT {REPLY}, {NEW} FROM replies r WHERE r.id >= ?2 AND r.id < ?3 AND r.last_words <= ?5 ORDER BY r.id LIMIT ?4"))?
                .query_map(params!["", prefix, end, most, stand_ins], reply)?
                .collect::<Result<Vec<_>, _>>()?,
        );
        found.extend(
            c.prepare_cached(&format!("SELECT {LEFT}, {NEW} FROM left_messages r WHERE r.id >= ?2 AND r.id < ?3 AND r.last_words <= ?5 ORDER BY r.id LIMIT ?4"))?
                .query_map(params!["", prefix, end, most, stand_ins], left)?
                .collect::<Result<Vec<_>, _>>()?,
        );
        Ok(found)
    }

    /// The messages of the conversations that begin with `roots`, each conversation in the
    /// order written and the conversations in the order they began, with what is new to
    /// `person` among them. (The id of its first message says when one began, also once the
    /// project's retention has taken that message.)
    pub fn conversations(&self, roots: &[String], person: &str) -> Result<Vec<Kept>, DbError> {
        if roots.is_empty() {
            return Ok(Vec::new());
        }
        let c = self.read_conn();
        let of = serde_json::to_string(roots)?;
        // (By id or by thread, each by its own index.)
        let mut all = c
            .prepare_cached(&format!(
                "SELECT {ENTRY} FROM inbox WHERE id IN (SELECT value FROM json_each(?1)) AND thread IS NULL AND {IS_MESSAGE}
                 UNION ALL SELECT {ENTRY} FROM inbox WHERE thread IN (SELECT value FROM json_each(?1)) AND {IS_MESSAGE}"
            ))?
            .query_map(params![of], entry)?
            .collect::<Result<Vec<_>, _>>()?;
        let in_them = "r.thread IN (SELECT value FROM json_each(?2))";
        all.extend(c.prepare_cached(&format!("SELECT {REPLY}, {NEW} FROM replies r WHERE {in_them}"))?.query_map(params![person, of], reply)?.collect::<Result<Vec<_>, _>>()?);
        all.extend(c.prepare_cached(&format!("SELECT {LEFT}, {NEW} FROM left_messages r WHERE {in_them}"))?.query_map(params![person, of], left)?.collect::<Result<Vec<_>, _>>()?);
        all.sort_by(|a, b| (&a.thread, a.at, &a.id).cmp(&(&b.thread, b.at, &b.id)));
        Ok(all)
    }

    /// The conversations people have had with an agent: the ids they began with, the newest
    /// `most`, or the newest that began before conversation `before`; and whether there are
    /// older ones. Agent `agent_id`'s alone: a reply of an agent of that name before it isn't
    /// this one's, as its mail isn't.
    pub fn conversations_with(&self, tree_id: &str, handle: &str, agent_id: &str, before: Option<&str>, most: usize) -> Result<(Vec<String>, bool), DbError> {
        let mut roots = self
            .read_conn()
            .prepare_cached(
                "SELECT root FROM (
                     SELECT COALESCE(thread, id) AS root FROM inbox WHERE tree_id = ?1 AND agent_handle = ?2 AND person IS NOT NULL
                     UNION SELECT thread FROM replies WHERE tree_id = ?1 AND agent_handle = ?2 AND agent_id = ?3
                 ) WHERE ?4 IS NULL OR root < ?4 ORDER BY root DESC LIMIT ?5",
            )?
            .query_map(params![tree_id, handle, agent_id, before, most as i64 + 1], |r| r.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        let more = roots.len() > most;
        roots.truncate(most);
        Ok((roots, more))
    }

    /// Keeps `agent`'s reply to `to`, a person's message or one of a conversation with them,
    /// and the event `told` makes of it, by its id: both or neither, and neither where `agent`
    /// has been removed since it asked ([`DbError::AgentLeft`]). It settles what the agent owes
    /// for that message and those before it in the conversation, and takes the place of the
    /// last words that stood in for it. The daemon's reminder of one of them, if it is still on
    /// its way, is taken back.
    pub fn keep_reply(&self, agent: &super::StoredAgent, person: &str, to: &Kept, body: &str, told: impl FnOnce(&str) -> super::NewEvent) -> Result<(String, olo_armada_proto::ArmadaEvent), DbError> {
        let id = super::new_id();
        let ev = {
            let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            let tx = write_tx(&c)?;
            super::still_there(&tx, &to.tree_id, &to.handle, &agent.agent_id)?;
            let reminders = tx
                .prepare_cached(
                    "SELECT DISTINCT reminded_by FROM inbox WHERE tree_id = ?1 AND agent_handle = ?2 AND owes = ?3 AND COALESCE(thread, id) = ?4 AND created_at <= ?5 AND reminded_by IS NOT NULL",
                )?
                .query_map(params![to.tree_id, to.handle, REMINDED, to.thread, to.at], |r| r.get(0))?
                .collect::<Result<Vec<String>, _>>()?;
            tx.execute(
                "UPDATE inbox SET owes = ?5 WHERE tree_id = ?1 AND agent_handle = ?2 AND owes > 0 AND COALESCE(thread, id) = ?3 AND created_at <= ?4",
                params![to.tree_id, to.handle, to.thread, to.at, OWES_NOTHING],
            )?;
            take_back_reminders(&tx, &reminders)?;
            // (Last words a person has written after stay: theirs may answer them.)
            tx.execute(
                "DELETE FROM replies WHERE thread = ?1 AND reply_to = ?2 AND last_words = 1
                     AND NOT EXISTS (SELECT 1 FROM inbox p WHERE p.thread = ?1 AND p.person IS NOT NULL AND p.id > replies.id)",
                params![to.thread, to.id],
            )?;
            let at = now_ms();
            consume_answered(&tx, &to.id, &agent.agent_id, at)?;
            tx.execute(
                "INSERT INTO replies(id, tree_id, agent_handle, agent_id, person, reply_to, thread, body, created_at) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![id, to.tree_id, to.handle, agent.agent_id, person, to.id, to.thread, body, at],
            )?;
            let ev = Self::write_new_event(&tx, told(&id))?;
            tx.commit()?;
            ev
        };
        self.bump_inbox_gen();
        self.event_appended(&ev);
        Ok((id, ev))
    }

    /// The people's messages `handle` was given and owes a reply to, as its turn is seen to
    /// end: those it hasn't been reminded of, and those it was given the reminder of before.
    pub fn owed_replies(&self, tree_id: &str, handle: &str) -> Result<Vec<OwedReply>, DbError> {
        Ok(self
            .read_conn()
            .prepare_cached(
                "SELECT id, COALESCE(thread, id), COALESCE(person, ''), body, owes FROM inbox
                 WHERE tree_id = ?1 AND agent_handle = ?2 AND owes > 0 AND (owes <> ?3 OR EXISTS (SELECT 1 FROM inbox r WHERE r.id = inbox.reminded_by AND r.delivered_at IS NULL AND r.handing = 0))
                     AND delivered_at IS NOT NULL AND handing = 0 ORDER BY created_at, rowid",
            )?
            .query_map(params![tree_id, handle, REMINDED], |r| Ok(OwedReply { id: r.get(0)?, thread: r.get(1)?, person: r.get(2)?, body: r.get(3)?, reminded: r.get::<_, i64>(4)? == REMINDER_GIVEN }))?
            .collect::<Result<Vec<_>, _>>()?)
    }

    /// `agent`'s turn has ended with `owed` ([`Self::owed_replies`], as the end was first seen)
    /// still owed: those replied to since are left out. One it was reminded of before gets
    /// `last_words` in its reply's place (none: nothing), and is owed no more. The others are
    /// named by one reminder, in the words `remind` makes, which is kept for it in `envelope`:
    /// in place of one still on its way. All of it or nothing, and nothing where the agent has
    /// been removed since. The reminder, and what it is owed no more, for words that come late
    /// ([`Self::words_came`]).
    pub fn settle_turn(
        &self,
        agent: &super::StoredAgent,
        owed: &[OwedReply],
        last_words: &str,
        envelope: &MessageEnvelope,
        remind: impl FnOnce(&[OwedReply]) -> Option<String>,
    ) -> Result<(Option<olo_armada_proto::InboxItem>, Vec<StoodIn>), DbError> {
        let (tree, handle) = (agent.manifest.tree_id.as_str(), agent.manifest.handle.as_str());
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = write_tx(&c)?;
        super::still_there(&tx, tree, handle, &agent.agent_id)?;
        let on_their_way = tx
            .prepare_cached("SELECT id FROM inbox WHERE tree_id = ?1 AND agent_handle = ?2 AND kind = 'reply_unanswered' AND delivered_at IS NULL")?
            .query_map(params![tree, handle], |r| r.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        take_back_reminders(&tx, &on_their_way)?;
        let mut still = Vec::with_capacity(owed.len());
        for one in owed {
            let owes: Option<Option<i64>> = tx.prepare_cached("SELECT owes FROM inbox WHERE id = ?1")?.query_row(params![one.id], |r| r.get(0)).optional()?;
            if owes.flatten() == Some(if one.reminded { REMINDER_GIVEN } else { OWES }) {
                still.push(one.clone());
            }
        }
        let (before, due): (Vec<OwedReply>, Vec<OwedReply>) = still.into_iter().partition(|o| o.reminded);
        let ended_at = now_ms();
        let mut stood_in = Vec::with_capacity(before.len());
        for of in before {
            tx.prepare_cached("UPDATE inbox SET owes = ?2 WHERE id = ?1")?.execute(params![of.id, OWES_NOTHING])?;
            let words = if last_words.trim().is_empty() { None } else { Some(stand_in(&tx, agent, &of, last_words, ended_at)?) };
            stood_in.push(StoodIn { of, words, ended_at });
        }
        let words = if due.is_empty() { None } else { remind(&due) };
        let reminder = match words {
            Some(words) => {
                let item = Self::add_entry_in(&tx, tree, handle, &words, envelope, false, olo_armada_proto::InboxKind::ReplyUnanswered, None, &super::EntryOf::default())?;
                for one in &due {
                    tx.prepare_cached("UPDATE inbox SET owes = ?2, reminded_by = ?3 WHERE id = ?1")?.execute(params![one.id, REMINDED, item.id])?;
                }
                Some(item)
            }
            None => None,
        };
        tx.commit()?;
        drop(c);
        self.bump_inbox_gen();
        Ok((reminder, stood_in))
    }

    /// The last words of the turn that ended with `stood_in` ([`Self::settle_turn`]) are
    /// `words`, in its record only now: where what stood in for a reply still does, it says
    /// them, and where the turn had no words they stand there, unless a reply has come since.
    /// What a person wrote meanwhile stays, after them. How many say them.
    pub fn words_came(&self, agent: &super::StoredAgent, stood_in: &mut [StoodIn], words: &str) -> Result<usize, DbError> {
        if stood_in.is_empty() || words.trim().is_empty() {
            return Ok(0);
        }
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = write_tx(&c)?;
        super::still_there(&tx, &agent.manifest.tree_id, &agent.manifest.handle, &agent.agent_id)?;
        let (mut say, mut new) = (0, Vec::new());
        // (Of the messages a reply settles, `keep_reply`'s: the one answered and those of its
        // conversation before it.)
        let replied = "SELECT 1 FROM replies r JOIN inbox of ON of.id = r.reply_to WHERE r.thread = ?1 AND r.agent_id = ?3 AND r.last_words = 0
             AND of.created_at >= (SELECT created_at FROM inbox WHERE id = ?2)";
        for (at, StoodIn { of, words: stand, ended_at }) in stood_in.iter().enumerate() {
            // (What stood there and a person has written after stays beside the reply, as they
            // read it.)
            if tx.prepare_cached(replied)?.exists(params![of.thread, of.id, agent.agent_id])? {
                continue;
            }
            match stand {
                Some(stand) => say += tx.execute("UPDATE replies SET body = ?2 WHERE id = ?1 AND last_words = 1 AND body <> ?2", params![stand, words])?,
                None => new.push((at, stand_in(&tx, agent, of, words, *ended_at)?)),
            }
        }
        tx.commit()?;
        say += new.len();
        for (at, id) in new {
            stood_in[at].words = Some(id);
        }
        Ok(say)
    }

    /// Whether `handle` still owes a reply for any message, given or on its way to it.
    pub fn owes_replies(&self, tree_id: &str, handle: &str) -> Result<bool, DbError> {
        Ok(self.read_conn().prepare_cached("SELECT 1 FROM inbox WHERE tree_id = ?1 AND agent_handle = ?2 AND owes > 0 LIMIT 1")?.exists(params![tree_id, handle])?)
    }

    /// The agents at the two ends of the messages events `seqs` say, by id
    /// ([`Kept::ends`]): the one an event is of, and the one that wrote its message. The same
    /// before [`Self::fill_messages_step`] has read an event as after.
    pub fn message_ends(&self, seqs: &[u64]) -> Result<std::collections::HashMap<u64, [Option<String>; 2]>, DbError> {
        if seqs.is_empty() {
            return Ok(Default::default());
        }
        let c = self.read_conn();
        // (What people wrote has no agent for its writer, and nothing more of it is read.)
        let mut stmt = c.prepare_cached(&format!(
            "SELECT seq, agent_id, act_by_id, tree_id, kind, CASE WHEN act_by_id IS NULL AND act IS NOT '{}' THEN payload_json END FROM events WHERE seq IN (SELECT value FROM json_each(?1))",
            act::PEOPLE
        ))?;
        let mut rows = stmt.query(params![serde_json::to_string(seqs)?])?;
        let mut ends = std::collections::HashMap::new();
        while let Some(r) = rows.next()? {
            let (of, mut by): (Option<String>, Option<String>) = (r.get(1)?, r.get(2)?);
            if let (Some(payload), Ok(kind)) = (r.get::<_, Option<String>>(5)?, serde_json::from_str(&r.get::<_, String>(4)?)) {
                by = said_by(&c, &r.get::<_, String>(3)?, of.as_deref(), kind, &serde_json::from_str(&payload).unwrap_or_default())?;
            }
            ends.insert(r.get::<_, i64>(0)? as u64, [of, by]);
        }
        Ok(ends)
    }

    /// Of events `seqs`, listed among what people did, those that say a message. By what they
    /// say: an earlier build keyed them by the name of the agent they were to, and
    /// [`Self::fill_messages_step`] can key one again between a list's read and this one.
    pub fn messages_among(&self, seqs: &[u64]) -> Result<std::collections::HashSet<u64>, DbError> {
        if seqs.is_empty() {
            return Ok(Default::default());
        }
        let c = self.read_conn();
        let mut found = std::collections::HashSet::new();
        let mut stmt = c.prepare_cached("SELECT seq, kind, payload_json FROM events WHERE seq IN (SELECT value FROM json_each(?1)) AND kind IN ('\"peer_message\"', '\"relayed_message\"')")?;
        let mut rows = stmt.query(params![serde_json::to_string(seqs)?])?;
        while let Some(r) = rows.next()? {
            let (seq, kind, payload): (i64, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
            if olo_armada_proto::activity::says_message(serde_json::from_str(&kind)?, &serde_json::from_str(&payload).unwrap_or_default()) {
                found.insert(seq as u64);
            }
        }
        Ok(found)
    }

    /// The ids of the agents that wrote messages `ids`, by message: none for a person's, and
    /// for one whose writer isn't known.
    pub fn writers_of(&self, ids: &[&str]) -> Result<std::collections::HashMap<String, String>, DbError> {
        if ids.is_empty() {
            return Ok(Default::default());
        }
        let of = |table: &str| format!("SELECT id, writer FROM {table} WHERE id IN (SELECT value FROM json_each(?1)) AND writer IS NOT NULL");
        Ok(self
            .read_conn()
            .prepare_cached(&format!("{} UNION ALL {}", of("inbox"), of("left_messages")))?
            .query_map(params![serde_json::to_string(ids)?], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?)
    }

    /// The id of the agent whose queue entry `id` is in: none where that agent has been
    /// removed, whatever agent has its name now.
    pub fn agent_with_entry(&self, id: &str) -> Result<Option<String>, DbError> {
        Ok(self
            .read_conn()
            .prepare_cached("SELECT a.agent_id FROM inbox i JOIN agents a ON a.tree_id = i.tree_id AND a.handle = i.agent_handle AND a.pruned = 0 WHERE i.id = ?1")?
            .query_row([id], |r| r.get(0))
            .optional()?)
    }

    /// How many messages of people and agents `handle` has not been given.
    pub fn messages_not_given(&self, tree_id: &str, handle: &str) -> Result<u64, DbError> {
        let sql = format!("SELECT COUNT(*) FROM inbox WHERE tree_id = ?1 AND agent_handle = ?2 AND consumed_at IS NULL AND (delivered_at IS NULL OR handing = 1) AND {IS_MESSAGE}");
        Ok(self.read_conn().prepare_cached(&sql)?.query_row(params![tree_id, handle], |r| r.get::<_, i64>(0))?.max(0) as u64)
    }

    /// The newest `limit` messages of `tree_id`, people's, replies to them and agents' to each
    /// other, newest first, with `person`'s marks. Each kind by its own key's index, whatever
    /// else the project has done.
    pub fn messages_listed(&self, tree_id: &str, person: &str, limit: usize) -> Result<Vec<super::ActRow>, DbError> {
        let one = |of: String| {
            format!(
                "SELECT * FROM (SELECT {}, CASE WHEN e.act = '{}' THEN e.act_by END FROM events e LEFT JOIN activity_marks m ON m.seq = e.seq AND m.person = ?2
                 WHERE e.tree_id = ?1 AND {of} ORDER BY e.seq DESC LIMIT ?3)",
                super::ACT_COLS,
                act::MESSAGE
            )
        };
        let replies = act::REPLY_TO;
        let sql = [
            one(format!("e.act_key = '{}'", act::AGENTS_MESSAGES)),
            one(format!("e.act_key = '{}'", act::PERSONS_MESSAGE)),
            // (Whoever is answered: from "reply:" to the first key after every one that begins so.)
            one(format!("e.act_key >= '{replies}' AND e.act_key < '{};'", replies.trim_end_matches(':'))),
        ]
        .join(" UNION ALL ");
        let c = self.read_conn();
        let mut rows = c.prepare_cached(&sql)?.query_map(params![tree_id, person, limit as i64], |r| Ok(super::ActRow { sender: r.get(8)?, ..super::act_row(r)? }))?.collect::<Result<Vec<_>, _>>()?;
        rows.sort_by_key(|r| std::cmp::Reverse(r.seq));
        rows.truncate(limit);
        Ok(rows)
    }

    /// How many messages there are between agents of `tree_id` that `person` has not archived.
    /// By their key's index alone.
    pub fn agents_messages_counted(&self, tree_id: &str, person: Option<&str>) -> Result<u32, DbError> {
        let c = self.read_conn();
        let all: i64 = c.prepare_cached("SELECT COUNT(*) FROM events WHERE tree_id = ?1 AND act_key = ?2")?.query_row(params![tree_id, act::AGENTS_MESSAGES], |r| r.get(0))?;
        let gone: i64 = match person {
            None => 0,
            Some(person) => c
                .prepare_cached("SELECT COUNT(*) FROM activity_marks m CROSS JOIN events e ON e.seq = m.seq WHERE m.tree_id = ?1 AND m.person = ?2 AND m.archived = 1 AND e.act_key = ?3")?
                .query_row(params![tree_id, person, act::AGENTS_MESSAGES], |r| r.get(0))?,
        };
        Ok((all - gone).max(0) as u32)
    }

    /// How many messages of `tree_id` agents `ids` have, sent to one of them or written by one
    /// ([`Kept::ends`]): those between agents; and those of people and to them, of the events
    /// before `below`.
    pub fn messages_counted_of(&self, tree_id: &str, ids: &[&str], below: u64) -> Result<(u32, Vec<CountedOf>), DbError> {
        let ids = serde_json::to_string(ids)?;
        let c = self.read_conn();
        let of = "(SELECT value FROM json_each(?2))";
        let between = c
            .prepare_cached(&format!("SELECT COUNT(*) FROM events WHERE tree_id = ?1 AND act_key = '{}' AND (agent_id IN {of} OR act_by_id IN {of})", act::AGENTS_MESSAGES))?
            .query_row(params![tree_id, ids], |r| r.get(0))?;
        let (wrote, replies) = (act::PERSONS_MESSAGE, act::REPLY_TO);
        let older = c
            .prepare_cached(&format!(
                "SELECT act_key = '{wrote}', COALESCE(CASE WHEN act_key = '{wrote}' THEN json_extract(payload_json, '$.by_person') ELSE handle END, ''), COUNT(*) FROM events
                 WHERE agent_id IN {of} AND seq < ?3 AND tree_id = ?1 AND (act_key = '{wrote}' OR (act_key >= '{replies}' AND act_key < '{};')) GROUP BY 1, 2",
                replies.trim_end_matches(':')
            ))?
            .query_map(params![tree_id, ids, below.min(i64::MAX as u64) as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        Ok((between, older))
    }

    /// How many events are still to be read for the messages among them ([`Self::fill_messages_step`]).
    pub fn messages_to_read(&self) -> Result<i64, DbError> {
        Ok(super::spanned(&todo(&self.read_conn())?))
    }

    /// One step of making the messages written by an earlier build ones that Activity lists as
    /// such and that know their event: the next `batch` events of the newest range still to
    /// do, in one transaction with where it stands. Whether more is left, and how many this
    /// one changed (none, where only this build has written).
    pub fn fill_messages_step(&self, batch: u64) -> Result<(bool, usize), DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = write_tx(&c)?;
        let mut left = todo(&tx)?;
        let Some(&(lo, hi)) = left.first() else { return Ok((false, 0)) };
        let from = (hi - batch.max(1) as i64 + 1).max(lo);
        let mut changed = 0;
        type Raw = (i64, i64, String, Option<String>, Option<String>, String, String, String, Option<String>, Option<String>);
        let raw: Vec<Raw> = tx
            .prepare_cached(&format!(
                "SELECT seq, ts, tree_id, agent_id, handle, kind, summary, payload_json, last_message, act FROM events
                 WHERE seq BETWEEN ?1 AND ?2 AND kind IN ('\"peer_message\"', '\"relayed_message\"') AND (act IS NULL OR (act = '{}' AND act_key <> '{}') OR (act = '{}' AND act_by IS NULL))",
                act::PEOPLE,
                act::PERSONS_MESSAGE,
                act::MESSAGE
            ))?
            .query_map(params![from, hi], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?)))?
            .collect::<Result<_, _>>()?;
        for (seq, ts, tree_id, agent_id, handle, kind, summary, payload, last_message, was) in raw {
            let Ok(kind) = serde_json::from_str(&kind) else { continue };
            let payload: serde_json::Value = serde_json::from_str(&payload).unwrap_or(serde_json::Value::Null);
            let Some((what, key)) = olo_armada_proto::activity::activity_of(kind, handle.as_deref(), &payload) else { continue };
            // (A press on a pin is what a person did, and no message.)
            if key != act::PERSONS_MESSAGE && key != act::AGENTS_MESSAGES {
                continue;
            }
            let sender = if what == act::MESSAGE { super::message_sender(&tree_id, &payload) } else { None };
            // (One whose sender isn't known is read each time, and is as it was.)
            changed += usize::from(was.as_deref() != Some(act::MESSAGE) || sender.is_some());
            tx.prepare_cached("UPDATE events SET act = ?2, act_key = ?3, act_by = ?4 WHERE seq = ?1")?.execute(params![seq, what, key, sender])?;
            let ev = olo_armada_proto::ArmadaEvent { seq: seq as u64, ts, tree_id, agent_id, handle, kind, summary, payload, last_message };
            message_said(&tx, seq, &ev.tree_id, ev.agent_id.as_deref(), ev.kind, &ev.payload)?;
            let (who, words) = crate::engine::activity::search_text(&ev, what, &key, None);
            tx.prepare_cached("INSERT INTO activity_text(seq, tree_id, who, who_key, words) VALUES(?1, ?2, ?3, ?4, ?5) ON CONFLICT(seq) DO NOTHING")?.execute(params![
                seq,
                ev.tree_id,
                who,
                who.to_lowercase(),
                words
            ])?;
        }
        if from <= lo {
            left.remove(0);
        } else {
            left[0].1 = from - 1;
        }
        keep_todo(&tx, &left)?;
        tx.commit()?;
        drop(c);
        // (A person's older messages are counted apart from the rest of what they did.)
        if left.is_empty() {
            self.forget_older(0, |_, _| true);
        }
        Ok((!left.is_empty(), changed))
    }
}

/// `daemon_meta`'s keys for that: the ranges of events still to be read, newest first, as
/// JSON; and the newest event there was as a build that writes messages so last opened the
/// store. What came between it and the next opening may be an earlier build's, run meanwhile.
const TODO: &str = "messages_todo";
const CHECKED: &str = "messages_checked";

fn todo(c: &Connection) -> rusqlite::Result<Vec<(i64, i64)>> {
    let kept: Option<String> = c.query_row("SELECT value FROM daemon_meta WHERE key = ?1", params![TODO], |r| r.get(0)).optional()?;
    Ok(kept.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default())
}

fn keep_meta(c: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    c.execute("INSERT INTO daemon_meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value", params![key, value])?;
    Ok(())
}

fn keep_todo(c: &Connection, left: &[(i64, i64)]) -> Result<(), DbError> {
    Ok(keep_meta(c, TODO, &serde_json::to_string(left)?)?)
}

/// As the store is opened, once its events have their Activity columns: which of them are to
/// be read for messages.
pub(super) fn init_messages(c: &Connection) -> Result<(), DbError> {
    let tx = write_tx(c)?;
    let checked: Option<String> = tx.query_row("SELECT value FROM daemon_meta WHERE key = ?1", params![CHECKED], |r| r.get(0)).optional()?;
    // (Each its own query: as one, SQLite reads a whole index for them.)
    let first: Option<i64> = tx.query_row("SELECT MIN(seq) FROM events", [], |r| r.get(0))?;
    let last: Option<i64> = tx.query_row("SELECT MAX(seq) FROM events", [], |r| r.get(0))?;
    let mut left = todo(&tx)?;
    if let (Some(first), Some(last)) = (first, last) {
        let from = checked.and_then(|v| v.parse::<i64>().ok()).map_or(first, |c| c + 1).max(first);
        if from <= last {
            left.insert(0, (from, last));
        }
    }
    keep_meta(&tx, CHECKED, &last.unwrap_or(0).to_string())?;
    keep_todo(&tx, &left)?;
    tx.commit()?;
    Ok(())
}
