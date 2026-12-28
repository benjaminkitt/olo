//! A list or table can move before the native scrollbar reports its new
//! position. Keep the same slice in the worker and its process owner.

use super::{HashMap, HashSet, J, Node, Range, Ranges, Res, View, Vm, builder};

enum Viewport {
    List(Rows),
    Table { row: Option<usize>, column: Option<usize> },
}

fn index(node: &Node, key: &str) -> Option<usize> {
    node.props.get(key).and_then(J::as_u64).and_then(|n| usize::try_from(n).ok())
}

#[derive(Clone, Copy)]
struct Rows {
    count: usize,
    bring: Option<usize>,
}

impl Rows {
    fn read(node: &Node) -> Self {
        Self { count: index(node, "count").unwrap_or_default(), bring: index(node, "bring") }
    }

    fn fit(&self, before: Option<&Self>, rows: &mut Range<usize>) {
        let len = rows.len();
        if len == 0 {
            return;
        }
        let last_page = self.count.saturating_sub(len);
        let mut start = rows.start;
        // A manual scroll wins until the target changes. A replacement
        // worker can receive a saved position before its first view.
        if before.is_some_and(|old| old.bring != self.bring)
            && let Some(target) = self.bring
        {
            let row = target.min(self.count.saturating_sub(1));
            if row < rows.start {
                start = row.min(last_page);
            } else if row >= rows.end {
                start = row + 1 - len;
            }
        }
        if start >= self.count || before.is_some_and(|old| old.count > self.count) {
            start = start.min(last_page);
        }
        *rows = start..start + len;
    }
}

pub(super) fn prepare(vm: &mut Vm, key: &str, rows: &mut Range<usize>) -> Res<()> {
    let bytes = 128 + key.len();
    vm.charge(bytes)?;
    let before = vm.tables.rows.list(key).copied();
    let build = builder(vm)?;
    let list = Rows::read(build.stack.last().expect("open Rows"));
    list.fit(before.as_ref(), rows);
    build.tables.rows.0.insert(key.to_owned(), Viewport::List(list));
    build.tables.bytes += bytes;
    Ok(())
}

/// Record the controls in a proposed frame, then publish them once the
/// frame and its callbacks have been accepted.
#[derive(Default)]
pub struct RowViewports(HashMap<String, Viewport>);

impl RowViewports {
    fn list(&self, key: &str) -> Option<&Rows> {
        let Viewport::List(list) = self.0.get(key)? else { return None };
        Some(list)
    }

    pub fn capture(&mut self, node: &Node) {
        let viewport = match node.kind.as_str() {
            "Rows" => Viewport::List(Rows::read(node)),
            "DataTable" => {
                // The worker has already applied sorting, filtering and any
                // manual scroll. Its column headings precede the visible rows.
                let (headings, rows) = node.children.split_at(node.children.partition_point(|n| n.kind == "Column"));
                let row = if index(node, "rows") == Some(0) { Some(0) } else { rows.first().and_then(|n| index(n, "row")) };
                let column = headings.first().and_then(|n| index(n, "column"));
                Viewport::Table { row, column }
            }
            _ => return,
        };
        self.0.insert(node.key.clone(), viewport);
    }

    pub fn publish(&self, before: &Self, visible: &mut Ranges, view: &View) {
        let move_to = |range: &mut Range<usize>, start: Option<usize>| {
            if let Some(start) = start
                && range.start < range.end
                && start != range.start
            {
                *range = start..start.saturating_add(range.len());
            }
        };
        for (key, viewport) in &self.0 {
            let Some((rows, columns)) = visible.get_mut(key) else { continue };
            match viewport {
                Viewport::List(list) => list.fit(before.list(key), rows),
                Viewport::Table { row, column } => {
                    move_to(rows, *row);
                    move_to(columns, *column);
                }
            }
        }
        forget_removed(before.0.keys().filter(|key| !self.0.contains_key(*key)), visible, view);
    }
}

// A virtual control can inherit a scroller from another kind of list or
// table. Look for a successor only when a published range might be lost.
pub(super) fn forget_removed<'a>(keys: impl Iterator<Item = &'a String>, visible: &mut Ranges, view: &View) {
    let mut removed: HashSet<_> = keys.filter(|key| visible.contains_key(*key)).collect();
    if removed.is_empty() {
        return;
    }
    for node in view.walk() {
        if matches!(node.kind.as_str(), "Rows" | "Table" | "DataTable") {
            removed.remove(&node.key);
        }
    }
    for key in removed {
        visible.remove(key);
    }
}
