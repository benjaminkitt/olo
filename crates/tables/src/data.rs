//! Range operations run against an immutable source revision. A row or
//! formula moved earlier in a fill or sort cannot become a later input.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use regex::{NoExpand, RegexBuilder};
use serde::{Deserialize, Serialize};

use crate::{
    format::{Align, Style},
    formula::{self, Results, Value},
    sheet::{COLS, Cell, MAX_CELLS, MAX_FIELD, ROWS, Selection, Sheet},
    workbook::{Aggregate, Filter, Pivot, RuleKind},
};

pub fn value(sheet: &Sheet, results: &Results, at: Cell) -> Value {
    match results.get(&at) {
        Some(Ok(v)) => v.clone(),
        Some(Err(e)) => Value::Text((*e).into()),
        None => Value::plain(sheet.text(at)),
    }
}

pub fn visible_style(sheet: &Sheet, at: Cell, value: &Value) -> Style {
    let mut format = sheet.style(at);
    for rule in &sheet.rules {
        if let RuleKind::Condition { expression, color } = &rule.kind
            && rule.range.contains(at)
            && formula::matches(value, expression, true)
        {
            format.fill = Some(*color);
        }
    }
    format
}

pub fn filtered(sheet: &Sheet, results: &Results, filter: &Filter, row: usize) -> bool {
    let (a, b) = filter.range.corners();
    (a.row..=b.row).contains(&row) && !formula::matches(&value(sheet, results, Cell { row, col: filter.col }), &filter.expression, true)
}

pub fn filtered_rows(sheet: &Sheet, results: &Results, filter: &Filter, stop: &std::sync::atomic::AtomicBool) -> BTreeSet<usize> {
    let mut hidden = BTreeSet::new();
    let (a, b) = filter.range.corners();
    for row in a.row..=b.row {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        if filtered(sheet, results, filter, row) {
            hidden.insert(row);
        }
    }
    hidden
}

// Keep the sheet coordinates of the visible rows and columns. Series use
// visible positions for their steps and actual cells for formula references.
#[derive(Serialize, Deserialize)]
pub(super) struct Projection {
    pub(super) rows: Vec<usize>,
    pub(super) cols: Vec<usize>,
}

impl Projection {
    pub(super) fn new(sheet: &Sheet, results: &Results, area: Selection, target: Option<Cell>, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<Self, String> {
        let (lo, hi) = area.corners();
        let mut rows = Vec::new();
        let mut cols = Vec::new();
        let layout = &sheet.layout;
        for row in lo.row..=hi.row {
            if row % 256 == 0 {
                tick(row - lo.row)?;
            }
            if layout.height(row) == 0 || layout.filter.as_ref().is_some_and(|f| filtered(sheet, results, f, row)) {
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

    pub(super) fn at(&self, local: Cell) -> Cell {
        Cell { row: self.rows[local.row], col: self.cols[local.col] }
    }

    pub(super) fn local(&self, source: Selection) -> Option<Selection> {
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
}

pub fn data_range(sheet: &Sheet, selection: Selection) -> Selection {
    if selection.count() == 1 { Selection { anchor: Cell::default(), cursor: sheet.last } } else { selection }
}

pub fn sort(sheet: &mut Sheet, results: &Results, range: Selection, key: usize, reverse: bool, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<(), String> {
    let (a, b) = range.corners();
    if range.count() > MAX_CELLS || !(a.col..=b.col).contains(&key) || a.row >= b.row {
        return Err("Choose at least two rows and a column to sort by.".into());
    }
    // The selected columns form a record, including hidden fields.
    // Keep hidden rows where they are and sort into the visible slots.
    let rows = Projection::new(sheet, results, range, None, tick)?.rows;
    let mut order = Vec::with_capacity(rows.len());
    for (i, &row) in rows.iter().enumerate() {
        tick(i)?;
        let key = match value(sheet, results, Cell { row, col: key }) {
            Value::Text(s) => Value::Text(s.to_lowercase().into()),
            other => other,
        };
        order.push((row, key));
    }
    order.sort_by(|(_, x), (_, y)| {
        let cmp = match (x, y) {
            (Value::Empty, Value::Empty) => Ordering::Equal,
            (Value::Empty, _) => return Ordering::Greater,
            (_, Value::Empty) => return Ordering::Less,
            (Value::Number(a), Value::Number(b)) => a.total_cmp(b),
            (Value::Number(_), _) => Ordering::Less,
            (_, Value::Number(_)) => Ordering::Greater,
            (Value::Text(a), Value::Text(b)) => a.cmp(b),
        };
        if reverse { cmp.reverse() } else { cmp }
    });
    // Refresh replaces every cell in the generated rectangle. Check the
    // entire permutation before moving a note into it or a result out of it.
    let output = pivot_output(sheet);
    if let Some(output) = output {
        let (first, last) = output.corners();
        let generated = first.row..=last.row;
        if a.col <= last.col && first.col <= b.col && rows.iter().zip(&order).any(|(to, (from, _))| generated.contains(to) != generated.contains(from)) {
            return Err("Sort the pivot table and the rows around it separately.".into());
        }
    }
    let before = sheet.clone();
    for (i, (row, (old, _))) in rows.into_iter().zip(order).enumerate() {
        tick(i)?;
        if row == old {
            continue;
        }
        let mut dest = before.row(row).to_vec();
        dest.resize(dest.len().max(b.col + 1), Arc::from(""));
        for (col, text) in dest.iter_mut().enumerate().take(b.col + 1).skip(a.col) {
            let src = Cell { row: old, col };
            let to = Cell { row, col };
            *text = formula::copied(before.text(src), src, to);
            sheet.set_style(Selection::single(to), before.style(src))?;
        }
        sheet.set_row(row, dest)?;
    }
    // On older sheets the total row identifies the output. A sort inside
    // the pivot table can move that row, so retain the original extent.
    if let Some(pivot) = &mut sheet.pivot {
        pivot.output = output;
    }
    Ok(())
}

pub fn find(sheet: &Sheet, after: Cell, query: &str, backward: bool, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<Cell, String> {
    if query.is_empty() {
        return Err("Enter text to find.".into());
    }
    let needle = query.to_lowercase();
    let (mut fallback, mut next) = (None, None);
    for (row, fields) in sheet.populated() {
        tick(row)?;
        for (col, field) in fields.iter().enumerate() {
            if !field.to_lowercase().contains(&needle) {
                continue;
            }
            let at = Cell { row, col };
            if !backward && at > after {
                return Ok(at);
            }
            if backward && at < after {
                next = Some(at);
            }
            if fallback.is_none() || backward {
                fallback = Some(at);
            }
        }
    }
    next.or(fallback).ok_or_else(|| "No matching cells.".to_owned())
}

pub fn replace(sheet: &mut Sheet, query: &str, replacement: &str, only: Option<Cell>, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<Cell, String> {
    if query.is_empty() {
        return Err("Enter text to find.".into());
    }
    let re = RegexBuilder::new(&regex::escape(query)).case_insensitive(true).build().map_err(|e| e.to_string())?;
    let before = sheet.clone();
    let mut first = None;
    for (row, fields) in before.populated() {
        tick(row)?;
        if only.is_some_and(|at| row != at.row) {
            continue;
        }
        let mut edits = None;
        for (col, field) in fields.iter().enumerate() {
            let at = Cell { row, col };
            if only.is_some_and(|cell| cell != at) || !re.is_match(field) {
                continue;
            }
            if replacement.len().saturating_mul(re.find_iter(field).count()) > MAX_FIELD {
                return Err("The replacement would make a cell too long.".into());
            }
            let updated = re.replace_all(field, NoExpand(replacement));
            edits.get_or_insert_with(|| fields.to_vec())[col] = Arc::from(updated.as_ref());
            first.get_or_insert(at);
        }
        if let Some(fields) = edits {
            sheet.set_row(row, fields)?;
        }
    }
    first.ok_or_else(|| "No matching cells.".to_owned())
}

pub fn extend(source: Selection, to: Cell) -> (Selection, bool) {
    let (a, b) = source.corners();
    let dx = to.col.abs_diff(to.col.clamp(a.col, b.col));
    let dy = to.row.abs_diff(to.row.clamp(a.row, b.row));
    let down = dy >= dx;
    let (anchor, cursor) =
        if down { (Cell { row: a.row.min(to.row), ..a }, Cell { row: b.row.max(to.row), ..b }) } else { (Cell { col: a.col.min(to.col), ..a }, Cell { col: b.col.max(to.col), ..b }) };
    (Selection { anchor, cursor }, down)
}

#[derive(Clone, Copy)]
pub enum Fill {
    Down,
    Right,
    Series(Cell),
}

pub fn fill(sheet: &mut Sheet, results: &Results, selection: Selection, mode: Fill, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<Selection, String> {
    let (full, down) = match mode {
        Fill::Down => (selection, true),
        Fill::Right => (selection, false),
        Fill::Series(to) => extend(selection, to),
    };
    if full.count() > MAX_CELLS {
        return Err("Select a smaller range to fill.".into());
    }
    let visible = Projection::new(sheet, results, full, None, tick)?;
    let mut source = visible.local(selection).ok_or("Select at least one visible cell.")?;
    match mode {
        Fill::Down => source.cursor.row = source.anchor.row,
        Fill::Right => source.cursor.col = source.anchor.col,
        Fill::Series(_) => {}
    }
    let (a, b) = source.corners();
    let original = sheet.clone();
    let length = if down { b.row - a.row + 1 } else { b.col - a.col + 1 };
    let width = visible.cols.last().unwrap() + 1;
    for (y, &row) in visible.rows.iter().enumerate() {
        tick(y)?;
        if down && (a.row..=b.row).contains(&y) {
            continue;
        }
        let mut dest = original.row(row).to_vec();
        dest.resize(dest.len().max(width), Arc::from(""));
        for (x, &col) in visible.cols.iter().enumerate() {
            if source.contains(Cell { row: y, col: x }) {
                continue;
            }
            let at = Cell { row, col };
            let step = if down { y as isize - a.row as isize } else { x as isize - a.col as isize };
            let seed = |i| if down { visible.at(Cell { row: a.row + i, col: x }) } else { visible.at(Cell { row: y, col: a.col + i }) };
            let from = seed(step.rem_euclid(length as isize) as usize);
            let sequence = if matches!(mode, Fill::Series(_)) {
                let first = seed(0);
                let start = original.text(first).parse::<f64>().ok().filter(|v| v.is_finite());
                let increment = if length > 1 {
                    original.text(seed(1)).parse::<f64>().ok().zip(start).map(|(b, a)| b - a)
                } else if original.style(first).number.to_ascii_lowercase().contains("yy") {
                    Some(1.)
                } else {
                    None
                };
                start.zip(increment)
            } else {
                None
            };
            dest[col] = if let Some((begin, change)) = sequence {
                let number = begin + step as f64 * change;
                if !number.is_finite() {
                    return Err("The series exceeds the numeric range.".into());
                }
                number.to_string().into()
            } else {
                formula::copied(original.text(from), from, at)
            };
            sheet.set_style(Selection::single(at), original.style(from))?;
        }
        sheet.set_row(row, dest)?;
    }
    Ok(full)
}

#[derive(Default)]
struct Bucket {
    sum: f64,
    numbers: usize,
    count: usize,
    min: f64,
    max: f64,
}
impl Bucket {
    fn add(&mut self, v: &Value) {
        if !matches!(v, Value::Empty) {
            self.count += 1;
        }
        if let Value::Number(n) = v {
            if self.numbers == 0 {
                self.min = *n;
                self.max = *n;
            }
            self.min = self.min.min(*n);
            self.max = self.max.max(*n);
            self.numbers += 1;
            self.sum += n;
        }
    }
    fn text(&self, op: Aggregate) -> Arc<str> {
        if op == Aggregate::Count {
            return self.count.to_string().into();
        }
        if self.numbers == 0 {
            return Arc::from("");
        }
        match op {
            Aggregate::Sum => self.sum,
            Aggregate::Average => self.sum / self.numbers as f64,
            Aggregate::Min => self.min,
            Aggregate::Max => self.max,
            Aggregate::Count => unreachable!(),
        }
        .to_string()
        .into()
    }
}

pub fn pivot(sheet: &Sheet, results: &Results, spec: Pivot, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<Sheet, String> {
    let (a, b) = spec.range.corners();
    let in_range = |c: usize| (a.col..=b.col).contains(&c);
    if !in_range(spec.group) || !in_range(spec.measure) || !spec.across.is_none_or(in_range) || a.row >= b.row {
        return Err("Choose a source with a header, data rows and the selected columns.".into());
    }
    let label = |row, col| match value(sheet, results, Cell { row, col }) {
        Value::Empty => String::new(),
        Value::Text(text) => crate::sheet::literal(&text),
        Value::Number(0.) => "0".into(),
        Value::Number(n) => n.to_string(),
    };
    let mut groups: BTreeMap<String, BTreeMap<String, Bucket>> = BTreeMap::new();
    let mut columns = BTreeSet::new();
    let mut totals = BTreeMap::<String, Bucket>::new();
    for row in a.row + 1..=b.row {
        tick(row - a.row)?;
        let group = label(row, spec.group);
        if group.is_empty() {
            continue;
        }
        let across = spec.across.map(|c| label(row, c)).unwrap_or_else(|| label(a.row, spec.measure));
        let measure = value(sheet, results, Cell { row, col: spec.measure });
        columns.insert(across.clone());
        if columns.len() >= COLS || groups.len() + 3 >= ROWS || (groups.len() + 3) * (columns.len() + 1) > MAX_CELLS {
            return Err("Choose fewer groups or column labels for this pivot table.".into());
        }
        groups.entry(group).or_default().entry(across.clone()).or_default().add(&measure);
        totals.entry(across).or_default().add(&measure);
    }
    if groups.is_empty() {
        return Err("The selected group column is empty.".into());
    }
    let mut out = Sheet::default();
    let mut first = vec![Arc::from(label(a.row, spec.group))];
    first.extend(columns.iter().map(|c| Arc::from(c.as_str())));
    out.set_row(0, first)?;
    let total = groups.len() + 1;
    let rows = groups.into_iter().chain(std::iter::once((olo_kit::words::tr("Total").into(), totals)));
    for (i, (group, fields)) in rows.enumerate() {
        tick(i)?;
        let mut row = vec![Arc::from(group)];
        row.extend(columns.iter().map(|col| fields.get(col).map_or_else(|| Arc::from(""), |bucket| bucket.text(spec.aggregate))));
        out.set_row(i + 1, row)?;
    }
    for row in [0, total] {
        out.set_style(Selection { anchor: Cell { row, col: 0 }, cursor: Cell { row, col: columns.len() } }, Style { bold: true, border: true, align: Align::Auto, ..Style::default() })?;
    }
    out.layout.freeze.row = 1;
    out.layout.widths.insert(0, 160);
    out.pivot = Some(Pivot { output: Some(Selection { anchor: Cell::default(), cursor: out.last }), ..spec });
    Ok(out)
}

// Early workbooks identified the generated rows by their heading and
// total formats. Infer only that rectangle, even if the sheet has notes
// or additional data to its right.
pub(super) fn pivot_output(sheet: &Sheet) -> Option<Selection> {
    if let Some(range) = sheet.pivot.as_ref()?.output {
        return Some(range);
    }
    let marked = |row, col| sheet.styles.get(&Cell { row, col }).is_some_and(|s| s.bold && s.border);
    let width = (0..COLS).take_while(|&col| marked(0, col)).count();
    if width < 2 {
        return None;
    }
    let row = (2..=sheet.last.row).find(|&row| (0..width).all(|col| marked(row, col)))?;
    Some(Selection { anchor: Cell::default(), cursor: Cell { row, col: width - 1 } })
}

/// Refresh only the cells the pivot table generated. The sheet can
/// also hold notes, other formulas, named ranges and charts.
pub fn refresh_pivot(sheet: &mut Sheet, mut table: Sheet, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<(), String> {
    let previous = pivot_output(sheet).ok_or("The previous pivot range is unknown. Create a new pivot table.")?;
    let (first, last) = previous.corners();
    let end = Cell { row: first.row + table.last.row, col: first.col + table.last.col };
    if !end.valid() {
        return Err("Choose fewer groups or column labels for this pivot table.".into());
    }
    let next = Selection { anchor: first, cursor: end };
    let heading = Style { bold: true, border: true, ..Style::default() };
    let mut result = sheet.clone();
    for row in first.row..=last.row.max(end.row) {
        tick(row - first.row)?;
        let right = if row > last.row {
            end.col
        } else if row > end.row {
            last.col
        } else {
            last.col.max(end.col)
        };
        let mut fields = sheet.row(row).to_vec();
        if fields.len() <= right {
            fields.resize(right + 1, Arc::from(""));
        }
        for (col, text) in fields.iter_mut().enumerate().take(right + 1).skip(first.col) {
            let at = Cell { row, col };
            let prior = previous.contains(at);
            if !prior && !text.is_empty() {
                return Err(olo_kit::tr!("Move the contents of {} before expanding the pivot table.", at));
            }
            let local = Cell { row: row - first.row, col: col - first.col };
            *text = if next.contains(at) { table.row(local.row)[local.col].clone() } else { Arc::from("") };
            let old_heading = prior && (row == first.row || row == last.row);
            if sheet.styles.get(&at).is_none_or(|style| old_heading && style.as_ref() == &heading) {
                if let Some(style) = table.styles.get(&local) {
                    result.styles.insert_mut(at, style.clone());
                } else if old_heading {
                    result.styles.remove_mut(&at);
                }
            }
        }
        result.set_row(row, fields)?;
    }
    if let Some(mut spec) = table.pivot.take() {
        spec.output = Some(next);
        result.pivot = Some(spec);
    }
    *sheet = result;
    Ok(())
}
