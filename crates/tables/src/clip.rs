//! Plain text and HTML travel with the native range. The native copy
//! contains only selected cells, including their formats and validations.

use std::{fmt::Write as _, sync::Arc};

use olo_kit::ClipboardItem;
use serde::{Deserialize, Serialize};

use crate::{
    data,
    formula::Results,
    sheet::{COLS, Cell, MAX_BYTES, MAX_CELLS, ROWS, Selection, Sheet},
    workbook::{MAX_BOOK, Rule, Workbook},
};

pub const MIME: &str = "application/x-olo-tables-range+json";
pub const PLAIN: &str = "text/plain;charset=utf-8";
pub const ORDER: [&str; 6] = [MIME, "text/tab-separated-values", PLAIN, "text/plain", "UTF8_STRING", "text/csv"];

#[derive(Serialize, Deserialize)]
struct Payload {
    origin: Option<Cell>,
    workbook: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<Projection>,
}

// Sheet coordinates for each row and column in a packed clipboard table.
// They keep relative references correct when a filter removes a middle row.
#[derive(Serialize, Deserialize)]
struct Projection {
    rows: Vec<usize>,
    cols: Vec<usize>,
}

impl Projection {
    fn new(sheet: &Sheet, results: &Results, area: Selection, target: Option<Cell>, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<Self, String> {
        let (lo, hi) = area.corners();
        let mut rows = Vec::new();
        let mut cols = Vec::new();
        let layout = &sheet.layout;
        for row in lo.row..=hi.row {
            if row % 256 == 0 {
                tick(row - lo.row)?;
            }
            if layout.height(row) == 0 || layout.filter.as_ref().is_some_and(|f| data::filtered(sheet, results, f, row)) {
                continue;
            }
            rows.push(row);
            if target.is_some_and(|end| rows.len() > end.row) {
                break;
            }
        }
        for col in lo.col..=hi.col {
            if layout.width(col) > 0 {
                cols.push(col);
            }
            if target.is_some_and(|end| cols.len() > end.col) {
                break;
            }
        }
        if target.is_some_and(|end| rows.len() <= end.row || cols.len() <= end.col) {
            return Err("The pasted range would extend past the sheet.".into());
        }
        if rows.is_empty() || cols.is_empty() {
            return Err("Select at least one visible cell.".into());
        }
        Ok(Self { rows, cols })
    }

    fn valid(&self, last: Cell) -> bool {
        let valid_axis = |values: &[usize], count, limit| values.len() == count && values.last().is_some_and(|&end| end < limit) && values.windows(2).all(|w| w[0] < w[1]);
        valid_axis(&self.rows, last.row + 1, ROWS) && valid_axis(&self.cols, last.col + 1, COLS)
    }

    fn area(&self) -> Selection {
        Selection { anchor: Cell { row: self.rows[0], col: self.cols[0] }, cursor: Cell { row: *self.rows.last().unwrap(), col: *self.cols.last().unwrap() } }
    }

    fn packed(&self) -> bool {
        self.area().count() == self.rows.len() * self.cols.len()
    }

    fn at(&self, local: Cell) -> Cell {
        Cell { row: self.rows[local.row], col: self.cols[local.col] }
    }

    fn local(&self, source: Selection) -> Option<Selection> {
        let (a, b) = source.corners();
        let y = self.rows.partition_point(|&r| r < a.row);
        let x = self.cols.partition_point(|&c| c < a.col);
        let end_y = self.rows.partition_point(|&r| r <= b.row);
        let end_x = self.cols.partition_point(|&c| c <= b.col);
        if end_y <= y || end_x <= x {
            return None;
        }
        Some(Selection { anchor: Cell { row: y, col: x }, cursor: Cell { row: end_y - 1, col: end_x - 1 } })
    }

    fn regions(&self, local: Selection) -> impl Iterator<Item = Selection> + '_ {
        let (a, b) = local.corners();
        let rows = &self.rows[a.row..=b.row];
        let cols = &self.cols[a.col..=b.col];
        let adjacent = |x: &usize, y: &usize| *x + 1 == *y;
        rows.chunk_by(adjacent)
            .flat_map(move |r| cols.chunk_by(adjacent).map(move |c| Selection { anchor: Cell { row: r[0], col: c[0] }, cursor: Cell { row: *r.last().unwrap(), col: *c.last().unwrap() } }))
    }

    fn clear(&self, sheet: &mut Sheet, formats: bool, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<(), String> {
        for (index, &row) in self.rows.iter().enumerate() {
            tick(index)?;
            let mut fields = sheet.row(row).to_vec();
            for &col in &self.cols {
                if !formats && col >= fields.len() {
                    break;
                }
                if let Some(field) = fields.get_mut(col) {
                    *field = "".into();
                }
                if formats {
                    sheet.styles.remove_mut(&Cell { row, col });
                }
            }
            if !fields.is_empty() {
                sheet.set_row(row, fields)?;
            }
        }
        if formats && !sheet.rules.is_empty() {
            let local = Selection { anchor: Cell::default(), cursor: Cell { row: self.rows.len() - 1, col: self.cols.len() - 1 } };
            for (index, range) in self.regions(local).enumerate() {
                tick(index)?;
                sheet.remove_rules(range);
                if sheet.rules.len() > 1024 {
                    return Err("Select fewer cells to copy.".into());
                }
                if sheet.rules.is_empty() {
                    break;
                }
            }
        }
        Ok(())
    }
}

pub fn copy(sheet: &mut Sheet, results: &Results, range: Selection, cut: bool, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<ClipboardItem, String> {
    if !range.valid() || range.count() > MAX_CELLS {
        return Err("Select fewer cells to copy.".into());
    }
    // Other tables and databases can use the displayed values without
    // interpreting formulas. Quote embedded tabs, line breaks and quotes.
    let mut tsv = csv::WriterBuilder::new().delimiter(b'\t').from_writer(Vec::new());
    let projection = Projection::new(sheet, results, range, None, tick)?;
    let start = projection.area().anchor;
    let mut selected = Sheet::default();
    let mut html = String::from("<table>");
    let mut display = String::new();
    for (dy, &row) in projection.rows.iter().enumerate() {
        tick(dy)?;
        let mut cells = Vec::new();
        html.push_str("<tr>");
        if row > start.row {
            display.push('\n');
        }
        for (dx, &col) in projection.cols.iter().enumerate() {
            let at = Cell { row, col };
            let local = Cell { row: dy, col: dx };
            let s = sheet.text(at);
            cells.push(Arc::from(s));
            if let Some(style) = sheet.styles.get(&at) {
                selected.styles.insert_mut(local, style.clone());
            }
            let value = data::value(sheet, results, at);
            let style = data::visible_style(sheet, at, &value);
            if style != Default::default() {
                html.push_str("<td style=\"");
                if style.bold {
                    html.push_str("font-weight:bold;");
                }
                if style.italic {
                    html.push_str("font-style:italic;");
                }
                if style.underline {
                    html.push_str("text-decoration:underline;");
                }
                if style.border {
                    html.push_str("border:1px solid;");
                }
                if style.size != 12 {
                    let _ = write!(html, "font-size:{}pt;", style.size);
                }
                let align = match style.align {
                    crate::format::Align::Center => "center",
                    crate::format::Align::Left => "left",
                    crate::format::Align::Right => "right",
                    crate::format::Align::Auto => "",
                };
                if !align.is_empty() {
                    let _ = write!(html, "text-align:{align};");
                }
                for (key, color) in [("color", style.ink), ("background-color", style.fill)] {
                    if let Some([r, g, b]) = color {
                        let _ = write!(html, "{key}:#{r:02x}{g:02x}{b:02x};");
                    }
                }
                html.push_str("\">");
            } else {
                html.push_str("<td>");
            }
            let label = style.display(&value);
            if col > start.col {
                display.push('\t');
            }
            display.push_str(&label);
            tsv.write_field(label.as_bytes()).map_err(|e| e.to_string())?;
            html.push_str(&label.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('\n', "<br>"));
            html.push_str("</td>");
            if html.len() > MAX_BOOK {
                return Err("Select fewer cells to copy.".into());
            }
        }
        tsv.write_record(std::iter::empty::<&[u8]>()).map_err(|e| e.to_string())?;
        html.push_str("</tr>");
        selected.set_row(dy, cells)?;
    }
    html.push_str("</table>");
    for rule in &sheet.rules {
        if let Some(range) = projection.local(rule.range) {
            selected.rules.push(Rule { range, kind: rule.kind.clone() });
        }
    }
    let mut tsv = tsv.into_inner().map_err(|e| e.to_string())?;
    tsv.pop();
    if tsv.len() > MAX_BYTES {
        return Err("Select fewer cells to copy.".into());
    }
    let csv = selected.csv();
    let workbook = Workbook::single(selected).encode()?;
    if cut {
        projection.clear(sheet, true, tick)?;
    }
    let source = (!cut && !projection.packed()).then_some(projection);
    let payload = Payload { origin: (!cut).then_some(start), workbook, source };
    let bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_BOOK {
        return Err("Select fewer cells to copy.".into());
    }
    Ok(ClipboardItem::new_string(display).and_data(MIME, bytes).and_data("text/tab-separated-values", tsv).and_data("text/csv", csv.into_bytes()).and_data("text/html", html.into_bytes()))
}

/// A plain paste imports literals. A native paste also moves references,
/// validation rules and styles between the visible source and target cells.
pub fn paste(sheet: &mut Sheet, results: &Results, start: Cell, mime: &str, bytes: &[u8], tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<Selection, String> {
    let invalid = "The clipboard doesn’t contain a valid range.";
    let rich = mime == MIME;
    let (src, origin, source) = if rich {
        if bytes.len() > MAX_BOOK {
            return Err(invalid.into());
        }
        let payload: Payload = serde_json::from_slice(bytes).map_err(|_| invalid)?;
        let mut book = Workbook::decode(payload.workbook.as_bytes(), tick)?;
        if book.sheets.len() != 1 {
            return Err(invalid.into());
        }
        let src = book.sheets.pop().unwrap();
        if payload.origin.is_some_and(|origin| !origin.valid()) || payload.source.as_ref().is_some_and(|map| !map.valid(src.last) || Some(map.area().anchor) != payload.origin) {
            return Err(invalid.into());
        }
        (src, payload.origin, payload.source)
    } else {
        let text = std::str::from_utf8(bytes).map_err(|_| invalid)?;
        let no_gaps = sheet.layout.filter.is_none() && sheet.layout.hidden_rows.is_empty() && sheet.layout.hidden_cols.is_empty();
        if mime != "text/csv" && no_gaps {
            return sheet.paste(start, text, None, tick);
        }
        let source = if mime == "text/csv" {
            Sheet::from_csv(text, tick)?
        } else {
            let mut plain = Sheet::default();
            plain.paste(Cell::default(), text, None, tick)?;
            plain
        };
        (source, None, None)
    };
    let range = Selection { anchor: Cell::default(), cursor: src.last };
    if rich && range.count() > MAX_CELLS {
        return Err(invalid.into());
    }
    let room = Selection { anchor: start, cursor: Cell { row: ROWS - 1, col: COLS - 1 } };
    let target = Projection::new(sheet, results, room, Some(src.last), tick)?;
    let out = target.area();
    if target.packed() && source.is_none() && range.count() <= MAX_CELLS {
        sheet.paste(out.anchor, &src.copy(range, tick)?, origin, tick)?;
    } else {
        for (dy, &row) in target.rows.iter().enumerate() {
            tick(dy)?;
            let mut fields = sheet.row(row).to_vec();
            let source_row = src.row(dy);
            for (dx, &col) in target.cols.iter().take(source_row.len()).enumerate() {
                let input = &source_row[dx];
                let value = if let Some(first) = origin {
                    let from = source.as_ref().map_or(Cell { row: first.row + dy, col: first.col + dx }, |coords| coords.at(Cell { row: dy, col: dx }));
                    if !from.valid() {
                        return Err(invalid.into());
                    }
                    crate::formula::copied(input, from, Cell { row, col })
                } else {
                    input.clone()
                };
                if fields.len() <= col {
                    fields.resize(col + 1, Arc::from(""));
                }
                fields[col] = value;
            }
            if !fields.is_empty() {
                sheet.set_row(row, fields)?;
            }
        }
    }
    if !rich {
        return Ok(out);
    }
    for (i, at) in range.cells().enumerate() {
        if i % 256 == 0 {
            tick(i)?;
        }
        let dest = target.at(at);
        if let Some(s) = src.styles.get(&at) {
            sheet.styles.insert_mut(dest, s.clone());
        } else {
            sheet.styles.remove_mut(&dest);
        }
    }
    for rule in &src.rules {
        if !range.contains(rule.range.anchor) || !range.contains(rule.range.cursor) {
            return Err(invalid.into());
        }
        for range in target.regions(rule.range) {
            // An identical second paste should not add another validation
            // or change the priority of the range's other conditions.
            sheet.rules.retain(|r| r.range.corners() != range.corners() || !(r.kind == rule.kind || r.kind.validates() && rule.kind.validates()));
            if sheet.rules.len() >= 1024 {
                return Err("Select fewer cells to copy.".into());
            }
            sheet.rules.push(Rule { range, kind: rule.kind.clone() });
        }
    }
    Ok(out)
}

pub fn clear(sheet: &mut Sheet, results: &Results, selection: Selection, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<(), String> {
    if sheet.layout.filter.is_none() && sheet.layout.hidden_rows.is_empty() && sheet.layout.hidden_cols.is_empty() {
        return sheet.clear(selection, tick);
    }
    Projection::new(sheet, results, selection, None, tick)?.clear(sheet, false, tick)
}
