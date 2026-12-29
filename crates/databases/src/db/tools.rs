//! SQLite operations for data transfer, inspection and maintenance.

use super::*;
use rusqlite::backup::{Backup, StepResult};
use std::io::Write;

pub fn publish(path: &Path, stop: &AtomicBool, write: impl FnOnce(&mut fs::File) -> Result<()>) -> Result<()> {
    ensure!(path.is_absolute(), "Choose a destination folder.");
    unused(path)?;
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().context("Choose a file name.")?)?;
    write(temp.as_file_mut())?;
    temp.as_file_mut().flush()?;
    temp.as_file().sync_all()?;
    check_stop(stop)?;
    temp.persist_noclobber(path).context("Choose a name that no file uses yet.")?;
    Ok(())
}

pub fn backup(file: &File, path: &Path, stop: &Arc<AtomicBool>) -> Result<()> {
    ensure!(path.is_absolute(), "Choose a destination folder.");
    unused(path)?;
    let source = file.connect(false, stop)?;
    let temp = tempfile::NamedTempFile::new_in(path.parent().context("Choose a file name.")?)?;
    let dest = File::at(temp.path())?;
    {
        let mut target = dest.connect(true, stop)?;
        let backup = Backup::new(&source, &mut target)?;
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            check_stop(stop)?;
            ensure!(Instant::now() < deadline, "The backup took too long. Try again when the database is idle.");
            match backup.step(128)? {
                StepResult::Done => break,
                StepResult::More => {}
                _ => bail!("The database is busy. Try the backup again."),
            }
        }
    }
    dest.verify()?;
    check_stop(stop)?;
    temp.as_file().sync_all()?;
    unused(path)?;
    temp.persist_noclobber(path).context("Choose a name that no file uses yet.")?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
pub enum Maintenance {
    Integrity,
    Vacuum,
    Optimize,
}

pub fn maintain(file: &File, action: Maintenance, stop: &Arc<AtomicBool>) -> Result<String> {
    let db = file.connect(action != Maintenance::Integrity, stop)?;
    match action {
        Maintenance::Integrity => {
            let mut report = Vec::new();
            if super::schema::missing_parent(&db)? {
                report.push(tr!("A foreign key refers to a missing table.").into());
            }
            for check in ["PRAGMA main.integrity_check(100)", "PRAGMA main.foreign_key_check"] {
                let mut stmt = db.prepare(check)?;
                let mut rows = stmt.query([])?;
                while report.len() < 100 {
                    check_stop(stop)?;
                    let Some(row) = rows.next()? else { break };
                    if row.as_ref().column_count() == 1 {
                        let message: String = row.get(0)?;
                        if message != "ok" {
                            report.push(message.chars().take(512).collect());
                        }
                    } else {
                        let (table, id, parent) = (row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?, row.get::<_, String>(2)?);
                        report.push(format!("{table} · {} → {parent}", id.map(|n| n.to_string()).unwrap_or_default()));
                    }
                }
            }
            Ok(if report.is_empty() { tr!("SQLite found no integrity or foreign key errors.").into() } else { report.join("\n") })
        }
        Maintenance::Vacuum => {
            // VACUUM builds a private temporary database on this connection.
            db.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 1)?;
            db.execute_batch("VACUUM main")?;
            Ok(tr!("SQLite compacted the database.").into())
        }
        Maintenance::Optimize => {
            db.execute_batch("PRAGMA main.optimize")?;
            Ok(tr!("SQLite updated the query planner statistics.").into())
        }
    }
}

fn current(db: &Connection, at: &Location) -> Result<Details> {
    let version: i64 = db.query_row("PRAGMA main.schema_version", [], |r| r.get(0))?;
    ensure!(at.version == version, "The schema has changed. Refresh the database before editing.");
    let table = tables(db)?.into_iter().find(|t| t.name == at.name).context("The table no longer exists.")?;
    details(db, &table)
}

pub fn full_value(at: &Location, record: &Record, column: usize, stop: &Arc<AtomicBool>) -> Result<Vec<u8>> {
    let mut db = at.file.connect(false, stop)?;
    let tx = db.transaction()?;
    let info = current(&tx, at)?;
    let name = &info.columns.get(column).context("Choose a column.")?.name;
    let (predicate, values) = info.locate(&tx, &at.name, record)?;
    let sql = format!("SELECT {} FROM main.{} WHERE {predicate}", ident(name), ident(&at.name));
    let mut stmt = tx.prepare_with_flags(&sql, PrepFlags::SQLITE_PREPARE_NO_VTAB)?;
    let mut rows = stmt.query(params_from_iter(values))?;
    match rows.next()?.context("Refresh the row.")?.get_ref(0)? {
        ValueRef::Blob(bytes) | ValueRef::Text(bytes) => Ok(bytes.to_vec()),
        _ => bail!("Select a BLOB or text value."),
    }
}

pub fn export(at: &Location, filter: &Filter, selected: &[usize], path: &Path, json: bool, stop: &Arc<AtomicBool>) -> Result<usize> {
    let mut db = at.file.connect(false, stop)?;
    let tx = db.transaction()?;
    let info = current(&tx, at)?;
    let names = selected.iter().map(|&i| info.columns.get(i).map(|c| &c.name).context("Choose a column.")).collect::<Result<Vec<_>>>()?;
    ensure!(!names.is_empty(), "Choose a column.");
    let (sql, values) = info.listing(&at.name, filter)?;
    let mut stmt = tx.prepare_with_flags(&sql, PrepFlags::SQLITE_PREPARE_NO_VTAB)?;
    let mut rows = stmt.query(params_from_iter(values))?;
    let mut count = 0;
    publish(path, stop, |output| {
        enum Sink<'a> {
            Json(std::io::BufWriter<&'a mut fs::File>),
            Csv(csv::Writer<&'a mut fs::File>),
        }
        let mut sink = if json {
            let mut out = std::io::BufWriter::new(output);
            out.write_all(b"[")?;
            Sink::Json(out)
        } else {
            let mut writer = csv::Writer::from_writer(output);
            writer.write_record(&names)?;
            Sink::Csv(writer)
        };
        while let Some(row) = rows.next()? {
            check_stop(stop)?;
            let mut record = serde_json::Map::new();
            for (&index, name) in selected.iter().zip(&names) {
                let raw = row.get_ref(index + usize::from(info.rowid.is_some()))?;
                let value = match raw {
                    ValueRef::Null => serde_json::Value::Null,
                    ValueRef::Integer(n) => n.into(),
                    ValueRef::Real(n) => serde_json::Number::from_f64(n).context("A number is not finite.")?.into(),
                    ValueRef::Text(b) => std::str::from_utf8(b)?.into(),
                    ValueRef::Blob(bytes) => {
                        use std::fmt::Write;
                        let mut hex = String::with_capacity(bytes.len() * 2);
                        for byte in bytes {
                            let _ = write!(hex, "{byte:02X}");
                        }
                        serde_json::json!({"$blob":hex})
                    }
                };
                if let Sink::Csv(csv) = &mut sink {
                    let field = match value {
                        serde_json::Value::String(s) if s.starts_with('\\') => format!("\\{s}"),
                        serde_json::Value::String(s) => s,
                        serde_json::Value::Null => "\\N".to_string(),
                        serde_json::Value::Object(obj) => format!("\\x{}", obj["$blob"].as_str().unwrap_or_default()),
                        other => other.to_string(),
                    };
                    csv.write_field(field)?;
                } else {
                    record.insert((*name).clone(), value);
                }
            }
            match &mut sink {
                Sink::Json(out) => {
                    if count != 0 {
                        out.write_all(b",")?;
                    }
                    serde_json::to_writer(out, &record)?;
                }
                Sink::Csv(csv) => csv.write_record(None::<&[u8]>)?,
            }
            count += 1;
        }
        match sink {
            Sink::Json(mut out) => {
                out.write_all(b"]\n")?;
                out.flush()?;
            }
            Sink::Csv(mut csv) => csv.flush()?,
        }
        Ok(())
    })?;
    Ok(count)
}
