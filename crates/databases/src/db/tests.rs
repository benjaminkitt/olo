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
