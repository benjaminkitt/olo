//! Token boundaries for highlighting, completion, formatting and statement selection.

use anyhow::{Result, ensure};
use olo_kit::palette::Syntax;
use std::ops::Range;

const KEYWORDS: &str = "SELECT FROM WHERE AND OR AS JOIN INNER LEFT OUTER RIGHT FULL CROSS ON USING GROUP BY HAVING ORDER ASC DESC LIMIT OFFSET DISTINCT COUNT SUM AVG MIN MAX UNION ALL EXCEPT INTERSECT WITH RECURSIVE OVER PARTITION WINDOW CASE WHEN THEN ELSE END NULL IS NOT LIKE IN EXISTS BETWEEN CAST COLLATE FILTER TRUE FALSE INSERT INTO VALUES DELETE UPDATE SET DEFAULT RETURNING CREATE TABLE INDEX UNIQUE IF ALTER DROP ADD COLUMN RENAME TO KEY PRIMARY REFERENCES FOREIGN CHECK CONSTRAINT INTEGER TEXT REAL BLOB NUMERIC";

pub(super) fn tokens(text: &str) -> Vec<(Range<usize>, Syntax)> {
    let mut tokens = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        let byte = bytes[i];
        i += 1;
        let kind = match byte {
            b if b.is_ascii_whitespace() => continue,
            b'-' if bytes.get(i) == Some(&b'-') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                Syntax::Comment
            }
            b'/' if bytes.get(i) == Some(&b'*') => {
                i += 1;
                while i + 1 < bytes.len() && &bytes[i..i + 2] != b"*/" {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                Syntax::Comment
            }
            b'\'' | b'"' | b'`' | b'[' => {
                let end = if byte == b'[' { b']' } else { byte };
                while i < bytes.len() {
                    let c = bytes[i];
                    i += 1;
                    if c == end {
                        if byte != b'[' && bytes.get(i) == Some(&end) {
                            i += 1;
                        } else {
                            break;
                        }
                    }
                }
                if byte == b'\'' { Syntax::String } else { Syntax::Attribute }
            }
            b'0'..=b'9' => {
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.') {
                    i += 1;
                }
                Syntax::Number
            }
            b if b.is_ascii_alphabetic() || b == b'_' || b >= 128 => {
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] >= 128 || matches!(bytes[i], b'_' | b'$')) {
                    i += 1;
                }
                let word = &text[start..i];
                let aggregate = ["COUNT", "SUM", "AVG", "MIN", "MAX"].iter().any(|s| word.eq_ignore_ascii_case(s));
                if aggregate && !text[i..].trim_start().starts_with('(') {
                    Syntax::Plain
                } else if KEYWORDS.split_ascii_whitespace().any(|s| word.eq_ignore_ascii_case(s)) {
                    Syntax::Keyword
                } else if bytes.get(i) == Some(&b'(') {
                    Syntax::Function
                } else {
                    Syntax::Plain
                }
            }
            _ => Syntax::Plain,
        };
        tokens.push((start..i, kind));
    }
    tokens
}

// The caret blinks and a theme can change without an edit. Keep token
// categories with each field and resolve the palette at paint time.
pub fn colors() -> impl Fn(&str, &olo_kit::palette::Palette) -> Vec<(Range<usize>, olo_kit::Hsla)> {
    let cache = std::cell::RefCell::new((zeroize::Zeroizing::new(String::new()), Vec::new()));
    move |text, palette| {
        let mut parsed = cache.borrow_mut();
        if parsed.0.as_str() != text {
            let ink: Vec<_> = tokens(text).into_iter().filter(|(_, kind)| !matches!(kind, Syntax::Plain)).collect();
            *parsed = (zeroize::Zeroizing::new(text.to_owned()), ink);
        }
        parsed.1.iter().map(|(range, kind)| (range.clone(), olo_kit::style::c(palette.syntax(*kind)))).collect()
    }
}

pub fn statement(text: &str) -> Result<(&str, &str)> {
    statement_range(text).map(|(range, first)| (&text[range], first))
}

pub fn statement_range(text: &str) -> Result<(Range<usize>, &str)> {
    let mut first = None;
    let mut end = 0;
    let mut closed = false;
    for (range, kind) in tokens(text) {
        if matches!(kind, Syntax::Comment) {
            continue;
        }
        ensure!(!closed, "Select one SQL statement to run.");
        if &text[range.clone()] == ";" {
            closed = true;
            continue;
        }
        first.get_or_insert(range.clone());
        end = range.end;
    }
    let Some(first) = first else { anyhow::bail!("Enter a SQL statement.") };
    Ok((first.start..end, &text[first]))
}

pub fn formatted(text: &str) -> String {
    let mut out = String::new();
    let mut previous = 0;
    let mut depth = 0usize;
    for (range, kind) in tokens(text) {
        let word = &text[range.clone()];
        let gap = &text[previous..range.start];
        if matches!(kind, Syntax::Keyword) && !text[..previous].ends_with('.') {
            let keyword = word.to_ascii_uppercase();
            if depth == 0
                && !out.is_empty()
                && matches!(
                    keyword.as_str(),
                    "FROM" | "WHERE" | "GROUP" | "ORDER" | "HAVING" | "LIMIT" | "UNION" | "EXCEPT" | "INTERSECT" | "RETURNING" | "VALUES" | "SET" | "LEFT" | "RIGHT" | "INNER" | "CROSS"
                )
            {
                out.push('\n');
            } else {
                out.push_str(gap);
            }
            out.push_str(&keyword);
        } else {
            if word == "(" {
                depth += 1;
            }
            if word == ")" {
                depth = depth.saturating_sub(1);
            }
            out.push_str(gap);
            out.push_str(word);
        }
        previous = range.end;
    }
    out.push_str(&text[previous..]);
    out
}

pub fn candidates(text: &str, caret: usize, db: &super::Browser, remote: Option<&super::remote::Connection>) -> (Range<usize>, Vec<String>) {
    let before = &text[..caret];
    let start = before.trim_end_matches(|ch: char| ch == '_' || ch.is_alphanumeric()).len();
    let prefix = before[start..].to_lowercase();
    let mut choices = Vec::new();
    let columns = db.schema.iter().flat_map(|s| s.columns.iter().map(|c| (&c.name, false)));
    let tables = db.tables.iter().map(|t| (&t.name, true));
    for (name, table) in columns.chain(tables) {
        if name.trim_start_matches('"').to_lowercase().starts_with(&prefix) {
            let choice = match remote {
                Some(connection) => connection.completion(name, table),
                None => super::db::ident(name),
            };
            if !choices.contains(&choice) {
                choices.push(choice);
            }
            if choices.len() == 100 {
                break;
            }
        }
    }
    choices.extend(KEYWORDS.split_ascii_whitespace().filter(|s| s.to_lowercase().starts_with(&prefix)).map(str::to_owned));
    choices.truncate(100);
    (start..caret, choices)
}
