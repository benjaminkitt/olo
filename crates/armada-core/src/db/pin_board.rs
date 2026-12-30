//! What Agent Pins' board and comments keep beside the pins (#208, #186): a project's bands,
//! each person's own folds, and each pin's thread, with its comments, where each went and how
//! far each reader has read. Kept apart from a pin's own record, so `oa pin data` and a pin set
//! again leave them as they are; a pin removed takes its own with it.

use std::collections::{BTreeMap, BTreeSet};

use olo_armada_proto::PinInfo;
use olo_armada_proto::pin_board::{PinBand, PinComment, PinReceipt, PinResolved, PinThread, PinThreadEntry, PinThreadFull, RESOLVED_BAND, Reader, ReceiptState};
use rusqlite::{Connection, OptionalExtension, ParamsFromIter, params, params_from_iter};

use super::{Db, DbError};

/// The tables, made where they aren't (a store from any earlier release has none of them, and
/// its pins read with no band, standard emphasis, no hue and no thread).
pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS pin_bands (
        tree_id TEXT NOT NULL,
        name TEXT NOT NULL,
        position INTEGER NOT NULL,
        folded INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (tree_id, name)
    );
    CREATE TABLE IF NOT EXISTS pin_person_folds (
        tree_id TEXT NOT NULL,
        pin TEXT NOT NULL,
        person TEXT NOT NULL,
        id TEXT NOT NULL,
        folded INTEGER NOT NULL,
        PRIMARY KEY (tree_id, pin, person, id)
    );
    CREATE TABLE IF NOT EXISTS pin_threads (
        tree_id TEXT NOT NULL,
        pin TEXT NOT NULL,
        resolved_at INTEGER,
        resolved_by TEXT,
        PRIMARY KEY (tree_id, pin)
    );
    CREATE TABLE IF NOT EXISTS pin_comments (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        tree_id TEXT NOT NULL,
        pin TEXT NOT NULL,
        author TEXT NOT NULL,
        agent_id TEXT,
        role TEXT NOT NULL,
        body TEXT NOT NULL,
        at INTEGER NOT NULL,
        edited_at INTEGER,
        deleted_at INTEGER,
        rev INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX IF NOT EXISTS idx_pin_comments ON pin_comments(tree_id, pin, id);
    CREATE TABLE IF NOT EXISTS pin_comment_receipts (
        comment INTEGER NOT NULL,
        tree_id TEXT NOT NULL,
        pin TEXT NOT NULL,
        recipient TEXT NOT NULL,
        msg_id TEXT,
        why TEXT,
        delivered_at INTEGER,
        PRIMARY KEY (comment, recipient)
    );
    CREATE INDEX IF NOT EXISTS idx_pin_comment_receipts ON pin_comment_receipts(tree_id, pin);
    CREATE INDEX IF NOT EXISTS idx_pin_comment_receipts_entry ON pin_comment_receipts(msg_id) WHERE msg_id IS NOT NULL;
    CREATE TABLE IF NOT EXISTS pin_comment_seen (
        tree_id TEXT NOT NULL,
        pin TEXT NOT NULL,
        reader TEXT NOT NULL,
        last INTEGER NOT NULL,
        PRIMARY KEY (tree_id, pin, reader)
    );
";

/// Older comments and read marks named agents by handle alone. Use the
/// timestamp in the agent's UUIDv7. Changes in the same millisecond
/// cannot establish which agent held the handle.
pub(super) fn init(c: &Connection) -> rusqlite::Result<()> {
    c.execute_batch(SCHEMA)?;
    if c.prepare("SELECT 1 FROM pragma_table_info('pin_comments') WHERE name = 'agent_id'")?.exists([])? {
        return Ok(());
    }
    let tx = super::write_tx(c)?;
    tx.execute_batch(
        "ALTER TABLE pin_comments ADD COLUMN agent_id TEXT;
         UPDATE pin_comments SET agent_id = (
             SELECT agent_id FROM agents a WHERE a.tree_id = pin_comments.tree_id AND a.handle = pin_comments.author AND a.pruned = 0
             AND substr(a.agent_id, 15, 1) = '7' AND substr(replace(a.agent_id, '-', ''), 1, 12) < printf('%012x', pin_comments.at)
         ) WHERE role != 'person';
         UPDATE pin_comments SET author = author || '@' || id WHERE role != 'person' AND agent_id IS NULL;
         UPDATE pin_comment_seen SET reader = COALESCE((
             SELECT 'agent-id:' || a.agent_id FROM agents a JOIN pin_comments c ON c.id = pin_comment_seen.last
             WHERE a.tree_id = pin_comment_seen.tree_id AND a.handle = substr(pin_comment_seen.reader, 7) AND a.pruned = 0
             AND substr(a.agent_id, 15, 1) = '7' AND substr(replace(a.agent_id, '-', ''), 1, 12) < printf('%012x', c.at)
         ), 'former:' || reader) WHERE reader GLOB 'agent:*';",
    )?;
    tx.commit()
}

/// An agent handle cannot contain @. Keep the original handle readable
/// while distinguishing its author on clients that compare names alone.
pub(super) fn agent_left(c: &Connection, tree: &str, id: &str) -> rusqlite::Result<()> {
    c.execute("UPDATE pin_comments SET author = author || '@' || substr(agent_id, -8) WHERE tree_id = ?1 AND agent_id = ?2", params![tree, id])?;
    c.execute("DELETE FROM pin_comment_seen WHERE tree_id = ?1 AND reader = 'agent-id:' || ?2", params![tree, id])?;
    Ok(())
}

/// The tables whose rows name a project: an id any of them holds is never a new project's.
pub(super) const OF_PROJECTS: [&str; 5] = ["pin_bands", "pin_person_folds", "pin_threads", "pin_comments", "pin_comment_seen"];

/// The pin a person's folds of bands are kept under: none has an empty name.
const BANDS_PIN: &str = "";

/// One comment as kept: who wrote it on which pin.
#[derive(Clone, Debug)]
pub struct StoredComment {
    pub tree_id: String,
    pub pin: String,
    pub author: Reader,
    pub agent_id: Option<String>,
    pub deleted: bool,
}

/// A pin as it is kept: without what is kept beside it (each person's folds, its thread),
/// which is put on it as it is read ([`fill`]).
pub(super) fn kept_json(pin: &PinInfo) -> Result<String, DbError> {
    let mut value = serde_json::to_value(pin)?;
    if let Some(map) = value.as_object_mut() {
        map.remove("person_folds");
        map.remove("thread");
    }
    Ok(serde_json::to_string(&value)?)
}

/// The rows of `tree_id`'s pins, or of `pin` alone, as a query's WHERE says them, and what it is
/// asked with. (Each its own query: SQLite finds one pin's rows by the pin only where it is told
/// that there is one, and read every row of the project for `?2 IS NULL OR pin = ?2`.)
fn rows_of<'a>(tree_id: &'a str, pin: Option<&'a str>) -> (&'static str, ParamsFromIter<Vec<&'a str>>) {
    let its = if pin.is_some() { "tree_id = ?1 AND pin = ?2" } else { "tree_id = ?1" };
    (its, params_from_iter([Some(tree_id), pin].into_iter().flatten().collect()))
}

/// [`rows_of`] one pin, with those that keep its name as bytes. Such a row can't be read, and is
/// the pin's all the same: its thread isn't given without it, nor is it left when the pin goes.
const ALL_OF_PIN: &str = "tree_id = ?1 AND pin IN (?2, CAST(?2 AS BLOB))";

/// `pins` (all of `tree_id`'s, or `pin` alone) with each person's folds and their threads put on
/// them.
pub(super) fn fill(c: &Connection, tree_id: &str, pin: Option<&str>, pins: &mut [PinInfo]) -> Result<(), DbError> {
    if pins.is_empty() {
        return Ok(());
    }
    let (its, asked) = rows_of(tree_id, pin);
    let mut stmt = c.prepare(&format!("SELECT pin, person, id, folded FROM pin_person_folds WHERE {its} AND pin != ''"))?;
    let folds = stmt.query_map(asked, |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, bool>(3)?)))?;
    let mut by_pin: BTreeMap<String, BTreeMap<String, BTreeMap<String, bool>>> = BTreeMap::new();
    for row in folds {
        let (pin, person, id, folded) = row?;
        by_pin.entry(pin).or_default().entry(person).or_default().insert(id, folded);
    }
    let mut threads = summaries(c, tree_id, pin)?;
    for pin in pins.iter_mut() {
        pin.person_folds = by_pin.remove(&pin.name).unwrap_or_default();
        pin.thread = threads.remove(&pin.name);
    }
    Ok(())
}

/// Each pin's thread of `tree_id` (`pin`: that pin's alone), as its board says it, by pin.
fn summaries(c: &Connection, tree_id: &str, pin: Option<&str>) -> Result<BTreeMap<String, PinThread>, DbError> {
    let mut threads: BTreeMap<String, PinThread> = BTreeMap::new();
    let (its, asked) = rows_of(tree_id, pin);
    let mut stmt = c.prepare(&format!("SELECT pin, id, author, role != 'person', deleted_at IS NOT NULL FROM pin_comments WHERE {its} ORDER BY id"))?;
    for row in stmt.query_map(asked.clone(), |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, bool>(3)?, r.get::<_, bool>(4)?)))? {
        let (pin, id, by, agent, deleted) = row?;
        threads.entry(pin).or_default().comments.push(PinThreadEntry { id: id as u64, by, agent, deleted });
    }
    let mut stmt = c.prepare(&format!("SELECT pin, resolved_at, resolved_by FROM pin_threads WHERE {its} AND resolved_at IS NOT NULL"))?;
    for row in stmt.query_map(asked.clone(), |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<String>>(2)?)))? {
        let (pin, at, by) = row?;
        if let Some(thread) = threads.get_mut(&pin) {
            thread.resolved = Some(PinResolved { by: by.unwrap_or_default(), at });
        }
    }
    let mut stmt = c.prepare(&format!("SELECT pin, reader, last FROM pin_comment_seen WHERE {its}"))?;
    let mut agent_marks = false;
    for row in stmt.query_map(asked.clone(), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))? {
        let (pin, reader, last) = row?;
        if reader.starts_with("former:") {
            continue;
        }
        if reader.starts_with("agent-id:") {
            agent_marks = true;
            continue;
        }
        if let Some(thread) = threads.get_mut(&pin) {
            thread.seen.insert(reader, last as u64);
        }
    }
    // A person's marks can still be read when the agents table is unavailable.
    if agent_marks {
        let mut stmt = c.prepare(&format!(
            "WITH marks AS (SELECT pin, reader, last FROM pin_comment_seen WHERE {its} AND reader GLOB 'agent-id:*')
             SELECT m.pin, a.handle, m.last FROM marks m JOIN agents a ON a.agent_id = substr(m.reader, 10) AND a.tree_id = ?1 AND a.pruned = 0"
        ))?;
        for row in stmt.query_map(asked, |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))? {
            let (pin, handle, last) = row?;
            if let Some(thread) = threads.get_mut(&pin) {
                thread.seen.insert(Reader::Agent(handle).key(), last as u64);
            }
        }
    }
    Ok(threads)
}

/// `pin` kept ([`kept_json`]). Each person's folds of sections its view no longer has go with
/// them, so a section of that id made later starts as it says.
pub(super) fn put_pin(c: &Connection, pin: &PinInfo) -> Result<(), DbError> {
    c.execute(
        "INSERT INTO pins(tree_id, name, pin_json, created_at) VALUES(?1, ?2, ?3, ?4)
         ON CONFLICT(tree_id, name) DO UPDATE SET pin_json = excluded.pin_json",
        params![pin.tree_id, pin.name, kept_json(pin)?, pin.created_at],
    )?;
    let mut stmt = c.prepare_cached("SELECT DISTINCT id FROM pin_person_folds WHERE tree_id = ?1 AND pin = ?2 AND id != ''")?;
    let folded = stmt.query_map(params![pin.tree_id, pin.name], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
    if !folded.is_empty() {
        let there = olo_armada_proto::pin_view::section_ids(&pin.view);
        for id in folded.iter().filter(|id| !there.contains(id)) {
            c.execute("DELETE FROM pin_person_folds WHERE tree_id = ?1 AND pin = ?2 AND id = ?3", params![pin.tree_id, pin.name, id])?;
        }
    }
    Ok(())
}

fn resolve_thread(c: &Connection, tree_id: &str, pin: &str, by: Option<(&str, i64)>) -> Result<(), DbError> {
    let (who, at) = by.map_or((None, None), |(who, at)| (Some(who), Some(at)));
    c.execute("UPDATE pin_threads SET resolved_by = ?3, resolved_at = ?4 WHERE tree_id = ?1 AND pin = ?2", params![tree_id, pin, who, at])?;
    Ok(())
}

/// What a pin removed takes with it. Whether it had a thread, one that couldn't be read too.
pub(super) fn forget_pin(c: &Connection, tree_id: &str, name: &str) -> Result<bool, DbError> {
    // A receipt can identify a comment whose pin name is damaged. Only trust
    // an integer ID in this project, and keep a comment that names another pin.
    let owned = format!(
        "SELECT id FROM pin_comments WHERE {ALL_OF_PIN}
         UNION SELECT id FROM pin_comments WHERE tree_id = ?1 AND typeof(pin) = 'blob'
         AND id IN (SELECT comment FROM pin_comment_receipts WHERE {ALL_OF_PIN} AND typeof(comment) = 'integer')"
    );
    let comments = c.prepare(&owned)?.query_map(params![tree_id, name], |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>()?;
    for id in &comments {
        c.prepare_cached("DELETE FROM pin_comment_receipts WHERE tree_id = ?1 AND comment = ?2")?.execute(params![tree_id, id])?;
        c.prepare_cached("DELETE FROM pin_comments WHERE tree_id = ?1 AND id = ?2")?.execute(params![tree_id, id])?;
    }
    let its_of = |table: &str| c.execute(&format!("DELETE FROM {table} WHERE {ALL_OF_PIN}"), params![tree_id, name]);
    let thread = its_of("pin_threads")? > 0 || !comments.is_empty();
    let receipts = its_of("pin_comment_receipts")?;
    its_of("pin_comment_seen")?;
    its_of("pin_person_folds")?;
    Ok(thread || receipts > 0)
}

/// Verify the stored comment before committing. SQLite returns the
/// updated row before any AFTER triggers can move or remove it.
fn says_its_pin(c: &Connection, id: i64, tree_id: &str, pin: &str) -> Result<(), DbError> {
    let mut query = c.prepare_cached("SELECT 1 FROM pin_comments WHERE id = ?1 AND tree_id = ?2 AND pin = ?3")?;
    if !query.exists(params![id, tree_id, pin])? {
        return Err(DbError::CommentUnread(id as u64));
    }
    Ok(())
}

fn bands_in(c: &Connection, tree_id: &str) -> Result<Vec<PinBand>, DbError> {
    let mut stmt = c.prepare("SELECT name, folded FROM pin_bands WHERE tree_id = ?1 ORDER BY position, name")?;
    let mut bands: Vec<PinBand> = stmt
        .query_map(params![tree_id], |r| Ok(PinBand { name: r.get(0)?, folded: r.get(1)?, folded_by: BTreeMap::new() }))?
        .collect::<Result<_, _>>()?;
    // (Each person's folds of Resolved, which always starts folded, given as a band of that
    // name, last, where anyone has one: it is no band of the project's, and isn't kept as one.)
    let mut resolved = PinBand { name: RESOLVED_BAND.to_owned(), folded: true, folded_by: BTreeMap::new() };
    let mut stmt = c.prepare("SELECT person, id, folded FROM pin_person_folds WHERE tree_id = ?1 AND pin = ''")?;
    for row in stmt.query_map(params![tree_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?)))? {
        let (person, id, folded) = row?;
        if id == RESOLVED_BAND {
            resolved.folded_by.insert(person, folded);
        } else if let Some(band) = bands.iter_mut().find(|b| b.name == id) {
            band.folded_by.insert(person, folded);
        }
    }
    if !resolved.folded_by.is_empty() {
        bands.push(resolved);
    }
    Ok(bands)
}

fn put_bands(c: &Connection, tree_id: &str, bands: &[PinBand]) -> Result<(), DbError> {
    c.execute("DELETE FROM pin_bands WHERE tree_id = ?1", params![tree_id])?;
    for (i, band) in bands.iter().filter(|b| b.name != RESOLVED_BAND).enumerate() {
        c.execute("INSERT INTO pin_bands(tree_id, name, position, folded) VALUES(?1, ?2, ?3, ?4)", params![tree_id, band.name, i as i64, band.folded])?;
    }
    Ok(())
}

/// The pins of `tree_id` in band `band`, each set to `to` (none: no band) and kept.
fn move_band_pins(c: &Connection, tree_id: &str, band: &str, to: Option<&str>) -> Result<(), DbError> {
    let mut stmt = c.prepare("SELECT pin_json FROM pins WHERE tree_id = ?1")?;
    let rows = stmt.query_map(params![tree_id], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
    for json in rows {
        let mut pin = serde_json::from_str::<PinInfo>(&json)?;
        if pin.band.as_deref() == Some(band) {
            pin.band = to.map(str::to_owned);
            c.execute("UPDATE pins SET pin_json = ?3 WHERE tree_id = ?1 AND name = ?2", params![tree_id, pin.name, kept_json(&pin)?])?;
        }
    }
    Ok(())
}

/// Where revision `rev` of comment `id` went for `to`: the entry it goes as, which
/// [`Db::confirm_given`] says was given, or why it couldn't go. Whether it was kept: nothing is
/// for one edited or deleted since. It names the comment's pin itself, so that what was given is
/// known to be on that pin whether or not the comment can be read then.
pub(super) fn put_receipt(c: &Connection, (id, rev): (u64, u64), to: &str, msg_id: Option<&str>, why: Option<&str>) -> Result<bool, DbError> {
    let kept = c.execute(
        "INSERT INTO pin_comment_receipts(comment, tree_id, pin, recipient, msg_id, why)
         SELECT id, tree_id, pin, ?3, ?4, ?5 FROM pin_comments WHERE id = ?1 AND rev = ?2 AND deleted_at IS NULL
         ON CONFLICT(comment, recipient) DO UPDATE SET msg_id = excluded.msg_id, why = excluded.why, delivered_at = NULL",
        params![id as i64, rev as i64, to, msg_id, why],
    )?;
    Ok(kept > 0)
}

/// The receipt of the comment that entry `?1` carried says that it was given (at `?2`, where
/// nothing else says when). Returns the comment, and its pin. (The receipt keeps when for itself:
/// its entry goes with the project's retention, or its agent, before this or after, and it was
/// delivered all the same.)
const RECEIPT_GIVEN: &str = "UPDATE pin_comment_receipts SET delivered_at = COALESCE((SELECT delivered_at FROM inbox WHERE id = ?1), delivered_at, ?2)
    WHERE msg_id = ?1 RETURNING comment, pin";

/// Entry `msg_id` was given by `now`: said on the receipt of the comment it carried
/// ([`RECEIPT_GIVEN`]), whose pin is added to `pins`. The comment says which that is where the
/// receipt can't. One where neither can is named in the daemon's log, and keeps no other back.
pub(super) fn receipt_given(c: &Connection, msg_id: &str, now: i64, pins: &mut BTreeSet<String>) -> Result<(), DbError> {
    let mut stmt = c.prepare_cached(RECEIPT_GIVEN)?;
    let mut given = stmt.query(params![msg_id, now])?;
    while let Some(row) = given.next()? {
        let of_comment = |_| c.query_row("SELECT pin FROM pin_comments WHERE id = ?1", params![row.get::<_, i64>(0)?], |r| r.get(0));
        match row.get(1).or_else(of_comment) {
            Ok(pin) => _ = pins.insert(pin),
            Err(e) => tracing::warn!("a comment on a pin was given ({msg_id}), and which pin's it is can't be read to tell the apps: {e}"),
        }
    }
    Ok(())
}

impl Db {
    /// A project's bands, in their order, with each person's folds of them.
    pub fn pin_bands(&self, tree_id: &str) -> Result<Vec<PinBand>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        bands_in(&c, tree_id)
    }

    /// A band added to `tree_id`'s at `index` of its order (past the end: last). The caller
    /// has checked its name.
    pub fn pin_band_add(&self, tree_id: &str, band: PinBand, index: usize) -> Result<Vec<PinBand>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = super::write_tx(&c)?;
        let mut bands = bands_in(&tx, tree_id)?;
        let end = bands.partition_point(|b| b.name != RESOLVED_BAND);
        bands.insert(index.min(end), band);
        put_bands(&tx, tree_id, &bands)?;
        tx.commit()?;
        Ok(bands)
    }

    /// Band `name` of `tree_id` named `to`: its pins and each person's fold of it with it. (The
    /// bands as they are then, read before it is kept: nothing is, where they can't be.)
    pub fn pin_band_rename(&self, tree_id: &str, name: &str, to: &str) -> Result<Vec<PinBand>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = super::write_tx(&c)?;
        tx.execute("UPDATE pin_bands SET name = ?3 WHERE tree_id = ?1 AND name = ?2", params![tree_id, name, to])?;
        tx.execute("UPDATE pin_person_folds SET id = ?3 WHERE tree_id = ?1 AND pin = '' AND id = ?2", params![tree_id, name, to])?;
        move_band_pins(&tx, tree_id, name, Some(to))?;
        let bands = bands_in(&tx, tree_id)?;
        tx.commit()?;
        Ok(bands)
    }

    /// Band `name` of `tree_id` taken away: its pins stay, in no band.
    pub fn pin_band_remove(&self, tree_id: &str, name: &str) -> Result<Vec<PinBand>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = super::write_tx(&c)?;
        tx.execute("DELETE FROM pin_bands WHERE tree_id = ?1 AND name = ?2", params![tree_id, name])?;
        tx.execute("DELETE FROM pin_person_folds WHERE tree_id = ?1 AND pin = '' AND id = ?2", params![tree_id, name])?;
        move_band_pins(&tx, tree_id, name, None)?;
        let bands = bands_in(&tx, tree_id)?;
        tx.commit()?;
        Ok(bands)
    }

    /// `person`'s own fold of `ids` of each of `pins` (`""`: the whole pin; a section's id), or of
    /// bands where `pins` is none (`""`: Resolved): `fold`, or none to let them go. All of them,
    /// or none.
    pub fn set_person_folds(&self, tree_id: &str, pins: Option<&[&str]>, person: &str, ids: &[String], fold: Option<bool>) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = super::write_tx(&c)?;
        for (pin, id) in pins.unwrap_or(&[BANDS_PIN]).iter().flat_map(|pin| ids.iter().map(move |id| (pin, id))) {
            match fold {
                Some(folded) => tx.execute(
                    "INSERT INTO pin_person_folds(tree_id, pin, person, id, folded) VALUES(?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(tree_id, pin, person, id) DO UPDATE SET folded = excluded.folded",
                    params![tree_id, pin, person, id, folded],
                )?,
                None => tx.execute("DELETE FROM pin_person_folds WHERE tree_id = ?1 AND pin = ?2 AND person = ?3 AND id = ?4", params![tree_id, pin, person, id])?,
            };
        }
        tx.commit()?;
        Ok(())
    }

    /// `pins` kept, all of them or none.
    pub fn save_pins(&self, pins: &[PinInfo]) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = super::write_tx(&c)?;
        for pin in pins {
            put_pin(&tx, pin)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// `pin` kept as [`PinInfo::resolved`] says. Resolved, every person's own fold of it is let
    /// go with it (their folds of its sections stay), so it is folded for each until they open
    /// it, and its thread, where it is open, is resolved by the same one.
    pub fn save_pin_resolved(&self, pin: &PinInfo) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = super::write_tx(&c)?;
        put_pin(&tx, pin)?;
        if let Some(by) = &pin.resolved {
            tx.execute("DELETE FROM pin_person_folds WHERE tree_id = ?1 AND pin = ?2 AND id = ''", params![pin.tree_id, pin.name])?;
            if pin.thread.as_ref().is_some_and(PinThread::is_open) {
                resolve_thread(&tx, &pin.tree_id, &pin.name, Some((&by.by, by.at)))?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// How many threads `tree_id` keeps, and how many comments pin `pin`'s has.
    pub fn pin_comment_counts(&self, tree_id: &str, pin: &str) -> Result<(usize, usize), DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let threads: i64 = c.query_row("SELECT COUNT(DISTINCT pin) FROM pin_comments WHERE tree_id = ?1", params![tree_id], |r| r.get(0))?;
        let comments: i64 = c.query_row("SELECT COUNT(*) FROM pin_comments WHERE tree_id = ?1 AND pin = ?2", params![tree_id, pin], |r| r.get(0))?;
        Ok((threads as usize, comments as usize))
    }

    /// A comment written on pin `pin`'s thread, which is open again if it was resolved: its id.
    pub fn pin_comment_add(&self, tree_id: &str, pin: &str, author: &str, role: &str, body: &str, at: i64) -> Result<u64, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = super::write_tx(&c)?;
        let agent_id = if role == "person" { None } else { Some(super::agent_id_of(&tx, tree_id, author)?.ok_or(DbError::AgentLeft)?) };
        tx.execute("INSERT INTO pin_comments(tree_id, pin, author, agent_id, role, body, at) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)", params![tree_id, pin, author, agent_id, role, body, at])?;
        let id = tx.last_insert_rowid();
        says_its_pin(&tx, id, tree_id, pin)?;
        tx.execute("INSERT INTO pin_threads(tree_id, pin) VALUES(?1, ?2) ON CONFLICT(tree_id, pin) DO UPDATE SET resolved_at = NULL, resolved_by = NULL", params![tree_id, pin])?;
        // (Its author's own is never new to them. How far they have read stays as it was: one
        // written meanwhile by another, before theirs, is still new.)
        tx.commit()?;
        Ok(id as u64)
    }

    /// Comment `id`, where it is one.
    pub fn pin_comment(&self, id: u64) -> Result<Option<StoredComment>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(c.query_row("SELECT tree_id, pin, author, role, deleted_at IS NOT NULL, agent_id FROM pin_comments WHERE id = ?1", params![id as i64], |r| {
            Ok(StoredComment { tree_id: r.get(0)?, pin: r.get(1)?, author: Reader::of(&r.get::<_, String>(2)?, &r.get::<_, String>(3)?), deleted: r.get(4)?, agent_id: r.get(5)? })
        })
        .optional()?)
    }

    /// Comment `id`'s words set again, at `at`, where its revision is `was` (none: whatever it
    /// is): its revision now, or none, nothing set, where it is another. The receipts of the
    /// words it had go with them.
    pub fn pin_comment_edit(&self, id: u64, was: Option<u64>, body: &str, at: i64) -> Result<Option<u64>, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = super::write_tx(&c)?;
        let set = "UPDATE pin_comments SET body = ?2, edited_at = ?3, rev = rev + 1 WHERE id = ?1 AND rev = COALESCE(?4, rev) RETURNING rev, tree_id, pin";
        let row = tx.query_row(set, params![id as i64, body, at, was.map(|was| was as i64)], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))).optional()?;
        let Some((rev, tree_id, pin)) = row else { return Ok(None) };
        says_its_pin(&tx, id as i64, &tree_id, &pin)?;
        tx.execute("DELETE FROM pin_comment_receipts WHERE comment = ?1", params![id as i64])?;
        tx.commit()?;
        Ok(Some(rev as u64))
    }

    /// Comment `id` deleted at `at`: its words go, and a line that it was stays.
    pub fn pin_comment_delete(&self, id: u64, at: i64) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = super::write_tx(&c)?;
        let delete = "UPDATE pin_comments SET body = '', deleted_at = ?2 WHERE id = ?1 RETURNING tree_id, pin";
        let (tree_id, pin) = tx.query_row(delete, params![id as i64, at], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        says_its_pin(&tx, id as i64, &tree_id, &pin)?;
        tx.execute("DELETE FROM pin_comment_receipts WHERE comment = ?1", params![id as i64])?;
        tx.commit()?;
        Ok(())
    }

    /// Why revision `rev` of comment `id` (0: as it was written) couldn't go to `to`. (Where it
    /// went, its receipt is kept with its entry: [`crate::db::EntryOf::comment`].)
    pub fn pin_comment_kept_from(&self, comment: (u64, u64), to: &str, why: &str) -> Result<bool, DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        put_receipt(&c, comment, to, None, Some(why))
    }

    /// Pin `pin`'s thread resolved by `by` at `at`, or (none) open again.
    pub fn pin_thread_resolve(&self, tree_id: &str, pin: &str, by: Option<(&str, i64)>) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        resolve_thread(&c, tree_id, pin, by)
    }

    /// `reader` has seen pin `pin`'s thread to its comment `last`.
    pub fn pin_thread_seen(&self, tree_id: &str, pin: &str, reader: &Reader, last: u64) -> Result<(), DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let key = match reader {
            Reader::Person(_) => reader.key(),
            Reader::Agent(handle) => format!("agent-id:{}", super::agent_id_of(&c, tree_id, handle)?.ok_or(DbError::AgentLeft)?),
        };
        c.execute(
            "INSERT INTO pin_comment_seen(tree_id, pin, reader, last) VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(tree_id, pin, reader) DO UPDATE SET last = MAX(last, excluded.last)",
            params![tree_id, pin, key, last as i64],
        )?;
        Ok(())
    }

    /// The next of the numbers that say when threads were read ([`PinThreads::said`]), with
    /// nothing read. Whatever was kept before it was drawn is in every thread read under a later
    /// one, since each of those draws its own before it reads, under the lock it reads under.
    pub fn pin_threads_said(&self) -> u64 {
        self.threads_said.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// [`Self::pin_threads_said`], drawn while `conn` is held, which it is asked with: no thread
    /// is read between what its holder read or kept under it and this number.
    pub(super) fn said_under(&self, _conn: &olo_sync::MutexGuard<'_, Connection>) -> u64 {
        self.pin_threads_said()
    }

    /// `tree_id`'s threads (`pin`: that pin's alone), each with its pin's title, in the order
    /// their pins were made, and when they were read ([`PinThreads::said`], given under the
    /// lock they are read under, so a later number is never an older thread). Only a receipt
    /// with its original message still in the inbox can be waiting for delivery.
    pub fn pin_threads(&self, tree_id: &str, pin: Option<&str>) -> Result<(u64, Vec<PinThreadFull>), DbError> {
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let said = self.said_under(&c);
        let mut threads: Vec<PinThreadFull> = Vec::new();
        let (its, asked) = rows_of(tree_id, pin);
        let all = if pin.is_some() { ALL_OF_PIN } else { its };
        let mut stmt = c.prepare(&format!("SELECT pin, id, author, role, body, at, edited_at, deleted_at, rev FROM pin_comments WHERE {all} ORDER BY pin, id"))?;
        let rows = stmt.query_map(asked.clone(), |r| {
            Ok((
                r.get::<_, String>(0)?,
                PinComment {
                    id: r.get::<_, i64>(1)? as u64,
                    by: r.get(2)?,
                    role: r.get(3)?,
                    text: r.get(4)?,
                    at: r.get(5)?,
                    edited: r.get(6)?,
                    deleted: r.get(7)?,
                    rev: Some(r.get::<_, i64>(8)? as u64),
                    receipts: Vec::new(),
                },
            ))
        })?;
        for row in rows {
            let (name, comment) = row?;
            match threads.last_mut() {
                Some(t) if t.pin == name => t.comments.push(comment),
                _ => threads.push(PinThreadFull { pin: name, title: String::new(), comments: vec![comment], resolved: None, seen: BTreeMap::new() }),
            }
        }
        // (By its own word or its comment's: said whichever of them can't be read.)
        let theirs = format!("{its} OR comment IN (SELECT id FROM pin_comments WHERE {its})");
        // Removing an agent clears its inbox. A replacement can have the same handle.
        // Check only pending receipts and keep the message ID for a late confirmation.
        let mut stmt = c.prepare(&format!(
            "SELECT comment, recipient, msg_id, why, delivered_at,
                    CASE WHEN delivered_at IS NULL AND msg_id IS NOT NULL THEN EXISTS (
                        SELECT 1 FROM inbox WHERE id = receipt.msg_id
                        AND tree_id = receipt.tree_id AND agent_handle = receipt.recipient
                    ) ELSE 0 END
             FROM pin_comment_receipts AS receipt WHERE {theirs} ORDER BY comment, recipient"
        ))?;
        let mut receipts: BTreeMap<u64, Vec<PinReceipt>> = BTreeMap::new();
        let mut rows = stmt.query(asked)?;
        while let Some(row) = rows.next()? {
            let comment = row.get::<_, i64>(0)? as u64;
            let to = row.get(1)?;
            let msg_id = row.get::<_, Option<String>>(2)?;
            let mut why = row.get(3)?;
            let delivered = row.get(4)?;
            let state = match (msg_id, delivered) {
                (_, Some(_)) => ReceiptState::Delivered,
                (Some(_), None) if row.get::<_, bool>(5)? => ReceiptState::Waiting,
                (Some(_), None) => {
                    why = Some(olo_armada_proto::pin_board::LEFT.to_owned());
                    ReceiptState::NotDelivered
                }
                (None, None) => ReceiptState::NotDelivered,
            };
            receipts.entry(comment).or_default().push(PinReceipt { to, state, at: delivered, why: why.filter(|_| state == ReceiptState::NotDelivered) });
        }
        for comment in threads.iter_mut().flat_map(|thread| &mut thread.comments) {
            comment.receipts = receipts.remove(&comment.id).unwrap_or_default();
        }
        // (A comment's receipts go with it: one there are some of still is there.)
        if let Some((&comment, _)) = receipts.first_key_value() {
            return Err(DbError::CommentUnread(comment));
        }
        if threads.is_empty() {
            return Ok((said, threads));
        }
        let summaries = summaries(&c, tree_id, pin)?;
        let mut titles = c.prepare("SELECT pin_json, created_at FROM pins WHERE tree_id = ?1 AND name = ?2")?;
        let mut made: BTreeMap<String, i64> = BTreeMap::new();
        for thread in threads.iter_mut() {
            if let Some(summary) = summaries.get(&thread.pin) {
                thread.resolved = summary.resolved.clone();
                thread.seen = summary.seen.clone();
            }
            if let Some((json, at)) = titles.query_row(params![tree_id, thread.pin], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).optional()? {
                thread.title = serde_json::from_str::<serde_json::Value>(&json).ok().and_then(|v| v.get("title").and_then(|t| t.as_str()).map(str::to_owned)).unwrap_or_default();
                made.insert(thread.pin.clone(), at);
            }
        }
        threads.sort_by(|a, b| made.get(&b.pin).cmp(&made.get(&a.pin)).then_with(|| a.pin.cmp(&b.pin)));
        Ok((said, threads))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failed write must leave the comment under its original pin. Use
    /// SQLite triggers to lose the row or change one part of its address.
    #[test]
    fn a_comment_cannot_move_to_another_pin_or_disappear_during_a_write() {
        let dir = crate::engine::tests::short_test_dir("comment-address");
        let db = Db::open(dir.join("d.sqlite")).unwrap();
        let sql = Connection::open(db.path()).unwrap();
        let add = || db.pin_comment_add("t", "plan", "ana", "person", "Friday?", 1);
        sql.execute_batch("CREATE TRIGGER move AFTER INSERT ON pin_comments BEGIN UPDATE pin_comments SET tree_id = 'other' WHERE id = NEW.id; END;").unwrap();
        assert!(add().is_err());
        assert_eq!(db.pin_comment_counts("other", "plan").unwrap(), (0, 0));
        sql.execute_batch("DROP TRIGGER move").unwrap();
        let id = add().unwrap();
        sql.execute_batch(
            "CREATE TRIGGER rename_pin AFTER UPDATE OF edited_at ON pin_comments BEGIN UPDATE pin_comments SET pin = 'other' WHERE id = NEW.id; END;
             CREATE TRIGGER disappear AFTER UPDATE OF deleted_at ON pin_comments BEGIN DELETE FROM pin_comments WHERE id = NEW.id; END;",
        )
        .unwrap();
        assert!(db.pin_comment_edit(id, Some(0), "Monday?", 2).is_err());
        assert!(db.pin_comment_delete(id, 3).is_err());
        let (_, threads) = db.pin_threads("t", Some("plan")).unwrap();
        assert_eq!(threads[0].comments[0].text, "Friday?");
    }

    #[test]
    fn pin_history_upgrades_agent_authors_and_reads_only_for_the_original_agent() {
        use olo_armada_proto::{AgentManifest, CliKind};
        let dir = crate::engine::tests::short_test_dir("pin-authors");
        let path = dir.join("old.sqlite");
        let db = Db::open(&path).unwrap();
        const CREATED: i64 = 0x0191_0000_0000;
        for name in ["reused", "tie", "same"] {
            db.upsert_agent(&AgentManifest::minimal("t", name, CliKind::Claude, "/srv")).unwrap();
        }
        drop(db);
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch("ALTER TABLE pin_comments DROP COLUMN agent_id").unwrap();
            for (id, author, at) in [(1, "reused", CREATED - 1), (2, "tie", CREATED), (3, "same", CREATED + 1)] {
                c.execute("UPDATE agents SET agent_id = ?1 WHERE handle = ?2", params![format!("01910000-0000-7000-8000-{id:012}"), author]).unwrap();
                c.execute("INSERT INTO pin_comments(id,tree_id,pin,author,role,body,at) VALUES(?1,'t','plan',?2,'agent','Before the upgrade',?3)", params![id, author, at]).unwrap();
                c.execute("INSERT INTO pin_comment_seen VALUES('t','plan','agent:' || ?1,?2)", params![author, id]).unwrap();
            }
        }
        for _ in 0..2 {
            let db = Db::open(&path).unwrap();
            assert!(db.pin_comment(2).unwrap().unwrap().agent_id.is_none());
            assert_eq!(db.pin_comment(3).unwrap().unwrap().agent_id.as_deref(), Some("01910000-0000-7000-8000-000000000003"));
            let summary = db.pin_threads("t", Some("plan")).unwrap().1[0].summary();
            assert_eq!(summary.new_for(&Reader::Agent("same".into())), 0);
            assert_eq!(summary.new_for(&Reader::Agent("reused".into())), 3);
            assert_eq!(summary.new_for(&Reader::Agent("tie".into())), 3);
        }
    }

    /// A store from before these tables opens with its pins whole and newest first, and a
    /// thread kept beside a pin survives the pin set again and goes when it is removed.
    /// (Faults: an upgrade that loses a pin or reads it wrong; `oa pin data` or a set dropping
    /// the thread; a removed pin's comments left behind to come back under a new pin of the
    /// same name; the apps left with the thread of a pin that is gone, or told of one that never
    /// was.)
    #[test]
    fn a_thread_is_kept_beside_its_pin_and_an_old_store_opens() {
        let dir = crate::engine::tests::short_test_dir("pin-board");
        let path = dir.join("old.sqlite");
        {
            // (A store as releases before #208 wrote it: the pins table, nothing beside it.)
            let c = Connection::open(&path).unwrap();
            c.execute_batch("CREATE TABLE pins (tree_id TEXT NOT NULL, name TEXT NOT NULL, pin_json TEXT NOT NULL, created_at INTEGER NOT NULL, PRIMARY KEY (tree_id, name));").unwrap();
            for (name, at) in [("old", 1), ("new", 2)] {
                let json = serde_json::json!({ "tree_id": "t", "name": name, "title": name.to_uppercase(), "owner": "a", "view": {"type": "text", "text": "x"}, "data": {}, "created_at": at, "updated_at": at, "data_updated_at": at, "folds": {"": true} });
                c.execute("INSERT INTO pins VALUES('t', ?1, ?2, ?3)", params![name, json.to_string(), at]).unwrap();
            }
        }
        let db = Db::open(&path).unwrap();
        let pins = db.list_pins("t").unwrap();
        assert_eq!(pins.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["new", "old"]);
        assert!(pins[0].is_folded() && pins[0].band.is_none() && pins[0].emphasis.is_none() && pins[0].thread.is_none());

        let id = db.pin_comment_add("t", "old", "dana", "person", "Is 8 s ours?", 10).unwrap();
        let mut pin = db.get_pin("t", "old").unwrap().unwrap();
        assert_eq!(pin.thread.as_ref().map(PinThread::size), Some(1));
        pin.view = serde_json::json!({"type": "text", "text": "set again"});
        db.save_pin(&pin).unwrap();
        let kept: String = db.conn.lock().unwrap().query_row("SELECT pin_json FROM pins WHERE name = 'old'", [], |r| r.get(0)).unwrap();
        assert!(!kept.contains("\"thread\""), "the thread isn't kept in the pin");
        assert_eq!(db.pin_threads("t", Some("old")).unwrap().1[0].comments[0].id, id);

        assert!(db.remove_pin("t", "old").unwrap());
        assert!(db.pin_threads("t", None).unwrap().1.is_empty());

        // (Whether a thread went is told to every app: said by any of it that can be read.)
        assert!(!db.remove_pin("t", "new").unwrap());
        for unread in ["pin_threads", "pin_comments"] {
            db.pin_comment_add("t", "new", "dana", "person", "Is 8 s ours?", 10).unwrap();
            db.conn.lock().unwrap().execute(&format!("UPDATE {unread} SET pin = X'00' WHERE pin = 'new'"), []).unwrap();
            assert!(db.remove_pin("t", "new").unwrap(), "{unread}");
        }
    }

    /// Where a comment went is said of the words it has now, for as long as it is there. (Faults:
    /// "delivered" become "waiting" again once the project's retention or its agent's removal
    /// took the message away, before its delivery was confirmed or after; "delivered" said of
    /// an edited comment whose new words went to nobody, or said by the old words' delivery as
    /// it ends after the edit; an agent given a comment's old words after its new ones, or a
    /// deleted comment's; every receipt of the host read at each delivery; a pin's thread that
    /// said nothing of an agent given its comment, and no app told, where the receipt couldn't
    /// say which pin it was on.)
    #[test]
    fn a_receipt_outlives_its_message_and_is_of_the_words_there_now() {
        use olo_armada_proto::pin_board::{
            LEFT,
            ReceiptState::{Delivered, NotDelivered, Waiting},
        };
        use olo_armada_proto::{AgentManifest, CliKind, DeliveryRoad, InboxKind, MessageEnvelope};
        let dir = crate::engine::tests::short_test_dir("pin-receipts");
        let db = Db::open(dir.join("d.sqlite")).unwrap();
        let from = MessageEnvelope::Relayed { original_person: "dana".into(), via_agent: "o".into(), via_session_id: "s".into() };
        let agents = ["a", "b", "c", "d"].map(|name| (name, db.upsert_agent(&AgentManifest::minimal("t", name, CliKind::Claude, "/srv")).unwrap().agent_id));
        let entry = |to: &str, comment: (u64, u64)| {
            let agent_id = agents.iter().find(|(name, _)| *name == to).unwrap().1.clone();
            let of = crate::db::EntryOf { from_bar: Some("pin_comment".into()), comment: Some(comment), for_agent: Some(agent_id), ..Default::default() };
            db.add_entry_of("t", to, "New comment", &from, false, InboxKind::Message, None, &of).map(|item| item.id)
        };
        let give = |to: &str| {
            let taken: Vec<String> = db.take_kept("t", to, DeliveryRoad::ToolEnd, |_| true).unwrap().into_iter().map(|i| i.id).collect();
            db.confirm_given(&taken).unwrap().1
        };
        let states = || {
            let (_, threads) = db.pin_threads("t", Some("plan")).unwrap();
            threads[0].comments[0].receipts.iter().map(|r| (r.to.clone(), r.state)).collect::<Vec<_>>()
        };
        let id = db.pin_comment_add("t", "plan", "dana", "person", "Friday?", 10).unwrap();
        for to in ["a", "b"] {
            entry(to, (id, 0)).unwrap();
        }
        // (c's is confirmed once the project's retention has taken its message.)
        let late = entry("c", (id, 0)).unwrap();
        assert_eq!(states(), [("a".to_owned(), Waiting), ("b".to_owned(), Waiting), ("c".to_owned(), Waiting)]);
        assert_eq!(give("a"), ["plan".to_owned()].into());
        db.conn.lock().unwrap().execute("DELETE FROM inbox WHERE id = ?1", params![late]).unwrap();
        db.confirm_given(&[late]).unwrap();
        db.purge_retention("t", i64::MAX).unwrap();
        assert_eq!(states(), [("a".to_owned(), Delivered), ("b".to_owned(), Waiting), ("c".to_owned(), Delivered)]);

        // An unrelated message waiting for the next b cannot carry this comment.
        for name in ["b", "c"] {
            assert!(db.prune_agent("t", name).unwrap());
            let next = db.upsert_agent(&AgentManifest::minimal("t", name, CliKind::Claude, "/srv")).unwrap();
            let of = crate::db::EntryOf { for_agent: Some(next.agent_id), ..Default::default() };
            db.add_entry_of("t", name, "New work", &from, false, InboxKind::Message, None, &of).unwrap();
        }
        assert_eq!(states(), [("a".to_owned(), Delivered), ("b".to_owned(), NotDelivered), ("c".to_owned(), Delivered)]);
        let receipt = &db.pin_threads("t", Some("plan")).unwrap().1[0].comments[0].receipts[1];
        assert_eq!(receipt.why.as_deref(), Some(LEFT));

        let rev = db.pin_comment_edit(id, None, "Monday?", 20).unwrap().unwrap();
        assert!(states().is_empty(), "the old words' receipts stand under the new ones");
        // (Two edits at once: the first one's delivery comes to an agent after the second is kept.)
        let kept = |to: &str| db.list_undelivered_inbox("t", to).unwrap().len();
        assert!(entry("a", (id, 0)).is_err());
        assert!(states().is_empty(), "the old words' delivery is said of the new ones");
        assert_eq!(kept("a"), 0, "the old words are kept for the agent after the new ones");
        entry("a", (id, rev)).unwrap();
        assert_eq!((states(), kept("a")), (vec![("a".to_owned(), Waiting)], 1));
        db.pin_comment_delete(id, 30).unwrap();
        assert!(entry("d", (id, rev)).is_err());
        assert_eq!(kept("d"), 0, "a deleted comment is kept for an agent");

        // One that can't say which pin it is on is said to be given on its comment's. Where the
        // comment can't either, it keeps no other from being said to be.
        let [notes, lost, _] = ["notes", "lost", "plan"].map(|pin| {
            let comment = db.pin_comment_add("t", pin, "dana", "person", "And here?", 40).unwrap();
            entry("d", (comment, 0)).unwrap();
            comment
        });
        for (table, id, comment) in [("pin_comment_receipts", "comment", notes), ("pin_comment_receipts", "comment", lost), ("pin_comments", "id", lost)] {
            assert_eq!(db.conn.lock().unwrap().execute(&format!("UPDATE {table} SET pin = X'00' WHERE {id} = ?1"), params![comment as i64]).unwrap(), 1);
        }
        assert_eq!(give("d"), ["notes".to_owned(), "plan".to_owned()].into());
        let of_notes = &db.pin_threads("t", Some("notes")).unwrap().1[0].comments[0];
        assert_eq!(of_notes.receipts.iter().map(|r| (r.to.as_str(), r.state)).collect::<Vec<_>>(), [("d", Delivered)]);

        let c = db.conn.lock().unwrap();
        let plan: Vec<String> = c.prepare(&format!("EXPLAIN QUERY PLAN {RECEIPT_GIVEN}")).unwrap().query_map(params!["", 0], |r| r.get(3)).unwrap().map(Result::unwrap).collect();
        assert!(!plan.iter().any(|step| step.starts_with("SCAN pin_comment_receipts")), "{plan:?}");
    }

    /// A pin and its thread are read at the same cost however much the project's other pins
    /// have. (Fault: every comment, receipt and mark of the project was read for each.)
    #[test]
    fn a_pins_thread_costs_the_same_whatever_the_others_have() {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        let dir = crate::engine::tests::short_test_dir("pin-cost");
        let db = Db::open(dir.join("d.sqlite")).unwrap();
        let add = |name: &str, comments: u64| {
            let pin = serde_json::json!({ "tree_id": "t", "name": name, "title": name, "owner": "o", "view": {"type": "text", "text": "x"}, "data": {}, "created_at": 1, "updated_at": 1, "data_updated_at": 1 });
            db.save_pin(&serde_json::from_value(pin).unwrap()).unwrap();
            for _ in 0..comments {
                let id = db.pin_comment_add("t", name, "dana", "person", "Friday?", 10).unwrap();
                db.pin_comment_kept_from((id, 0), "o", "away").unwrap();
            }
            db.pin_thread_seen("t", name, &Reader::Person("dana".into()), 1).unwrap();
            db.set_person_folds("t", Some(&[name]), "dana", &[String::new()], Some(false)).unwrap();
        };
        let steps = std::sync::Arc::new(AtomicU64::new(0));
        let counted = steps.clone();
        db.with_conn(|c| c.progress_handler(1, Some(move || counted.fetch_add(1, Relaxed) == u64::MAX))).unwrap();
        let cost = |read: &dyn Fn()| {
            let from = steps.load(Relaxed);
            read();
            steps.load(Relaxed) - from
        };
        let costs = || {
            let pin = cost(&|| assert!(db.get_pin("t", "plan").unwrap().unwrap().thread.is_some()));
            let thread = cost(&|| assert_eq!(db.pin_threads("t", Some("plan")).unwrap().1[0].comments.len(), 3));
            (pin, thread)
        };
        // (One on either side of it, as there are then.)
        [("a", 1), ("plan", 3), ("z", 1)].iter().for_each(|&(name, comments)| add(name, comments));
        let alone = costs();
        (0..20).for_each(|nth| add(&format!("{}-{nth}", ["b", "y"][nth % 2]), 10));
        assert_eq!(costs(), alone, "with 200 comments on 20 others");
    }

    /// What one request changes of the board is kept whole or not at all. (Faults, each where
    /// the store refuses the second write, a full disk's: a pin removed and its thread left to
    /// a new pin of its name; a pin resolved whose thread stays open, or that lost everyone's
    /// folds and wasn't resolved; half a band's pins given new places.)
    #[test]
    fn a_change_of_the_board_is_kept_whole_or_not_at_all() {
        let dir = crate::engine::tests::short_test_dir("pin-whole");
        let db = Db::open(dir.join("d.sqlite")).unwrap();
        let refuse = |on: &str| db.conn.lock().unwrap().execute_batch(&format!("CREATE TRIGGER full BEFORE {on} BEGIN SELECT RAISE(ABORT, 'full'); END;")).unwrap();
        let room = || db.conn.lock().unwrap().execute_batch("DROP TRIGGER full;").unwrap();
        for name in ["a", "b"] {
            let pin = serde_json::json!({ "tree_id": "t", "name": name, "title": name, "owner": "o", "view": {"type": "text", "text": "x"}, "data": {}, "created_at": 1, "updated_at": 1, "data_updated_at": 1 });
            db.save_pin(&serde_json::from_value(pin).unwrap()).unwrap();
        }
        db.pin_comment_add("t", "a", "dana", "person", "Friday?", 10).unwrap();
        db.set_person_folds("t", Some(&["a"]), "dana", &[String::new()], Some(false)).unwrap();
        let before = db.list_pins("t").unwrap();

        refuse("DELETE ON pin_threads");
        assert!(db.remove_pin("t", "a").is_err());
        room();
        refuse("UPDATE ON pin_threads");
        let resolved = PinInfo { resolved: Some(PinResolved { by: "dana".into(), at: 20 }), ..before[0].clone() };
        assert!(db.save_pin_resolved(&resolved).is_err());
        room();
        refuse("UPDATE ON pins WHEN NEW.name = 'b'");
        let moved: Vec<PinInfo> = before.iter().map(|p| PinInfo { place: Some(5.0), ..p.clone() }).collect();
        assert!(db.save_pins(&moved).is_err());
        room();
        assert_eq!(db.list_pins("t").unwrap(), before);

        db.save_pin_resolved(&resolved).unwrap();
        let after = db.get_pin("t", "a").unwrap().unwrap();
        assert!(after.resolved.is_some() && after.person_folds.is_empty() && after.thread.is_some_and(|t| t.resolved.is_some()));
    }
}
