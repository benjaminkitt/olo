//! Fetch metadata and rows in the same read-only transaction. Keep one
//! page and stop decoding a cell once it exceeds the local grid’s budget.

use super::{
    protocol::{Table, listing},
    *,
};
use crate::db::{self, Cell, Column, Kind, Record};
use futures_util::TryStreamExt;
use rusqlite::types::ValueRef as Raw;
use sqlx::{AssertSqlSafe, Column as _, Executor, Row, SqlSafeStr, Statement, TypeInfo, ValueRef, mysql::MySqlRow, postgres::PgRow};

impl Client {
    async fn tables(&mut self) -> Result<Vec<Table>> {
        let mut tables = Vec::new();
        match self {
            Self::Pg(db) => {
                let mut rows = sqlx::query(
                    "SELECT table_schema::text, table_name::text, table_type::text
                    FROM information_schema.tables WHERE table_schema NOT IN ('pg_catalog','information_schema')
                    AND table_schema NOT LIKE 'pg\\_%' AND table_type IN ('BASE TABLE','VIEW')
                    ORDER BY table_schema, table_name LIMIT 1025",
                )
                .fetch(&mut *db);
                while let Some(r) = rows.try_next().await? {
                    tables.push(Table { schema: r.try_get(0)?, name: r.try_get(1)?, view: r.try_get::<String, _>(2)? == "VIEW" });
                }
            }
            Self::My(db) => {
                let mut rows = sqlx::query(
                    "SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES
                    WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE IN ('BASE TABLE','VIEW') ORDER BY TABLE_NAME LIMIT 1025",
                )
                .fetch(&mut *db);
                while let Some(r) = rows.try_next().await? {
                    tables.push(Table { schema: r.try_get(0)?, name: r.try_get(1)?, view: r.try_get::<String, _>(2)? == "VIEW" });
                }
            }
        }
        ensure!(tables.len() <= 1024 && tables.iter().all(|t| t.name.len() <= 1024 && t.schema.len() <= 1024), "This database has too many tables or an unusually long table name.");
        Ok(tables)
    }

    async fn columns(&mut self, table: &Table) -> Result<Vec<Column>> {
        let mut columns = Vec::new();
        match self {
            Self::Pg(db) => {
                let mut rows = sqlx::query(
                    "SELECT a.attname::text, format_type(a.atttypid, a.atttypmod), a.attnotnull,
                    left(pg_get_expr(d.adbin, d.adrelid), 1024), coalesce(array_position(pk.conkey, a.attnum),0)::bigint,
                    a.attgenerated <> '' FROM pg_attribute a JOIN pg_class c ON a.attrelid=c.oid
                    JOIN pg_namespace n ON n.oid=c.relnamespace
                    LEFT JOIN pg_attrdef d ON d.adrelid=c.oid AND d.adnum=a.attnum
                    LEFT JOIN pg_constraint pk ON pk.conrelid=c.oid AND pk.contype='p'
                    WHERE n.nspname=$1 AND c.relname=$2 AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum LIMIT 257",
                )
                .bind(&table.schema)
                .bind(&table.name)
                .fetch(&mut *db);
                while let Some(r) = rows.try_next().await? {
                    columns.push(Column { name: r.try_get(0)?, declared: r.try_get(1)?, required: r.try_get(2)?, default: r.try_get(3)?, key: r.try_get(4)?, generated: r.try_get(5)? });
                }
            }
            Self::My(db) => {
                let mut rows = sqlx::query(
                    "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, LEFT(COLUMN_DEFAULT,1024), COLUMN_KEY, EXTRA
                    FROM information_schema.COLUMNS WHERE TABLE_SCHEMA=? AND TABLE_NAME=? ORDER BY ORDINAL_POSITION LIMIT 257",
                )
                .bind(&table.schema)
                .bind(&table.name)
                .fetch(&mut *db);
                let mut key = 0;
                while let Some(r) = rows.try_next().await? {
                    let primary = r.try_get::<String, _>(4)? == "PRI";
                    if primary {
                        key += 1;
                    }
                    columns.push(Column {
                        name: r.try_get(0)?,
                        declared: r.try_get(1)?,
                        required: r.try_get::<String, _>(2)? == "NO",
                        default: r.try_get(3)?,
                        key: if primary { key } else { 0 },
                        generated: r.try_get::<String, _>(5)?.contains(" GENERATED"),
                    });
                }
            }
        }
        ensure!(!columns.is_empty() && columns.len() <= 256 && columns.iter().all(|c| c.name.len() <= 1024 && c.declared.len() <= 4096), "Choose a table with at most 256 visible columns.");
        Ok(columns)
    }

    pub(super) async fn browse(&mut self, label: String, name: &str, offset: usize, filter: &Filter) -> Result<Browser> {
        let engine = self.engine();
        let tables = self.tables().await?;
        let names = tables.iter().map(|t| (t.label(engine), t.view)).collect();
        let Some(table) = tables.iter().find(|t| t.label(engine) == name).or_else(|| tables.first()) else {
            return Ok(Browser::remote(label, String::new(), names, vec![], vec![], None));
        };
        let columns = self.columns(table).await?;
        let fallback = Filter::default();
        let (offset, filter) = if name == table.label(engine) { (offset, filter) } else { (0, &fallback) };
        let (sql, values) = listing(engine, table, &columns, offset, filter)?;
        let page = self.page(sql, values, offset).await?;
        ensure!(page.columns.len() == columns.len(), "The table changed. Refresh the database.");
        let kind = if table.view { "view" } else { "table" };
        let definition = columns.iter().map(|c| format!("{} {}{}", engine.quote(&c.name), c.declared, if c.required { " NOT NULL" } else { "" })).collect::<Vec<_>>().join(",\n    ");
        let preview = format!("{} (\n    {definition}\n)", table.qualified(engine));
        let definitions = vec![(kind.into(), table.label(engine), preview)];
        let mut browser = Browser::remote(label, table.label(engine), names, columns, definitions, Some(page));
        browser.example = Some(format!("SELECT * FROM {}", table.qualified(engine)));
        Ok(browser)
    }

    pub(super) async fn page(&mut self, sql: String, values: Vec<String>, offset: usize) -> Result<Page> {
        let mut page = Page { columns: Vec::new(), offset, rows: Vec::new(), more: false };
        // The two drivers expose distinct row and statement types. Both use
        // the same prepared SQL, validation, binding and page limit.
        macro_rules! read {
            ($db:expr, $convert:ident) => {{
                let stmt = (&mut *$db).prepare(AssertSqlSafe(sql.as_str()).into_sql_str()).await?;
                ensure!(!stmt.columns().is_empty() && stmt.columns().len() <= 256, "Choose up to 256 columns.");
                page.columns = stmt.columns().iter().map(|col| col.name().chars().take(256).collect()).collect();
                let mut query = sqlx::query(AssertSqlSafe(sql));
                for value in values {
                    query = query.bind(value);
                }
                let mut rows = query.fetch(&mut *$db);
                while let Some(row) = rows.try_next().await? {
                    if page.rows.len() == db::PAGE {
                        page.more = true;
                        break;
                    }
                    let mut budget = db::MAX_ROW;
                    let mut cells = Vec::with_capacity(page.columns.len());
                    for i in 0..page.columns.len() {
                        cells.push($convert(&row, i, &mut budget)?);
                    }
                    page.rows.push(Record { rowid: None, cells });
                }
            }};
        }
        match self {
            Self::Pg(db) => read!(db, postgres),
            Self::My(db) => read!(db, mysql),
        }
        Ok(page)
    }
}

fn number(value: String, kind: Kind, room: &mut usize) -> Cell {
    if value.len() > (*room).min(db::MAX_VALUE) {
        return Cell { kind: Kind::Preview, text: "…".into() };
    }
    *room -= value.len();
    Cell { kind, text: value }
}

fn postgres(row: &PgRow, i: usize, room: &mut usize) -> Result<Cell> {
    let raw = row.try_get_raw(i)?;
    if raw.is_null() {
        return Ok(Cell::read(Raw::Null, room));
    }
    let ty = row.column(i).type_info().name();
    let value = match ty {
        "INT2" => Raw::Integer(row.try_get::<i16, _>(i)? as i64),
        "INT4" => Raw::Integer(row.try_get::<i32, _>(i)? as i64),
        "INT8" => Raw::Integer(row.try_get(i)?),
        "FLOAT4" => Raw::Real(row.try_get::<f32, _>(i)? as f64),
        "FLOAT8" => Raw::Real(row.try_get(i)?),
        "BOOL" => return Ok(number(row.try_get::<bool, _>(i)?.to_string(), Kind::Text, room)),
        "TIMESTAMP" => return Ok(number(row.try_get::<chrono::NaiveDateTime, _>(i)?.to_string(), Kind::Text, room)),
        "TIMESTAMPTZ" => return Ok(number(row.try_get::<chrono::DateTime<chrono::Utc>, _>(i)?.to_rfc3339(), Kind::Text, room)),
        "DATE" => return Ok(number(row.try_get::<chrono::NaiveDate, _>(i)?.to_string(), Kind::Text, room)),
        "TIME" => return Ok(number(row.try_get::<chrono::NaiveTime, _>(i)?.to_string(), Kind::Text, room)),
        "BYTEA" => Raw::Blob(row.try_get::<&[u8], _>(i)?),
        "NUMERIC" => {
            let bytes = raw.as_bytes().map_err(|_| anyhow::anyhow!("Invalid decimal value."))?;
            return Ok(decimal(bytes, room));
        }
        "VARCHAR" | "TEXT" | "BPCHAR" | "NAME" | "CHAR" | "JSON" | "JSONB" | "XML" => {
            let data = raw.as_bytes().map_err(|_| anyhow::anyhow!("Invalid text value."))?;
            Raw::Text(if ty == "JSONB" { data.strip_prefix(&[1]).unwrap_or(data) } else { data })
        }
        _ => return Ok(Cell { kind: Kind::Preview, text: ty.chars().take(64).collect() }),
    };
    Ok(Cell::read(value, room))
}

fn mysql(row: &MySqlRow, i: usize, room: &mut usize) -> Result<Cell> {
    if row.try_get_raw(i)?.is_null() {
        return Ok(Cell::read(Raw::Null, room));
    }
    let ty = row.column(i).type_info().name();
    let value = match ty {
        "BOOLEAN" | "TINYINT" | "SMALLINT" | "MEDIUMINT" | "INT" | "BIGINT" => Raw::Integer(row.try_get_unchecked::<i64, _>(i)?),
        n if n.ends_with(" UNSIGNED") => return Ok(number(row.try_get_unchecked::<u64, _>(i)?.to_string(), Kind::Integer, room)),
        "DOUBLE" => Raw::Real(row.try_get(i)?),
        "FLOAT" => Raw::Real(row.try_get::<f32, _>(i)? as f64),
        "DECIMAL" => return Ok(number(row.try_get_unchecked::<String, _>(i)?, Kind::Real, room)),
        "DATETIME" | "TIMESTAMP" => return Ok(number(row.try_get_unchecked::<chrono::NaiveDateTime, _>(i)?.to_string(), Kind::Text, room)),
        "DATE" => return Ok(number(row.try_get::<chrono::NaiveDate, _>(i)?.to_string(), Kind::Text, room)),
        "TIME" => return Ok(number(row.try_get::<chrono::NaiveTime, _>(i)?.to_string(), Kind::Text, room)),
        "BLOB" | "TINYBLOB" | "MEDIUMBLOB" | "LONGBLOB" | "BINARY" | "VARBINARY" | "BIT" | "GEOMETRY" => Raw::Blob(row.try_get_unchecked::<&[u8], _>(i)?),
        _ => Raw::Text(row.try_get_unchecked::<&[u8], _>(i)?),
    };
    Ok(Cell::read(value, room))
}

// PostgreSQL NUMERIC uses groups of four digits and a decimal scale.
// Preserve all digits, including trailing zeroes, when copying the cell.
fn decimal(bytes: &[u8], room: &mut usize) -> Cell {
    use std::fmt::Write;
    let preview = || Cell { kind: Kind::Preview, text: "NUMERIC".into() };
    if bytes.len() < 8 {
        return preview();
    }
    let word = |i: usize| u16::from_be_bytes([bytes[2 * i], bytes[2 * i + 1]]);
    let digits = word(0) as usize;
    let weight = word(1) as i16 as i32;
    let scale = word(3) as usize;
    if bytes.len() != 8 + digits * 2 || !matches!(word(2), 0 | 0x4000) || scale + 4 * (weight + 1).max(0) as usize > db::MAX_VALUE {
        return preview();
    }
    let mut value = if word(2) == 0 { String::new() } else { "-".to_owned() };
    let digit = |power: i32| {
        let index = weight - power;
        if index >= 0 && (index as usize) < digits { word(index as usize + 4) } else { 0 }
    };
    let _ = write!(value, "{}", digit(weight.max(0)));
    for power in (0..weight).rev() {
        let _ = write!(value, "{:04}", digit(power));
    }
    if scale > 0 {
        value.push('.');
        let to = value.len() + scale;
        for n in 1..=scale.div_ceil(4) {
            let _ = write!(value, "{:04}", digit(-(n as i32)));
        }
        value.truncate(to);
    }
    number(value, Kind::Real, room)
}
