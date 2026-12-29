//! Workbook exchange on the file worker. Only local archive members
//! participate. Neither a relationship nor a formula can fetch data.

mod ods;
#[cfg(test)]
mod tests;
mod xlsx;

use crate::{
    format::{Align, Style},
    formula::{self, Value},
    sheet::{COLS, Cell, MAX_CELLS, MAX_FIELD, ROWS, Selection, Sheet, column},
    workbook::{MAX_BOOK, MAX_SHEETS, NamedRange, Workbook},
};
use roxmltree::{Document, Node, ParsingOptions};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::Write as _,
    io::{Cursor, Read, Write as _},
    sync::{Arc, LazyLock},
};
use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

type Result<T> = std::result::Result<T, String>;
type Tick<'a> = dyn FnMut(usize) -> Result<()> + 'a;
type Warnings = BTreeSet<&'static str>;
const INVALID: &str = "This workbook is incomplete or damaged.";
const LIMIT: &str = "This workbook is too large to open in Tables.";
const LOSS: &str = "Save a Tables workbook to keep charts, rules, pivot settings and the print layout.";
const OBJECTS: &str = "Tables opens the cell data. Some drawings, filters and page settings are omitted.";
const FORMAT: &str = "Some formatting could not be preserved.";
const NAMES: &str = "Tables skipped names that refer to formulas or unsupported ranges.";
const FORMULAS: &str = "Some formulas use features outside Tables. Check the results before saving.";
const MAX_XML: usize = 64 << 20;
const MAX_STYLES: usize = 16384;
const DECL: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#;

fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#13;"),
            '\n' => out.push_str("&#10;"),
            '\t' => out.push_str("&#9;"),
            '\0'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => out.push('\u{fffd}'),
            _ => out.push(c),
        }
    }
    out
}

fn parse(s: &str) -> Result<Document<'_>> {
    Document::parse_with_options(s, ParsingOptions { nodes_limit: 2_200_000, ..Default::default() }).map_err(|_| INVALID.into())
}

fn tag<'a>(n: Node<'a, '_>) -> &'a str {
    n.tag_name().name()
}

fn attr<'a>(n: Node<'a, '_>, k: &str) -> Option<&'a str> {
    n.attributes().find(|a| a.name() == k).map(|a| a.value())
}

fn text<'a>(n: Node<'a, '_>) -> &'a str {
    n.text().unwrap_or_default()
}
fn number(n: Node<'_, '_>, k: &str) -> Option<usize> {
    attr(n, k)?.parse().ok()
}
fn yes(n: Node<'_, '_>, k: &str) -> bool {
    matches!(attr(n, k), Some("true" | "1"))
}
fn color(rgb: &str) -> Option<[u8; 3]> {
    let rgb = rgb.trim_start_matches('#');
    if !matches!(rgb.len(), 6 | 8) {
        return None;
    }
    let [_, r, g, b] = u32::from_str_radix(rgb, 16).ok()?.to_be_bytes();
    Some([r, g, b])
}
fn hex([r, g, b]: [u8; 3]) -> String {
    format!("{r:02X}{g:02X}{b:02X}")
}
fn literal(value: &str) -> String {
    if value.starts_with(['=', '\'']) || value.trim().parse::<f64>().is_ok() { format!("'{value}") } else { value.to_string() }
}

fn reference(s: &str) -> Result<Cell> {
    formula::address(s).map_err(|_| INVALID.to_owned())
}
fn range_name(name: &str) -> String {
    format!("'{}'", name.replace('\'', "''"))
}
fn absolute(c: Cell) -> String {
    format!("${}${}", column(c.col), c.row + 1)
}
fn add_name(book: &mut Workbook, name: &str, sheet: &str, coords: &str, warn: &mut Warnings) {
    let sheet = sheet.trim_start_matches('$').trim_matches('\'').replace("''", "'");
    let (a, b) = coords.split_once(':').unwrap_or((coords, coords));
    if let Some(index) = book.index(&sheet)
        && let (Ok(anchor), Ok(cursor)) = (reference(a), reference(b.rsplit('.').next().unwrap_or(b)))
        && crate::workbook::valid_name(name)
        && book.names.len() < 2048
    {
        book.names.insert(name.to_ascii_uppercase(), NamedRange { sheet: index, range: Selection { anchor, cursor } });
    } else {
        warn.insert(NAMES);
    }
}

struct Input<'a> {
    zip: ZipArchive<Cursor<&'a [u8]>>,
    available: usize,
    fields: usize,
    content: usize,
}
impl Input<'_> {
    fn part(&mut self, key: &str) -> Result<String> {
        let entry = self.zip.by_name(key).map_err(|_| INVALID)?;
        let limit = self.available.min(MAX_XML);
        if entry.size() > limit as u64 {
            return Err(LIMIT.into());
        }
        let mut s = String::new();
        entry.take(limit as u64 + 1).read_to_string(&mut s).map_err(|_| INVALID)?;
        if s.len() > limit {
            return Err(LIMIT.into());
        }
        self.available -= s.len();
        Ok(s)
    }
    fn optional(&mut self, key: &str) -> Result<String> {
        if self.zip.index_for_name(key).is_some() { self.part(key) } else { Ok(String::new()) }
    }
    fn account(&mut self, cells: usize, bytes: usize) -> Result<()> {
        self.fields = self.fields.checked_sub(cells).ok_or(LIMIT)?;
        self.content = self.content.checked_sub(bytes).ok_or(LIMIT)?;
        Ok(())
    }
}

pub(crate) fn import(bytes: &[u8], ods: bool, tick: &mut impl FnMut(usize) -> Result<()>) -> Result<(Workbook, Vec<String>)> {
    if bytes.len() > MAX_XML {
        return Err(LIMIT.into());
    }
    tick(0)?;
    let zip = ZipArchive::new(Cursor::new(bytes)).map_err(|_| INVALID)?;
    if zip.len() > 4096 {
        return Err(LIMIT.into());
    }
    let mut warn = Warnings::new();
    if zip.file_names().flatten().any(|n| n.starts_with("xl/drawings/") || n.starts_with("xl/pivotTables/") || n.starts_with("xl/charts/") || n.starts_with("Pictures/")) {
        warn.insert(OBJECTS);
    }
    if zip.file_names().flatten().any(|n| n.ends_with("vbaProject.bin") || n.starts_with("Basic/") || n.starts_with("xl/externalLinks/")) {
        warn.insert("Tables omits macros and links to other workbooks.");
    }
    let mut input = Input { zip, available: 96 << 20, fields: MAX_CELLS, content: MAX_BOOK };
    let book = if ods { ods::read(&mut input, tick, &mut warn)? } else { xlsx::read(&mut input, tick, &mut warn)? };
    if !book.valid() {
        return Err(INVALID.into());
    }
    tick(bytes.len())?;
    Ok((book, messages(warn)))
}

struct Output {
    zip: ZipWriter<Cursor<Vec<u8>>>,
    remaining: usize,
}
impl Output {
    fn put(&mut self, name: &str, data: &str) -> Result<()> {
        self.remaining = self.remaining.checked_sub(data.len()).ok_or(LIMIT)?;
        let method = if name == "mimetype" { CompressionMethod::Stored } else { CompressionMethod::Deflated };
        self.zip.start_file(name, SimpleFileOptions::default().compression_method(method)).map_err(error)?;
        self.zip.write_all(data.as_bytes()).map_err(error)
    }
}

struct Styles {
    ids: HashMap<Style, usize>,
    list: Vec<Style>,
}
impl Styles {
    fn new(book: &Workbook) -> Result<Self> {
        let mut result = Self { ids: HashMap::from([(Style::default(), 0)]), list: vec![Style::default()] };
        for sheet in &book.sheets {
            for (_, s) in sheet.styles.iter() {
                if !result.ids.contains_key(s.as_ref()) {
                    if result.list.len() >= MAX_STYLES {
                        return Err(LIMIT.into());
                    }
                    result.ids.insert((**s).clone(), result.list.len());
                    result.list.push((**s).clone());
                }
            }
        }
        Ok(result)
    }
    fn id(&self, sheet: &Sheet, cell: Cell) -> usize {
        sheet.styles.get(&cell).and_then(|v| self.ids.get(v.as_ref()).copied()).unwrap_or(0)
    }
}

fn row_ends(sheet: &Sheet) -> BTreeMap<usize, usize> {
    let mut rows: BTreeMap<_, _> = sheet.populated().map(|(i, row)| (i, row.len())).collect();
    for (p, _) in sheet.styles.iter() {
        let len = rows.entry(p.row).or_default();
        *len = (*len).max(p.col + 1);
    }
    for &n in sheet.layout.heights.keys().chain(&sheet.layout.hidden_rows) {
        rows.entry(n).or_default();
    }
    rows
}

fn messages(warn: Warnings) -> Vec<String> {
    warn.into_iter().map(|s| olo_kit::words::tr(s).to_owned()).collect()
}

pub(crate) fn export(book: &Workbook, ods: bool, tick: &mut impl FnMut(usize) -> Result<()>) -> Result<(Vec<u8>, Vec<String>)> {
    if !book.valid() {
        return Err(INVALID.into());
    }
    tick(0)?;
    let mut out = Output { zip: ZipWriter::new(Cursor::new(Vec::new())), remaining: 96 << 20 };
    let mut warn = Warnings::new();
    if book.sheets.iter().any(|sheet| sheet.has_extras() || sheet.layout.filter.is_some()) {
        warn.insert(LOSS);
    }
    let styles = Styles::new(book)?;
    if ods {
        ods::write(book, &styles, &mut out, tick, &mut warn)?
    } else {
        xlsx::write(book, &styles, &mut out, tick, &mut warn)?
    }
    let bytes = out.zip.finish().map_err(error)?.into_inner();
    if bytes.len() > MAX_XML {
        return Err(LIMIT.into());
    }
    Ok((bytes, messages(warn)))
}
