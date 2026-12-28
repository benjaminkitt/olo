//! SQLite database initialization, migrations, connection pooling, and backups.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::data::Space;
use anyhow::{Context, Result, bail};
use jiff::tz::TimeZone;
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior, params};

/// Append-only SQLite schema migrations indexed by `PRAGMA user_version`.
const STEPS: &[&str] = &[
    "
create table meta(name text primary key, value text not null) without rowid;

-- Every version of every thing. Saving adds a row and never changes one,
-- apart from `next`, which says which version came after it.
create table things(
  seq integer primary key autoincrement,
  kind text not null,
  id text not null,
  body text,                    -- none: it was deleted
  t0 integer, t1 integer,       -- when it starts and ends, if it has a time
  far integer not null default 0, -- it repeats, or takes longer than a day
  at integer not null,
  app text not null,
  why text not null,
  action integer not null,
  born integer not null,        -- the first version of it
  next integer
);
create unique index things_now on things(kind, id) where next is null;
create index things_time on things(kind, t0) where next is null and far = 0;
create index things_far on things(kind) where next is null and far = 1;
create index things_old on things(kind, next) where next is not null;
create index things_all on things(kind, id, seq);
create index things_app on things(app, at);

-- A copy of everything: what was there at `base`, and what differs since.
create table copies(id integer primary key autoincrement, base integer not null, at integer not null, what text not null);

-- Kinds that apps brought, and extra fields they put on kinds.
create table kinds(name text primary key, about text not null, fields text not null, app text not null) without rowid;

create table apps(
  id integer primary key autoincrement,
  name text not null,           -- as other apps call it
  origin text not null,
  version integer not null,
  auto integer not null default 0,
  added integer not null,
  private integer not null default 0,
  removed integer
);
create unique index apps_name on apps(name) where removed is null;
create table versions(
  id integer primary key autoincrement,
  app integer not null,
  change integer not null,
  at integer not null,
  name text not null, title text not null,
  spec text not null, code text not null, checks text not null,
  settings text not null,
  extra text not null           -- pictures and sounds, where lines came from, how they were checked
);
create index versions_app on versions(app, id);
create table changes(
  id integer primary key autoincrement,
  at integer not null,
  who text not null,
  sort text not null,
  title text not null,
  body text not null,
  apps text not null,
  undone integer
);


create unique index apps_origin on apps(origin) where origin != '';
create table rules(kind text not null, app integer not null, rule text not null);
create index rules_kind on rules(kind);
create table fields(kind text primary key, schema text not null, app integer not null) without rowid;
create table refs(kind text, id text, target text, item text, primary key(kind,id,target,item)) without rowid;
create index refs_target on refs(target,item);
create table requests(
    operation text primary key, body text not null, result text not null, first integer not null, last integer not null
) without rowid;
create table attribution(
    seq integer primary key, actor text not null, layer text not null, cause text not null, operation text not null
);
create index by_cause on attribution(cause, seq);
create table suspended(cause text primary key, after_seq integer not null, cycle text) without rowid;
create table retention(id integer primary key, floor integer not null);
insert into retention values (1, 0);
",
    "
-- A shared edit or permanent removal invalidates a live preparation.
-- Thinning old versions and writing app-private values leave it valid.
create table shared_revision(id integer primary key check(id=1), counter integer not null);
insert into shared_revision select 1, coalesce(max(seq),0) from things where kind not like 'keep %';
create trigger shared_insert after insert on things when new.kind not like 'keep %'
begin update shared_revision set counter=counter+1; end;
create trigger shared_remove after delete on things when old.next is null and old.kind not like 'keep %'
begin update shared_revision set counter=counter+1; end;
",
];

/// A new profile contains every migration in STEPS.
pub const SCHEMA_VERSION: usize = STEPS.len();

/// In-memory delta table holding writes made inside a snapshot copy.
const MINE: &str = "
create table mine(
  seq integer primary key autoincrement,
  kind text not null, id text not null, body text, t0 integer, t1 integer, far integer not null default 0,
  at integer not null, app text not null, why text not null, action integer not null, born integer not null, next integer
);
create unique index mine_now on mine(kind, id) where next is null;
";

struct LocalZone {
    value: TimeZone,
    follows_system: bool,
    pages: Option<Arc<str>>,
}

impl LocalZone {
    fn replace(&mut self, value: TimeZone) {
        if self.value != value {
            self.value = value;
            self.pages = None;
        }
    }
}

pub struct Inner {
    pub path: PathBuf,
    space: Space,
    // Closing a read-only connection last can leave a live WAL beside
    // the database. The writer must checkpoint after all readers close.
    readers: Mutex<Vec<Connection>>,
    write: Mutex<Connection>,
    zone: Mutex<LocalZone>,
    /// Per-kind generation counters incremented on writes.
    pub(crate) counts: Mutex<HashMap<Arc<str>, u64>>,
    pub(crate) bindings: Mutex<HashMap<i64, Arc<crate::Ready>>>,
    pub(crate) caller: Mutex<Option<Arc<crate::apps::CheckedCaller>>>,
    pub(crate) gate: crate::gate::Gate,
    pub(crate) next: std::sync::atomic::AtomicU64,
    pub(crate) wake: Mutex<Vec<std::sync::Weak<crate::data::Signal>>>,
    // Drop the process lock after all connections have closed.
    owner: Option<std::fs::File>,
    preview_of: Option<Store>,
    expired_copies: Mutex<Vec<i64>>,
    /// In a copy: newly approved `(app, access_key)` pairs not yet saved to the live store.
    pub(crate) agreed: Mutex<BTreeSet<(i64, String)>>,
}

/// Cheap to clone: all clones are the same store.
#[derive(Clone)]
pub struct Store(pub(crate) Arc<Inner>);

fn prepare(c: &Connection) -> Result<()> {
    c.busy_timeout(std::time::Duration::from_secs(10))?;
    c.set_prepared_statement_cache_capacity(128);
    c.execute_batch("pragma foreign_keys = on; pragma temp_store = memory; pragma mmap_size = 268435456; pragma cache_size = -16000;")?;
    Ok(())
}

impl Store {
    /// Opens the only writable service for this profile.
    pub fn open(folder: &Path) -> Result<Store> {
        let owner = lock_profile(folder)?;
        let _activation = shared_lock(folder)?;
        Self::open_locked(folder, owner)
    }

    fn open_locked(folder: &Path, owner: std::fs::File) -> Result<Store> {
        let path = folder.join("records.sqlite3");
        let mut c = Connection::open(&path).with_context(|| format!("Cannot open {}", path.display()))?;
        prepare(&c)?;
        Self::migrate(&mut c)?;
        c.query_row("pragma journal_mode = wal", [], |_| Ok(()))?;
        c.execute_batch("pragma synchronous = full;")?;
        c.execute("delete from copies", [])?;
        c.execute("insert or ignore into meta(name,value) values('profile',?)", [new_id()])?;
        let identity = c.query_row("select value from meta where name='profile'", [], |r| r.get::<_, String>(0))?;
        let mut store = Self::around(path, Space::LIVE, c, crate::gate::Gate::open(Some((folder, &identity)))?);
        Arc::get_mut(&mut store.0).unwrap().owner = Some(owner);
        Ok(store)
    }

    /// Each run gets its own database and reproducible sequence of new IDs.
    pub fn sandbox(seed: u64) -> Result<Store> {
        let mut c = Connection::open_in_memory()?;
        prepare(&c)?;
        Self::copy_empty_schema(&mut c)?;
        let store = Self::around(":memory:".into(), Space::EMPTY, c, crate::gate::Gate::open(None)?);
        store.0.next.store(seed, std::sync::atomic::Ordering::Relaxed);
        store.set_zone(TimeZone::UTC);
        Ok(store)
    }

    // Build the empty tables once. Only this private connection can be
    // the source. Each worker gets new pages before adding its own data.
    fn copy_empty_schema(target: &mut Connection) -> Result<()> {
        use rusqlite::backup::{Backup, StepResult};
        static EMPTY: Mutex<Option<Connection>> = Mutex::new(None);
        let mut schema = EMPTY.lock().unwrap_or_else(|e| e.into_inner());
        let source = match schema.as_ref() {
            Some(c) => c,
            None => {
                let mut c = Connection::open_in_memory()?;
                prepare(&c)?;
                Self::migrate(&mut c)?;
                c.execute_batch(MINE)?;
                c.execute_batch("pragma query_only = on;")?;
                schema.insert(c)
            }
        };
        let copy = Backup::new(source, target)?;
        anyhow::ensure!(matches!(copy.step(-1)?, StepResult::Done), "Cannot copy the empty database for this check.");
        Ok(())
    }

    fn migrate(c: &mut Connection) -> Result<()> {
        let found = c.query_row("pragma user_version", [], |r| r.get::<_, i64>(0))? as usize;
        if found == 0 {
            anyhow::ensure!(!c.prepare("select 1 from sqlite_master where type='table'")?.exists([])?, "This file belongs to another database. Choose a different profile.");
        }
        if found > STEPS.len() {
            bail!("These records need a newer otalk Data Kit.");
        }
        for (i, step) in STEPS.iter().enumerate().skip(found) {
            let t = c.transaction()?;
            t.execute_batch(step)?;
            t.pragma_update(None, "user_version", i as i64 + 1)?;
            t.commit()?;
        }
        crate::schema::refresh_occurrence_index(c)
    }

    fn around(path: PathBuf, space: Space, c: Connection, gate: crate::gate::Gate) -> Store {
        Store(Arc::new(Inner {
            path,
            space,
            write: Mutex::new(c),
            readers: Mutex::default(),
            zone: Mutex::new(LocalZone { value: TimeZone::system(), follows_system: std::env::var_os("TZ").is_none(), pages: None }),
            counts: Mutex::default(),
            bindings: Mutex::default(),
            caller: Mutex::default(),
            gate,
            next: std::sync::atomic::AtomicU64::new(1),
            wake: Mutex::default(),
            owner: None,
            preview_of: None,
            expired_copies: Mutex::default(),
            agreed: Mutex::default(),
        }))
    }

    /// Opens a snapshot copy created by [`Store::copy`], attaching `records.sqlite3` read-only and keeping
    /// writes in memory.
    pub fn open_copy(folder: &Path, space: Space) -> Result<Store> {
        let path = folder.join("records.sqlite3");
        anyhow::ensure!(!space.is_live(), "A preview needs a snapshot sequence.");
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_URI;
        let c = Connection::open_with_flags(":memory:", flags)?;
        prepare(&c)?;
        c.execute_batch(MINE)?;
        // Percent-encode special URI characters in the SQLite file path.
        let bytes = path.as_os_str().as_encoded_bytes();
        let safe = |b: &u8| b.is_ascii_alphanumeric() || b"/._-".contains(b);
        let name: String = bytes.iter().map(|b| if safe(b) { (*b as char).to_string() } else { format!("%{b:02x}") }).collect();
        c.execute("attach database ?1 as live", [format!("file:{name}?mode=ro")]).with_context(|| format!("can't open {}", path.display()))?;
        if space != Space::EMPTY {
            anyhow::ensure!(c.prepare_cached("select 1 from copies where id = ? and base = ?")?.exists(params![space.copy, space.base])?, "The snapshot has expired.");
        }
        Ok(Self::around(path, space, c, crate::gate::Gate::open(None)?))
    }

    pub fn space(&self) -> Space {
        self.0.space
    }

    pub fn folder(&self) -> &Path {
        self.0.path.parent().expect("the store is in a folder")
    }

    pub fn zone(&self) -> TimeZone {
        self.0.zone.lock().expect("the zone").value.clone()
    }

    // A zone name alone cannot distinguish two sets of local clock rules.
    // Readers share a page key for as long as the rules stay the same.
    pub(crate) fn page_zone(&self) -> (TimeZone, Arc<str>) {
        let mut zone = self.0.zone.lock().expect("the zone");
        let key = zone.pages.get_or_insert_with(|| new_id().into()).clone();
        (zone.value.clone(), key)
    }

    pub fn set_zone(&self, zone: TimeZone) {
        let mut current = self.0.zone.lock().expect("the zone");
        current.replace(zone);
        current.follows_system = false;
        drop(current);
        self.invalidate();
    }

    /// A fixture or explicit TZ keeps its chosen zone.
    pub fn follows_system_zone(&self) -> bool {
        self.0.zone.lock().expect("the zone").follows_system
    }

    /// Read the replacement file directly. A cached system lookup can
    /// return the previous zone for several minutes.
    pub fn refresh_system_zone(&self) -> Result<()> {
        let path = Path::new("/etc/localtime");
        let name = std::fs::canonicalize(path)?;
        let name = name.strip_prefix("/usr/share/zoneinfo").ok().and_then(Path::to_str).unwrap_or("localtime");
        let updated = TimeZone::tzif(name, &std::fs::read(path)?)?;
        let mut zone = self.0.zone.lock().expect("the zone");
        if zone.follows_system {
            zone.replace(updated);
            drop(zone);
            self.invalidate();
        }
        Ok(())
    }

    /// Call from the system clock change handler after a manual clock adjustment.
    pub fn clock_changed(&self) {
        self.invalidate()
    }

    /// Return local midnight boundaries. A daylight saving transition can
    /// make this interval an hour shorter or longer than 168 hours.
    pub fn week(&self, now: i64, first: u8) -> Result<(i64, i64)> {
        anyhow::ensure!((1..=7).contains(&first), "The week starts on a day from 1 to 7.");
        let zone = self.zone();
        let today = crate::repeat::local(now, &zone).0;
        let offset = (today.weekday().to_monday_one_offset() - first as i8).rem_euclid(7);
        let start = today.checked_sub(jiff::Span::new().days(offset))?;
        let end = start.checked_add(jiff::Span::new().days(7))?;
        Ok((start.to_zoned(zone.clone())?.timestamp().as_millisecond(), end.to_zoned(zone)?.timestamp().as_millisecond()))
    }

    /// Returns true for the live store, false for a copy.
    pub(crate) fn is_live(&self) -> bool {
        self.0.space.is_live()
    }

    pub(crate) fn writer(&self) -> MutexGuard<'_, Connection> {
        // A panic while writing rolled its transaction back, so the connection is fine.
        self.0.write.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The broker takes this directory exclusively across its final input
    /// check and publication. Every writer opens an independent descriptor.
    pub(crate) fn write_guard(&self) -> Result<Option<std::fs::File>> {
        self.is_live().then(|| shared_lock(self.folder())).transpose()
    }

    /// Runs `f` inside an `IMMEDIATE` write transaction.
    pub(crate) fn step<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let _activation = self.write_guard()?;
        let mut c = self.writer();
        if self.is_live() {
            let mut expired = self.0.expired_copies.lock().unwrap();
            while let Some(id) = expired.last() {
                c.execute("delete from copies where id=?", [id])?;
                expired.pop();
            }
        }
        let t = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = match f(&t) {
            Ok(out) => out,
            Err(e) => {
                if let Some(cycle) = e.downcast_ref::<crate::Cycle>() {
                    t.rollback()?;
                    c.execute("insert or replace into suspended values(?,0,?)", params![cycle.cause, serde_json::to_string(cycle)?])?;
                }
                return Err(e);
            }
        };
        t.commit()?;
        Ok(out)
    }

    /// Runs a read-only query using a pooled WAL reader connection.
    pub(crate) fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        if !self.0.space.is_live() {
            // Copies store changes in an in-memory table visible only on the writer connection.
            return f(&self.writer());
        }
        let free = self.0.readers.lock().expect("the readers").pop();
        let c = match free {
            Some(c) => c,
            None => {
                let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
                let c = Connection::open_with_flags(&self.0.path, flags)?;
                prepare(&c)?;
                c
            }
        };
        let out = f(&c);
        self.0.readers.lock().expect("the readers").push(c);
        out
    }

    pub fn note(&self, name: &str) -> Result<Option<String>> {
        self.read(|c| {
            let mut q = c.prepare_cached("select value from meta where name = ?1")?;
            Ok(q.query_row([name], |r| r.get(0)).map(Some).or_else(none_if_missing)?)
        })
    }

    pub fn set_note(&self, name: &str, value: &str) -> Result<()> {
        anyhow::ensure!(name != "profile", "The profile identifier is reserved.");
        self.step(|t| {
            t.execute("insert or replace into meta values(?1, ?2)", params![name, value])?;
            Ok(())
        })
    }

    /// The last reader to close releases the sequence for compaction.
    pub fn preview(&self) -> Result<Self> {
        let space = self.copy("preview", 0)?;
        match Self::open_copy(self.folder(), space) {
            Ok(mut copy) => {
                Arc::get_mut(&mut copy.0).unwrap().preview_of = Some(self.clone());
                copy.set_zone(self.zone());
                Ok(copy)
            }
            Err(e) => {
                self.release_preview(space);
                Err(e)
            }
        }
    }

    fn release_preview(&self, space: Space) {
        if self.drop_copy(space).is_err() {
            // A window can close during publication. The next writer can
            // unpin the copy, or a restart clears all of the old pins.
            self.0.expired_copies.lock().unwrap().push(space.copy);
        }
    }

    // ---- backups ----

    pub(crate) fn backups(folder: &Path) -> Vec<(String, PathBuf)> {
        let Ok(dir) = std::fs::read_dir(folder.join("backups")) else { return Vec::new() };
        let name = |p: &Path| Some(p.file_name()?.to_str()?.strip_prefix("records-")?.strip_suffix(".db")?.to_string());
        let mut all: Vec<_> = dir.flatten().filter_map(|e| Some((name(&e.path())?, e.path()))).collect();
        all.sort();
        all
    }

    /// Writes a daily SQLite backup for `day` and retains only the 7 most recent backups.
    pub fn back_up(&self, day: &str) -> Result<()> {
        anyhow::ensure!(self.is_live() && day.parse::<jiff::civil::Date>().is_ok(), "Choose a backup date.");
        let _activation = self.write_guard()?;
        let dir = self.folder().join("backups");
        std::fs::create_dir_all(&dir)?;
        let (part, whole) = (dir.join(format!("{day}.part")), dir.join(format!("records-{day}.db")));
        let _ = std::fs::remove_file(&part);
        self.read(|c| {
            let mut to = Connection::open(&part)?;
            rusqlite::backup::Backup::new(c, &mut to)?.run_to_completion(2000, std::time::Duration::from_millis(2), None)?;
            Ok(())
        })?;
        std::fs::File::open(&part)?.sync_all()?;
        std::fs::rename(&part, &whole)?;
        std::fs::File::open(&dir)?.sync_all()?;
        let all = Self::backups(self.folder());
        for (_, p) in all.iter().rev().skip(7) {
            std::fs::remove_file(p)?;
        }
        Ok(())
    }

    /// Opens the store, or restores from the newest valid backup if `records.sqlite3` is corrupt (renaming
    /// the corrupt file to `damaged.db` and returning the backup date).
    pub fn open_or_mend(folder: &Path) -> Result<(Store, Option<String>)> {
        let path = folder.join("records.sqlite3");
        let owner = lock_profile(folder)?;
        let _activation = shared_lock(folder)?;
        if !path.exists() || is_good(&path)? {
            return Ok((Self::open_locked(folder, owner)?, None));
        }
        for (day, backup) in Self::backups(folder).into_iter().rev() {
            if !is_good(&backup)? {
                continue;
            }
            // Stage and check the complete replacement before touching the
            // damaged database. A failed copy leaves the original path intact.
            let replacement = folder.join("records.restore");
            let _ = std::fs::remove_file(&replacement);
            std::fs::copy(&backup, &replacement)?;
            {
                let mut candidate = Connection::open(&replacement)?;
                Self::migrate(&mut candidate)?;
                candidate.execute("insert or replace into meta values('profile',?)", [new_id()])?;
                candidate.close().map_err(|(_, e)| e)?;
            }
            std::fs::File::open(&replacement)?.sync_all()?;
            let saved = if folder.join("damaged.db").exists() { format!("damaged-{}.db", new_id()) } else { "damaged.db".to_string() };
            for end in ["", "-wal", "-shm"] {
                let from = folder.join(format!("records.sqlite3{end}"));
                if from.exists() {
                    std::fs::copy(&from, folder.join(format!("{saved}{end}")))?;
                }
            }
            for end in ["-wal", "-shm"] {
                let from = folder.join(format!("records.sqlite3{end}"));
                if from.exists() {
                    std::fs::remove_file(from)?;
                }
            }
            std::fs::rename(&replacement, &path)?;
            std::fs::File::open(folder)?.sync_all()?;
            return Ok((Self::open_locked(folder, owner)?, Some(day)));
        }
        bail!("Your data can't be read, and there is no usable backup in {}.", folder.join("backups").display())
    }
}

/// Checks database integrity with `PRAGMA quick_check(1)`.
fn is_good(path: &Path) -> Result<bool> {
    let check = || -> rusqlite::Result<bool> {
        let c = Connection::open(path)?;
        c.busy_timeout(std::time::Duration::from_secs(5))?;
        // Defer a newer schema to migrate(), even if that format no longer
        // has the old tables. Never replace it from an older backup.
        let version = c.query_row("pragma user_version", [], |r| r.get::<_, i64>(0))?;
        if version > STEPS.len() as i64 {
            return Ok(true);
        }
        let says: String = c.query_row("pragma quick_check(1)", [], |r| r.get(0))?;
        let has_records = c.prepare("select 1 from sqlite_master where name='things' and type='table'")?.exists([])?;
        Ok(says == "ok" && has_records)
    };
    match check() {
        Ok(ok) => Ok(ok),
        Err(rusqlite::Error::SqliteFailure(err, _)) if matches!(err.code, rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn none_if_missing<T>(e: rusqlite::Error) -> rusqlite::Result<Option<T>> {
    match e {
        rusqlite::Error::QueryReturnedNoRows => Ok(None),
        e => Err(e),
    }
}

/// Generates a globally unique 16-character random base32 record ID.
pub fn new_id() -> String {
    const LETTERS: &[u8] = b"0123456789abcdefghjkmnpqrstvwxyz";
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("random numbers from the system");
    b.iter().map(|b| LETTERS[*b as usize % 32] as char).collect()
}

fn shared_lock(folder: &Path) -> Result<std::fs::File> {
    let file = std::fs::File::open(folder)?;
    match file.try_lock_shared() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => bail!("An app update is being published. Try again in a moment."),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

fn lock_profile(folder: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(folder)?;
    let lock = std::fs::File::options().read(true).write(true).create(true).truncate(false).open(folder.join("writer.lock"))?;
    lock.try_lock().context("This profile already has a data service.")?;
    Ok(lock)
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(store) = &self.preview_of {
            store.release_preview(self.space);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Edit, Who};
    use serde_json::json;

    #[test]
    fn checks_start_with_an_empty_schema_and_have_independent_pages() -> Result<()> {
        let first = Store::sandbox(5)?;
        first.set_note("test", "first")?;
        first.writer().execute_batch("drop table mine; pragma user_version = 0;")?;
        let second = Store::sandbox(6)?;
        assert_eq!(second.note("test")?, None);
        {
            let c = second.writer();
            assert_eq!(c.query_row("pragma user_version", [], |r| r.get::<_, i64>(0))?, SCHEMA_VERSION as i64);
            assert_eq!(c.query_row("select count(*) from mine", [], |r| r.get::<_, i64>(0))?, 0);
            assert!(c.query_row("pragma foreign_keys", [], |r| r.get::<_, bool>(0))?);
        }
        second.set_note("test", "second")?;
        assert_eq!(first.note("test")?.as_deref(), Some("first"));
        assert_eq!(second.note("test")?.as_deref(), Some("second"));
        drop((first, second));
        assert_eq!(Store::sandbox(5)?.note("test")?, None);
        Ok(())
    }

    #[test]
    fn a_database_writer_holds_the_publication_guard_until_commit() -> Result<()> {
        let dir = tempfile::tempdir_in("/var/tmp")?;
        let db = Store::open(dir.path())?;
        let publication = std::fs::File::open(dir.path())?;
        db.step(|tx| {
            assert!(matches!(publication.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
            tx.execute("insert into meta values('test','saved')", [])?;
            Ok(())
        })?;
        publication.try_lock()?;
        assert_eq!(db.note("test")?.as_deref(), Some("saved"));
        Ok(())
    }

    #[test]
    fn version_one_upgrade_tracks_permanent_removal_but_ignores_private_edits() -> Result<()> {
        let dir = tempfile::tempdir_in("/var/tmp")?;
        let old = Connection::open(dir.path().join("records.sqlite3"))?;
        old.execute_batch(STEPS[0])?;
        old.execute_batch(
            "pragma user_version=1;
            insert into things(kind,id,body,at,app,why,action,born)
            values('Note','old','{\"title\":\"Meeting\"}',0,'owner','fixture',0,1),
                  ('keep 1','draft','{\"value\":\"other\"}',0,'owner','fixture',0,2);",
        )?;
        drop(old);
        let store = Store::open(dir.path())?;
        assert_eq!(store.shared_revision()?, 1);
        let who = Who::default();
        store.edit(&[Edit::Delete { kind: "Note".into(), id: "old".into() }], &who)?;
        let removal = store.review_removal("Note", "old")?;
        store.edit(&[Edit::Add { kind: "Note".into(), id: "new".into(), body: json!({"title":"Newer"}) }], &who)?;
        let mark = store.shared_revision()?;
        store.edit(&[Edit::Delete { kind: "keep 1".into(), id: "draft".into() }], &who)?;
        assert_eq!(store.shared_revision()?, mark);
        store.remove_history(&removal)?;
        drop(store);
        let store = Store::open(dir.path())?;
        assert!(store.shared_revision()? > mark);
        assert_eq!(store.get("Note", "new")?.unwrap()["title"], "Newer");
        Ok(())
    }

    #[test]
    fn old_occurrence_overrides_can_be_repaired_one_field_at_a_time() -> Result<()> {
        use serde_json::Value;
        for step in 1..=SCHEMA_VERSION {
            let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
            let start = "2026-12-24T15:00:00Z".parse::<jiff::Timestamp>()?.as_millisecond();
            let end = start + 3_600_000;
            let old = Connection::open(dir.path().join("records.sqlite3"))?;
            for schema in &STEPS[..step] {
                old.execute_batch(schema)?;
            }
            old.pragma_update(None, "user_version", step as i64)?;
            let body = json!({
                "title":"Schedule", "place":"Studio", "start":start, "end":end, "repeat":{"every":"week"},
                "@moved":{"2026-12-24":[start,end,{"title":false,"place":12}]}
            });
            old.execute(
                "insert into things(seq,kind,id,body,t0,t1,far,at,app,why,action,born) values (1,'Event','weekly',?1,?2,?3,1,0,'owner','appointment',1,1)",
                params![body.to_string(), start, end],
            )?;
            drop(old);
            let db = Store::open(dir.path())?;
            db.set_zone(TimeZone::UTC);
            let event = "weekly@2026-12-24";
            assert_eq!(db.get("Event", "weekly")?, Some(body.clone()));
            assert_eq!(db.get("Event", event)?.unwrap()["title"], false);
            let change = |id: &str, name: &str, value: Value| {
                let edit = Edit::Change { kind: "Event".into(), id: id.into(), fields: [(name.into(), value)].into_iter().collect() };
                db.edit(&[edit], &Who::default())
            };
            change("weekly", "title", json!("Review"))?;
            change(event, "title", json!("Kickoff"))?;
            let partial = db.get("Event", event)?.unwrap();
            assert_eq!(partial["title"], "Kickoff");
            assert_eq!(partial["place"], 12);
            change(event, "place", json!("Office"))?;
            assert_eq!(db.versions("Event", "weekly")?[0].body, Some(body));
            drop(db);
            let db = Store::open(dir.path())?;
            db.set_zone(TimeZone::UTC);
            assert_eq!(db.get("Event", event)?.unwrap()["title"], "Kickoff");
            assert_eq!(db.get("Event", event)?.unwrap()["place"], "Office");
            assert_eq!(db.get("Event", "weekly")?.unwrap()["title"], "Review");
        }
        Ok(())
    }

    #[test]
    fn repairing_old_occurrence_links_can_resume_and_follow_an_older_writer() -> Result<()> {
        use crate::data::put;
        // Earlier writers rebuilt links from the series fields alone.
        let older_save = |c: &Connection, project: &str, field: &str| -> Result<i64> {
            let body = json!({
                "title":"Original", "project":"first", "start":0, "end":3_600_000, "repeat":{"every":"week"},
                "@moved":{
                    "1970-01-01":[0,3_600_000,{"project":project,"team":[false,"third"]}],
                    "1970-01-08":[604_800_000,608_400_000,{(field):project}]
                }
            });
            c.execute("delete from refs where kind='Appointment' and id='weekly'", [])?;
            c.execute("insert into refs values('Appointment','weekly','Project','first')", [])?;
            put(c, Space::LIVE, "Appointment", "weekly", Some(&body), &Who::default())
        };
        let remove = |db: &Store, id: &str| db.edit(&[Edit::Delete { kind: "Project".into(), id: id.into() }], &Who::default());
        for step in 1..=SCHEMA_VERSION {
            let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
            let file = dir.path().join("records.sqlite3");
            let old = Connection::open(&file)?;
            for schema in &STEPS[..step] {
                old.execute_batch(schema)?;
            }
            old.pragma_update(None, "user_version", step as i64)?;
            let schema = json!({"records":{},"enums":{},"fields":[
                {"name":"project","shape":{"Id":"Project"},"defaulted":false,"about":""},
                {"name":"backup","shape":{"Id":"Project"},"defaulted":true,"about":""},
                {"name":"team","shape":{"List":{"Id":"Project"}},"defaulted":true,"about":""}
            ]});
            old.execute("insert into fields values('Appointment',?,1)", [schema.to_string()])?;
            for id in ["first", "second", "third"] {
                put(&old, Space::LIVE, "Project", id, Some(&json!({"name":id})), &Who::default())?;
            }
            let original = older_save(&old, "second", "project")?;
            old.execute_batch("create trigger interrupt before insert on refs when new.item='third' begin select raise(abort,'interrupted'); end;")?;
            drop(old);
            assert!(Store::open(dir.path()).is_err());
            let old = Connection::open(&file)?;
            assert_eq!(old.query_row("select count(*) from refs", [], |r| r.get::<_, i64>(0))?, 1);
            old.execute_batch("drop trigger interrupt")?;
            drop(old);
            let db = Store::open(dir.path())?;
            assert_eq!(db.newest()?, original);
            assert!(remove(&db, "second").is_err());
            assert!(remove(&db, "third").is_err());
            drop(db);

            let old = Connection::open(&file)?;
            let other_field = older_save(&old, "missing", "backup")?;
            let later = older_save(&old, "missing", "project")?;
            drop(old);
            let db = Store::open(dir.path())?;
            assert_eq!(db.newest()?, later);
            assert_eq!(db.versions("Appointment", "weekly")?.len(), 3);
            assert!(remove(&db, "third").is_err());
            remove(&db, "second")?;
            let change = |field: &str, value: &str| {
                let fields = [(field.into(), json!(value))].into_iter().collect();
                db.edit(&[Edit::Change { kind: "Appointment".into(), id: "weekly@1970-01-01".into(), fields }], &Who::default())
            };
            // Moving a broken link to another field must fail, even on
            // the same date. Restoring only the original title is safe.
            assert!(db.restore("Appointment", "weekly", other_field, 1).is_err());
            change("title", "Corrected")?;
            db.restore("Appointment", "weekly", later, 2)?;
            assert_eq!(db.get("Appointment", "weekly@1970-01-01")?.unwrap()["title"], "Original");
            change("project", "first")?;
            let repaired = db.newest()?;
            assert!(change("project", "missing").is_err());
            assert!(db.apply_inverse(&db.plan_inverse(repaired)?, 3).is_err());
            assert!(db.restore("Appointment", "weekly", later, 5).is_err());
            assert_eq!(db.newest()?, repaired);
            assert_eq!(db.get("Appointment", "weekly@1970-01-01")?.unwrap()["project"], "first");
            assert_eq!(db.get("Appointment", "weekly@1970-01-08")?.unwrap()["project"], "missing");
        }
        Ok(())
    }
}
