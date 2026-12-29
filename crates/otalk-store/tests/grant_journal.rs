use anyhow::Result;
use otalk_lang::access::Access;
use otalk_store::{Door, Long, May, Parts, Scope, Store};
use rusqlite::{Connection, OpenFlags};

fn log(title: &str) -> Parts {
    let code = r#"app Log {
        needs Entry read, change because "Rename a log entry."
        view {
            for e in Entry.all {
                Button(e.title, press: () => { change e { title = "Renamed" } })
            }
        }
    }
    kind Entry {
        title: Text
        note: Text
    }"#;
    Parts { title: title.into(), code: code.into(), ..Parts::default() }
}

#[test]
fn carrying_eligible_scopes_is_atomic_and_preserves_each_decision() -> Result<()> {
    let dir = tempfile::tempdir_in("/var/tmp")?;
    let store = Store::open(dir.path())?;
    let old = store.bind("log", log("Old"), 0)?;
    let read = Access::Read("Entry".into());
    let change = Access::Change("Entry".into());
    let caller = Scope { caller: "billing@one".into(), ..Default::default() };
    let stable = Scope { layer: "week".into(), ..Default::default() };
    let changed = Scope { layer: "rates".into(), ..Default::default() };
    store.grant(&old, &read, Long::Once, 0)?;
    store.grant(&old, &change, Long::Always, 0)?;
    store.grant_read(&old, "Entry", &caller, Long::Quarter, 0, &["title"])?;
    store.grant_scoped(&old, &read, &stable, Long::Always, 0)?;
    store.grant_scoped(&old, &read, &changed, Long::Always, 0)?;
    let new = store.bind("log", log("New"), 1)?;
    store.revoke(&new, &change)?;
    let before = store.gate_count();
    let scopes = [Scope::default(), caller.clone(), stable.clone()];
    let mut door = Door::new(&store, new.clone());
    assert_eq!(store.carry_grants_for(&old, &new, &[], 2)?, 0);
    let db = Connection::open(dir.path().join("access.sqlite3"))?;
    db.execute_batch("create trigger stop_carry before insert on grants when new.scope like '%billing@one%' begin select raise(abort, 'interrupted'); end;")?;
    assert!(store.carry_grants_for(&old, &new, &scopes, 2).is_err());
    assert_eq!(store.gate_count(), before);
    assert_eq!(door.may_now(&read, 2)?, May::Ask);
    db.execute_batch("drop trigger stop_carry")?;
    assert_eq!(store.carry_grants_for(&old, &new, &scopes, 3)?, 3);
    assert_eq!(store.gate_count(), before + 1);
    // The base write was revoked, the caller is separate and the next
    // read must remain available to the app after a permission review.
    assert_eq!(store.always_allowed(&new)?, [(stable.layer.clone(), read.to_string())].into());
    assert_eq!(door.dispatch(&read, 4)?, May::Yes);
    assert_eq!(store.carry_grants_for(&old, &new, &scopes, 5)?, 0);
    assert_eq!(door.dispatch(&read, 5)?, May::Ask);
    assert_eq!(door.may_now(&change, 5)?, May::No);
    door.scope = caller;
    assert_eq!(door.may_now(&read, 5)?, May::Yes);
    assert!(door.check_fields("Entry", ["note"]).is_err());
    assert_eq!(door.may_now(&read, 900_000)?, May::Ask);
    door.scope.layer = stable.layer.clone();
    assert_eq!(door.may_now(&read, 5)?, May::Ask);
    door.scope = stable;
    assert_eq!(door.may_now(&read, 5)?, May::Yes);
    door.scope = changed;
    assert_eq!(door.may_now(&read, 5)?, May::Ask);
    Ok(())
}

#[test]
fn upgrade_preserves_decisions_and_an_interrupted_owner_cannot_replay_a_grant() -> Result<()> {
    const CHILD: &str = "OTALK_TEST_ACCESS_WAL";
    let read = Access::Read("Entry".into());
    let change = Access::Change("Entry".into());
    if let Some(dir) = std::env::var_os(CHILD) {
        let folder = std::path::Path::new(&dir);
        let db = Store::open(folder)?;
        assert!(Store::open(folder).is_err());
        let reader = Connection::open_with_flags(folder.join("access.sqlite3"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        assert_eq!(reader.query_row("pragma journal_mode", [], |r| r.get::<_, String>(0))?, "wal");
        let app = db.bound("log")?;
        let door = Door::new(&db, app.clone());
        assert_eq!(door.may_now(&change, 1)?, May::Yes);
        assert_eq!(door.dispatch(&read, 1)?, May::Yes);
        db.revoke(&app, &change)?;
        // Exit before SQLite can checkpoint the last writer on close.
        std::process::exit(0);
    }
    let dir = tempfile::tempdir_in("/var/tmp")?;
    {
        let db = Store::open(dir.path())?;
        let app = db.bind("log", log("Log"), 0)?;
        db.grant(&app, &read, Long::Once, 0)?;
        db.grant(&app, &change, Long::Always, 0)?;
    }
    let old = Connection::open(dir.path().join("access.sqlite3"))?;
    assert_eq!(old.query_row("pragma journal_mode=delete", [], |r| r.get::<_, String>(0))?, "delete");
    drop(old);
    let child = std::process::Command::new(std::env::current_exe()?).args(["--exact", "upgrade_preserves_decisions_and_an_interrupted_owner_cannot_replay_a_grant"]).env(CHILD, dir.path()).output()?;
    assert!(child.status.success(), "{} {}", String::from_utf8_lossy(&child.stdout), String::from_utf8_lossy(&child.stderr));
    assert!(dir.path().join("access.sqlite3-wal").is_file());
    for _ in 0..2 {
        let db = Store::open(dir.path())?;
        let door = Door::new(&db, db.bound("log")?);
        assert_eq!(door.may_now(&read, 2)?, May::Ask);
        assert_eq!(door.may_now(&change, 2)?, May::No);
    }
    Ok(())
}
