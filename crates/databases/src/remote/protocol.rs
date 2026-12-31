//! Only a single read query reaches the server. Browsing uses server metadata
//! for names and driver parameters for all search terms and typed filters.

use super::*;
use crate::db::{Column, Kind};
use anyhow::Context;
use olo_kit::palette::Syntax;

pub(super) fn checked(sql: &str, server: Server) -> Result<&str> {
    ensure!(sql.len() <= 32768 && !sql.contains(['\0', '\\', '$', '@', '#']), "Choose a single SELECT without session variables or escape sequences.");
    let (one, first) = crate::sql::statement(sql)?;
    ensure!(first.eq_ignore_ascii_case("SELECT") || first.eq_ignore_ascii_case("WITH"), "Start the query with SELECT or WITH.");
    let mut previous = String::new();
    let mut prev_before = String::new();
    let mut depth = 0_usize;
    for (range, kind) in crate::sql::tokens(one) {
        let token = &one[range];
        ensure!(!matches!(kind, Syntax::Comment) && !token.starts_with('[') && !(server == Server::Postgres && token.starts_with('`')), "Remove comments and use the server’s identifier quotes.");
        let upper = token.to_ascii_uppercase();
        ensure!(
            !matches!(
                upper.as_str(),
                "INSERT"
                    | "UPDATE"
                    | "DELETE"
                    | "REPLACE"
                    | "UPSERT"
                    | "MERGE"
                    | "INTO"
                    | "OUTFILE"
                    | "DUMPFILE"
                    | "COPY"
                    | "CALL"
                    | "DO"
                    | "SET"
                    | "CREATE"
                    | "DROP"
                    | "TRUNCATE"
                    | "LOCK"
                    | "FOR"
                    | "PROCEDURE"
                    | "EXECUTE"
                    | "CURRENT_USER"
                    | "SESSION_USER"
                    | "SYSTEM_USER"
                    | "LOAD"
                    | "ALTER"
                    | "GRANT"
                    | "REVOKE"
                    | "HANDLER"
                    | "RESET"
                    | "TABLESAMPLE"
            ),
            "Choose a read-only SELECT without locks or file operations."
        );
        if token == "(" {
            depth += 1;
            ensure!(depth <= 64, "Simplify the nested query.");
            if previous.ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '"' | '`')) {
                ensure!(
                    prev_before != "."
                        && matches!(
                            previous.as_str(),
                            "SELECT"
                                | "FROM"
                                | "AS"
                                | "WITH"
                                | "IN"
                                | "EXISTS"
                                | "OR"
                                | "AND"
                                | "ON"
                                | "WHERE"
                                | "HAVING"
                                | "JOIN"
                                | "OVER"
                                | "NOT"
                                | "DISTINCT"
                                | "WHEN"
                                | "BY"
                                | "THEN"
                                | "ELSE"
                                | "VALUES"
                                | "FILTER"
                                | "ALL"
                                | "ANY"
                                | "COUNT"
                                | "AVG"
                                | "MIN"
                                | "MAX"
                                | "SUM"
                                | "ABS"
                                | "COALESCE"
                                | "NULLIF"
                                | "LOWER"
                                | "UPPER"
                                | "LENGTH"
                                | "CHAR_LENGTH"
                                | "OCTET_LENGTH"
                                | "SUBSTRING"
                                | "SUBSTR"
                                | "TRIM"
                                | "ROUND"
                                | "CAST"
                                | "CONCAT"
                                | "DATE"
                                | "DATE_TRUNC"
                                | "EXTRACT"
                                | "ROW_NUMBER"
                                | "RANK"
                                | "DENSE_RANK"
                                | "LAG"
                                | "LEAD"
                                | "JSON_EXTRACT"
                                | "JSON_TYPE"
                        ),
                    "This function isn’t available in a remote read-only query."
                );
            }
        } else if token == ")" {
            depth = depth.checked_sub(1).context("Check the query parentheses.")?;
        }
        prev_before = previous;
        previous = upper;
    }
    ensure!(depth == 0, "Check the query parentheses.");
    Ok(one)
}

#[derive(Clone)]
pub(super) struct Table {
    pub schema: String,
    pub name: String,
    pub view: bool,
}

impl Table {
    pub fn label(&self, server: Server) -> String {
        if server == Server::Postgres && (self.schema != "public" || self.name.contains('"')) { self.qualified(server) } else { self.name.clone() }
    }
    pub fn qualified(&self, server: Server) -> String {
        format!("{}.{}", server.quote(&self.schema), server.quote(&self.name))
    }
}

impl Connection {
    pub(crate) fn completion(&self, label: &str, table: bool) -> String {
        // PostgreSQL table labels outside public already include both
        // quoted names. A column can itself start with a double quote.
        let server = self.0.server;
        if table && server == Server::Postgres && label.starts_with('"') { label.to_owned() } else { server.quote(label) }
    }
}

impl Server {
    pub(super) fn quote(self, word: &str) -> String {
        match self {
            Self::Postgres => crate::db::ident(word),
            Self::Mysql => format!("`{}`", word.replace('`', "``")),
        }
    }

    fn cast(self, name: &str) -> String {
        if self == Self::Postgres { format!("CAST({name} AS TEXT)") } else { format!("CAST({name} AS CHAR)") }
    }
}

pub(super) fn listing(engine: Server, table: &Table, columns: &[Column], offset: usize, filter: &Filter) -> Result<(String, Vec<String>)> {
    let mut statement = format!("SELECT * FROM {}", table.qualified(engine));
    let mut parameters = Vec::new();
    let mut bind = |value: String| {
        parameters.push(value);
        if engine == Server::Postgres { format!("${}", parameters.len()) } else { "?".to_owned() }
    };
    let mut conditions = Vec::new();
    if !filter.search.is_empty() {
        ensure!(filter.search.len() <= 1024, "Use a shorter search.");
        let mut alternatives = Vec::new();
        for c in columns.iter().filter(|c| filter.column.as_ref().is_none_or(|n| n == &c.name)) {
            let field = engine.cast(&engine.quote(&c.name));
            let arg = bind(filter.search.clone());
            alternatives.push(match engine {
                Server::Postgres => format!("POSITION(lower({arg}) IN lower({field})) > 0"),
                Server::Mysql => format!("LOCATE(lower({arg}), lower({field})) > 0"),
            });
        }
        ensure!(!alternatives.is_empty(), "Choose a search column.");
        conditions.push(format!("({})", alternatives.join(" OR ")));
    }
    for (name, cell) in &filter.equals {
        ensure!(columns.iter().any(|c| &c.name == name), "Choose a filter column.");
        let field = engine.quote(name);
        match cell.kind {
            Kind::Null => conditions.push(format!("{field} IS NULL")),
            Kind::Blob => {
                let hex = if engine == Server::Postgres { format!("upper(encode({field}, 'hex'))") } else { format!("HEX({field})") };
                conditions.push(format!("{hex} = {}", bind(cell.text.to_ascii_uppercase())));
            }
            Kind::Default | Kind::Preview => bail!("Choose a complete value."),
            _ => conditions.push(format!("{} = {}", engine.cast(&field), bind(cell.text.clone()))),
        }
    }
    if !conditions.is_empty() {
        statement.push_str(&format!(" WHERE {}", conditions.join(" AND ")));
    }
    let mut order = Vec::new();
    if let Some((i, ascending)) = filter.sort {
        let column = &columns.get(i).context("Choose a sort column.")?.name;
        order.push(format!("{} {}", engine.quote(column), if ascending { "ASC" } else { "DESC" }));
    }
    let mut keys = columns.iter().filter(|c| c.key > 0).collect::<Vec<_>>();
    keys.sort_by_key(|c| c.key);
    order.extend(keys.into_iter().map(|c| engine.quote(&c.name)));
    if order.is_empty()
        && let Some(c) = columns.first()
    {
        order.push(engine.quote(&c.name));
    }
    if !order.is_empty() {
        statement.push_str(&format!(" ORDER BY {}", order.join(", ")));
    }
    statement.push_str(&format!(" LIMIT {} OFFSET {offset}", crate::db::PAGE + 1));
    Ok((statement, parameters))
}
