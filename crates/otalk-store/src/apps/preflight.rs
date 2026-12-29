//! Resolve a package against public kind declarations. The app and its
//! checks never receive a connection to the recipient's store.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use otalk_lang::{Program, access::Access};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Serialize;
use serde_json::{Map, json};

use super::{Ready, Store, Version, names_for_kinds, selected_vias};
use crate::{Space, schema};

#[derive(Serialize)]
pub struct KindMatch {
    pub id: String,
    pub resolution: &'static str,
    pub collection: String,
    pub source_schema: Option<String>,
    pub target_schema: String,
    pub mapping: String,
}

pub struct Plan {
    pub kinds: BTreeMap<String, KindMatch>,
    /// The operation and underlying fields, in permission review order.
    pub permissions: Vec<(String, BTreeSet<String>)>,
}

/// SQLite can create WAL files even when the main database is read-only.
/// With no writer, hold its lock and read a clean checkpoint directly.
fn catalog<T>(folder: &Path, empty: impl FnOnce() -> Result<T>, read: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    let file = folder.join("records.sqlite3");
    if !file.try_exists()? {
        return empty();
    }
    let lock = File::open(folder.join("writer.lock"))?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let mut db = match lock.try_lock_shared() {
        Ok(()) => {
            for suffix in ["-wal", "-journal"] {
                let log = folder.join(format!("records.sqlite3{suffix}"));
                ensure!(!log.try_exists()? || log.metadata()?.len() == 0, "Open the local app to finish recovering its records, then try again.");
            }
            let name: String = file.as_os_str().as_encoded_bytes().iter().map(|b| if *b == b'/' { "/".to_owned() } else { format!("%{b:02x}") }).collect();
            Connection::open_with_flags(format!("file:{name}?immutable=1"), flags | OpenFlags::SQLITE_OPEN_URI)?
        }
        Err(std::fs::TryLockError::WouldBlock) => Connection::open_with_flags(file, flags)?,
        Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
    };
    let tx = db.transaction()?;
    let version = tx.query_row("pragma user_version", [], |r| r.get::<_, i64>(0))?;
    ensure!((1..=crate::db::SCHEMA_VERSION as i64).contains(&version), "Open the local app with a compatible Data Kit before trying this package.");
    let out = read(&tx)?;
    tx.commit()?;
    Ok(out)
}

fn owner(db: &Connection, name: &str) -> Result<Option<String>> {
    let found = db
        .prepare_cached(
            "select case when a.version>0 and a.private=0 and a.removed is null then a.origin end
             from fields f left join apps a on a.id=f.app where f.kind=?",
        )?
        .query_row([name], |r| r.get::<_, Option<String>>(0))
        .optional()?;
    match found {
        Some(Some(id)) => Ok(Some(id)),
        None if super::kind_row(db, name)?.is_none() => Ok(None),
        _ => bail!("This collection is unavailable. Try the package in a separate profile."),
    }
}

fn resolve(db: &Connection, id: &str, feature: bool, program: Arc<Program>) -> Result<(Ready, Plan)> {
    // A package with the same spelling as a local app cannot claim its
    // identity. Only a feature checked against that installation can.
    let app = if feature { db.query_row("select id from apps where origin=? and private=0 and removed is null", [id], |row| row.get(0)).optional()?.unwrap_or(0) } else { 0 };
    let mut kinds: BTreeSet<_> = program.brings.iter().map(|i| program.types.records[*i as usize].name.clone()).collect();
    for lens in &program.lenses {
        kinds.extend([lens.from.clone(), lens.name.clone()]);
    }
    for need in &program.needs {
        if let Access::Read(k) | Access::Add(k) | Access::Change(k) | Access::Delete(k) = &need.access {
            kinds.insert(k.clone());
        }
    }
    for kind in &kinds {
        if !program.lenses.iter().any(|lens| lens.name == *kind) {
            owner(db, kind)?;
        }
    }
    let aliases = names_for_kinds(db, &program, app)?;
    for name in aliases.values() {
        owner(db, name)?;
    }
    let extra = Map::from_iter([("kinds".into(), json!(aliases))]);
    let vias = selected_vias(db, &program, &extra, app, Some(id), |k| kinds.contains(k))?;
    let version = Version { id: 0, app, change: 0, at: 0, name: program.name.clone(), parts: Arc::default() };
    let ready = Ready { app, program, version, vias, mapped_at: 0 };
    let mut matches = BTreeMap::new();
    for (kind, via) in &ready.vias {
        let types = &ready.program.types;
        let index = types.record(kind).context("This kind has no declaration.")?;
        let source_schema = schema::local_fingerprint(db, &via.kind)?;
        let target_schema = schema::declared_fingerprint(types, index)?;
        let resolution = if !via.lenses.is_empty() {
            "lens"
        } else if kind != &via.kind {
            "separate"
        } else if source_schema.is_some() {
            "direct"
        } else {
            "new"
        };
        let mapping = crate::batch::digest(&(owner(db, &via.kind)?, format!("{:?}", via.lenses)))?;
        matches.insert(kind.to_string(), KindMatch { id: format!("{id}/{kind}"), collection: via.kind.to_string(), resolution, source_schema, target_schema, mapping });
    }
    let mut permissions = Vec::new();
    for need in &ready.program.needs {
        permissions.push((ready.real(&need.access).to_string(), ready.required_fields(&need.access)?));
    }
    Ok((ready, Plan { kinds: matches, permissions }))
}

impl Store {
    /// Look up the last binding, including an earlier revision that the
    /// profile has replaced since the last time the app opened.
    pub fn source_owner(folder: &Path, name: &str) -> Result<Option<String>> {
        catalog(folder, || Ok(None), |db| Ok(db.query_row("select case when private=0 then origin else '' end from apps where name=? and removed is null", [name], |row| row.get(0)).optional()?))
    }

    /// Resolve only the candidate's schemas and run the normal lens laws on
    /// generated records after closing the read transaction. No grants apply.
    pub fn match_kinds(folder: &Path, id: &str, feature: bool, program: Arc<Program>) -> Result<Plan> {
        let empty = Self::sandbox(1)?;
        let read = |db: &Connection| resolve(db, id, feature, program.clone());
        let (ready, plan) = catalog(folder, || empty.read(read), read)?;
        if !ready.program.lenses.is_empty() {
            empty.read(|db| crate::fit::try_all(db, Space::EMPTY, &empty.zone(), &ready, true))?;
        }
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Door, Long, Parts};

    fn program(code: &str) -> Result<Arc<Program>> {
        otalk_lang::compile(otalk_lang::Inputs { app: code, ..Default::default() }).map(Arc::new).map_err(|e| anyhow::anyhow!("{}", e.show()))
    }

    #[test]
    fn a_private_lens_field_uses_the_installation_id_before_the_first_binding() -> Result<()> {
        let folder = tempfile::tempdir_in("/var/tmp")?;
        let code = r#"app ShiftLog {
            needs Shift read, change because "Choose a color for each shift."
            view { for s in Shift.all() { Button(s.tag, press: () => { change s { tag = "red" } }) } }
        }
        kind Slot { title: Text }
        kind Shift { label: Text, tag: Text }
        lens Shift from Slot {
            label = title
            tag = kept("blue")
        }"#;
        let id = "shift-log";
        let parts = Parts { code: code.into(), ..Default::default() };
        let trial = Store::match_kinds(folder.path(), id, false, program(code)?)?;
        let feature = Store::match_kinds(folder.path(), id, true, program(code)?)?;
        let store = Store::open(folder.path())?;
        let before = store.ready_for_review(0, Some(id), &parts, &[])?;
        let bound = store.bind(id, parts, 1)?;
        let write = &bound.program.needs[1].access;
        let fields = bound.required_fields(write)?;
        assert!(fields.contains("@shift-log.Shift.tag"));
        assert_eq!(before.required_fields(write)?, fields);
        assert_eq!(trial.permissions[1].1, fields);
        assert_eq!(feature.permissions[1].1, fields);
        Ok(())
    }

    #[test]
    fn a_compatibility_lens_resolves_as_it_does_for_a_granted_read() -> Result<()> {
        let folder = tempfile::Builder::new().prefix("otalk plus?#").tempdir_in("/var/tmp")?;
        let old = r#"app Timer {
            needs Visit read because "Show each visit"
            view { for v in Visit.all() { Text(v.label) } }
        }
        kind Visit { label: Text, minutes: Int }"#;
        let current = format!(
            r#"{}
            kind Previous {{ label: Text, minutes: Int }}
            lens Previous from Visit {{
                label = label
                minutes = minutes / 1min
            }}"#,
            old.replace("minutes: Int", "minutes: Duration")
        );
        let client = old.replace("app Timer", "app Reception");
        let mapping = {
            let store = Store::open(folder.path())?;
            store.bind("timer", Parts { code: old.into(), ..Default::default() }, 1)?;
            store.bind("reception", Parts { code: client.clone(), ..Default::default() }, 2)?;
            store.bind("timer", Parts { code: current, ..Default::default() }, 3)?;
            let read = store.bound("reception")?;
            store.grant(&read, &read.program.needs[0].access, Long::Once, 4)?;
            let plan = Store::match_kinds(folder.path(), "reception", true, program(&client)?)?;
            assert_eq!(plan.kinds["Visit"].resolution, "lens");
            assert_eq!(plan.permissions[0].1, BTreeSet::from(["label".into(), "minutes".into()]));
            Door::new(&store, read).describe("Visit".into(), 5)?.mapping.unwrap()
        };
        let plan = Store::match_kinds(folder.path(), "reception", false, program(&client)?)?;
        let kind = &plan.kinds["Visit"];
        assert_eq!(kind.id, mapping.id);
        assert_eq!(kind.source_schema.as_deref(), Some(mapping.source_schema.as_str()));
        assert_eq!(kind.target_schema, mapping.target_schema);
        Ok(())
    }

    #[test]
    fn matching_rejects_private_or_unowned_schemas_and_creates_no_files() -> Result<()> {
        let root = tempfile::tempdir_in("/var/tmp")?;
        let folder = root.path().join("records");
        let code = r#"app Timer {
            needs Visit read because "Show recent visits"
            view { for v in Visit.all() { Text(v.label) } }
        }
        kind Visit { label: Text }"#;
        let inspect = || Store::match_kinds(&folder, "timer", true, program(code)?);
        assert_eq!(inspect()?.kinds["Visit"].resolution, "new");
        assert!(!folder.try_exists()?);
        let store = Store::open(&folder)?;
        let timer = store.bind("timer", Parts { code: code.into(), ..Default::default() }, 1)?;
        assert_eq!(inspect()?.kinds["Visit"].resolution, "direct");
        store.step(|tx| Ok(tx.execute("update apps set private=1 where id=?", [timer.app])?))?;
        assert!(inspect().is_err());
        store.step(|tx| Ok(tx.execute("update fields set app=999 where kind='Visit'", [])?))?;
        assert!(inspect().is_err());
        Ok(())
    }
}
