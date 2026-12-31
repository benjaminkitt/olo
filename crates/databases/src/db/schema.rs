//! Read relationships and compare two independent, read-only SQLite snapshots.

use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct Relation {
    pub child: String,
    pub parent: String,
    pub columns: Vec<(String, String)>,
}

impl Relation {
    pub fn target(&self, table: &str, columns: &[Column], record: &Record) -> Result<(String, Filter)> {
        let from_child = table == self.child;
        ensure!(from_child || table == self.parent, "Choose a relationship for this table.");
        let mut filter = Filter::default();
        for (child, parent) in &self.columns {
            let (here, there) = if from_child { (child, parent) } else { (parent, child) };
            let index = columns.iter().position(|c| c.name.eq_ignore_ascii_case(here)).context("The key column no longer exists.")?;
            let value = record.cells.get(index).context("Choose a row.")?;
            ensure!(!matches!(value.kind, Kind::Null | Kind::Preview), "Choose a row with a complete foreign key.");
            filter.equals.push((there.clone(), value.clone()));
        }
        Ok((if from_child { self.parent.clone() } else { self.child.clone() }, filter))
    }
}

pub type TableKeys = BTreeMap<String, Vec<String>>;

pub struct Relationships {
    pub keys: TableKeys,
    pub links: Vec<Relation>,
}

pub fn relationships(at: &Location, stop: &Arc<AtomicBool>) -> Result<Relationships> {
    let mut db = at.file.connect(false, stop)?;
    let tx = db.transaction()?;
    let list = tables(&tx)?;
    let mut indexes = BTreeMap::new();
    let mut edges = BTreeMap::new();
    let mut keys = TableKeys::new();
    let mut total = 0;
    for table in list.iter().filter(|t| !t.view) {
        check_stop(stop)?;
        let mut primary = Vec::<(i64, String)>::new();
        if list.len() <= 48 {
            let mut info = tx.prepare(&format!("PRAGMA main.table_info({})", ident(&table.name)))?;
            let mut columns = info.query([])?;
            while let Some(row) = columns.next()? {
                let position: i64 = row.get(5)?;
                if position > 0 {
                    primary.push((position, row.get(1)?));
                }
            }
            primary.sort_by_key(|(order, _)| *order);
        }
        keys.insert(table.name.clone(), primary.into_iter().map(|(_, n)| n).collect());
        let mut fk = tx.prepare(&format!("PRAGMA main.foreign_key_list({})", ident(&table.name)))?;
        let mut rows = fk.query([])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let nth = usize::try_from(row.get::<_, i64>(1)?)?;
            let parent: String = row.get(2)?;
            let child_column: String = row.get(3)?;
            let target = list.iter().find(|t| t.name.eq_ignore_ascii_case(&parent)).context("A foreign key refers to a missing table.")?;
            if !indexes.contains_key(&target.name) {
                let info = details(&tx, target)?;
                indexes.insert(target.name.clone(), (info.keys(), info.columns));
            }
            let (keys, columns) = &indexes[&target.name];
            let parent_column = match row.get::<_, Option<String>>(4)? {
                None => columns.get(*keys.get(nth).context("The parent key is incomplete.")?),
                Some(name) => columns.iter().find(|c| c.name.eq_ignore_ascii_case(&name)),
            }
            .context("A foreign key refers to a missing column.")?;
            let edge = edges.entry((table.name.clone(), id)).or_insert_with(|| Relation { child: table.name.clone(), parent: target.name.clone(), columns: Vec::new() });
            total += child_column.len() + parent_column.name.len() + table.name.len() + target.name.len();
            ensure!(edge.columns.len() < 64 && total <= 1024 * 1024, "This database has too many relationships to draw.");
            edge.columns.push((child_column, parent_column.name.clone()));
        }
        ensure!(edges.len() <= 4096, "This database has too many relationships to draw.");
    }
    Ok(Relationships { keys, links: edges.into_values().collect() })
}

// SQLite checks references when a value needs a match. An empty child
// table or a nullable key can hide a missing parent from foreign_key_check.
pub(super) fn missing_parent(db: &Connection) -> Result<bool> {
    let mut statement = db.prepare(
        r#"SELECT 1
        FROM main.sqlite_schema AS child
        CROSS JOIN pragma_foreign_key_list(child.name, 'main') AS ref
        WHERE child.type = 'table' AND NOT EXISTS (
            SELECT 1 FROM main.sqlite_schema AS parent
            WHERE parent.type = 'table' AND parent.name = ref."table" COLLATE NOCASE
        ) LIMIT 1"#,
    )?;
    Ok(statement.exists([])?)
}

struct Definition {
    name: String,
    table: String,
    sql: String,
    columns: Vec<String>,
}

type Schema = BTreeMap<(String, String), Definition>;

fn catalog(file: &File, target: bool, stop: &Arc<AtomicBool>) -> Result<(i64, Schema)> {
    let mut db = file.connect(false, stop)?;
    let tx = db.transaction()?;
    let version = tx.query_row("PRAGMA main.schema_version", [], |r| r.get(0))?;
    if target {
        ensure!(!missing_parent(&tx)?, "A foreign key refers to a missing table.");
    }
    let mut out = Schema::new();
    let mut bytes = 0;
    for table in tables(&tx)? {
        check_stop(stop)?;
        let info = details(&tx, &table)?;
        for (kind, name, sql) in info.definitions {
            bytes += name.len() + sql.len();
            ensure!(bytes <= 1024 * 1024, "The schema is too large to compare.");
            let columns = if kind == "table" { info.columns.iter().filter(|c| !c.generated).map(|c| c.name.clone()).collect() } else { Vec::new() };
            // SQLite resolves identifiers without regard to ASCII case.
            // Treat a spelling change as a rebuild so it preserves rows.
            out.insert((kind, name.to_ascii_lowercase()), Definition { name, table: table.name.clone(), sql, columns });
        }
    }
    Ok((version, out))
}

pub struct Comparison {
    pub changes: Vec<String>,
    pub script: String,
}

fn signature(sql: &str) -> Result<&str> {
    let range = crate::sql::tokens(sql).into_iter().map(|(r, _)| r).find(|r| &sql[r.clone()] == "(").context("SQLite could not read the columns.")?;
    Ok(&sql[range.end..])
}

pub fn compare(at: &Location, other: &File, stop: &Arc<AtomicBool>) -> Result<Comparison> {
    let (version, old) = catalog(&at.file, false, stop)?;
    ensure!(version == at.version, "The schema has changed. Refresh the database before editing.");
    let (_, new) = catalog(other, true, stop)?;
    let mut changes = Vec::new();
    let mut script = String::from("PRAGMA foreign_keys = OFF;\nBEGIN IMMEDIATE;\n");
    let changed = |key: &(String, String)| match (old.get(key), new.get(key)) {
        (Some(before), Some(after)) => before.sql != after.sql,
        _ => true,
    };
    // SQLite checks every view and trigger while renaming the rebuilt
    // table. Remove them during the gap and restore the target definitions.
    let rebuilding = old.keys().any(|key| matches!(key.0.as_str(), "table" | "view") && changed(key));
    let dependent = |kind: &str, table: &str| match kind {
        "view" | "trigger" => rebuilding,
        "index" => changed(&("table".to_owned(), table.to_ascii_lowercase())),
        _ => false,
    };
    for kind in ["trigger", "view", "index", "table"] {
        for (key, before) in old.iter().filter(|((k, _), _)| k == kind) {
            check_stop(stop)?;
            let name = &before.name;
            if !changed(key) && !dependent(kind, &before.table) {
                continue;
            }
            if !new.contains_key(key) {
                changes.push(format!("− {kind} · {name}"));
            }
            if kind == "table" && new.contains_key(key) {
                continue;
            }
            script.push_str(&format!("DROP {} IF EXISTS {};\n", kind.to_ascii_uppercase(), ident(name)));
        }
    }
    for kind in ["table", "index", "view", "trigger"] {
        for (key, after) in new.iter().filter(|((k, _), _)| k == kind) {
            check_stop(stop)?;
            let name = &after.name;
            if !changed(key) && !dependent(kind, &after.table) {
                continue;
            }
            if changed(key) {
                changes.push(format!("{} {kind} · {name}", if old.contains_key(key) { "±" } else { "+" }));
            }
            if kind == "table"
                && let Some(before) = old.get(key)
            {
                let mut temp = format!("__olo_copy_{name}");
                while old.keys().chain(new.keys()).any(|(_, n)| n.eq_ignore_ascii_case(&temp)) {
                    temp.push('_');
                }
                let shared = after.columns.iter().filter(|col| before.columns.iter().any(|old| old.eq_ignore_ascii_case(col))).map(|col| ident(col)).collect::<Vec<_>>();
                let (quoted, copy) = (ident(name), ident(&temp));
                let rest = signature(&after.sql)?;
                ensure!(after.sql.contains('(') && !shared.is_empty(), "The tables have no matching columns. Write an explicit data conversion before changing this schema.");
                let fields = shared.join(", ");
                script.push_str(&format!(
                    "CREATE TABLE {copy} ({rest};\nINSERT OR ROLLBACK INTO {copy} ({fields}) SELECT {fields} FROM {quoted};\nDROP TABLE {quoted};\nALTER TABLE {copy} RENAME TO {quoted};\n"
                ));
            } else {
                script.push_str(&after.sql);
                script.push_str(";\n");
            }
            ensure!(script.len() <= 2 * 1024 * 1024, "The migration script is too large.");
        }
    }
    // A report alone would still allow COMMIT with orphaned references.
    script.push_str(
        "CREATE TEMP TABLE __olo_fk_check(n INTEGER CHECK(n = 0));\n\
        INSERT OR ROLLBACK INTO temp.__olo_fk_check SELECT count(*) FROM pragma_foreign_key_check;\n\
        DROP TABLE temp.__olo_fk_check;\nCOMMIT;\nPRAGMA foreign_keys = ON;\n",
    );
    Ok(Comparison { changes, script })
}
