//! Workbook files own the sheets, cell formats and print settings. A CSV
//! record stays readable without the application or any filesystem metadata.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::{
    format::Style,
    formula,
    sheet::{COLS, Cell, MAX_CELLS, ROWS, Selection, Sheet},
};

pub const MAX_BOOK: usize = 24 * 1024 * 1024;
pub const MAX_SHEETS: usize = 128;
const PLAIN_HEADER: usize = 1024;
const INVALID: &str = "This workbook has an invalid sheet, format or range.";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Layout {
    pub widths: BTreeMap<usize, u16>,
    pub heights: BTreeMap<usize, u16>,
    pub hidden_rows: BTreeSet<usize>,
    pub hidden_cols: BTreeSet<usize>,
    pub freeze: Cell,
    pub filter: Option<Filter>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filter {
    pub range: Selection,
    pub col: usize,
    pub expression: String,
}

impl Layout {
    pub fn width(&self, col: usize) -> u16 {
        if self.hidden_cols.contains(&col) { 0 } else { self.widths.get(&col).copied().unwrap_or(112) }
    }

    pub fn height(&self, row: usize) -> u16 {
        if self.hidden_rows.contains(&row) { 0 } else { self.heights.get(&row).copied().unwrap_or(24) }
    }

    fn valid(&self) -> bool {
        self.widths.iter().all(|(&n, &w)| n < COLS && (16..=2048).contains(&w))
            && self.heights.iter().all(|(&n, &h)| n < ROWS && (12..=1024).contains(&h))
            && self.hidden_rows.iter().all(|&n| n < ROWS)
            && self.hidden_rows.len() < ROWS
            && self.hidden_cols.iter().all(|&n| n < COLS)
            && self.hidden_cols.len() < COLS
            && self.freeze.valid()
            && self.filter.as_ref().is_none_or(|f| f.col < COLS && f.range.valid() && f.expression.len() <= 1024)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub range: Selection,
    pub kind: RuleKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuleKind {
    Checkbox,
    List(Vec<String>),
    Number { minimum: String, maximum: String },
    Date,
    Condition { expression: String, color: [u8; 3] },
}

impl RuleKind {
    pub fn validates(&self) -> bool {
        !matches!(self, Self::Condition { .. })
    }

    pub fn valid(&self) -> bool {
        match self {
            Self::Checkbox | Self::Date => true,
            Self::List(choices) => (1..=256).contains(&choices.len()) && choices.iter().all(|s| !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(char::is_control)),
            Self::Number { minimum, maximum } => minimum.len() <= 1024 && maximum.len() <= 1024 && limits(minimum, maximum).is_some(),
            Self::Condition { expression, .. } => !expression.is_empty() && expression.len() <= 1024,
        }
    }

    pub fn accepts(&self, text: &str) -> bool {
        if text.is_empty() {
            return true;
        }
        match self {
            Self::Condition { .. } => true,
            Self::List(choices) => choices.iter().any(|s| s == text),
            Self::Checkbox => ["1", "0", "TRUE", "FALSE"].iter().any(|s| text.eq_ignore_ascii_case(s)),
            Self::Date => crate::format::parse_date(text).or_else(|| text.parse().ok()).and_then(crate::format::date).is_some(),
            Self::Number { minimum, maximum } => limits(minimum, maximum).is_some_and(|(a, b)| text.trim().parse::<f64>().is_ok_and(|n| n.is_finite() && (a..=b).contains(&n))),
        }
    }
}

fn limits(min: &str, max: &str) -> Option<(f64, f64)> {
    let a = if min.is_empty() { f64::MIN } else { min.parse().ok()? };
    let b = if max.is_empty() { f64::MAX } else { max.parse().ok()? };
    (a.is_finite() && b.is_finite() && a <= b).then_some((a, b))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChartKind {
    Line,
    Bar,
    Pie,
    Scatter,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chart {
    pub title: String,
    pub kind: ChartKind,
    pub range: Selection,
    pub headers: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Aggregate {
    Sum,
    Count,
    Average,
    Min,
    Max,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pivot {
    pub source: String,
    pub range: Selection,
    pub group: usize,
    pub across: Option<usize>,
    pub measure: usize,
    pub aggregate: Aggregate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Selection>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PageSetup {
    pub paper: String,
    pub landscape: bool,
    pub margin: u16,
    pub repeat_rows: usize,
    pub repeat_cols: usize,
    pub fit_width: bool,
    pub grid_lines: bool,
    pub area: Option<Selection>,
}

impl Default for PageSetup {
    fn default() -> Self {
        Self { paper: String::new(), landscape: false, margin: 36, repeat_rows: 0, repeat_cols: 0, fit_width: true, grid_lines: true, area: None }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedRange {
    pub sheet: usize,
    pub range: Selection,
}

#[derive(Clone)]
pub struct Workbook {
    pub sheets: Vec<Sheet>,
    pub active: usize,
    pub names: BTreeMap<String, NamedRange>,
    metadata_bytes: usize,
}

impl Default for Workbook {
    fn default() -> Self {
        Self::single(Sheet::default())
    }
}

impl Workbook {
    pub fn single(mut sheet: Sheet) -> Self {
        if sheet.name.is_empty() {
            sheet.name = "Sheet1".into();
        }
        Self { sheets: vec![sheet], active: 0, names: BTreeMap::new(), metadata_bytes: PLAIN_HEADER }
    }

    pub fn sheet(&self) -> &Sheet {
        &self.sheets[self.active]
    }
    pub fn sheet_mut(&mut self) -> &mut Sheet {
        &mut self.sheets[self.active]
    }

    pub fn simple_csv(&self) -> bool {
        self.active == 0
            && self.sheets.len() == 1
            && self.names.is_empty()
            && !self.sheet().has_extras()
            && !self.sheet().has_formats()
            && self.sheet().layout == Layout::default()
            && self.sheet().name == "Sheet1"
    }

    /// A plain sheet already has a lossless private representation. Keep
    /// it as CSV so JSON escaping cannot push a valid 8 MiB sheet beyond
    /// the workbook limit during a reload or an automatic draft save.
    pub fn snapshot_into(&self, state: &mut serde_json::Value) {
        if self.simple_csv() {
            state["csv"] = serde_json::Value::String(self.sheet().csv());
        } else {
            state["workbook"] = serde_json::Value::String(self.archive());
        }
    }

    pub fn index(&self, name: &str) -> Option<usize> {
        self.sheets.iter().position(|s| s.name.eq_ignore_ascii_case(name))
    }

    pub fn name_range(&mut self, name: &str, range: Selection) -> Result<(), String> {
        let name = name.trim().to_ascii_uppercase();
        if !valid_name(&name) || !range.valid() {
            return Err("Start the name with a letter or underscore. A name can’t be a cell address.".into());
        }
        if !self.names.contains_key(&name) && self.names.len() >= 2048 {
            return Err("This workbook has too many names.".into());
        }
        self.names.insert(name, NamedRange { sheet: self.active, range });
        Ok(())
    }

    pub fn next_name(&self, prefix: &str) -> String {
        let mut n = 1;
        while self.index(&format!("{prefix}{n}")).is_some() {
            n += 1;
        }
        format!("{prefix}{n}")
    }

    pub fn add(&mut self, mut sheet: Sheet, name: &str) -> Result<(), String> {
        if self.sheets.len() >= MAX_SHEETS {
            return Err("A workbook can contain up to 128 sheets.".into());
        }
        let name = name.trim();
        if !valid_title(name) || self.index(name).is_some() {
            return Err("Choose a unique sheet name of up to 63 characters.".into());
        }
        sheet.name = name.to_owned();
        self.sheets.push(sheet);
        self.active = self.sheets.len() - 1;
        Ok(())
    }

    pub fn valid(&self) -> bool {
        if self.sheets.is_empty() || self.sheets.len() > MAX_SHEETS || self.active >= self.sheets.len() || self.names.len() > 2048 {
            return false;
        }
        if self.sheets.iter().map(|s| s.stored_fields() + s.styles.size()).sum::<usize>() > 2_097_152 {
            return false;
        }
        let mut seen = BTreeSet::new();
        self.sheets.iter().all(|s| {
            valid_title(&s.name)
                && s.styles.size() <= MAX_CELLS
                && seen.insert(s.name.to_ascii_lowercase())
                && s.layout.valid()
                && s.rules.len() <= 1024
                && s.rules.iter().all(|r| r.range.valid() && r.kind.valid())
                && s.charts.len() <= 128
                && s.charts.iter().all(|c| c.range.valid() && c.title.len() <= 256 && !c.title.chars().any(char::is_control))
                && s.page.paper.len() <= 256
                && s.page.margin <= 144
                && s.page.repeat_rows <= 128
                && s.page.repeat_cols <= 32
                && s.page.area.is_none_or(Selection::valid)
                && s.pivot.as_ref().is_none_or(|p| {
                    p.source.len() <= 252 && p.range.valid() && p.measure < COLS && p.group < COLS && p.across.is_none_or(|n| n < COLS) && p.output.is_none_or(|r| r.valid() && r.count() <= MAX_CELLS)
                })
        }) && self.names.iter().all(|(name, r)| valid_name(name) && r.sheet < self.sheets.len() && r.range.valid())
    }

    // Workers measure the archive exactly after a structural change.
    // Ordinary keystrokes need only the cached row sizes and sheet counts.
    pub fn measure(&mut self) -> Result<(), String> {
        if self.simple_csv() {
            self.metadata_bytes = PLAIN_HEADER;
            return Ok(());
        }
        let bytes = self.encode()?.len();
        let data = self.sheets.iter().map(Sheet::data_bytes).sum::<usize>();
        self.metadata_bytes = bytes.saturating_sub(data) + 2;
        Ok(())
    }

    pub fn fits(&self, current: &Sheet) -> Result<(), String> {
        let mut fields = 0;
        let mut bytes = self.metadata_bytes;
        for (i, sheet) in self.sheets.iter().enumerate() {
            let s = if i == self.active { current } else { sheet };
            fields += s.stored_fields() + s.styles.size();
            bytes += s.data_bytes();
        }
        if bytes > MAX_BOOK && !self.simple_csv() {
            return Err("The workbook exceeds 24 MiB.".into());
        }
        if fields > 2_097_152 {
            return Err("This workbook contains too many cells.".into());
        }
        Ok(())
    }

    pub fn estimated_bytes(&self) -> usize {
        self.metadata_bytes + self.sheets.iter().map(Sheet::data_bytes).sum::<usize>()
    }

    pub fn reserve_metadata(&mut self, extra: usize) -> Result<(), String> {
        self.metadata_bytes += extra;
        self.fits(self.sheet())
    }

    pub fn encode(&self) -> Result<String, String> {
        if !self.valid() {
            return Err(INVALID.into());
        }
        let result = self.archive();
        if result.len() > MAX_BOOK {
            return Err("The workbook exceeds 24 MiB.".into());
        }
        Ok(result)
    }

    pub fn archive(&self) -> String {
        let mut file = File { format: 1, active: self.active, names: self.names.clone(), sheets: Vec::new() };
        for sheet in &self.sheets {
            let mut ids: HashMap<&Style, usize> = HashMap::new();
            let mut palette = Vec::new();
            let mut styles = Vec::new();
            for (&cell, style) in sheet.styles.iter() {
                let index = *ids.entry(style.as_ref()).or_insert_with(|| {
                    palette.push(style.as_ref().clone());
                    palette.len() - 1
                });
                styles.push((cell.row, cell.col, index));
            }
            let csv = sheet.csv();
            file.sheets.push(StoredSheet {
                name: sheet.name.clone(),
                csv,
                palette,
                styles,
                layout: sheet.layout.clone(),
                page: sheet.page.clone(),
                rules: sheet.rules.clone(),
                charts: sheet.charts.clone(),
                pivot: sheet.pivot.clone(),
            });
        }
        serde_json::to_string(&file).expect("a workbook contains only serializable fields")
    }

    pub fn decode(bytes: &[u8], tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<Self, String> {
        if bytes.len() > MAX_BOOK {
            return Err("The workbook exceeds 24 MiB.".into());
        }
        let file: File = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        if file.format != 1 {
            return Err("This version of Tables can’t read that workbook format.".into());
        }
        if file.sheets.is_empty() || file.sheets.len() > MAX_SHEETS {
            return Err(INVALID.into());
        }
        let mut book = Self { active: file.active, names: file.names, sheets: Vec::with_capacity(file.sheets.len()), metadata_bytes: 0 };
        let mut total = 0usize;
        for item in file.sheets {
            if item.styles.len() > MAX_CELLS || item.palette.iter().any(|s| !s.valid()) {
                return Err(INVALID.into());
            }
            let mut sheet = Sheet::from_csv(&item.csv, tick)?;
            total += sheet.fields + item.styles.len();
            if total > 2_097_152 {
                return Err("This workbook contains too many cells.".into());
            }
            sheet.name = item.name;
            sheet.layout = item.layout;
            sheet.page = item.page;
            sheet.charts = item.charts;
            sheet.rules = item.rules;
            sheet.pivot = item.pivot;
            let styles: Vec<_> = item.palette.into_iter().map(std::sync::Arc::new).collect();
            for (i, (row, col, index)) in item.styles.into_iter().enumerate() {
                let cell = Cell { row, col };
                if !cell.valid() {
                    return Err(INVALID.into());
                }
                if i % 1024 == 0 {
                    tick(i)?;
                }
                sheet.styles.insert_mut(cell, styles.get(index).ok_or(INVALID)?.clone());
            }
            book.sheets.push(sheet);
        }
        book.measure()?;
        Ok(book)
    }
}

pub fn valid_title(name: &str) -> bool {
    !name.trim().is_empty() && name.chars().count() <= 63 && !name.chars().any(|c| c.is_control() || "[]:*?/\\".contains(c))
}

pub fn valid_name(name: &str) -> bool {
    name.len() <= 128
        && name.starts_with(|c: char| c.is_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_alphanumeric() || c == '_')
        && !["TRUE", "FALSE"].contains(&name.to_ascii_uppercase().as_str())
        && formula::address(name).is_err()
}

#[derive(Serialize, Deserialize)]
struct File {
    format: u8,
    active: usize,
    names: BTreeMap<String, NamedRange>,
    sheets: Vec<StoredSheet>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct StoredSheet {
    name: String,
    csv: String,
    palette: Vec<Style>,
    styles: Vec<(usize, usize, usize)>,
    layout: Layout,
    page: PageSetup,
    charts: Vec<Chart>,
    rules: Vec<Rule>,
    pivot: Option<Pivot>,
}
