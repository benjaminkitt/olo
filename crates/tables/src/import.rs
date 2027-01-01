//! Delimited text is previewed from the same bytes that will be imported.
//! Changing the encoding cannot race a replacement on disk.

use std::sync::Arc;

use encoding_rs::{GBK, SHIFT_JIS, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252};

use crate::{
    format::{self, Style},
    sheet::{self, COLS, Cell, Selection, Sheet},
};

pub const DELIMITERS: [&str; 4] = ["Comma", "Tab", "Semicolon", "Vertical Bar"];
pub const ENCODINGS: [&str; 6] = ["UTF-8", "Windows-1252", "UTF-16 LE", "UTF-16 BE", "Shift JIS", "GBK"];
pub const TYPES: [&str; 5] = ["Automatic", "Text", "Number", "Date", "Skip"];

#[derive(Clone, Default)]
pub struct Source {
    pub bytes: Arc<Vec<u8>>,
    pub delimiter: usize,
    pub encoding: usize,
    pub headers: bool,
    pub types: Vec<usize>,
    pub example: Arc<Vec<Vec<String>>>,
    pub problem: Option<String>,
    pub column: usize,
}

impl Source {
    pub fn new(bytes: Vec<u8>) -> Self {
        let encoding = if bytes.starts_with(&[0xff, 0xfe]) {
            2
        } else if bytes.starts_with(&[0xfe, 0xff]) {
            3
        } else if std::str::from_utf8(&bytes).is_err() {
            1
        } else {
            0
        };
        let header = bytes.split(|&b| b == b'\n').next().unwrap_or_default();
        let delimiter = b",\t;|".iter().enumerate().map(|(i, c)| (header.iter().filter(|b| *b == c).count(), i)).filter(|(n, _)| *n > 0).max().map_or(0, |(_, i)| i);
        Self { bytes: Arc::new(bytes), encoding, delimiter, ..Default::default() }
    }

    fn rows(&self, take: impl FnMut(usize, &csv::StringRecord) -> Result<(), String>) -> Result<(), String> {
        let encoding = [UTF_8, WINDOWS_1252, UTF_16LE, UTF_16BE, SHIFT_JIS, GBK][self.encoding];
        let (text, errors) = encoding.decode_with_bom_removal(&self.bytes);
        if errors {
            return Err("Some text can’t be read with this encoding. Choose another encoding.".into());
        }
        sheet::records(&text, b",\t;|"[self.delimiter], take)
    }

    pub fn preview(mut self, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Self {
        let mut rows = Vec::new();
        let mut cols = 0;
        self.problem = self
            .rows(|row, fields| {
                tick(row)?;
                cols = cols.max(fields.len());
                if cols > COLS {
                    return Err("Choose a delimiter that gives at most 1,024 columns.".into());
                }
                if row < 64 && rows.len().saturating_mul(cols) < 4096 {
                    rows.push(fields.iter().map(|s| s.chars().take(80).collect()).collect());
                }
                Ok(())
            })
            .err();
        self.types.resize(cols.min(COLS), 0);
        self.column = self.column.min(self.types.len().saturating_sub(1));
        self.example = Arc::new(rows);
        self
    }

    pub fn read(&self, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<Sheet, String> {
        if self.types.iter().all(|&k| k == 4) {
            return Err("Choose at least one column to import.".into());
        }
        let mut sheet = Sheet::default();
        self.rows(|row, fields| {
            tick(row)?;
            let mut cells = Vec::new();
            for (col, text) in fields.iter().enumerate() {
                let key = self.types.get(col).copied().unwrap_or_default();
                let at = Cell { row, col };
                let value: Arc<str> = match key {
                    4 => continue,
                    _ if text.is_empty() || row == 0 && self.headers => text.into(),
                    1 => format!("'{text}").into(),
                    2 => text.trim().parse::<f64>().ok().filter(|n| n.is_finite()).ok_or_else(|| olo_kit::tr!("{} isn’t a number.", at))?.to_string().into(),
                    3 => format::parse_date(text.trim()).ok_or_else(|| olo_kit::tr!("{} isn’t a date.", at))?.to_string().into(),
                    _ => text.into(),
                };
                cells.push(value);
            }
            if cells.is_empty() {
                cells.push(Arc::from(""));
            }
            sheet.set_row(row, cells)
        })?;
        for (col, &kind) in self.types.iter().filter(|&&n| n != 4).enumerate() {
            if kind == 3 && sheet.last.row >= usize::from(self.headers) {
                sheet.set_style(
                    Selection { anchor: Cell { row: usize::from(self.headers), col }, cursor: Cell { row: sheet.last.row, col } },
                    Style { number: "yyyy-mm-dd".into(), ..Default::default() },
                )?;
            }
        }
        Ok(sheet)
    }
}
