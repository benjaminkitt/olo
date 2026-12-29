//! A1 syntax shared by the evaluator, formula bar and structural editing.
//! Quoted sheet names double an apostrophe. A string inside a formula is
//! never scanned for cell references.

use std::{
    fmt::Write as _,
    ops::Range,
    sync::{Arc, OnceLock},
};

use regex::Regex;

use crate::{
    formula::address,
    sheet::{Cell, Selection, column},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Endpoint {
    pub cell: Cell,
    lock_col: bool,
    lock_row: bool,
}

impl Endpoint {
    fn parse(word: &str) -> Option<Self> {
        let cell = address(word).ok()?;
        Some(Self { cell, lock_col: word.starts_with('$'), lock_row: word[1..].contains('$') })
    }

    fn write(&self, out: &mut String) {
        if self.lock_col {
            out.push('$');
        }
        out.push_str(&column(self.cell.col));
        if self.lock_row {
            out.push('$');
        }
        let _ = write!(out, "{}", self.cell.row + 1);
    }

    fn shift(&mut self, from: Cell, to: Cell) -> Option<()> {
        if !self.lock_col {
            self.cell.col = (self.cell.col + to.col).checked_sub(from.col)?;
        }
        if !self.lock_row {
            self.cell.row = (self.cell.row + to.row).checked_sub(from.row)?;
        }
        self.cell.valid().then_some(())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Reference {
    pub sheet: Option<String>,
    pub first: Endpoint,
    pub last: Option<Endpoint>,
}

impl Reference {
    pub fn selection(&self) -> Selection {
        Selection { anchor: self.first.cell, cursor: self.last.map_or(self.first.cell, |v| v.cell) }
    }

    pub fn set_range(&mut self, range: Selection) {
        self.first.cell = range.anchor;
        if let Some(end) = &mut self.last {
            end.cell = range.cursor;
        }
    }

    pub fn write(&self, out: &mut String) {
        if let Some(name) = &self.sheet {
            // Only write a bare name when it starts like an identifier.
            // Quoting other scripts also covers digits and combining marks.
            if name.is_ascii() && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && name.chars().all(ident) {
                out.push_str(name);
            } else {
                out.push('\'');
                out.push_str(&name.replace('\'', "''"));
                out.push('\'');
            }
            out.push('!');
        }
        self.first.write(out);
        if let Some(last) = self.last {
            out.push(':');
            last.write(out);
        }
    }
}

fn ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '.'
}

pub fn parse(text: &str) -> Option<(Reference, usize)> {
    static REF: OnceLock<Regex> = OnceLock::new();
    let re = REF.get_or_init(|| Regex::new(r"^(?:(‘[^’]*’|'(?:[^']|'')+'|[\p{L}_][\p{L}\p{N}_.]*)!)?(\$?[A-Za-z]{1,3}\$?[0-9]{1,6})(?:\s*:\s*(\$?[A-Za-z]{1,3}\$?[0-9]{1,6}))?").unwrap());
    let caps = re.captures(text)?;
    let len = caps.get(0)?.end();
    if text[len..].starts_with(|c| ident(c) || c == '(' || c == '$' || c == '!') {
        return None;
    }
    let sheet = caps.get(1).map(|m| {
        let name = m.as_str();
        if let Some(body) = name.strip_prefix('\'').and_then(|rest| rest.strip_suffix('\'')) { body.replace("''", "'") } else { name.trim_matches(['‘', '’']).to_owned() }
    });
    let first = Endpoint::parse(caps.get(2)?.as_str())?;
    let last = if let Some(m) = caps.get(3) { Some(Endpoint::parse(m.as_str())?) } else { None };
    Some((Reference { sheet, first, last }, len))
}

pub fn visit(text: &str, mut visit: impl FnMut(Range<usize>, Reference)) {
    let mut i = 0;
    let mut quoted = false;
    let mut boundary = true;
    while i < text.len() {
        let tail = &text[i..];
        let c = tail.chars().next().unwrap();
        if c == '"' {
            quoted = !quoted;
        }
        if !quoted
            && boundary
            && (c.is_alphabetic() || matches!(c, '$' | '\'' | '_' | '‘'))
            && let Some((r, n)) = parse(tail)
        {
            visit(i..i + n, r);
            i += n;
            boundary = false;
            continue;
        }
        boundary = !ident(c) && c != '$';
        i += c.len_utf8();
    }
}

pub fn rewrite(text: &str, mut update: impl FnMut(&mut Reference) -> bool) -> Arc<str> {
    if !text.starts_with('=') {
        return text.into();
    }
    let mut result = String::with_capacity(text.len());
    let mut previous = 0;
    visit(text, |range, mut reference| {
        result.push_str(&text[previous..range.start]);
        let before = reference.clone();
        if !update(&mut reference) {
            result.push_str("#REF!");
        } else if reference == before {
            result.push_str(&text[range.clone()]);
        } else {
            reference.write(&mut result);
        }
        previous = range.end;
    });
    result.push_str(&text[previous..]);
    result.into()
}

pub fn copied(text: &str, from: Cell, to: Cell) -> Arc<str> {
    if from == to {
        return text.into();
    }
    rewrite(text, |r| r.first.shift(from, to).is_some() && r.last.as_mut().is_none_or(|v| v.shift(from, to).is_some()))
}
