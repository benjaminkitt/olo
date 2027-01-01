//! Cell formats are independent of the entered value. Calculations always
//! consume a number or a string, never the presentation used by the grid.

use chrono::{Datelike, Days, NaiveDate};
use serde::{Deserialize, Serialize};

use crate::formula::Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Align {
    #[default]
    Auto,
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct Style {
    pub family: String,
    pub size: u16,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub border: bool,
    pub ink: Option<[u8; 3]>,
    pub fill: Option<[u8; 3]>,
    pub number: String,
    pub align: Align,
}

impl Default for Style {
    fn default() -> Self {
        Self { family: String::new(), size: 12, bold: false, italic: false, underline: false, border: false, ink: None, fill: None, number: String::new(), align: Align::Auto }
    }
}

impl Style {
    pub fn valid(&self) -> bool {
        (5..=96).contains(&self.size) && self.family.len() <= 256 && self.number.len() <= 128 && !self.family.chars().chain(self.number.chars()).any(char::is_control)
    }

    pub fn font(&self) -> olo_kit::Font {
        use olo_kit::{FontStyle, FontWeight, style};
        let weight = if self.bold { FontWeight::BOLD } else { FontWeight::NORMAL };
        let mut f = if self.family.is_empty() { style::ui_font(weight) } else { olo_kit::font(self.family.clone()) };
        f.weight = weight;
        if self.italic {
            f.style = FontStyle::Italic;
        }
        f
    }

    pub fn display(&self, value: &Value) -> String {
        if self.number.is_empty() || self.number.eq_ignore_ascii_case("general") {
            return value.display();
        }
        let Value::Number(n) = value else { return value.display() };
        let sections = self.number.split(';').collect::<Vec<_>>();
        let section = match *n {
            n if n < 0. && sections.len() > 1 => sections[1],
            0. if sections.len() > 2 => sections[2],
            _ => sections[0],
        };
        let lower = section.to_ascii_lowercase();
        if lower.contains("yy") || lower.contains("dd") || lower.contains("mm/") {
            if let Some(date) = date(*n) {
                return date_pattern(date, &lower);
            }
            return "#NUM!".into();
        }
        number(*n, section, sections.len() == 1)
    }
}

/// Convert a real calendar date to the serial day used in workbook formulas.
/// The first two months of 1900 precede Excel's fictitious leap day.
pub fn serial(date: NaiveDate) -> f64 {
    let epoch = NaiveDate::from_ymd_opt(1899, 12, 30).unwrap();
    let days = (date - epoch).num_days();
    if days <= 60 { (days - 1) as f64 } else { days as f64 }
}

pub fn date(n: f64) -> Option<NaiveDate> {
    if !n.is_finite() || !(0.0..=2_958_465.99999).contains(&n) {
        return None;
    }
    let days = n.floor() as u64;
    if days == 60 {
        return None;
    }
    NaiveDate::from_ymd_opt(1899, 12, 30)?.checked_add_days(Days::new(days + u64::from(days < 60)))
}

pub fn parse_date(text: &str) -> Option<f64> {
    ["%Y-%m-%d", "%Y/%m/%d", "%m/%d/%Y", "%d.%m.%Y"].iter().find_map(|format| NaiveDate::parse_from_str(text.trim(), format).ok().map(serial))
}

fn date_pattern(date: NaiveDate, mut pattern: &str) -> String {
    let mut out = String::new();
    while let Some(first) = pattern.chars().next() {
        let (part, len) = if pattern.starts_with("yyyy") {
            (format!("{:04}", date.year()), 4)
        } else if pattern.starts_with("yy") {
            (format!("{:02}", date.year().rem_euclid(100)), 2)
        } else if pattern.starts_with("mmmm") {
            (date.format("%B").to_string(), 4)
        } else if pattern.starts_with("mmm") {
            (date.format("%b").to_string(), 3)
        } else if pattern.starts_with("mm") {
            (format!("{:02}", date.month()), 2)
        } else if pattern.starts_with("dd") {
            (format!("{:02}", date.day()), 2)
        } else if first == 'm' {
            (date.month().to_string(), 1)
        } else if first == 'd' {
            (date.day().to_string(), 1)
        } else {
            (first.to_string(), first.len_utf8())
        };
        out.push_str(&part);
        pattern = &pattern[len..];
    }
    out
}

fn literal(s: &str) -> String {
    let mut out = String::new();
    let mut bracket = false;
    for c in s.chars() {
        match c {
            '[' => bracket = true,
            ']' => bracket = false,
            '"' | '\\' => {}
            _ if !bracket => out.push(c),
            _ => {}
        }
    }
    out
}

fn number(n: f64, pattern: &str, negative_sign: bool) -> String {
    let Some(first) = pattern.find(['#', '0']) else {
        return if pattern == "@" { Value::Number(n).display() } else { literal(pattern) };
    };
    let last = pattern.rfind(['#', '0']).unwrap_or(first);
    let parts = &pattern[first..=last];
    let (whole, decimals) = parts.split_once('.').unwrap_or((parts, ""));
    let digits = decimals.chars().filter(|c| matches!(c, '#' | '0')).count().min(12);
    let required = decimals.matches('0').count().min(digits);
    let scaled = n.abs() * if pattern.contains('%') { 100. } else { 1. };
    if !scaled.is_finite() {
        return "#NUM!".into();
    }
    let shown = format!("{scaled:.digits$}");
    let (integer, mut tail) = shown.split_once('.').unwrap_or((&shown, ""));
    while tail.len() > required && tail.ends_with('0') {
        tail = &tail[..tail.len() - 1];
    }
    let mut out = String::new();
    if negative_sign && n < 0. {
        out.push('-');
    }
    out.push_str(&literal(&pattern[..first]));
    let min = whole.matches('0').count();
    let integer = format!("{integer:0>min$}");
    for (i, c) in integer.chars().enumerate() {
        if whole.contains(',') && i != 0 && (integer.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if !tail.is_empty() {
        out.push('.');
        out.push_str(tail);
    }
    out.push_str(&literal(&pattern[last + 1..]));
    out
}

pub fn color(text: &str) -> Result<Option<[u8; 3]>, String> {
    let text = text.trim().trim_start_matches('#');
    if text.is_empty() {
        return Ok(None);
    }
    if text.len() == 6
        && let Ok(n) = u32::from_str_radix(text, 16)
    {
        return Ok(Some([(n >> 16) as u8, (n >> 8) as u8, n as u8]));
    }
    Err("Enter a six-digit hexadecimal color, such as #486481.".into())
}
