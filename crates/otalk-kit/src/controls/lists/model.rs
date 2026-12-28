//! Keep the keyboard cursor independent of the app's selection. A Rows
//! view supplies a consecutive slice whose first row need not be zero.

use std::hash::{DefaultHasher, Hash, Hasher};

use otalk_runtime::{Node, View};

use super::Props as _;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Key {
    pub(super) id: String,
    source: (u32, u32),
    explicit: bool,
    caption: u64,
}

// A generated key names a position. Two jobs can occupy that position
// in successive frames, even when the row function is the same.
fn signature(n: &Node, hash: &mut DefaultHasher) {
    (n.start, n.end, &n.kind, n.label(), n.text(), n.string("identity")).hash(hash);
    for child in &n.children {
        if !child.flag("away") && !child.flag("secret") {
            signature(child, hash);
        }
    }
}

impl Key {
    pub(super) fn of(n: &Node) -> Self {
        let explicit = !n.string("id").is_empty() || !n.string("key").is_empty();
        let mut hash = DefaultHasher::new();
        if explicit && !n.label().is_empty() {
            (n.label(), n.string("identity")).hash(&mut hash);
        } else {
            signature(n, &mut hash);
        }
        Self { id: n.key.clone(), source: (n.start, n.end), explicit, caption: hash.finish() }
    }

    // An app can rename a keyed item without moving the cursor. A held
    // click still has to match the caption the user pressed.
    fn follows(&self, other: &Self) -> bool {
        self == other || (self.explicit && other.explicit && self.id == other.id)
    }
}

fn shown(n: &Node) -> bool {
    !n.flag("away") && !matches!(n.kind.as_str(), "Title" | "Commands")
}

fn available(n: &Node) -> bool {
    shown(n) && !n.flag("hidden") && !n.flag("disabled") && !n.flag("secret")
}

pub(super) fn item(n: &Node) -> bool {
    n.kind == "ListItem" && available(n) && (n.callbacks.contains_key("press") || n.callbacks.contains_key("double_press"))
}

pub(super) fn nested(n: &Node) -> bool {
    shown(n) && (!n.callbacks.is_empty() || !n.string("drag").is_empty() || n.needs_row_tab_order() || n.children.iter().any(nested))
}

pub(super) fn heading(n: &Node) -> bool {
    !item(n) && (n.string("role") == "heading" || n.string("style") == "heading" || (n.kind == "ListItem" && !n.flag("disabled") && n.children.first().is_some_and(|c| c.string("style") == "heading")))
}

// Recheck the row against the worker's view as well as the window's.
// A callback id lasts only until the next render.
pub(crate) struct Target {
    pub(super) list: String,
    pub(super) virtual_rows: bool,
    pub(super) parent_source: (u32, u32),
    pub(super) nested: bool,
    pub(super) item: Key,
    pub(super) action: &'static str,
    pub(crate) after_press: Option<u64>,
}

fn members(list: &Node) -> impl Iterator<Item = &Node> {
    list.children.iter().filter_map(|child| match &*list.kind {
        "Rows" if available(child) => match child.children.as_slice() {
            [row] => Some(row),
            _ => None,
        },
        "ItemList" => Some(child),
        _ => None,
    })
}

pub(super) fn contains(list: &Node, n: &Node) -> bool {
    matches!(&*list.kind, "ItemList" | "Rows") && members(list).any(|row| std::ptr::eq(row, n))
}

pub(super) fn has_item(list: &Node, key: &Key, controls: bool) -> bool {
    members(list).any(|n| n.key == key.id && item(n) && n.children.iter().any(nested) == controls && Key::of(n) == *key)
}

impl Target {
    fn same_row(&self, n: &Node, view: &View) -> bool {
        if n.kind != "ListItem" || n.key != self.item.id || !available(n) || Key::of(n) != self.item || self.nested != n.children.iter().any(nested) {
            return false;
        }
        let Some(list) = view.walk().find(|row| row.key == self.list) else { return false };
        available(list) && (list.start, list.end) == self.parent_source && (list.kind == "Rows") == self.virtual_rows && contains(list, n)
    }

    pub(crate) fn retired(&self, view: &View) -> bool {
        self.after_press.is_some() && self.action == "double_press" && !view.walk().any(|n| self.same_row(n, view))
    }

    pub(crate) fn current(&self, n: &Node, view: &View) -> bool {
        n.callbacks.contains_key(self.action) && self.same_row(n, view)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Cursor {
    pub(super) index: usize,
    pub(super) key: Key,
}

#[derive(Debug)]
enum Slot {
    Item(Key),
    Heading,
    Skip,
}

#[derive(Debug, Default)]
pub(super) struct Slice {
    pub(super) total: usize,
    pub(super) mixed: bool,
    pub(super) virtual_rows: bool,
    first: usize,
    inactive: bool,
    slots: Vec<Slot>,
    selected: Option<Cursor>,
}

impl Slice {
    pub(super) fn read(list: &Node) -> Self {
        let virtual_rows = list.kind == "Rows";
        let first = if virtual_rows { list.children.first().map_or(0, |n| n.usize("row")) } else { 0 };
        let mut slice = Self { first, virtual_rows, slots: Vec::with_capacity(list.children.len()), ..Default::default() };
        for child in &list.children {
            let row = if virtual_rows {
                let [row] = child.children.as_slice() else {
                    if child.children.iter().any(nested) {
                        slice.mixed = true;
                        return slice;
                    }
                    slice.slots.push(Slot::Skip);
                    continue;
                };
                row
            } else {
                if !shown(child) {
                    continue;
                }
                child
            };
            let slot = if !shown(row) {
                Slot::Skip
            } else {
                slice.mixed = if row.kind == "ListItem" {
                    row.children.iter().any(nested) || (!item(row) && (!row.string("drag").is_empty() || row.callbacks.contains_key("choose") || row.callbacks.contains_key("drop")))
                } else {
                    nested(row)
                };
                if slice.mixed {
                    return slice;
                }
                if row.kind == "ListItem" && row.flag("inactive_row") && !row.flag("hidden") && !row.flag("secret") {
                    slice.inactive = true;
                }
                if item(row) {
                    let key = Key::of(row);
                    if row.flag("selected") && slice.selected.is_none() {
                        slice.selected = Some(Cursor { index: first + slice.slots.len(), key: key.clone() });
                    }
                    Slot::Item(key)
                } else if heading(row) {
                    Slot::Heading
                } else {
                    Slot::Skip
                }
            };
            slice.slots.push(slot);
        }
        slice.total = if virtual_rows { list.usize("count") } else { slice.slots.len() };
        slice
    }

    fn slot(&self, index: usize) -> Option<&Slot> {
        self.slots.get(index.checked_sub(self.first)?)
    }

    pub(super) fn key(&self, index: usize) -> Option<&Key> {
        if let Slot::Item(key) = self.slot(index)? { Some(key) } else { None }
    }

    pub(super) fn loaded(&self, index: usize) -> bool {
        self.slot(index).is_some()
    }

    pub(super) fn has_items(&self) -> bool {
        self.slots.iter().any(|s| matches!(s, Slot::Item(_)))
    }

    pub(super) fn partial(&self) -> bool {
        self.virtual_rows && self.slots.len() < self.total
    }

    // A disabled row keeps its role even though its callback is absent.
    // Later pages may still have actions. Pure text lists have no stop.
    pub(super) fn may_have_items(&self) -> bool {
        self.has_items() || self.inactive && self.partial()
    }

    pub(super) fn group(&self, row: usize) -> usize {
        for i in (self.first..row).rev() {
            match self.slot(i) {
                Some(Slot::Heading) => return i,
                Some(Slot::Skip) => {}
                _ => break,
            }
        }
        row
    }

    fn find(&self, wanted: Option<&Key>) -> Option<Cursor> {
        self.slots.iter().enumerate().find_map(|(i, slot)| match slot {
            Slot::Item(key) if wanted.is_none_or(|w| w.follows(key)) => Some(Cursor { index: self.first + i, key: key.clone() }),
            _ => None,
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum Pending {
    // No click or key can schedule an action to run when a slice arrives.
    Click(usize),
    Seek { row: usize, forward: bool, turn: Option<usize> },
}

impl Pending {
    fn index(self) -> usize {
        match self {
            Self::Click(row) | Self::Seek { row, .. } => row,
        }
    }
}

#[derive(Default)]
pub(super) struct Model {
    pub(super) slice: Slice,
    pub(super) cursor: Option<Cursor>,
    pub(super) keyboard: bool,
    selected: Option<Key>,
    bring: Option<usize>,
    pending: Option<Pending>,
    entry: Option<usize>,
    pub(super) pending_y: Option<f32>,
    requested: Vec<(u64, Key)>,
}

impl Model {
    pub(super) fn requested(&mut self, serial: u64, key: Key) {
        self.requested.push((serial, key));
    }

    pub(super) fn waiting(&self) -> Option<usize> {
        self.pending.map(Pending::index)
    }

    pub(super) fn at(&self) -> Option<usize> {
        self.waiting().or_else(|| self.cursor.as_ref().map(|r| r.index))
    }

    pub(super) fn replaced(&self) -> bool {
        self.pending.is_none() && self.cursor.as_ref().is_some_and(|old| self.slice.loaded(old.index) && self.slice.key(old.index) != Some(&old.key))
    }

    pub(super) fn active(&self) -> Option<&Cursor> {
        let cursor = self.cursor.as_ref()?;
        (self.pending.is_none() && self.slice.key(cursor.index) == Some(&cursor.key)).then_some(cursor)
    }

    pub(super) fn enter(&mut self) -> Option<usize> {
        if self.at().is_some() || !self.slice.partial() || !self.slice.may_have_items() {
            return None;
        }
        let start = self.bring.filter(|&i| self.slice.loaded(i)).unwrap_or(self.slice.first);
        let reveal = self.browse(start, true);
        self.entry = self.pending.map(|_| start);
        reveal
    }

    pub(super) fn cancel(&mut self) {
        self.entry = None;
        self.pending = None;
        self.pending_y = None;
    }

    pub(super) fn scrolled(&mut self, y: f32, scale: f32) -> bool {
        if self.pending.is_some() && self.pending_y.is_some_and(|expected| (y - expected).abs() > 0.5 / scale + 0.01) {
            self.cancel();
            return true;
        }
        false
    }

    pub(super) fn click(&mut self, index: usize) {
        self.keyboard = false;
        self.cancel();
        if let Some(key) = self.slice.key(index) {
            self.cursor = Some(Cursor { index, key: key.clone() });
        } else if index < self.slice.total && !self.slice.loaded(index) {
            self.pending = Some(Pending::Click(index));
        }
    }

    pub(super) fn browse(&mut self, index: usize, forward: bool) -> Option<usize> {
        self.keyboard = true;
        let index = index.min(self.slice.total.checked_sub(1)?);
        self.seek(index, forward, Some(index))
    }

    fn seek(&mut self, mut row: usize, mut forward: bool, mut turn: Option<usize>) -> Option<usize> {
        self.cancel();
        let next = |i: usize, ahead| if ahead { i.checked_add(1).filter(|&i| i < self.slice.total) } else { i.checked_sub(1) };
        loop {
            match self.slice.slot(row) {
                Some(Slot::Item(key)) => {
                    self.cursor = Some(Cursor { index: row, key: key.clone() });
                    return Some(row);
                }
                None => {
                    self.pending = Some(Pending::Seek { row, forward, turn });
                    return Some(row);
                }
                _ => {}
            }
            if let Some(i) = next(row, forward) {
                row = i;
            } else {
                // At the far end, search back from the requested position
                // once. This also skips a run of headings across slices.
                forward = !forward;
                row = next(turn.take()?, forward)?;
            }
        }
    }

    /// Return the position to reveal if the new frame moved the cursor.
    pub(super) fn publish(&mut self, slice: Slice, bring: Option<usize>, serial: u64, focused: bool) -> Option<usize> {
        let jump = bring.filter(|&i| Some(i) != self.bring && i < slice.total).filter(|&i| {
            // Sorting can change bring while keeping the same selected key.
            let Some(before) = self.bring.and_then(|old| self.slice.key(old)) else { return true };
            !slice.key(i).is_some_and(|item| item.follows(before))
        });
        self.bring = bring;
        let selected = slice.selected.as_ref().map(|r| &r.key);
        let ack = self.requested.iter().any(|(sent, k)| *sent == serial && (selected.is_some_and(|s| s.follows(k)) || jump.and_then(|i| slice.key(i)).is_some_and(|s| s.follows(k))));
        self.requested.retain(|(sent, _)| *sent > serial);
        // The selected item can enter a virtual slice for the first time
        // as the user pages through it. That isn't a new app selection.
        let changed = selected
            .is_some_and(|new| self.selected.as_ref().map_or_else(|| !focused || !slice.virtual_rows || self.slice.total == 0 || self.slice.find(Some(new)).is_some(), |old| !old.follows(new)));
        if selected.is_some() || !slice.virtual_rows {
            self.selected = selected.cloned();
        }
        self.slice = slice;
        if self.slice.total == 0 {
            self.cancel();
            self.cursor = None;
            self.selected = None;
            return None;
        }
        if !ack {
            if changed {
                self.cancel();
                self.cursor.clone_from(&self.slice.selected);
                return self.at();
            }
            if let Some(index) = jump {
                // Reveal the requested position without activating a new
                // job on the next Space. A sort can also move the old job.
                if self.pending.is_none()
                    && let Some(cursor) = &mut self.cursor
                {
                    if let Some(current) = self.slice.find(Some(&cursor.key)) {
                        *cursor = current;
                        return Some(index);
                    }
                    if self.slice.partial() {
                        cursor.index = cursor.index.min(self.slice.total - 1);
                        return Some(index);
                    }
                }
                // Respect bring immediately, but don't fetch further pages
                // of disabled entries before the user tabs into this list.
                if !focused && self.slice.partial() && self.slice.key(index).is_none() {
                    self.cancel();
                    self.cursor = None;
                    return Some(index);
                }
                return self.seek(index, true, Some(index));
            }
        }
        if let Some(waiting) = self.pending.take()
            && waiting.index() < self.slice.total
        {
            if !self.slice.loaded(waiting.index()) {
                self.pending = Some(waiting);
                return None;
            }
            match waiting {
                Pending::Click(i) => {
                    self.click(i);
                    return None;
                }
                Pending::Seek { row, forward, turn } => {
                    let start = self.entry.take();
                    let reveal = self.seek(row, forward, turn);
                    if self.pending.is_some() {
                        self.entry = start;
                    }
                    return reveal.or(start);
                }
            }
        }
        let Some(old) = &self.cursor else {
            // A refresh can supply the buffer around a disabled bring
            // target before Tab. Search from that position on entry.
            if !focused
                && self.slice.partial()
                && let Some(index) = self.bring.filter(|&i| i < self.slice.total)
            {
                self.cursor = self.slice.key(index).cloned().map(|key| Cursor { index, key });
            } else {
                self.cursor = self.slice.find(None);
            }
            return None;
        };
        if let Some(current) = self.slice.find(Some(&old.key)) {
            let moved = current.index != old.index;
            self.cursor = Some(current);
            return self.at().filter(|_| focused && moved);
        }
        // A different job in this slot can mean the old key moved to
        // another page. Keep the key for a later page or the next arrow.
        let index = old.index.min(self.slice.total - 1);
        if self.slice.partial() {
            self.cursor.as_mut().unwrap().index = index;
            return None;
        }
        self.cursor = None;
        let moved = self.seek(index, true, Some(index));
        if !focused && self.pending.is_some() {
            self.cancel();
            self.cursor = self.slice.find(None);
        }
        moved.filter(|_| focused)
    }
}

#[cfg(test)]
#[path = "model/tests.rs"]
mod tests;
