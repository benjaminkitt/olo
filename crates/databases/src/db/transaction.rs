//! Collect edits without holding a lock. Check every original and the schema
//! inside a single write transaction before publishing any change.

use super::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Group {
    pub label: String,
    pub table: String,
    pub version: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<String>,
    pub changes: Vec<Change>,
    pub sql: Vec<String>,
}

impl Group {
    pub fn new(at: &Location, label: &str, changes: Vec<Change>) -> Self {
        Self { table: at.name.clone(), version: at.version, label: label.into(), columns: vec![], changes, sql: Vec::new() }
    }

    pub fn bytes(&self) -> usize {
        let row = |cells: &[Cell]| size(cells) + cells.len() * 48;
        self.columns.iter().map(|s| s.len() + 24).sum::<usize>()
            + self.label.len()
            + self.table.len()
            + self.sql.iter().map(|s| s.len() + 32).sum::<usize>()
            + self
                .changes
                .iter()
                .map(|change| {
                    96 + match change {
                        Change::Create { name, columns } => name.len() + columns.len(),
                        Change::Delete(original) => row(&original.cells),
                        Change::Save { original, cells } => row(cells) + original.as_ref().map_or(0, |r| row(&r.cells)),
                    }
                })
                .sum::<usize>()
    }
}

fn authorize_write(ctx: AuthContext<'_>) -> Authorization {
    if ctx.accessor.is_some() || ctx.database_name.is_some_and(|name| name != "main" && name != "temp") {
        return Authorization::Deny;
    }
    match ctx.action {
        AuthAction::Insert { .. }
        | AuthAction::Update { .. }
        | AuthAction::Delete { .. }
        | AuthAction::CreateIndex { .. }
        | AuthAction::CreateTable { .. }
        | AuthAction::DropIndex { .. }
        | AuthAction::DropTable { .. }
        | AuthAction::Reindex { .. }
        | AuthAction::AlterTable { .. } => Authorization::Allow,
        // ALTER TABLE validates definitions in SQLite’s temporary schema.
        AuthAction::Read { .. } if ctx.database_name == Some("temp") => Authorization::Allow,
        AuthAction::Function { function_name }
            if matches!(function_name, "sqlite_rename_table" | "sqlite_rename_column" | "sqlite_rename_test" | "sqlite_rename_quotefix" | "sqlite_drop_column" | "printf") =>
        {
            Authorization::Allow
        }
        _ => read_query(ctx),
    }
}

fn execute_sql(tx: &Connection, source: &str) -> Result<()> {
    let (source, operation) = crate::sql::statement(source)?;
    let first = operation.to_ascii_uppercase();
    ensure!(matches!(first.as_str(), "CREATE" | "DROP" | "ALTER" | "UPDATE" | "INSERT" | "DELETE"), "Choose a table, index or row change.");
    ensure!(!source.contains('\0') && source.len() <= 32768, "Use one statement of at most 32 KiB.");
    tx.authorizer(Some(authorize_write))?;
    let before = tx.total_changes();
    let result = (|| -> Result<()> {
        let mut stmt = tx.prepare_with_flags(source, PrepFlags::SQLITE_PREPARE_NO_VTAB)?;
        ensure!(!stmt.readonly() && stmt.column_count() == 0 && stmt.parameter_count() == 0, "Use one write without parameters or RETURNING.");
        let count = stmt.execute([])?;
        if matches!(first.as_str(), "UPDATE" | "DELETE" | "INSERT") {
            ensure!(tx.total_changes() == before + count as u64, "This statement would change other rows.");
        }
        if first == "DROP" {
            ensure!(tx.total_changes() == before, "This statement would change other rows.");
        }
        Ok(())
    })();
    tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)?;
    result
}

pub fn apply(at: &Location, change: &Change, stop: &Arc<AtomicBool>) -> Result<Location> {
    let group = Group::new(at, "", vec![change.clone()]);
    commit(at, &[group], stop)
}

pub fn commit(at: &Location, groups: &[Group], stop: &Arc<AtomicBool>) -> Result<Location> {
    let mut db = at.file.connect(true, stop)?;
    ensure!(!db.is_readonly("main")?, "This database is read-only.");
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = tx.query_row("PRAGMA main.schema_version", [], |r| r.get(0))?;
    ensure!(at.version == version && groups.iter().all(|g| g.version == version), "The schema has changed. Refresh the database before editing.");
    // A staged ALTER can change the meaning of a column without changing
    // the row ID or any of its values. Keep the original table definition
    // for grid edits that follow SQL, including edits from old handoffs.
    let mut layouts = std::collections::HashMap::new();
    if let Some(first) = groups.iter().position(|g| !g.sql.is_empty()) {
        for group in &groups[first + 1..] {
            if group.changes.iter().any(|c| !matches!(c, Change::Create { .. }))
                && let std::collections::hash_map::Entry::Vacant(slot) = layouts.entry(group.table.as_str())
            {
                check_stop(stop)?;
                let sql: String = tx.query_row("SELECT sql FROM main.sqlite_schema WHERE type='table' AND name=?", [&group.table], |r| r.get(0)).context("The table no longer exists.")?;
                slot.insert(sql);
            }
        }
    }
    let mut next = at.clone();
    // Later grid edits refer to the values shown in the pending preview.
    // SQLite can change the rowid, coerce a value or recompute a column.
    // Remember that exact result so the next edit can check it against
    // the live row, including after any intervening SQL in this batch.
    let mut written = std::collections::HashMap::new();
    for group in groups {
        check_stop(stop)?;
        let mut info = None;
        for change in &group.changes {
            check_stop(stop)?;
            if let Change::Create { name, columns } = change {
                create_table(&tx, name.trim(), columns)?;
                next.name = name.trim().to_owned();
                next.offset = 0;
                info = None;
            } else {
                if info.is_none() {
                    let table = tables(&tx)?.into_iter().find(|t| t.name == group.table).context("The table no longer exists.")?;
                    let current = details(&tx, &table)?;
                    if let Some(original) = layouts.get(group.table.as_str()) {
                        ensure!(
                            current.definitions.iter().any(|(kind, _, sql)| kind == "table" && sql == original),
                            "A pending schema change affects this table. In Review Changes, copy any edits you need. Undo later operations, then commit the schema change."
                        );
                    }
                    info = Some(current);
                }
                let table = group.table.as_str();
                let prior = match change {
                    Change::Save { original: Some(row), .. } | Change::Delete(row) => written.remove(&(table, row.rowid, row.cells.as_slice())),
                    _ => None,
                };
                let saved = info.as_ref().unwrap().change(&tx, table, change, prior.as_ref())?;
                if let (Some(saved), Change::Save { original: Some(row), cells }) = (saved, change)
                    && (saved.rowid != row.rowid || saved.cells != *cells)
                {
                    written.insert((table, row.rowid, cells.as_slice()), saved);
                }
            }
        }
        for sql in &group.sql {
            check_stop(stop)?;
            execute_sql(&tx, sql)?;
        }
    }
    next.version = tx.query_row("PRAGMA main.schema_version", [], |r| r.get(0))?;
    if next.version != version {
        ensure!(!super::schema::missing_parent(&tx)?, "A foreign key refers to a missing table.");
        ensure!(!tx.prepare("PRAGMA main.foreign_key_check")?.exists([])?, "This change would break a foreign key.");
    }
    at.file.verify()?;
    check_stop(stop)?;
    tx.commit()?;
    Ok(next)
}
