//! A matrix keeps its headings and bits on one node. A check resolves
//! the cell it needs, including cells outside the scrolling area.

use super::{HashMap, HashSet, J, Node, Res, Value, View, Vm, stop};
use std::borrow::Cow;

const MAX_AXIS: usize = 128;
const MAX_CELLS: usize = 4_096;

#[derive(Clone, Copy)]
pub(crate) struct Bounds {
    rows: usize,
    columns: usize,
}

impl Bounds {
    pub(crate) fn of(node: &Node) -> Self {
        Self { rows: list(node, "rows").len(), columns: list(node, "columns").len() }
    }

    pub(crate) fn check(self, args: &[J]) -> Res<()> {
        if !matches!(args, [row, column, J::Bool(_)]
            if row.as_u64().is_some_and(|i| i < self.rows as u64)
            && column.as_u64().is_some_and(|i| i < self.columns as u64))
        {
            return stop("Change a ToggleMatrix cell with a valid row, column and boolean value.");
        }
        Ok(())
    }
}

fn list<'a>(node: &'a Node, name: &str) -> &'a [J] {
    node.props.get(name).and_then(J::as_array).map_or(&[], Vec::as_slice)
}

fn message<'a>(node: &'a Node, name: &str) -> Option<&'a str> {
    node.props.get(name)?.as_str().filter(|s| !s.trim().is_empty())
}

fn axis(vm: &mut Vm, node: &Node, name: &str, count: usize, keys: bool) -> Res<()> {
    if node.props.get(name).is_none_or(J::is_null) {
        return Ok(());
    }
    let entries = list(node, name);
    if entries.len() != count {
        let unit = if count == 1 { "entry" } else { "entries" };
        return stop(format!("Give ToggleMatrix {count} {unit} in {name}, one for each heading."));
    }
    let mut seen = HashSet::new();
    if keys {
        vm.charge(count * 40)?;
        seen.reserve(count);
    }
    for entry in entries {
        let s = entry.as_str().unwrap_or_default();
        if s.len() > 512 || s.trim().is_empty() || s.contains(char::is_control) {
            return stop(format!("Use nonblank text in ToggleMatrix {name}, up to 512 UTF-8 bytes without control characters."));
        }
        if keys && !seen.insert(s) {
            return stop(format!("Give each entry in ToggleMatrix {name} a unique key."));
        }
    }
    Ok(())
}

pub(super) fn prepare(vm: &mut Vm, node: &mut Node, handlers: &mut Vec<(String, Value)>) -> Res<Bounds> {
    let Bounds { rows, columns } = Bounds::of(node);
    if rows > MAX_AXIS || columns > MAX_AXIS || rows * columns > MAX_CELLS {
        return stop("Use at most 128 rows, 128 columns and 4,096 cells in ToggleMatrix.");
    }
    vm.spend(rows * columns + 3 * (rows + columns))?;
    let values = list(node, "values");
    if values.len() != rows || values.iter().any(|row| row.as_array().is_none_or(|cells| cells.len() != columns || cells.iter().any(|v| !v.is_boolean()))) {
        return stop("Give ToggleMatrix a list of booleans per row, one value for each column.");
    }
    for (full, short, keys, count) in [("rows", "short_rows", "row_keys", rows), ("columns", "short_columns", "column_keys", columns)] {
        axis(vm, node, full, count, false)?;
        axis(vm, node, short, count, false)?;
        axis(vm, node, keys, count, true)?;
    }
    let current = node.props.get("current").and_then(J::as_i64).unwrap_or(-1);
    if !(-1..columns as i64).contains(&current) {
        return stop("Set ToggleMatrix current to -1 or a column index starting at zero.");
    }
    if rows == 0 || columns == 0 || message(node, "locked").is_some() {
        handlers.retain(|(name, _)| name != "change");
    }
    vm.charge(64)?;
    node.props.insert("current".into(), current.into());
    Ok(Bounds { rows, columns })
}

// An index starts with @. A supplied key can never spell an index or
// cross a slash, even if it contains an escape sequence of its own.
fn escaped(key: &str) -> Cow<'_, str> {
    if key.contains(['%', '/', '@']) { key.replace('%', "%25").replace('/', "%2F").replace('@', "%40").into() } else { Cow::Borrowed(key) }
}

fn segment<'a>(node: &'a Node, keys: &str, index: usize) -> Cow<'a, str> {
    list(node, keys).get(index).and_then(J::as_str).map_or_else(|| Cow::Owned(format!("@{index}")), escaped)
}

// The longest cell key combines the longest segment on each axis.
// Count bytes here without building the cross product.
pub(super) fn longest_suffix(node: &Node) -> usize {
    let axis = |keys: &str, count: usize| {
        list(node, keys)
            .iter()
            .filter_map(J::as_str)
            .map(|s| s.len() + 2 * s.bytes().filter(|b| matches!(b, b'%' | b'/' | b'@')).count())
            .max()
            .unwrap_or_else(|| 2 + (count - 1).max(1).ilog10() as usize)
    };
    let (rows, columns) = (list(node, "rows").len(), list(node, "columns").len());
    if rows == 0 || columns == 0 {
        return 0;
    }
    "/cell//".len() + axis("row_keys", rows) + axis("column_keys", columns)
}

// A real control can precede the matrix whose cell key it reuses.
// Only build a lookup table when a real ID has the shape of a cell ID.
pub(super) fn check_ids(vm: &mut Vm, view: &View, keys: &HashSet<String>) -> Res<()> {
    let mut candidates = keys
        .iter()
        .filter_map(|key| {
            let (parent, _) = key.rsplit_once('/')?;
            let (path, _) = parent.rsplit_once('/')?;
            Some((path.strip_suffix("/cell")?, key))
        })
        .peekable();
    if candidates.peek().is_none() {
        return Ok(());
    }
    let mut matrices = HashMap::new();
    for node in view.walk().filter(|node| node.kind == "ToggleMatrix") {
        vm.charge(64)?;
        matrices.insert(node.key.as_str(), node);
    }
    if candidates.any(|(owner, key)| matrices.get(owner).is_some_and(|node| node.toggle_cell_at_key(key).is_some())) {
        return stop("A control and a ToggleMatrix cell have the same ID.");
    }
    Ok(())
}

fn lookup(node: &Node, keys: &str, key: &str) -> Option<usize> {
    let supplied = list(node, keys);
    if supplied.is_empty() {
        let digits = key.strip_prefix('@')?;
        let index = digits.parse::<usize>().ok()?;
        return (digits == index.to_string()).then_some(index);
    }
    supplied.iter().position(|s| s.as_str().is_some_and(|text| escaped(text) == key))
}

impl Node {
    /// A checkbox key survives relabeling and, with explicit keys, reordering.
    pub fn toggle_cell_key(&self, row: usize, column: usize) -> Option<String> {
        self.toggle_cell_value(row, column)?;
        Some(format!("{}/cell/{}/{}", self.key, segment(self, "row_keys", row), segment(self, "column_keys", column)))
    }

    /// The accessible name uses both full headings, even in a small window.
    pub fn toggle_cell_name(&self, row: usize, column: usize) -> Option<String> {
        self.toggle_cell_value(row, column)?;
        Some(format!("{}, {}", list(self, "rows").get(row)?.as_str()?, list(self, "columns").get(column)?.as_str()?))
    }

    /// Read the app’s value even when editing is locked.
    pub fn toggle_cell_value(&self, row: usize, column: usize) -> Option<bool> {
        if self.kind != "ToggleMatrix" {
            return None;
        }
        list(self, "values").get(row)?.as_array()?.get(column)?.as_bool()
    }

    pub(crate) fn toggle_cell_at_key(&self, key: &str) -> Option<(usize, usize)> {
        if self.kind != "ToggleMatrix" {
            return None;
        }
        let (row, column) = key.strip_prefix(&self.key)?.strip_prefix("/cell/")?.split_once('/')?;
        let r = lookup(self, "row_keys", row)?;
        let c = lookup(self, "column_keys", column)?;
        self.toggle_cell_value(r, c)?;
        Some((r, c))
    }

    /// The playhead selects a heading. It never changes a checkbox.
    pub fn toggle_column_selected(&self, column: usize) -> bool {
        self.kind == "ToggleMatrix" && self.props.get("current").and_then(J::as_u64) == Some(column as u64)
    }
}

fn headings<'a>(node: &'a Node, axis: &str) -> &'a [J] {
    if node.kind != "ToggleMatrix" || list(node, "rows").is_empty() || list(node, "columns").is_empty() {
        return &[];
    }
    list(node, axis)
}

// Match the two components without allocating a name for every cell.
// Headings can include commas and several records can share a name.
pub(crate) fn cells<'a>(node: &'a Node, name: &'a str, by_name: bool) -> impl Iterator<Item = (usize, usize)> + 'a {
    let exact = node.toggle_cell_at_key(name);
    let rows = if exact.is_none() && by_name { headings(node, "rows") } else { &[] };
    let labels = rows.iter().enumerate().filter_map(move |(i, row)| Some((i, name.strip_prefix(row.as_str()?)?.strip_prefix(", ")?)));
    exact.into_iter().chain(labels.flat_map(move |(i, suffix)| list(node, "columns").iter().enumerate().filter_map(move |(j, col)| (col.as_str() == Some(suffix)).then_some((i, j)))))
}

fn captions(node: &Node) -> impl Iterator<Item = (&'static str, &str, bool)> {
    let rows = headings(node, "rows");
    let columns = headings(node, "columns");
    let mut label = None;
    let mut problem = None;
    if node.kind == "ToggleMatrix" {
        problem = message(node, "problem");
        label = if rows.is_empty() { problem.is_none().then(|| message(node, "empty").unwrap_or("No items")) } else { message(node, "locked") };
    }
    columns
        .iter()
        .enumerate()
        .map(|(i, s)| ("ColumnHeader", s.as_str().unwrap_or_default(), node.toggle_column_selected(i)))
        .chain(rows.iter().map(|s| ("RowHeader", s.as_str().unwrap_or_default(), false)))
        .chain(label.map(|s| ("Label", s, false)))
        .chain(problem.map(|s| ("Error", s, false)))
}

pub(crate) fn matches<'a>(node: &'a Node, name: &'a str) -> impl Iterator<Item = (&'a str, bool)> + 'a {
    captions(node).filter_map(move |(_, label, selected)| (label == name).then_some((label, selected))).chain(cells(node, name, true).filter_map(move |(row, column)| {
        let checked = node.toggle_cell_value(row, column)?;
        Some((if checked { "true" } else { "false" }, checked))
    }))
}

pub(crate) fn names(vm: &mut Vm, node: &Node, role: &str, names: &mut Vec<Value>) -> Res<()> {
    let wanted = |kind: &str| role.is_empty() || role.eq_ignore_ascii_case(kind);
    for (kind, label, _) in captions(node) {
        if wanted(kind) {
            vm.charge(40 + label.len())?;
            names.push(Value::text(label));
        }
    }
    if wanted("CheckBox") || wanted("Check") {
        let rows = headings(node, "rows");
        let columns = headings(node, "columns");
        vm.items(names.len() + rows.len() * columns.len())?;
        vm.spend(rows.len() * columns.len())?;
        for row in rows {
            let row = row.as_str().unwrap_or_default();
            for column in columns {
                let column = column.as_str().unwrap_or_default();
                vm.charge(42 + row.len() + column.len())?;
                names.push(Value::text(format!("{row}, {column}")));
            }
        }
    }
    Ok(())
}

// Each matrix keeps its keyboard cursor while another control has focus.
// A removed heading leaves the cursor at the nearest remaining position.
#[derive(Default)]
pub(crate) struct Cursor {
    row: Position,
    column: Position,
    pub(crate) present: bool,
}

#[derive(Default)]
struct Position {
    index: usize,
    key: Option<String>,
}

impl Position {
    fn set(&mut self, keys: &[J], index: usize) {
        self.index = index;
        let key = keys.get(index).and_then(J::as_str);
        if self.key.as_deref() != key {
            self.key = key.map(str::to_owned);
        }
    }

    fn follow(&mut self, keys: &[J], count: usize) {
        if self.index < count && self.key.as_deref() == keys.get(self.index).and_then(J::as_str) {
            return;
        }
        let at = self.key.as_deref().and_then(|old| keys.iter().position(|key| key.as_str() == Some(old)));
        self.set(keys, at.unwrap_or_else(|| self.index.min(count - 1)));
    }
}

impl Cursor {
    pub(crate) fn sync(&mut self, node: &Node) {
        self.present = true;
        if node.toggle_cell_value(0, 0).is_none() {
            return;
        }
        self.row.follow(list(node, "row_keys"), list(node, "rows").len());
        self.column.follow(list(node, "column_keys"), list(node, "columns").len());
    }

    pub(crate) fn place(&mut self, node: &Node, row: usize, column: usize) {
        self.row.set(list(node, "row_keys"), row);
        self.column.set(list(node, "column_keys"), column);
    }

    pub(crate) fn cell(&self) -> (usize, usize) {
        (self.row.index, self.column.index)
    }

    pub(crate) fn navigate(&mut self, node: &Node, key: &str, command: bool) -> bool {
        let (r, c) = self.cell();
        let last_row = list(node, "rows").len() - 1;
        let last_column = list(node, "columns").len() - 1;
        let (row, column) = match key {
            "Home" | "home" => (if command { 0 } else { r }, 0),
            "End" | "end" => (if command { last_row } else { r }, last_column),
            "Left" | "left" if !command => (r, c.saturating_sub(1)),
            "Right" | "right" if !command => (r, (c + 1).min(last_column)),
            "Up" | "up" if !command => (r.saturating_sub(1), c),
            "Down" | "down" if !command => ((r + 1).min(last_row), c),
            _ => return false,
        };
        self.place(node, row, column);
        true
    }
}

// A live count can reorder the matrix before its click is delivered.
// Follow explicit keys. A positional edit needs the same label in place.
pub(crate) fn rebind(before: &Node, after: &Node, args: &mut [J]) -> bool {
    let index = |names: &str, keys: &str, old: &J| {
        let i = usize::try_from(old.as_u64()?).ok()?;
        if let Some(key) = list(before, keys).get(i) {
            return list(after, keys).iter().position(|value| value == key);
        }
        let name = list(before, names).get(i)?;
        (list(after, keys).is_empty() && list(after, names).get(i) == Some(name)).then_some(i)
    };
    let [row, column, J::Bool(_)] = args else { return false };
    let Some(r) = index("rows", "row_keys", row) else { return false };
    let Some(c) = index("columns", "column_keys", column) else { return false };
    *row = r.into();
    *column = c.into();
    true
}
