//! One connection per job. Browsing opens the chosen file read-only.
//! A write takes the lock before checking the schema and the original row.

use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use olo_kit::tr;
use rusqlite::{
    Connection, OpenFlags, PrepFlags, TransactionBehavior,
    config::DbConfig,
    hooks::{AuthAction, AuthContext, Authorization},
    limits::Limit,
    params_from_iter,
    types::{Value, ValueRef},
};
use serde::{Deserialize, Serialize};

pub const PAGE: usize = 64;
pub const MAX_VALUE: usize = 4096;
pub const MAX_ROW: usize = 8192;
const MAX_COLUMNS: usize = 256;
const MAX_OBJECTS: usize = 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct File {
    #[serde(with = "filename")]
    pub path: PathBuf,
    device: u64,
    inode: u64,
}

// Preserve Tracker’s exact file name when the handoff needs more than UTF-8.
mod filename {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::{
        ffi::OsString,
        os::unix::ffi::{OsStrExt, OsStringExt},
        path::{Path, PathBuf},
    };

    pub fn serialize<S: Serializer>(path: &Path, out: S) -> Result<S::Ok, S::Error> {
        match path.to_str() {
            Some(name) => out.serialize_str(name),
            None => out.serialize_bytes(path.as_os_str().as_bytes()),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<PathBuf, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Name {
            Text(String),
            Bytes(Vec<u8>),
        }

        Ok(match Name::deserialize(input)? {
            Name::Text(name) => name.into(),
            Name::Bytes(bytes) => OsString::from_vec(bytes).into(),
        })
    }
}

impl File {
    fn at(path: &Path) -> Result<Self> {
        ensure!(path.is_absolute(), "Choose a database in the file panel.");
        let info = fs::symlink_metadata(path)?;
        ensure!(info.is_file(), "Choose a regular SQLite file.");
        Ok(Self { path: path.to_owned(), device: info.dev(), inode: info.ino() })
    }

    pub fn open(path: &Path) -> Result<Self> {
        Self::at(&path.canonicalize()?)
    }

    fn read_only(&self) -> Result<bool> {
        Ok(fs::symlink_metadata(&self.path)?.permissions().readonly())
    }

    fn verify(&self) -> Result<()> {
        ensure!(&Self::at(&self.path)? == self, "Another file has replaced this database. Open it again.");
        Ok(())
    }

    pub fn create(path: &Path, stop: &Arc<AtomicBool>) -> Result<Self> {
        ensure!(path.is_absolute(), "Choose a folder for the new database.");
        let parent = path.parent().context("Choose a file name.")?.canonicalize()?;
        let target = parent.join(path.file_name().context("Choose a file name.")?);
        unused(&target)?;
        let temp = tempfile::NamedTempFile::new_in(parent)?;
        let file = Self::at(temp.path())?;
        {
            let db = file.connect(true, stop)?;
            db.execute_batch("PRAGMA user_version = 0")?;
        }
        file.verify()?;
        check_stop(stop)?;
        temp.persist_noclobber(&target).context("Choose a name that no file uses yet.")?;
        Ok(Self { path: target, ..file })
    }

    fn connect(&self, write: bool, stop: &Arc<AtomicBool>) -> Result<Connection> {
        check_stop(stop)?;
        self.verify()?;
        ensure!(!write || !self.read_only()?, "This database is read-only.");
        let access = if write { OpenFlags::SQLITE_OPEN_READ_WRITE } else { OpenFlags::SQLITE_OPEN_READ_ONLY };
        let db = Connection::open_with_flags(&self.path, access | OpenFlags::SQLITE_OPEN_NOFOLLOW | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE)?;
        self.verify()?;
        db.busy_timeout(Duration::from_millis(300))?;
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, true)?;
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DML, false)?;
        for (kind, limit) in [
            (Limit::SQLITE_LIMIT_ATTACHED, 0),
            (Limit::SQLITE_LIMIT_LENGTH, 4 * 1024 * 1024),
            (Limit::SQLITE_LIMIT_SQL_LENGTH, 128 * 1024),
            (Limit::SQLITE_LIMIT_COLUMN, MAX_COLUMNS as i32 + 1),
            (Limit::SQLITE_LIMIT_EXPR_DEPTH, 128),
            (Limit::SQLITE_LIMIT_COMPOUND_SELECT, 32),
            (Limit::SQLITE_LIMIT_VDBE_OP, 100_000),
            (Limit::SQLITE_LIMIT_VARIABLE_NUMBER, 1024),
            (Limit::SQLITE_LIMIT_LIKE_PATTERN_LENGTH, 1024),
            (Limit::SQLITE_LIMIT_TRIGGER_DEPTH, 16),
        ] {
            db.set_limit(kind, limit)?;
        }
        let stop = stop.clone();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut remaining = 50_000usize;
        db.progress_handler(
            1000,
            Some(move || {
                remaining = remaining.saturating_sub(1);
                remaining == 0 || stop.load(Ordering::Relaxed) || Instant::now() >= deadline
            }),
        )?;
        if !write {
            db.execute_batch("PRAGMA query_only = ON")?;
        }
        Ok(db)
    }
}

fn check_stop(stop: &AtomicBool) -> Result<()> {
    ensure!(!stop.load(Ordering::Relaxed), "Stopped.");
    Ok(())
}

pub fn unused(path: &Path) -> Result<()> {
    // SQLite also gives these neighboring names meaning when it opens a file.
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        match fs::symlink_metadata(name) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
            Ok(_) => bail!("That name is already in use. Choose a new file name."),
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Location {
    pub file: File,
    pub name: String,
    pub offset: usize,
    pub(super) version: i64,
}

impl Location {
    pub fn same_table(&self, other: &Self) -> bool {
        self.file == other.file && self.name == other.name && self.version == other.version
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum Kind {
    Default,
    Null,
    Text,
    Integer,
    Real,
    Blob,
    Preview,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct Cell {
    pub kind: Kind,
    pub text: String,
}

impl Cell {
    pub(super) fn read(raw: ValueRef<'_>, remaining: &mut usize) -> Self {
        use std::fmt::Write as _;
        let room = MAX_VALUE.min(*remaining);
        let (kind, text) = match raw {
            ValueRef::Null => (Kind::Null, String::new()),
            ValueRef::Integer(n) => (Kind::Integer, n.to_string()),
            ValueRef::Real(n) if n.is_finite() => (Kind::Real, n.to_string()),
            ValueRef::Real(n) => (Kind::Preview, n.to_string()),
            ValueRef::Text(b)
                if b.len() <= room
                    && let Ok(s) = std::str::from_utf8(b)
                    && !s.contains('\0') =>
            {
                (Kind::Text, s.to_owned())
            }
            ValueRef::Blob(b) if b.len() * 2 <= room => {
                let mut hex = String::with_capacity(b.len() * 2);
                for byte in b {
                    let _ = write!(hex, "{byte:02X}");
                }
                (Kind::Blob, hex)
            }
            ValueRef::Blob(b) => (Kind::Preview, tr!("BLOB · {} bytes", b.len())),
            ValueRef::Text(b) => (Kind::Preview, tr!("{}… · {} bytes", String::from_utf8_lossy(&b[..b.len().min(80)]), b.len())),
        };
        *remaining = remaining.saturating_sub(text.len());
        Self { kind, text }
    }

    pub fn display(&self) -> String {
        let short = || {
            use std::fmt::Write as _;
            let mut label = String::with_capacity(self.text.len().min(256));
            for ch in self.text.chars() {
                if label.len() >= 256 {
                    label.push('…');
                    break;
                }
                match ch {
                    '\n' | '\r' | '\t' => label.push(' '),
                    c if c.is_control() => {
                        let _ = write!(label, "\\x{:02X}", c as u32);
                    }
                    c => label.push(c),
                }
            }
            label
        };
        match self.kind {
            Kind::Null => "NULL".into(),
            Kind::Default => "DEFAULT".into(),
            Kind::Blob => format!("x'{}'", short()),
            Kind::Text if self.text.is_empty() => "“”".into(),
            Kind::Text if self.text == "NULL" => "“NULL”".into(),
            _ => short(),
        }
    }

    pub fn value(&self) -> Result<Value> {
        Ok(match self.kind {
            Kind::Null => Value::Null,
            Kind::Integer => Value::Integer(self.text.trim().parse().context("Enter a whole number.")?),
            Kind::Real => {
                let value: f64 = self.text.trim().parse().context("Enter a decimal number.")?;
                ensure!(value.is_finite(), "Enter a finite number.");
                Value::Real(value)
            }
            Kind::Text => Value::Text(self.text.clone()),
            Kind::Blob => {
                let s = self.text.trim();
                ensure!(s.len().is_multiple_of(2) && s.bytes().all(|b| b.is_ascii_hexdigit()), "Enter two hexadecimal digits per byte.");
                Value::Blob((0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16)).collect::<Result<_, _>>()?)
            }
            Kind::Default | Kind::Preview => bail!("Choose a value type."),
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Record {
    pub rowid: Option<i64>,
    pub cells: Vec<Cell>,
}

impl Record {
    pub fn editable(&self) -> bool {
        self.cells.iter().all(|c| c.kind != Kind::Preview) && size(&self.cells) <= MAX_ROW
    }

    /// Copy one complete, tab-separated row. Leave SQL NULL unquoted
    /// and quote the literal text "NULL" so the two stay distinct.
    pub fn copied(&self, order: &[usize]) -> String {
        let mut row = String::new();
        for (index, column) in order.iter().enumerate() {
            if index != 0 {
                row.push('\t');
            }
            let cell = &self.cells[*column];
            let text = &cell.text;
            match cell.kind {
                Kind::Null => row.push_str("NULL"),
                Kind::Blob => {
                    row.push_str("x'");
                    row.push_str(text);
                    row.push('\'');
                }
                Kind::Text if text.is_empty() || text == "NULL" || text.contains(['\t', '\n', '\r', '"']) => {
                    row.push('"');
                    row.push_str(&text.replace('"', "\"\""));
                    row.push('"');
                }
                _ => row.push_str(text),
            }
        }
        row
    }

    fn read(row: &rusqlite::Row<'_>, has_id: bool) -> Result<Self> {
        let start = usize::from(has_id);
        let mut remaining = MAX_ROW;
        let mut cells = Vec::new();
        for i in start..row.as_ref().column_count() {
            cells.push(Cell::read(row.get_ref(i)?, &mut remaining));
        }
        Ok(Self { rowid: if has_id { Some(row.get(0)?) } else { None }, cells })
    }
}

pub fn size(cells: &[Cell]) -> usize {
    cells.iter().map(|v| v.text.len()).sum()
}

/// Other columns keep their share of the row while this cell is open.
pub fn edit_limit(cells: &[Cell], column: usize) -> usize {
    MAX_VALUE.min(MAX_ROW.saturating_sub(size(cells) - cells[column].text.len()))
}

#[derive(Clone, Debug)]
pub struct Page {
    pub columns: Vec<String>,
    pub rows: Vec<Record>,
    pub offset: usize,
    pub more: bool,
}

fn page(mut stmt: rusqlite::Statement<'_>, has_id: bool, offset: usize, skip: usize, values: &[Value]) -> Result<Page> {
    let columns = stmt.column_names().into_iter().skip(usize::from(has_id)).map(|s| s.chars().take(256).collect()).collect();
    let mut rows = Vec::new();
    let mut result = stmt.query(params_from_iter(values))?;
    for _ in 0..skip {
        if result.next()?.is_none() {
            break;
        }
    }
    while rows.len() < PAGE {
        let Some(row) = result.next()? else { break };
        rows.push(Record::read(row, has_id)?);
    }
    Ok(Page { columns, rows, offset, more: result.next()?.is_some() })
}

#[derive(Clone, Debug)]
pub struct Table {
    pub name: String,
    pub view: bool,
    without_rowid: bool,
}

#[derive(Clone, Debug)]
pub struct Column {
    pub name: String,
    pub declared: String,
    pub required: bool,
    pub default: Option<String>,
    pub key: i64,
    pub generated: bool,
}

#[derive(Clone, Debug)]
pub struct Details {
    pub columns: Vec<Column>,
    pub definitions: Vec<(String, String, String)>,
    pub read_only: Option<&'static str>,
    rowid: Option<&'static str>,
}

pub fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn tables(db: &Connection) -> Result<Vec<Table>> {
    let mut objects = Vec::new();
    let mut stmt = db.prepare("PRAGMA main.table_list")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let name: String = r.get(1)?;
        let kind: String = r.get(2)?;
        if name.to_ascii_lowercase().starts_with("sqlite_") || !matches!(kind.as_str(), "table" | "view") {
            continue;
        }
        ensure!(objects.len() < MAX_OBJECTS && name.len() <= 1024, "This database has too many tables or an unusually long table name.");
        objects.push(Table { name, view: kind == "view", without_rowid: r.get::<_, bool>(4)? });
    }
    objects.sort_by_cached_key(|a| (a.view, a.name.to_lowercase()));
    Ok(objects)
}

fn details(db: &Connection, table: &Table) -> Result<Details> {
    let mut definitions = Vec::new();
    let mut stmt = db.prepare("SELECT type, name, sql FROM main.sqlite_schema WHERE tbl_name = ? COLLATE NOCASE AND sql IS NOT NULL ORDER BY type IN ('table','view') DESC, type, name")?;
    let mut rows = stmt.query([&table.name])?;
    let mut bytes = 0;
    while let Some(r) = rows.next()? {
        let sql: String = r.get(2)?;
        bytes += sql.len();
        ensure!(definitions.len() < MAX_OBJECTS && bytes <= 512 * 1024, "This table has too many definitions to show.");
        definitions.push((r.get::<_, String>(0)?, r.get(1)?, sql));
    }
    let mut columns = Vec::new();
    let mut stmt = db.prepare(&format!("PRAGMA main.table_xinfo({})", ident(&table.name)))?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        ensure!(columns.len() < MAX_COLUMNS, "This table has more than 256 columns.");
        columns.push(Column { name: r.get(1)?, declared: r.get(2)?, required: r.get(3)?, default: r.get(4)?, key: r.get(5)?, generated: r.get::<_, i64>(6)? != 0 });
    }
    ensure!(!columns.is_empty(), "SQLite could not read the columns.");
    let rowid = ["_rowid_", "rowid", "oid"].into_iter().find(|alias| !table.view && !table.without_rowid && !columns.iter().any(|c| c.name.eq_ignore_ascii_case(alias)));
    let read_only = if table.view {
        Some("Views are read-only.")
    } else if definitions.iter().any(|(kind, ..)| kind == "trigger") {
        Some("Tables with triggers are read-only.")
    } else if rowid.is_none() && !table.without_rowid {
        Some("This table hides its row ID.")
    } else {
        None
    };
    Ok(Details { columns, definitions, read_only, rowid })
}

impl Details {
    fn select(&self, name: &str) -> String {
        let id = self.rowid.map_or(String::new(), |alias| format!("{alias}, "));
        format!("SELECT {id}* FROM main.{}", ident(name))
    }

    pub fn keys(&self) -> Vec<usize> {
        let mut keys = (0..self.columns.len()).filter(|&i| self.columns[i].key > 0).collect::<Vec<_>>();
        keys.sort_by_key(|&i| self.columns[i].key);
        keys
    }

    fn browse(&self, db: &Connection, at: &Location, filter: &Filter) -> Result<Page> {
        let (sql, values) = self.listing(&at.name, filter)?;
        let sql = format!("{sql} LIMIT {} OFFSET {}", PAGE + 1, at.offset);
        page(db.prepare_with_flags(&sql, PrepFlags::SQLITE_PREPARE_NO_VTAB)?, self.rowid.is_some(), at.offset, 0, &values)
    }

    fn listing(&self, name: &str, filter: &Filter) -> Result<(String, Vec<Value>)> {
        let mut order = Vec::new();
        if let Some((index, ascending)) = filter.sort {
            let name = &self.columns.get(index).context("Choose a sort column.")?.name;
            order.push(format!("{} {}", ident(name), if ascending { "ASC" } else { "DESC" }));
        }
        if let Some(id) = self.rowid {
            order.push(id.to_owned());
        } else {
            order.extend(self.keys().iter().map(|&i| ident(&self.columns[i].name)));
        }
        let mut sql = self.select(name);
        let mut predicates = Vec::new();
        let mut values = Vec::new();
        if !filter.search.is_empty() {
            let mut parts = self
                .columns
                .iter()
                .filter(|column| filter.column.as_ref().is_none_or(|name| name == &column.name))
                .map(|column| format!("instr(lower(CAST({} AS TEXT)), lower(?1)) > 0", ident(&column.name)))
                .collect::<Vec<_>>();
            ensure!(!parts.is_empty(), "Choose a search column.");
            // Keep the expression below the depth limit on wide tables.
            while parts.len() > 1 {
                parts = parts.chunks(2).map(|pair| format!("({})", pair.join(" OR "))).collect();
            }
            values.push(Value::Text(filter.search.clone()));
            predicates.extend(parts);
        }
        for (name, cell) in &filter.equals {
            ensure!(self.columns.iter().any(|column| name == &column.name), "The filter column no longer exists.");
            predicates.push(format!("{} IS ?", ident(name)));
            values.push(cell.value()?);
        }
        if !predicates.is_empty() {
            sql.push_str(&format!(" WHERE {}", predicates.join(" AND ")));
        }
        if !order.is_empty() {
            sql.push_str(&format!(" ORDER BY {}", order.join(", ")));
        }
        Ok((sql, values))
    }
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Filter {
    pub search: String,
    pub column: Option<String>,
    pub sort: Option<(usize, bool)>,
    pub equals: Vec<(String, Cell)>,
}

#[derive(Clone, Debug)]
pub struct Browser {
    pub at: Location,
    pub tables: Vec<Table>,
    pub schema: Option<Details>,
    pub page: Option<Page>,
    pub issue: Option<String>,
    pub example: Option<String>,
    pub read_only: bool,
}

impl Browser {
    pub fn remote(label: String, name: String, tables: Vec<(String, bool)>, columns: Vec<Column>, definitions: Vec<(String, String, String)>, page: Option<Page>) -> Self {
        let file = File { path: label.into(), device: 0, inode: 0 };
        let at = Location { file, name, offset: page.as_ref().map_or(0, |p| p.offset), version: 0 };
        let tables = tables.into_iter().map(|(name, view)| Table { name, view, without_rowid: true }).collect();
        let schema = (!columns.is_empty()).then_some(Details { columns, definitions, read_only: Some("Remote tables are read-only."), rowid: None });
        Self { at, tables, schema, page, issue: None, example: None, read_only: true }
    }
}

pub fn browse(file: File, name: &str, offset: usize, stop: &Arc<AtomicBool>) -> Result<Browser> {
    browse_filtered(file, name, offset, &Filter::default(), stop)
}

pub fn browse_filtered(file: File, name: &str, offset: usize, filter: &Filter, stop: &Arc<AtomicBool>) -> Result<Browser> {
    let mut db = file.connect(false, stop)?;
    let read_only = file.read_only()?;
    let tx = db.transaction()?;
    let version = tx.query_row("PRAGMA main.schema_version", [], |r| r.get(0))?;
    let tables = tables(&tx)?;
    let table = tables.iter().find(|t| t.name == name).or_else(|| tables.first());
    let mut at = Location { file, name: String::new(), offset: 0, version };
    let mut schema = None;
    let mut page = None;
    let mut issue = None;
    if let Some(table) = table {
        if table.name == name {
            at.offset = offset;
        }
        at.name.clone_from(&table.name);
        match details(&tx, table) {
            Ok(mut info) => {
                if read_only {
                    info.read_only = Some("This database is read-only.");
                }
                let fallback = Filter::default();
                let active = if table.name == name { filter } else { &fallback };
                match info.browse(&tx, &at, active) {
                    Ok(data) => page = Some(data),
                    Err(e) => issue = Some(e.to_string()),
                }
                schema = Some(info);
            }
            Err(e) => issue = Some(e.to_string()),
        }
    }
    check_stop(stop)?;
    tx.commit()?;
    Ok(Browser { at, tables, schema, page, issue, example: None, read_only })
}

fn read_query(ctx: AuthContext<'_>) -> Authorization {
    // SQLite may invoke a function in a view as well as in the typed SELECT.
    let allowed = match ctx.action {
        AuthAction::Read { .. } => ctx.database_name.is_none_or(|name| name == "main"),
        AuthAction::Select | AuthAction::Recursive => true,
        AuthAction::Function { function_name } => matches!(
            function_name.to_ascii_lowercase().as_str(),
            "abs"
                | "avg"
                | "char"
                | "coalesce"
                | "count"
                | "date"
                | "datetime"
                | "dense_rank"
                | "first_value"
                | "glob"
                | "group_concat"
                | "hex"
                | "ifnull"
                | "iif"
                | "instr"
                | "json"
                | "json_extract"
                | "json_type"
                | "json_valid"
                | "julianday"
                | "lag"
                | "last_value"
                | "lead"
                | "length"
                | "like"
                | "lower"
                | "ltrim"
                | "max"
                | "min"
                | "nullif"
                | "octet_length"
                | "quote"
                | "rank"
                | "replace"
                | "round"
                | "row_number"
                | "rtrim"
                | "sign"
                | "sqlite_version"
                | "strftime"
                | "substr"
                | "substring"
                | "sum"
                | "time"
                | "total"
                | "trim"
                | "typeof"
                | "unicode"
                | "unixepoch"
                | "upper"
        ),
        _ => false,
    };
    if allowed { Authorization::Allow } else { Authorization::Deny }
}

pub fn query(file: &File, sql: &str, offset: usize, stop: &Arc<AtomicBool>) -> Result<Page> {
    read(file, sql, offset, false, stop)
}

pub fn read(file: &File, sql: &str, offset: usize, plan: bool, stop: &Arc<AtomicBool>) -> Result<Page> {
    ensure!(sql.len() <= 32768 && !sql.contains('\0'), "Enter one short SELECT statement.");
    let (sql, first) = crate::sql::statement(sql)?;
    ensure!(first.eq_ignore_ascii_case("select") || first.eq_ignore_ascii_case("with"), "Start the query with SELECT or WITH.");
    let db = file.connect(false, stop)?;
    db.authorizer(Some(read_query))?;
    let source = if plan { format!("EXPLAIN QUERY PLAN {sql}") } else { sql.to_owned() };
    let stmt = db.prepare_with_flags(&source, PrepFlags::SQLITE_PREPARE_NO_VTAB)?;
    ensure!(stmt.readonly() && stmt.column_count() > 0 && stmt.parameter_count() == 0, "Use one read-only query without parameters.");
    page(stmt, false, offset, offset, &[])
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Change {
    Create { name: String, columns: String },
    Save { original: Option<Record>, cells: Vec<Cell> },
    Delete(Record),
}

fn create_table(tx: &Connection, name: &str, columns: &str) -> Result<()> {
    let valid = |name: &str| !name.is_empty() && !name.chars().any(char::is_control) && name.len() <= 256;
    ensure!(valid(name), "Enter a table name of up to 256 bytes.");
    let mut definitions = vec![String::from("id INTEGER PRIMARY KEY")];
    for field in columns.split(',') {
        let mut parts = field.split_whitespace();
        let column = parts.next().unwrap_or_default();
        let kind = parts.next().unwrap_or("TEXT").to_ascii_uppercase();
        ensure!(valid(column) && parts.next().is_none(), "Separate the columns with commas. Use one word for each column name.");
        ensure!(matches!(kind.as_str(), "INTEGER" | "REAL" | "TEXT" | "BLOB" | "NUMERIC"), "Use INTEGER, REAL, TEXT, BLOB or NUMERIC.");
        ensure!(!column.eq_ignore_ascii_case("id"), "The new table already includes an id column.");
        ensure!(definitions.len() < MAX_COLUMNS, "Use at most 255 columns in addition to id.");
        definitions.push(format!("{} {kind}", ident(column)));
    }
    tx.execute(&format!("CREATE TABLE main.{} ({})", ident(name), definitions.join(", ")), [])?;
    Ok(())
}

impl Details {
    fn locate(&self, tx: &Connection, name: &str, original: &Record) -> Result<(String, Vec<Value>)> {
        ensure!(original.cells.len() == self.columns.len(), "Refresh the row before editing.");
        let (filter, values) = if let Some(alias) = self.rowid {
            (format!("{alias} = ?"), vec![Value::Integer(original.rowid.context("Missing row ID.")?)])
        } else {
            let keys = self.keys();
            ensure!(!keys.is_empty(), "SQLite could not identify this row.");
            let filter = keys.iter().map(|&i| format!("{} = ?", ident(&self.columns[i].name))).collect::<Vec<_>>().join(" AND ");
            let values = keys.iter().map(|&i| original.cells[i].value()).collect::<Result<Vec<_>>>()?;
            (filter, values)
        };
        let sql = format!("{} WHERE {filter}", self.select(name));
        let mut stmt = tx.prepare_with_flags(&sql, PrepFlags::SQLITE_PREPARE_NO_VTAB)?;
        let mut rows = stmt.query(params_from_iter(&values))?;
        let live = rows.next()?.map(|row| Record::read(row, self.rowid.is_some())).transpose()?;
        ensure!(live.as_ref() == Some(original) && rows.next()?.is_none(), "The row has changed. Refresh the table before editing it again.");
        Ok((filter, values))
    }

    fn identify(&self, tx: &Connection, name: &str, original: &Record) -> Result<(String, Vec<Value>)> {
        ensure!(original.editable(), "Refresh the row before editing.");
        self.locate(tx, name, original)
    }

    fn change(&self, tx: &Connection, name: &str, change: &Change, written: Option<&Record>) -> Result<Option<Record>> {
        if let Some(reason) = self.read_only {
            bail!("{reason}");
        }
        let target = format!("main.{}", ident(name));
        let (sql, values) = match change {
            Change::Create { .. } => unreachable!(),
            Change::Delete(original) => {
                let (filter, values) = self.identify(tx, name, written.unwrap_or(original))?;
                (format!("DELETE FROM {target} WHERE {filter}"), values)
            }
            Change::Save { original, cells } => {
                ensure!(cells.len() == self.columns.len() && size(cells) <= MAX_ROW && cells.iter().all(|c| c.text.len() <= MAX_VALUE), "Use at most 4 KiB per value and 8 KiB per row.");
                let mut names = Vec::new();
                let mut values = Vec::new();
                for (i, (column, cell)) in self.columns.iter().zip(cells).enumerate() {
                    if column.generated || original.as_ref().is_some_and(|row| row.cells.get(i) == Some(cell)) || original.is_none() && cell.kind == Kind::Default {
                        continue;
                    }
                    names.push(ident(&column.name));
                    values.push(cell.value().with_context(|| tr!("Check the value in “{}”.", column.name))?);
                }
                if let Some(original) = original {
                    ensure!(!names.is_empty(), "No values have changed.");
                    let (filter, keys) = self.identify(tx, name, written.unwrap_or(original))?;
                    values.extend(keys);
                    let assignments = names.iter().map(|n| format!("{n} = ?")).collect::<Vec<_>>().join(", ");
                    let id = self.rowid.map_or(String::new(), |alias| format!("{alias}, "));
                    (format!("UPDATE OR ABORT {target} SET {assignments} WHERE {filter} RETURNING {id}*"), values)
                } else if names.is_empty() {
                    (format!("INSERT OR ABORT INTO {target} DEFAULT VALUES"), values)
                } else {
                    let marks = vec!["?"; names.len()].join(", ");
                    (format!("INSERT OR ABORT INTO {target} ({}) VALUES ({marks})", names.join(", ")), values)
                }
            }
        };
        let before = tx.total_changes();
        let mut stmt = tx.prepare_with_flags(&sql, PrepFlags::SQLITE_PREPARE_NO_VTAB)?;
        let saved = if matches!(change, Change::Save { original: Some(_), .. }) {
            let mut rows = stmt.query(params_from_iter(values))?;
            let row = Record::read(rows.next()?.context("Refresh the row before editing.")?, self.rowid.is_some())?;
            ensure!(rows.next()?.is_none(), "This change would affect other rows. SQLite rolled it back.");
            Some(row)
        } else {
            ensure!(stmt.execute(params_from_iter(values))? == 1, "This change would affect other rows. SQLite rolled it back.");
            None
        };
        ensure!(tx.total_changes() == before + 1, "This change would affect other rows. SQLite rolled it back.");
        Ok(saved)
    }
}

mod schema;
pub use schema::*;
mod tools;
pub use tools::*;
mod transaction;
pub use transaction::{Group, apply, commit};

#[cfg(test)]
mod tests;
