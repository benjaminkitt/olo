use super::*;

fn cell(kind: Kind, text: &str) -> Cell {
    Cell { kind, text: text.to_owned() }
}

#[test]
fn creating_a_database_never_replaces_a_file_and_typed_rows_round_trip() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stop = Arc::new(AtomicBool::new(false));
    let path = tmp.path().join("Records.sqlite");
    let file = File::create(&path, &stop)?;
    let empty = browse(file.clone(), "", 0, &stop)?;
    let create = Change::Create { name: "My \"data\"".into(), columns: "label, price REAL, notes TEXT, picture BLOB".into() };
    let at = apply(&empty.at, &create, &stop)?;
    let cells = vec![cell(Kind::Default, ""), cell(Kind::Text, "O'Neil"), cell(Kind::Real, "4.25"), cell(Kind::Null, ""), cell(Kind::Blob, "00EAFF")];
    apply(&at, &Change::Save { original: None, cells: cells.clone() }, &stop)?;
    assert!(File::create(&path, &stop).is_err());
    let view = browse(file.clone(), &at.name, 0, &stop)?;
    let row = &view.page.as_ref().unwrap().rows[0];
    assert_eq!(row.cells[0], cell(Kind::Integer, "1"));
    assert_eq!(row.cells[1..], cells[1..]);
    apply(&at, &Change::Delete(row.clone()), &stop)?;
    assert!(browse(file, &at.name, 0, &stop)?.page.unwrap().rows.is_empty());
    Ok(())
}

#[test]
fn a_stale_edit_and_a_cascading_delete_leave_other_rows_alone() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stop = Arc::new(AtomicBool::new(false));
    let path = tmp.path().join("Customers.db");
    let other = Connection::open(&path)?;
    other.execute_batch(
        "CREATE TABLE customers(region TEXT, code INTEGER, name TEXT, PRIMARY KEY(region,code)) WITHOUT ROWID;
        CREATE TABLE orders(region TEXT, code INTEGER, FOREIGN KEY(region,code) REFERENCES customers ON DELETE CASCADE);
        INSERT INTO customers VALUES ('UK',1,'Ada'),('DE',1,'Anja');
        INSERT INTO orders VALUES ('DE',1)",
    )?;
    let file = File::open(&path)?;
    let view = browse(file.clone(), "customers", 0, &stop)?;
    let first = view.page.unwrap().rows.remove(0);
    let mut cells = first.cells.clone();
    cells[2] = cell(Kind::Text, "Anna");
    let edit = Change::Save { original: Some(first.clone()), cells };
    assert!(apply(&view.at, &Change::Delete(first), &stop).is_err());
    assert_eq!(other.query_row("SELECT count(*) FROM orders", [], |r| r.get::<_, i64>(0))?, 1);
    apply(&view.at, &edit, &stop)?;
    assert!(apply(&view.at, &edit, &stop).is_err());
    let names = query(&file, "SELECT name FROM customers ORDER BY region", 0, &stop)?;
    assert_eq!(names.rows[0].cells[0].text, "Anna");
    assert_eq!(names.rows[1].cells[0].text, "Ada");
    let replacement = tmp.path().join("other.db");
    other.execute("VACUUM INTO ?1", [replacement.to_str().unwrap()])?;
    fs::rename(replacement, path)?;
    assert!(apply(&view.at, &Change::Create { name: "extra".into(), columns: "name".into() }, &stop).is_err());
    Ok(())
}

#[test]
fn browsing_and_read_only_queries_page_without_running_side_effects() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stop = Arc::new(AtomicBool::new(false));
    let path = tmp.path().join("events.sqlite");
    let db = Connection::open(&path)?;
    db.execute_batch(
        "CREATE TABLE events(rowid TEXT, stamp INTEGER);
        WITH RECURSIVE series(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM series WHERE i < 70)
        INSERT INTO events SELECT 'same', i FROM series;
        CREATE VIEW recent AS SELECT * FROM events WHERE stamp > 60;
        CREATE TRIGGER audit AFTER DELETE ON EVENTS BEGIN SELECT 1; END;",
    )?;
    let file = File::open(&path)?;
    let view = browse(file.clone(), "events", 0, &stop)?;
    let first = view.page.unwrap();
    assert!(first.more);
    assert_eq!(first.rows.len(), PAGE);
    assert!(apply(&view.at, &Change::Delete(first.rows[0].clone()), &stop).is_err());
    let second = browse(file.clone(), "events", PAGE, &stop)?.page.unwrap();
    assert_eq!(second.rows.len(), 6);
    assert!(!second.more);
    let sql = "WITH events_by_date AS (SELECT stamp FROM events) SELECT stamp FROM events_by_date ORDER BY stamp";
    assert_eq!(query(&file, sql, PAGE, &stop)?.rows[0].cells[0].text, "65");
    for command in
        ["PRAGMA writable_schema = ON", "ATTACH ':memory:' AS extra", "SELECT 1; DELETE FROM events", "WITH x AS (SELECT 1) DELETE FROM events RETURNING stamp", "SELECT * FROM pragma_database_list"]
    {
        assert!(query(&file, command, 0, &stop).is_err(), "{command}");
    }
    assert_eq!(query(&file, "SELECT count(*) FROM recent", 0, &stop)?.rows[0].cells[0].text, "10");
    stop.store(true, Ordering::Relaxed);
    assert!(query(&file, sql, 0, &stop).is_err());
    Ok(())
}

#[test]
fn a_reviewed_batch_checks_every_original_and_rolls_back_schema_and_data_together() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stop = Arc::new(AtomicBool::new(false));
    let path = tmp.path().join("tasks.sqlite");
    let other = Connection::open(&path)?;
    other.execute_batch(
        "CREATE TABLE tasks(id INTEGER PRIMARY KEY, title TEXT);
        INSERT INTO tasks VALUES (1,'Call'), (2,'Visit')",
    )?;
    let file = File::open(&path)?;
    let db = browse(file.clone(), "tasks", 0, &stop)?;
    let rows = db.page.unwrap().rows;
    let edit = |i: usize, text: &str| {
        let mut cells = rows[i].cells.clone();
        cells[1] = cell(Kind::Text, text);
        Change::Save { original: Some(rows[i].clone()), cells }
    };
    let updates = Group::new(&db.at, "Tasks", vec![edit(0, "Call Mae"), edit(1, "Visit Tess")]);
    let mut index = Group::new(&db.at, "Index", vec![]);
    index.sql.push("CREATE UNIQUE INDEX by_title ON tasks(title)".into());
    let batch = [index.clone(), updates];
    other.execute("UPDATE tasks SET title='Travel' WHERE id=2", [])?;
    assert!(commit(&db.at, &batch, &stop).is_err());
    assert_eq!(other.query_row("SELECT title FROM tasks WHERE id=1", [], |r| r.get::<_, String>(0))?, "Call");
    assert_eq!(other.query_row("SELECT COUNT(*) FROM sqlite_schema WHERE name='by_title'", [], |r| r.get::<_, i64>(0))?, 0);
    other.execute("UPDATE tasks SET title='Visit' WHERE id=2", [])?;
    let next = commit(&db.at, &batch, &stop)?;
    let plan = read(&file, "SELECT * FROM tasks WHERE title='Call Mae'", 0, true, &stop)?;
    assert!(plan.rows.iter().any(|r| r.cells[3].text.contains("by_title")));
    let mut ddl = Group::new(&next, "Schema", vec![]);
    ddl.sql.extend(["ALTER TABLE tasks ADD COLUMN priority INTEGER NOT NULL DEFAULT '1'".into(), "ALTER TABLE tasks RENAME COLUMN priority TO importance".into()]);
    let fresh = commit(&next, &[ddl], &stop)?;
    assert_eq!(other.query_row("SELECT importance FROM tasks WHERE title='Visit Tess'", [], |r| r.get::<_, i64>(0))?, 1);
    other.execute_batch("CREATE TRIGGER writes AFTER UPDATE ON tasks BEGIN DELETE FROM tasks; END;")?;
    let latest = browse(file, &fresh.name, 0, &stop)?;
    let mut unsafe_change = Group::new(&latest.at, "Update", vec![]);
    unsafe_change.sql.push("UPDATE tasks SET title='Other' WHERE id=1".into());
    assert!(commit(&latest.at, &[unsafe_change], &stop).is_err());
    assert_eq!(other.query_row("SELECT count(*) FROM tasks", [], |r| r.get::<_, i64>(0))?, 2);
    Ok(())
}

#[test]
fn a_grid_edit_cannot_follow_a_renamed_column_in_the_same_transaction() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stop = Arc::new(AtomicBool::new(false));
    let path = tmp.path().join("Directory.sqlite");
    let db = Connection::open(&path)?;
    db.execute_batch(
        "CREATE TABLE contacts(id INTEGER PRIMARY KEY, email TEXT, phone TEXT);
                      INSERT INTO contacts VALUES(1,'old@example.invalid','555-0100')",
    )?;
    let grid = browse(File::open(&path)?, "contacts", 0, &stop)?;
    let page = grid.page.unwrap();
    let original = page.rows[0].clone();
    let mut cells = original.cells.clone();
    cells[1] = cell(Kind::Text, "new@example.invalid");
    let mut edit = Group::new(&grid.at, "Edit Row", vec![Change::Save { original: Some(original), cells }]);
    edit.columns = page.columns;

    // The row still has the same ID and ordered values after the rename.
    let mut rename = Group::new(&grid.at, "Rename", vec![]);
    rename.sql.extend([
        "ALTER TABLE contacts RENAME COLUMN email TO old_email".into(),
        "ALTER TABLE contacts RENAME COLUMN phone TO email".into(),
        "ALTER TABLE contacts RENAME COLUMN old_email TO phone".into(),
    ]);
    assert!(commit(&grid.at, &[rename, edit.clone()], &stop).is_err());
    let contact = || db.query_row("SELECT email, phone FROM contacts", [], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)));
    assert_eq!(contact()?, ("old@example.invalid".into(), "555-0100".into()));
    commit(&grid.at, &[edit], &stop)?;
    assert_eq!(contact()?, ("new@example.invalid".into(), "555-0100".into()));
    Ok(())
}

#[test]
fn repeated_edits_follow_the_saved_key_and_generated_values_but_still_detect_conflicts() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stop = Arc::new(AtomicBool::new(false));
    let path = tmp.path().join("Visitation.sqlite");
    let file = Connection::open(&path)?;
    file.execute_batch(
        "CREATE TABLE visits(id INTEGER PRIMARY KEY, note TEXT, count INTEGER, total INTEGER GENERATED ALWAYS AS (count*3) STORED);
        INSERT INTO visits(id,note,count) VALUES (1,'Cedar Point',2),(2,'Willow Marsh',6)",
    )?;
    let db = browse(File::open(&path)?, "visits", 0, &stop)?;
    let mut preview = db.page.unwrap().rows.remove(0);
    let mut edits = Vec::new();
    for (column, value) in [(0, cell(Kind::Integer, "41")), (2, cell(Kind::Text, "0005")), (1, cell(Kind::Text, "North shore"))] {
        let original = preview.clone();
        preview.cells[column] = value;
        edits.push(Group::new(&db.at, "Edit", vec![Change::Save { original: Some(original), cells: preview.cells.clone() }]));
    }
    let mut sql = Group::new(&db.at, "Correction", vec![]);
    sql.sql.push("UPDATE visits SET note='Elsewhere' WHERE id=41".into());
    edits.insert(2, sql);
    assert!(commit(&db.at, &edits, &stop).is_err());
    let read = || file.query_row("SELECT id,note,count,total FROM visits WHERE id<>2", [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?)));
    assert_eq!(read()?, (1, "Cedar Point".into(), 2, 6));
    edits.remove(2);
    commit(&db.at, &edits, &stop)?;
    assert_eq!(read()?, (41, "North shore".into(), 5, 15));
    Ok(())
}

#[test]
fn nullable_foreign_keys_cannot_hide_a_missing_or_incompatible_parent() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stop = Arc::new(AtomicBool::new(false));
    let path = tmp.path().join("store.sqlite");
    let other = Connection::open(&path)?;
    other.execute_batch(
        "CREATE TABLE orders(item TEXT); INSERT INTO orders VALUES ('Bread');
        CREATE TABLE branches(city TEXT, name TEXT, PRIMARY KEY(city, name));",
    )?;
    let file = File::open(&path)?;
    let at = browse(file.clone(), "orders", 0, &stop)?.at;
    for parent in ["missing", "branches"] {
        let mut group = Group::new(&at, "Schema", vec![]);
        group.sql.push(format!("ALTER TABLE orders ADD COLUMN shop INTEGER REFERENCES {parent}"));
        assert!(commit(&at, &[group], &stop).is_err());
        assert_eq!(other.query_row("SELECT count(*) FROM pragma_table_info('orders')", [], |r| r.get::<_, i64>(0))?, 1);
    }
    let mut group = Group::new(&at, "Schema", vec![]);
    group.sql.push("CREATE TABLE Shops(id INTEGER PRIMARY KEY)".into());
    group.sql.push("ALTER TABLE orders ADD COLUMN shop INTEGER REFERENCES shops".into());
    commit(&at, &[group], &stop)?;
    assert_eq!(other.query_row("SELECT count(*) FROM orders WHERE shop IS NULL", [], |r| r.get::<_, i64>(0))?, 1);
    other.execute_batch("CREATE TABLE unlinked(store INTEGER REFERENCES Stores)")?;
    assert!(maintain(&file, Maintenance::Integrity, &stop)?.contains("missing table"));
    Ok(())
}

#[test]
fn filtered_exports_round_trip_csv_and_json_through_explicit_mapping_and_backup() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stop = Arc::new(AtomicBool::new(false));
    let path = tmp.path().join("library.sqlite");
    let db = Connection::open(&path)?;
    db.execute_batch(
        "CREATE TABLE source(id INTEGER PRIMARY KEY, title TEXT, value BLOB, note TEXT);
        CREATE TABLE copies(data BLOB, note TEXT, name TEXT);
        WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i < 90)
        INSERT INTO source SELECT i, CASE WHEN i>70 THEN '100%_Done' ELSE 'Outstanding' END, X'FF0001', NULL FROM seq;
        UPDATE source SET note='\\N' WHERE id=90",
    )?;
    let file = File::open(&path)?;
    let filter = Filter { column: Some("title".into()), search: "%_done".into(), sort: Some((0, false)), ..Default::default() };
    let view = browse_filtered(file.clone(), "source", 0, &filter, &stop)?;
    assert_eq!(view.page.as_ref().unwrap().rows[0].cells[0].text, "90");
    let dest = browse(file.clone(), "copies", 0, &stop)?;
    for json in [false, true] {
        let export_path = tmp.path().join(if json { "book.json" } else { "book.csv" });
        assert_eq!(export(&view.at, &filter, &[1, 2, 3], &export_path, json, &stop)?, 20);
        assert!(export(&view.at, &filter, &[0], &export_path, json, &stop).is_err());
        let source = crate::transfer::import(&export_path, json, &stop)?;
        let targets = source
            .names
            .iter()
            .map(|name| match name.as_str() {
                "value" => Some(0),
                "note" => Some(1),
                "title" => Some(2),
                _ => None,
            })
            .collect::<Vec<_>>();
        let group = crate::transfer::mapped(&dest.at, dest.schema.as_ref().unwrap(), &source, &targets, &stop)?;
        commit(&dest.at, &[group], &stop)?;
    }
    let archive = tmp.path().join("archive.sqlite");
    backup(&file, &archive, &stop)?;
    db.execute("DELETE FROM copies", [])?;
    assert!(backup(&file, &archive, &stop).is_err());
    let saved = Connection::open(&archive)?;
    assert_eq!(saved.query_row("SELECT COUNT(*) FROM copies WHERE data=x'ff0001' AND name='100%_Done' AND note IS NULL", [], |r| r.get::<_, i64>(0))?, 38);
    assert_eq!(saved.query_row("SELECT COUNT(*) FROM copies WHERE note='\\N'", [], |r| r.get::<_, i64>(0))?, 2);
    Ok(())
}

#[test]
fn composite_key_navigation_large_values_and_migration_keep_source_data() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stop = Arc::new(AtomicBool::new(false));
    let path = tmp.path().join("gallery.sqlite");
    let source = Connection::open(&path)?;
    source.execute_batch(
        "CREATE TABLE albums(series TEXT, number INTEGER, title TEXT, PRIMARY KEY(series,number)) WITHOUT ROWID;
        CREATE TABLE pictures(series TEXT, number INTEGER, image BLOB, FOREIGN KEY(series,number) REFERENCES albums);
        CREATE VIEW sizes AS SELECT length(image) AS bytes FROM pictures;
        INSERT INTO albums VALUES('A', 2, 'Mountains'), ('B', 2, 'Islands');
        INSERT INTO pictures VALUES('B',2,zeroblob(40000))",
    )?;
    let file = File::open(&path)?;
    let view = browse(file.clone(), "pictures", 0, &stop)?;
    let record = &view.page.as_ref().unwrap().rows[0];
    assert_eq!(record.cells[2].kind, Kind::Preview);
    assert_eq!(full_value(&view.at, record, 2, &stop)?.len(), 40000);
    let links = relationships(&view.at, &stop)?.links;
    let (target, filter) = links[0].target("pictures", &view.schema.as_ref().unwrap().columns, record)?;
    let albums = browse_filtered(file.clone(), &target, 0, &filter, &stop)?.page.unwrap();
    assert_eq!(albums.rows.len(), 1);
    assert_eq!(albums.rows[0].cells[2].text, "Islands");
    let target = tmp.path().join("target.sqlite");
    backup(&file, &target, &stop)?;
    let alter = Connection::open(&target)?;
    alter.execute_batch("ALTER TABLE pictures ADD COLUMN rating INTEGER DEFAULT 0; CREATE INDEX ratings ON pictures(rating);")?;
    let migration = compare(&view.at, &File::open(&target)?, &stop)?;
    assert!(source.prepare("SELECT rating FROM pictures").is_err());
    source.execute_batch(&migration.script)?;
    assert_eq!(source.query_row("SELECT length(image) FROM pictures WHERE rating=0", [], |r| r.get::<_, i64>(0))?, 40000);
    assert_eq!(source.query_row("SELECT bytes FROM sizes", [], |r| r.get::<_, i64>(0))?, 40000);
    Ok(())
}

#[test]
fn a_large_read_only_database_still_pages_searches_exports_and_backs_up() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("measurements.sqlite3");
    let stop = Arc::new(AtomicBool::new(false));
    Connection::open(&path)?.execute_batch(
        "CREATE TABLE samples(id INTEGER PRIMARY KEY, label TEXT NOT NULL, value REAL NOT NULL);
        WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<125000)
        INSERT INTO samples SELECT i, CASE WHEN i>124900 THEN 'late' ELSE 'early' END, i*0.25 FROM n;
        CREATE INDEX by_value ON samples(value)",
    )?;
    let file = File::open(&path)?;
    let first = browse(file.clone(), "samples", 0, &stop)?;
    let old = first.page.unwrap().rows.remove(0);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o444))?;
    assert!(apply(&first.at, &Change::Delete(old), &stop).is_err());
    let filtered = Filter { search: "late".into(), column: Some("label".into()), sort: Some((2, false)), ..Default::default() };
    let end = browse_filtered(file.clone(), "samples", PAGE, &filtered, &stop)?;
    assert!(end.read_only && end.schema.unwrap().read_only.is_some());
    let page = end.page.unwrap();
    assert_eq!(page.rows.len(), 36);
    assert_eq!(page.rows[0].cells[0].text, "124936");
    assert!(!page.more);
    assert_eq!(export(&end.at, &filtered, &[0, 1], &tmp.path().join("last.csv"), false, &stop)?, 100);
    let copy = tmp.path().join("writable.sqlite3");
    backup(&file, &copy, &stop)?;
    assert!(maintain(&file, Maintenance::Vacuum, &stop).is_err());
    let backup = File::open(&copy)?;
    maintain(&backup, Maintenance::Vacuum, &stop)?;
    maintain(&backup, Maintenance::Optimize, &stop)?;
    maintain(&backup, Maintenance::Integrity, &stop)?;
    assert_eq!(query(&backup, "SELECT count(*) FROM samples", 0, &stop)?.rows[0].cells[0].text, "125000");
    assert_eq!(query(&file, "SELECT id FROM samples ORDER BY id DESC", 124999, &stop)?.rows[0].cells[0].text, "1");
    Ok(())
}

#[test]
fn a_case_only_table_rename_preserves_rows_and_an_invalid_new_reference_rolls_back() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let stop = Arc::new(AtomicBool::new(false));
    let source_path = tmp.path().join("catalog.sqlite");
    let target_path = tmp.path().join("model.sqlite");
    let source = Connection::open(&source_path)?;
    let target = Connection::open(&target_path)?;
    source.execute_batch("CREATE TABLE items(name TEXT); INSERT INTO items VALUES('Oak');")?;
    target.execute_batch("CREATE TABLE Items(name TEXT);")?;
    let from = File::open(&source_path)?;
    let to = File::open(&target_path)?;
    let at = browse(from.clone(), "items", 0, &stop)?.at;
    source.execute_batch(&compare(&at, &to, &stop)?.script)?;
    assert_eq!(source.query_row("SELECT name FROM Items", [], |r| r.get::<_, String>(0))?, "Oak");
    target.execute_batch(
        "CREATE TABLE owners(id INTEGER PRIMARY KEY);
        ALTER TABLE Items ADD COLUMN owner INTEGER REFERENCES owners(id) DEFAULT 12;",
    )?;
    let at = browse(from, "Items", 0, &stop)?.at;
    assert!(source.execute_batch(&compare(&at, &to, &stop)?.script).is_err());
    assert!(source.is_autocommit());
    assert_eq!(source.query_row("SELECT name FROM Items", [], |r| r.get::<_, String>(0))?, "Oak");
    assert!(source.prepare("SELECT owner FROM Items").is_err());
    Ok(())
}
