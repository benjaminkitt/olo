//! Hints follow the innermost unfinished call at the insertion point.

use olo_kit::{
    Hsla,
    palette::{Hue, Palette},
    style,
};
use std::ops::Range;

use crate::{Workbook, references};

pub const FUNCTIONS: &[&str] = &[
    "SUM(values…)",
    "AVERAGE(values…)",
    "COUNT(values…)",
    "COUNTA(values…)",
    "COUNTBLANK(range)",
    "MIN(values…)",
    "MAX(values…)",
    "PRODUCT(values…)",
    "IF(test, true, false)",
    "IFERROR(value, fallback)",
    "IFNA(value, fallback)",
    "AND(tests…)",
    "OR(tests…)",
    "NOT(test)",
    "ABS(value)",
    "SQRT(value)",
    "INT(value)",
    "MOD(value, divisor)",
    "ROUND(value, places)",
    "ROUNDUP(value, places)",
    "ROUNDDOWN(value, places)",
    "COUNTIF(range, condition)",
    "COUNTIFS(range, condition…)",
    "SUMIF(range, condition, sum range)",
    "SUMIFS(sum range, range, condition…)",
    "AVERAGEIF(range, condition, average range)",
    "AVERAGEIFS(average range, range, condition…)",
    "INDEX(range, row, column)",
    "MATCH(value, range, type)",
    "VLOOKUP(value, table, column, approximate)",
    "HLOOKUP(value, table, row, approximate)",
    "XLOOKUP(value, range, results, fallback)",
    "CONCAT(values…)",
    "TEXTJOIN(delimiter, ignore empty, values…)",
    "LEFT(text, length)",
    "RIGHT(text, length)",
    "MID(text, start, length)",
    "LEN(text)",
    "UPPER(text)",
    "LOWER(text)",
    "TRIM(text)",
    "SUBSTITUTE(text, old, new, occurrence)",
    "TEXT(value, format)",
    "VALUE(text)",
    "DATE(year, month, day)",
    "TODAY()",
    "YEAR(date)",
    "MONTH(date)",
    "DAY(date)",
    "DATEVALUE(text)",
    "EDATE(date, months)",
    "EOMONTH(date, months)",
    "PMT(rate, periods, present, future, due)",
    "PV(rate, periods, payment, future, due)",
    "FV(rate, periods, payment, present, due)",
    "NPV(rate, values…)",
];

pub fn color(i: usize, p: &Palette) -> Hsla {
    const CYCLE: [Hue; 6] = [Hue::Blue, Hue::Orange, Hue::Teal, Hue::Purple, Hue::Green, Hue::Pink];
    style::c(p.hue_text(CYCLE[i % CYCLE.len()]))
}

pub fn highlight(text: &str, p: &Palette) -> Vec<(Range<usize>, Hsla)> {
    let mut spans = Vec::new();
    if text.starts_with('=') {
        references::visit(text, |span, _| {
            spans.push((span, color(spans.len(), p)));
        });
    }
    spans
}

pub struct Hint {
    pub text: String,
    pub complete: Option<(Range<usize>, String)>,
}

pub fn hint(text: &str, caret: usize, book: &Workbook) -> Option<Hint> {
    if !text.starts_with('=') || caret == 0 {
        return None;
    }
    let left = text.get(..caret)?;
    let mut calls = Vec::new();
    let mut quote = None;
    let mut word = 1;
    for (i, c) in left.char_indices().skip(1) {
        if quote.is_some() {
            if Some(c) == quote {
                quote = None;
                word = i + c.len_utf8();
            }
            continue;
        }
        match c {
            '"' | '\'' => quote = Some(c),
            '(' => calls.push((&left[word..i], 0usize)),
            ')' => {
                calls.pop();
            }
            ',' | ';' => {
                if let Some((_, index)) = calls.last_mut() {
                    *index += 1;
                }
            }
            _ => {}
        }
        if !c.is_alphanumeric() && c != '_' {
            word = i + c.len_utf8();
        }
    }
    if quote.is_some() {
        return None;
    }
    let prefix = left[word..].to_ascii_uppercase();
    if !prefix.is_empty() && !text[caret..].starts_with(|c: char| c.is_alphanumeric() || c == '(' || c == '_') {
        let names = book.names.keys().filter(|n| n.starts_with(&prefix) && **n != prefix).map(String::as_str);
        let choices: Vec<_> = FUNCTIONS.iter().copied().filter(|s| s.starts_with(&prefix)).chain(names).take(4).collect();
        if let Some(first) = choices.first() {
            let chosen = match first.split_once('(') {
                Some((name, ")")) => format!("{name}()"),
                Some((name, _)) => format!("{name}("),
                None => (*first).to_owned(),
            };
            let text = choices.iter().map(|n| n.split('(').next().unwrap_or(n)).collect::<Vec<_>>().join("   ");
            return Some(Hint { text: olo_kit::tr!("Tab · {}", text), complete: Some((word..caret, chosen)) });
        }
    }
    let (function, index) = calls.last()?;
    let signature = FUNCTIONS.iter().find(|s| s.split_once('(').is_some_and(|(name, _)| name.eq_ignore_ascii_case(function)))?;
    let (name, fields) = signature.split_once('(')?;
    let args = fields.trim_end_matches(')').split(", ").enumerate().map(|(i, field)| if i == *index { format!("[{field}]") } else { field.to_owned() }).collect::<Vec<_>>().join(", ");
    Some(Hint { text: format!("{name}({args})"), complete: None })
}
