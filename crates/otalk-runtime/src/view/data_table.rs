//! The worker owns the record order. Only the visible part of the table
//! crosses the window boundary, using the same rows and columns as Table.

use std::borrow::Cow;
use std::cmp::{Ordering, Reverse};
use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::sync::{Arc, Weak};

use otalk_lang::types::Type;
use serde::{Deserialize, Serialize};

use super::{HashMap, HashSet, J, Machine, Node, Res, Span, Value, Vm, builder, close, open_column, stop, too_much};
use crate::{Runtime, source::TYPED, value::Src, vm::LONGEST};

#[derive(Default)]
pub(super) struct Input {
    pub headings: Value,
    pub records: Value,
    pub keys: Value,
    pub states: Value,
    pub query: Value,
    pub select: Value,
}

#[derive(Default)]
pub(crate) struct Tables {
    pub(super) rows: super::rows::RowViewports,
    entries: HashMap<String, Table>,
    saved: BTreeMap<String, Position>,
    last_order: u64,
    pub bytes: usize,
}

const MAX_TABLES: usize = 64;
const MAX_ID: usize = 256;

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Position {
    sort: Option<Sort>,
    record: Option<usize>,
    identity: Option<u64>,
}

// A key can contain private text. A saved position only needs to
// recognize the same key among the records of the new window.
fn fingerprint(key: &str) -> u64 {
    otalk_lang::facts::fingerprint([key.as_bytes()])
}

impl Tables {
    fn remember(&mut self, id: &str, position: Position) {
        self.bytes += 192 + id.len();
        self.saved.insert(id.into(), position);
    }

    pub(crate) fn capture(&mut self, view: &super::View) {
        if self.entries.is_empty() {
            return;
        }
        // The workspace has already removed callbacks for collapsed panes.
        for node in view.walk() {
            if self.saved.len() == MAX_TABLES {
                break;
            }
            if node.kind == "DataTable"
                && persistent(node)
                && let Some(position) = self.entries.get(&node.key).and_then(Table::position)
            {
                self.remember(&node.key, position);
            }
        }
    }

    pub(crate) fn stamp(&self, meta: &mut J) {
        if !self.saved.is_empty() {
            meta["tables"] = serde_json::json!(self.saved);
        }
    }

    pub(crate) fn restore(meta: Option<&J>) -> Self {
        let mut tables = Self::default();
        if let Some(saved) = meta.and_then(|m| m.get("tables")).and_then(J::as_object).filter(|m| m.len() <= MAX_TABLES) {
            for (id, value) in saved {
                if !id.is_empty()
                    && id.len() <= MAX_ID
                    && let Ok(position) = Position::deserialize(value)
                {
                    tables.remember(id, position);
                }
            }
        }
        tables
    }

    // A range can arrive from an earlier frame, a saved window or a
    // different control with the same key. Keep the page length but
    // move a range past the end back to the last page.
    fn fit_ranges(&self, key: &str, table: &Table, (rows, columns): &mut (Range<usize>, Range<usize>)) {
        let old = self.entries.get(key);
        let fit = |range: &mut Range<usize>, count: usize| {
            let length = range.len();
            if length > 0 && range.start >= count {
                let start = count.saturating_sub(length);
                *range = start..start + length;
            }
        };
        if old.is_some_and(|old| old.query_revision != table.query_revision || old.bring != table.bring) {
            *rows = table.page(rows.clone());
        }
        fit(rows, table.index.order.len());
        fit(columns, table.index.numeric.len());
    }

    pub(crate) fn publish(&mut self, previous: &Self, visible: &mut super::Ranges, view: &super::View) {
        // A table can disappear for a frame and return with the same ID.
        // Keep the counter in its window even while no tables are shown.
        self.last_order = previous.last_order;
        self.rows.publish(&previous.rows, visible, view);
        // A second render can arrive before the native scrollbar reports
        // its new bounds. Keep using the adjusted slice until that report.
        for (key, table) in &self.entries {
            self.last_order = self.last_order.max(table.order_revision);
            if let Some(ranges) = visible.get_mut(key) {
                previous.fit_ranges(key, table, ranges);
            }
        }
        if self.entries.len() != previous.entries.len() || self.last_order != previous.last_order {
            super::rows::forget_removed(previous.entries.keys().filter(|key| !self.entries.contains_key(*key)), visible, view);
        }
    }
}

fn persistent(node: &Node) -> bool {
    node.key.len() <= MAX_ID && node.props.get("id").and_then(J::as_str) == Some(node.key.as_str()) && node.callbacks.contains_key("pick") && node.props.get("hidden") != Some(&J::Bool(true))
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sort {
    column: usize,
    descending: bool,
}

#[derive(Default)]
struct Index {
    // The VM uses copy-on-write lists. A weak reference lets a scroll
    // reuse the index without keeping a discarded data set alive.
    records: Weak<Vec<Value>>,
    content: u64,
    order: Vec<usize>,
    numeric: Vec<bool>,
    widest: Vec<usize>,
    sort: Option<Sort>,
    sources: Src,
}

#[derive(Clone, Default)]
struct Table {
    index: Arc<Index>,
    column_stamp: u64,
    order_revision: u64,
    keys: Value,
    key_bytes: usize,
    query: Value,
    query_revision: u64,
    unsortable: Arc<Vec<bool>>,
    sort: Option<Sort>,
    requested: Option<i64>,
    selected: Option<usize>,
    // A search can hide the chosen record. The first matching row
    // takes its place on screen until the record appears again.
    preferred: Option<usize>,
    // A pick changes selected before the next frame. Keep the scroll
    // target that the kit last saw so a manual scroll stays put.
    bring: Option<usize>,
    top: bool,
    sources: Src,
}

fn width(text: &str) -> usize {
    text.chars().take(32).count()
}

fn number(text: &str) -> Option<f64> {
    let value = text.parse::<f64>().ok().filter(|n| n.is_finite())?;
    // A very small exponent can parse as zero regardless of its size.
    // Require a signed 32-bit exponent so shifting the point fits in i64.
    if let Some((_, exponent)) = text.split_once(['e', 'E']) {
        exponent.parse::<i32>().ok()?;
    }
    Some(value)
}

// The column has already passed the finite-number check. Compare its
// significant digits directly when two values could round to the same f64.
#[derive(PartialEq, PartialOrd)]
enum Decimal<'a> {
    BlankFirst,
    Negative(Reverse<(i64, Cow<'a, str>)>),
    Zero,
    Positive((i64, Cow<'a, str>)),
    BlankLast,
}

fn decimal_key<'a>(vm: &mut Vm, text: &'a str, descending: bool) -> Res<(Decimal<'a>, usize)> {
    let text = text.trim();
    if text.is_empty() {
        return Ok((if descending { Decimal::BlankFirst } else { Decimal::BlankLast }, 0));
    }
    let signless = text.strip_prefix(['-', '+']).unwrap_or(text);
    let (mantissa, exponent) = signless.split_once(['e', 'E']).unwrap_or((signless, "0"));
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let whole = whole.trim_start_matches('0');
    let fraction = fraction.trim_end_matches('0');
    // Compare the position of the decimal point first. For 12.30,
    // 1.23e1 and 123e-1, it falls after the second digit of 123.
    let (places, digits) = if whole.is_empty() {
        let digits = fraction.trim_start_matches('0');
        if digits.is_empty() {
            return Ok((Decimal::Zero, 0));
        }
        (digits.len() as i64 - fraction.len() as i64, Cow::Borrowed(digits))
    } else if fraction.is_empty() {
        (whole.len() as i64, Cow::Borrowed(whole.trim_end_matches('0')))
    } else {
        vm.charge(whole.len() + fraction.len())?;
        (whole.len() as i64, Cow::Owned(format!("{whole}{fraction}")))
    };
    let power = i64::from(exponent.parse::<i32>().expect("validated decimal exponent")) + places;
    let bytes = digits.len();
    let key = (power, digits);
    let value = if text.starts_with('-') { Decimal::Negative(Reverse(key)) } else { Decimal::Positive(key) };
    Ok((value, bytes))
}

fn lowercase(vm: &mut Vm, text: &str) -> Res<String> {
    vm.charge(text.len() * if text.is_ascii() { 1 } else { 3 })?;
    Ok(text.to_lowercase())
}

impl Index {
    fn build(vm: &mut Vm, records: &Arc<Vec<Value>>, columns: usize, query: &str, sort: Option<Sort>) -> Res<Self> {
        vm.charge(records.len() * size_of::<usize>())?;
        let mut order = Vec::with_capacity(records.len());
        let mut numeric = vec![!records.is_empty(); columns];
        let mut precise = false;
        let mut widest = vec![0; columns];
        let query = lowercase(vm, query.trim())?;
        let mut sources = 0;
        // The view may rebuild an equivalent list on every turn. Compare
        // its contents and filter membership without retaining the cells.
        let mut content = DefaultHasher::new();
        for (i, record) in records.iter().enumerate() {
            let cells = record.as_list();
            if cells.len() != columns {
                return stop(format!("DataTable record {} needs one cell for each of the {columns} headings.", i + 1));
            }
            sources |= record.src();
            let mut found = query.is_empty();
            for (column, cell) in cells.iter().enumerate() {
                let Value::Text(src, text) = cell else { return stop("Each DataTable cell must be text.") };
                sources |= src;
                if text.len() > LONGEST {
                    return too_much("A DataTable cell exceeds the text limit.");
                }
                vm.spend(1 + text.len() / 8)?;
                text.hash(&mut content);
                widest[column] = widest[column].max(width(text));
                if numeric[column] {
                    let value = text.trim();
                    numeric[column] = value.is_empty() || number(value).is_some();
                    if !precise && sort.is_some_and(|s| s.column == column) {
                        // Even a short number with an exponent can underflow.
                        precise = value.len() > f64::DIGITS as usize || value.contains(['e', 'E']);
                    }
                }
                if !found {
                    found = lowercase(vm, text)?.contains(&query);
                }
            }
            found.hash(&mut content);
            if found {
                order.push(i);
            }
        }
        if let Some(sort) = sort {
            let column = sort.column;
            let text = |i: usize| records[i].as_list()[column].as_str();
            // Decide once per column. Comparing some pairs numerically and
            // others as text would give an inconsistent order.
            if numeric[column] && precise {
                sort_rows(vm, &mut order, sort, |vm, i| decimal_key(vm, text(i), sort.descending))?;
            } else if numeric[column] {
                // A missing size is different from zero. Keep blank cells
                // at the end in either direction, in their source order.
                let blank = if sort.descending { f64::NEG_INFINITY } else { f64::INFINITY };
                sort_rows(vm, &mut order, sort, |_, i| Ok((number(text(i).trim()).unwrap_or(blank), 0)))?;
            } else {
                sort_rows(vm, &mut order, sort, |vm, i| {
                    let value = lowercase(vm, text(i))?;
                    let bytes = value.len();
                    Ok((value, bytes))
                })?;
            }
        }
        Ok(Self { records: Arc::downgrade(records), content: content.finish(), order, numeric, widest, sort, sources })
    }
}

// Count the bytes a comparison may read even when a key borrows its digits.
fn sort_rows<K: PartialOrd>(vm: &mut Vm, order: &mut [usize], sort: Sort, mut key: impl FnMut(&mut Vm, usize) -> Res<(K, usize)>) -> Res<()> {
    if order.len() < 2 {
        return Ok(());
    }
    let rounds = 1 + order.len().ilog2() as usize;
    vm.spend(rounds * order.len())?;
    vm.charge(order.len() * size_of::<(usize, K)>())?;
    let mut keys = Vec::with_capacity(order.len());
    for &i in order.iter() {
        let (value, bytes) = key(vm, i)?;
        vm.spend(rounds * (bytes / 16))?;
        keys.push((i, value));
    }
    keys.sort_unstable_by(|(i, a), (j, b)| {
        let cmp = a.partial_cmp(b).unwrap_or(Ordering::Equal);
        let cmp = if sort.descending { cmp.reverse() } else { cmp };
        cmp.then(i.cmp(j))
    });
    for (slot, (i, _)) in order.iter_mut().zip(keys) {
        *slot = i;
    }
    vm.interrupt()
}

impl Table {
    fn source(&self) -> Option<usize> {
        self.selected.map(|row| self.index.order[row])
    }

    fn page(&self, range: Range<usize>) -> Range<usize> {
        let length = range.len();
        let Some(row) = self.bring.filter(|row| length > 0 && !range.contains(row)) else { return range };
        // The kit reveals an earlier row at the top and a later row at
        // the bottom. Send that slice before the scrollbar reports back.
        let start = if row < range.start { row.min(self.index.order.len().saturating_sub(length)) } else { row + 1 - length };
        start..start + length
    }

    fn position(&self) -> Option<Position> {
        // The app restores its own explicit selection. For a table
        // without one, remember the choice even while it's hidden.
        let record = if self.requested.is_none() { self.preferred } else { self.source() };
        if record.is_none() && self.sort.is_none() {
            return None;
        }
        let identity = record.and_then(|i| self.keys.as_list().get(i)).map(|key| fingerprint(key.as_str()));
        Some(Position { sort: self.sort, record, identity })
    }

    fn bytes(&self) -> usize {
        self.key_bytes + self.query.as_str().len() + self.index.order.capacity() * size_of::<usize>() + self.index.widest.len() * (size_of::<usize>() + 2) + 568
    }

    fn update(&self, vm: &mut Vm, input: &Input, requested: Option<i64>, disabled: Vec<bool>, saved: Option<Position>, column_stamp: u64) -> Res<Self> {
        let Value::List(_, records) = &input.records else { return stop("DataTable needs a list of records.") };
        let columns = disabled.len();
        vm.items(records.len())?;
        vm.charge_value(&input.query, 0)?;
        let query = input.query.as_str();
        let changed = query != self.query.as_str();
        let sort = self.sort.or_else(|| saved.and_then(|s| s.sort)).filter(|s| !records.is_empty() && disabled.get(s.column) == Some(&false));
        let same = !changed && sort == self.index.sort && columns == self.index.numeric.len() && self.index.records.ptr_eq(&Arc::downgrade(records));
        let index = if same { self.index.clone() } else { Arc::new(Index::build(vm, records, columns, query, sort)?) };
        let explicit = requested.and_then(|i| usize::try_from(i).ok());
        let mut source = if requested == self.requested { self.preferred.or(explicit) } else { explicit };
        let resume = saved.filter(|p| requested.is_none() && p.record.is_some());
        if let Some(p) = resume
            && p.identity.is_none()
            && input.keys.is_none()
        {
            source = p.record;
        }
        let same_keys = input.keys.is_same(&self.keys);
        let mut key_bytes = self.key_bytes;
        if !input.keys.is_none() && input.keys.as_list().len() != records.len() {
            return stop("DataTable needs one key for each record.");
        }
        if !same_keys {
            let start = vm.made;
            vm.charge_value(&input.keys, 0)?;
            key_bytes = vm.made - start;
            vm.spend(key_bytes / 16)?;
            let keys = input.keys.as_list();
            vm.charge(40 * keys.len())?;
            let mut seen = HashSet::with_capacity(keys.len());
            let prior = self.preferred.and_then(|i| self.keys.as_list().get(i));
            let follow = requested == self.requested && prior.is_some() && !input.keys.is_none();
            if follow {
                // When a new folder replaces every key, its first source
                // record can be anywhere in the retained sort order.
                source = explicit;
            }
            for (i, key) in keys.iter().enumerate() {
                if key.as_str().is_empty() || !seen.insert(key.as_str()) {
                    return stop("Give each DataTable record a unique, nonempty key.");
                }
                if (follow && Some(key) == prior) || resume.and_then(|p| p.identity).is_some_and(|id| id == fingerprint(key.as_str())) {
                    source = Some(i);
                }
            }
        }
        let selected = if same && same_keys && self.requested == requested {
            self.selected
        } else {
            vm.spend(index.order.len())?;
            source.and_then(|i| index.order.iter().position(|&j| j == i)).or_else(|| (requested != Some(-1) && !index.order.is_empty()).then_some(0))
        };
        let preferred = source.filter(|&i| i < records.len()).or_else(|| selected.map(|row| index.order[row]));
        // A new search starts at the top. Clearing it returns to the
        // chosen record, or to the top if nothing is selected.
        let top = if changed { selected.is_none() || !query.trim().is_empty() } else { self.top && requested == self.requested };
        let bring = if top && !index.order.is_empty() { Some(0) } else { selected };
        // Compare with the published sort. A heading click reverses the
        // next sort direction even when all values in that column tie.
        let equivalent =
            self.order_revision != 0 && self.column_stamp == column_stamp && self.index.content == index.content && self.index.sort == index.sort && (same_keys || self.keys == input.keys);
        Ok(Self {
            index,
            column_stamp,
            order_revision: if equivalent { self.order_revision } else { vm.tables.last_order + 1 },
            keys: input.keys.clone(),
            key_bytes,
            query: input.query.clone(),
            query_revision: self.query_revision.wrapping_add(u64::from(changed)),
            unsortable: Arc::new(disabled),
            sort,
            requested,
            selected,
            preferred,
            bring,
            top,
            sources: input.records.src() | input.query.src() | input.keys.src() | input.states.src(),
        })
    }

    fn describe(&self, node: &mut Node, headings: &[Value], count: usize) {
        let rows = self.index.order.len();
        let p = &mut node.props;
        let index = |i: Option<usize>| J::from(i.map_or(-1, |n| n as i64));
        p.insert("columns".into(), headings.len().into());
        p.insert("rows".into(), rows.into());
        p.insert("row_count".into(), count.into());
        p.insert("selected_row".into(), index(self.selected));
        p.insert("selected_record".into(), index(self.source()));
        p.insert("bring_row".into(), index(self.bring));
        p.insert("sorted_column".into(), index(self.sort.map(|s| s.column)));
        p.insert("descending".into(), self.sort.is_some_and(|s| s.descending).into());
        p.insert("query_revision".into(), self.query_revision.into());
        p.insert("order_revision".into(), self.order_revision.into());
        p.insert("has_keys".into(), (!self.keys.is_none()).into());
        p.insert("numeric_columns".into(), J::Array(self.index.numeric.iter().enumerate().filter_map(|(i, &yes)| yes.then_some(i.into())).collect()));
        p.insert("widest".into(), J::Array(headings.iter().zip(&self.index.widest).map(|(h, &w)| width(h.as_str()).max(w).into()).collect()));
        p.entry("value".into()).or_insert_with(|| rows.to_string().into());
    }
}

impl Input {
    pub(super) fn populate(self, vm: &mut Vm) -> Res<()> {
        let headings = self.headings.as_list();
        if headings.is_empty() {
            return stop("DataTable needs at least one heading.");
        }
        vm.charge_value(&self.headings, 0)?;
        vm.charge(1600 + headings.len() * 128)?;
        let mut columns = DefaultHasher::new();
        for heading in headings {
            let text = heading.as_str();
            vm.spend(1 + text.len() / 16)?;
            text.hash(&mut columns);
        }
        let mut disabled = vec![false; headings.len()];
        let parent = builder(vm)?.stack.last().expect("open DataTable");
        if let Some(columns) = parent.props.get("unsortable").and_then(J::as_array) {
            for column in columns {
                let Some(slot) = column.as_u64().and_then(|n| disabled.get_mut(n as usize)) else {
                    return stop("An unsortable column is outside the DataTable headings.");
                };
                *slot = true;
            }
        }
        let column = |name: &str| -> Res<Option<usize>> {
            let Some(value) = parent.props.get(name).filter(|value| !value.is_null()) else { return Ok(None) };
            let Some(index) = value.as_u64().and_then(|n| usize::try_from(n).ok()).filter(|&i| i < headings.len()) else {
                return stop(format!("DataTable {name} is outside the headings. The first column is 0."));
            };
            Ok(Some(index))
        };
        let state_column = column("state_column")?;
        let primary_column = column("primary_column")?;
        let has_states = !self.states.is_none();
        if has_states != state_column.is_some() {
            return stop("Give DataTable both states and state_column.");
        }
        if has_states && self.states.as_list().len() != self.records.as_list().len() {
            return stop("DataTable needs one state for each record.");
        }
        let requested = parent.props.get("selected").and_then(J::as_i64);
        disabled.hash(&mut columns);
        parent.callbacks.contains_key("pick").hash(&mut columns);
        (parent.props.get("has_select") == Some(&J::Bool(true))).hash(&mut columns);
        let named = persistent(parent);
        let key = parent.key.clone();
        vm.charge(3 * key.len())?;
        let old = vm.tables.entries.get(&key).cloned().unwrap_or_default();
        let saved = if named && old.index.numeric.is_empty() { vm.tables.saved.get(&key).copied() } else { None };
        let table = old.update(vm, &self, requested, disabled, saved, columns.finish())?;
        let parent = builder(vm)?.stack.last_mut().expect("open DataTable");
        table.describe(parent, headings, self.records.as_list().len());
        if has_states {
            parent.props.insert("has_states".into(), true.into());
        }
        let (rows, columns) = if let Some(mut ranges) = vm.visible.get(&key).cloned() {
            vm.tables.fit_ranges(&key, &table, &mut ranges);
            ranges
        } else {
            (table.page(0..(vm.size.1 / 22.).ceil() as usize + 2), 0..(vm.size.0 / 60.).ceil() as usize + 2)
        };
        let columns = columns.start..columns.end.min(headings.len());
        for column in columns.clone() {
            cell(vm, format!("{key}/heading:{column}"), column, &headings[column], false, false, None)?;
        }
        for row in rows.start..rows.end.min(table.index.order.len()) {
            let mut group = Node { key: format!("{key}/row:{row}"), kind: "Row".into(), ..Node::default() };
            vm.charge(384 + group.key.len() * 2)?;
            group.props.insert("row".into(), row.into());
            group.props.insert("selected".into(), (table.selected == Some(row)).into());
            let limit = vm.limits.nodes;
            builder(vm)?.push(group, limit)?;
            let record = table.index.order[row];
            let cells = self.records.as_list()[record].as_list();
            for column in columns.clone() {
                let state = (state_column == Some(column)).then(|| &self.states.as_list()[record]);
                cell(vm, format!("{key}/cell:{row}:{column}"), column, &cells[column], table.index.numeric[column], primary_column == Some(column), state)?;
            }
            close(vm)?;
        }
        let tables = &mut builder(vm)?.tables;
        tables.bytes = tables.bytes.saturating_add(key.len() + table.bytes());
        tables.entries.insert(key, table);
        Ok(())
    }
}

fn cell(vm: &mut Vm, key: String, column: usize, value: &Value, numeric: bool, primary: bool, state: Option<&Value>) -> Res<()> {
    vm.charge(448 + 2 * key.len())?;
    vm.charge_value(value, 0)?;
    open_column(vm, key, column)?;
    let mut text = Node { kind: "Text".into(), ..Node::default() };
    text.props.insert("content".into(), value.as_str().into());
    if primary {
        vm.charge(64)?;
        text.props.insert("emphasis".into(), true.into());
    }
    if let Some(state) = state {
        let Value::Case(kind, _, None) = state else { return stop("DataTable states must be ItemState values.") };
        text.props.insert("state".into(), vm.encode(state, &Type::Enum(*kind))?);
    }
    if numeric {
        text.props.insert("digits".into(), true.into());
        text.props.insert("align".into(), "end".into());
    }
    let limit = vm.limits.nodes;
    builder(vm)?.push(text, limit)?;
    close(vm)?;
    close(vm)
}

enum Action {
    Sort(Sort),
    Select { row: usize, record: usize, sources: Src },
}

impl Table {
    fn action(&self, args: &[J]) -> Res<Option<Action>> {
        let [p] = args else { return stop("Expected a single DataTable cell.") };
        let (Some(phase), Some(row), Some(col), Some(right)) = (p["phase"].as_str(), p["row"].as_i64(), p["column"].as_i64(), p["right"].as_bool()) else {
            return stop("Expected a DataTable cell pick.");
        };
        if !matches!(phase, "start" | "move" | "end") {
            return stop("Unknown DataTable pick phase.");
        }
        if right || phase != "end" || col == -1 || p["from_column"] == -1 || (row >= 0 && p["from_row"] == -1) {
            return Ok(None);
        }
        let column = col as usize;
        let Some(&locked) = self.unsortable.get(column) else { return stop("That column is outside the DataTable.") };
        if row == -1 {
            if locked || p["from_row"] != row || p["from_column"] != col {
                return Ok(None);
            }
            let descending = self.sort.is_some_and(|s| s.column == column && !s.descending);
            return Ok(Some(Action::Sort(Sort { column, descending })));
        }
        let row = row as usize;
        let Some(&record) = self.index.order.get(row) else { return stop("That row is outside the DataTable.") };
        let sources = self.index.sources | self.sources | self.keys.as_list().get(record).map_or(0, Value::src);
        Ok(Some(Action::Select { row, record, sources }))
    }
}

impl Runtime {
    pub(crate) fn pick_table(&mut self, key: &str, origin: Vec<Span>, select: Value, args: &[J]) -> Res<()> {
        self.vm.interrupt()?;
        let Some(table) = self.vm.tables.entries.get(key) else { return stop("The DataTable has changed.") };
        let Some(action) = table.action(args)? else { return Ok(()) };
        self.turn("control", |vm| {
            vm.origin = origin;
            if let Action::Select { record, sources, .. } = action
                && !select.is_none()
            {
                let src = sources | vm.sources.named(TYPED);
                vm.call(&mut Machine::default(), &select, [Value::Int(src, record as i64)])?;
            }
            Ok(())
        })?;
        // Publish only after the source callback and its host transaction
        // have succeeded. The displayed order stays fixed until a new frame.
        let table = self.vm.tables.entries.get_mut(key).expect("published DataTable");
        table.top = false;
        match action {
            Action::Sort(sort) => table.sort = Some(sort),
            Action::Select { row, record, .. } => {
                table.selected = Some(row);
                table.preferred = Some(record);
            }
        }
        if let Some(saved) = self.vm.tables.saved.get_mut(key)
            && let Some(position) = table.position()
        {
            *saved = position;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::View;
    use serde_json::json;

    fn board(app: &str) -> Runtime {
        let p = otalk_lang::compile(otalk_lang::Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
        Runtime::new(Arc::new(p)).unwrap()
    }

    fn text<'a>(view: &'a View, key: &str) -> &'a Node {
        &view.walk().find(|node| node.key == key).unwrap().children[0]
    }

    fn pick(r: &mut Runtime, view: &View, row: i64, column: i64) {
        let p = json!({"phase":"end","row":row,"column":column,"from_row":row,"from_column":column,"right":false});
        r.invoke(view.nodes[0].callbacks["pick"], &[p]).unwrap();
    }

    #[test]
    fn states_follow_source_records_through_sort_filter_and_scroll() {
        let mut r = board(
            r#"app Board {
            state search = ""
            state chosen = 0
            state rows = [["10", "West", "Same"], ["2", "East", "Same"], ["11", "East", "Same"], ["3", "West", "Same"]]
            state flags: List<ItemState> = [.warning, .error, .normal, .complete]
            action resolve() { flags = [.warning, .error, .normal, .normal] }
            action filterEast() { search = "East" }
            view {
                DataTable(["Boxes", "Port", "Report"], rows, id: "board", states: flags, state_column: 2,
                    primary_column: 0, query: search, selected: chosen, select: i => chosen = i)
            }
        }"#,
        );
        let first = r.render(460., 300.).unwrap();
        let props = &first.nodes[0].props;
        assert_eq!(props["has_states"], true);
        assert!(!props.contains_key("states"));
        assert_eq!(text(&first, "board/cell:0:2").props["state"], "warning");
        let amount = &text(&first, "board/cell:0:0").props;
        assert_eq!(amount["align"], "end");
        assert_eq!(amount["digits"], true);
        assert_eq!(amount["emphasis"], true);
        assert!(!amount.contains_key("state"));
        assert!(!text(&first, "board/heading:0").props.contains_key("emphasis"));
        pick(&mut r, &first, -1, 0);
        let sorted = r.render(460., 300.).unwrap();
        for (row, state) in ["error", "complete", "warning", "normal"].into_iter().enumerate() {
            let label = text(&sorted, &format!("board/cell:{row}:2"));
            assert_eq!(label.text(), "Same");
            assert_eq!(label.props["state"], state);
        }
        r.set_visible("board", 1..2, 2..3);
        r.call("resolve", &[]).unwrap();
        let part = r.render(460., 300.).unwrap();
        assert_eq!(part.nodes[0].props["order_revision"], sorted.nodes[0].props["order_revision"]);
        assert_eq!(part.walk().filter(|n| n.props.contains_key("state")).count(), 1);
        assert_eq!(text(&part, "board/cell:1:2").props["state"], "normal");
        r.set_visible("board", 0..4, 0..3);
        r.call("filterEast", &[]).unwrap();
        let filtered = r.render(460., 300.).unwrap();
        assert_eq!(filtered.nodes[0].props["rows"], 2);
        assert_eq!(text(&filtered, "board/cell:0:2").props["state"], "error");
        assert_eq!(text(&filtered, "board/cell:1:2").props["state"], "normal");
        pick(&mut r, &filtered, 1, 2);
        assert_eq!(r.state()["chosen"], 2);
    }

    #[test]
    fn data_table_requires_paired_states_and_valid_columns() {
        for (args, expected) in [
            ("states: [.normal]", "both states and state_column"),
            ("state_column: 0", "both states and state_column"),
            ("states: [.error, .warning], state_column: 0", "one state for each record"),
            ("states: [.complete], state_column: -1", "state_column is outside"),
            ("primary_column: 1", "primary_column is outside"),
        ] {
            let mut r = board(&format!(r#"app Board {{ view {{ DataTable(["X"], [["Y"]], {args}) }} }}"#));
            let error = r.render(400., 200.).unwrap_err().to_string();
            assert!(error.contains(expected), "{args}: {error}");
        }
        let mut plain = board(r#"app Board { view { DataTable(["X"], [["Y"]], id: "board", states: none, state_column: none, primary_column: none) } }"#);
        let view = plain.render(400., 200.).unwrap();
        let props = &text(&view, "board/cell:0:0").props;
        assert!(!props.contains_key("state") && !props.contains_key("emphasis"));
        let mut old = board(r#"app Board { view { DataTable(["Report"], [["Cancelled"]], id: "board") } }"#);
        let view = old.render(400., 200.).unwrap();
        let label = text(&view, "board/cell:0:0");
        assert!(!view.nodes[0].props.contains_key("has_states"));
        assert!(!label.props.contains_key("state") && !label.props.contains_key("emphasis"));
    }
}
