//! A list's selection and sort, for the kit's list views (its
//! `ColumnListView`, Tracker's icon view, Mail's conversations): the
//! selection every file manager has ([`ListState::click`],
//! [`ListState::move_to`] for the keyboard, [`ListState::band`] for a
//! selection band, select all, invert), the keyboard moved on alone and
//! a row added or taken away where it is ([`ListState::move_cursor`],
//! [`ListState::toggle_cursor`]: Windows' Ctrl with the arrows and Ctrl+
//! Space), and type to select ([`TypeSelect`]).

use std::{
    collections::{BTreeSet, HashSet},
    hash::Hash,
    time::Instant,
};

/// Rows whose keys were selected, in the new display order.
pub fn matching_rows<'a, K: Eq + Hash + ?Sized + 'a>(selected: impl IntoIterator<Item = &'a K>, rows: impl IntoIterator<Item = &'a K>) -> impl Iterator<Item = usize> {
    let selected: HashSet<_> = selected.into_iter().collect();
    rows.into_iter().enumerate().filter_map(move |(row, key)| selected.contains(key).then_some(row))
}

/// The modifiers a click or band starts with: ⌘ (Ctrl on a PC keyboard)
/// and ⇧.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mods {
    pub command: bool,
    pub shift: bool,
}

/// Selection and sort state the app keeps for a list (or a grid of
/// icons: rows are items in their order). Its methods are the selection
/// every file manager has: [`click`](Self::click),
/// [`move_to`](Self::move_to) for the keyboard, [`band`](Self::band) for
/// a selection band, [`select_all`](Self::select_all) and
/// [`invert`](Self::invert).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ListState {
    pub selected: BTreeSet<usize>,
    /// Where a ⇧ range starts: the row last clicked alone or with ⌘.
    pub anchor: Option<usize>,
    /// Where the keyboard is: the row last clicked or moved to, the far
    /// end of a ⇧ range ([`cursor`](Self::cursor)).
    pub cursor: Option<usize>,
    /// Sort column and ascending flag.
    pub sort: Option<(usize, bool)>,
    /// Whether more than one row may be selected.
    pub multiple: bool,
    /// The cursor was moved on alone ([`move_cursor`](Self::move_cursor)),
    /// so it may be on a row that isn't selected.
    pub roving: bool,
}

impl ListState {
    pub fn single(&self) -> Option<usize> {
        self.selected.iter().next().copied()
    }

    /// Follow the same items through a sort, filter or refresh. Return the new
    /// index of an old row, or None if it left the list. The keyboard cursor
    /// can be on an unselected item, and a Shift range can run either way.
    pub fn remap_rows(&mut self, mut position: impl FnMut(usize) -> Option<usize>) {
        let anchor = self.anchor.and_then(&mut position);
        let cursor = if self.cursor == self.anchor { anchor } else { self.cursor.and_then(&mut position) };
        // A single selection normally has both ends on the same row.
        // Ask for that item's new position only once.
        self.selected = self
            .selected
            .iter()
            .filter_map(|&row| {
                if self.anchor == Some(row) {
                    anchor
                } else if self.cursor == Some(row) {
                    cursor
                } else {
                    position(row)
                }
            })
            .collect();
        self.anchor = anchor;
        self.cursor = cursor;
        self.roving &= cursor.is_some();
    }

    /// `row` alone.
    pub fn select(&mut self, row: usize) {
        self.selected.clear();
        self.selected.insert(row);
        self.anchor = Some(row);
        self.cursor = Some(row);
        self.roving = false;
    }

    /// The row the keyboard moves on from: the last clicked or moved to,
    /// else the anchor (when the selection was set some other way).
    pub fn cursor(&self) -> Option<usize> {
        self.cursor.filter(|c| self.roving || self.selected.contains(c)).or(self.anchor)
    }

    /// The keyboard moved to `row` with the selection left as it is
    /// (Windows' Ctrl with an arrow): [`toggle_cursor`](Self::toggle_cursor)
    /// then adds it or takes it away. In a list of one row only, it is
    /// selected, as [`move_to`](Self::move_to) does.
    pub fn move_cursor(&mut self, row: usize) {
        if !self.multiple {
            self.select(row);
            return;
        }
        self.cursor = Some(row);
        self.roving = true;
    }

    /// The row the keyboard is on added to the selection, or taken from
    /// it (Ctrl+Space), and the anchor of the next ⇧ range; with nothing
    /// to be on, nothing.
    pub fn toggle_cursor(&mut self) {
        let Some(row) = self.cursor() else { return };
        if !self.multiple {
            self.select(row);
            return;
        }
        if !self.selected.remove(&row) {
            self.selected.insert(row);
        }
        self.anchor = Some(row);
        self.cursor = Some(row);
        self.roving = true;
    }

    /// A click on `row`: it alone; with ⌘ it added or taken away; with ⇧
    /// everything from the anchor to it (the anchor stays, so another ⇧
    /// click makes the range again from there); with ⌘⇧ that range added
    /// to what's selected.
    pub fn click(&mut self, row: usize, mods: Mods) {
        if !self.multiple || !(mods.command || mods.shift) {
            self.select(row);
        } else if mods.shift {
            let a = self.anchor.unwrap_or(row);
            let range = a.min(row)..=a.max(row);
            if mods.command {
                self.selected.extend(range);
            } else {
                self.selected = range.collect();
            }
            self.anchor = Some(a);
            self.cursor = Some(row);
            self.roving = false;
        } else {
            if !self.selected.remove(&row) {
                self.selected.insert(row);
            }
            self.anchor = Some(row);
            self.cursor = Some(row);
            self.roving = false;
        }
    }

    /// The keyboard moved to `row`: it alone, or with ⇧ (`extend`)
    /// everything from the anchor to it, so ⇧↓ grows a range and ⇧↑
    /// takes it back.
    pub fn move_to(&mut self, row: usize, extend: bool) {
        if extend && self.multiple {
            let a = self.anchor.or(self.cursor).unwrap_or(row);
            self.selected = (a.min(row)..=a.max(row)).collect();
            self.anchor = Some(a);
            self.cursor = Some(row);
            self.roving = false;
        } else {
            self.select(row);
        }
    }

    /// The row `d` on from the cursor among `rows`, kept to them; with no
    /// cursor, the first going forward and the last going back.
    pub fn step(&self, d: isize, rows: usize) -> Option<usize> {
        let last = rows.checked_sub(1)?;
        Some(match self.cursor() {
            Some(c) => (c as isize + d).clamp(0, last as isize) as usize,
            None if d < 0 => last,
            None => 0,
        })
    }

    /// Every one of `rows`.
    pub fn select_all(&mut self, rows: usize) {
        if self.multiple {
            self.selected = (0..rows).collect();
        }
    }

    /// Every one of `rows` that wasn't selected, and none that was.
    pub fn invert(&mut self, rows: usize) {
        if self.multiple {
            self.selected = (0..rows).filter(|r| !self.selected.contains(r)).collect();
        }
    }

    /// A selection band starting with `mods` held: only what it covers;
    /// with ⇧ that added to what's selected now; with ⌘ what it covers
    /// flipped, as in Finder.
    pub fn band(&self, mods: Mods) -> SelectionBand {
        let keep = self.multiple && (mods.command || mods.shift);
        SelectionBand { base: if keep { self.selected.clone() } else { BTreeSet::new() }, flip: self.multiple && mods.command }
    }
}

/// What was selected when a selection band started, and how what it
/// covers changes that ([`ListState::band`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SelectionBand {
    pub base: BTreeSet<usize>,
    pub flip: bool,
}

impl SelectionBand {
    /// The selection with the band over `rows`.
    pub fn over(&self, rows: impl IntoIterator<Item = usize>) -> BTreeSet<usize> {
        let mut out = self.base.clone();
        for r in rows {
            if !(self.flip && out.remove(&r)) {
                out.insert(r);
            }
        }
        out
    }
}

/// What's being typed to select: letters typed within a moment of each
/// other are the start of a name ([`type_match`]); a space starts
/// nothing (it's Quick Look's, a button's) but goes into a name being
/// typed.
#[derive(Debug, Clone, Default)]
pub struct TypeSelect {
    prefix: String,
    at: Option<Instant>,
}

impl TypeSelect {
    /// `typed` came: the row to go to, of `rows` named by `name`, from
    /// the row the keyboard is on.
    pub fn typed<'n>(&mut self, typed: &str, rows: usize, from: Option<usize>, name: impl Fn(usize) -> &'n str) -> Option<usize> {
        if !self.took(typed, rows, Instant::now()) {
            return None;
        }
        type_match(&self.prefix, rows, from, name)
    }

    /// [`Self::typed`] for rows that aren't in name order (a menu's
    /// items): only to a row whose name starts with what's typed. Where
    /// none does, nowhere (the next in name order is no place in a
    /// menu), and what was typed is let go: the name being typed stays
    /// as it was, so a slip is forgiven and a space that goes on with no
    /// name is the row's own key again. A miss puts back the letters
    /// and the time of the last letter taken, also when the pause had
    /// already ended that name: it comes back ended, and the next letter
    /// starts a new name either way.
    pub fn typed_start<'n>(&mut self, typed: &str, rows: usize, from: Option<usize>, name: impl Fn(usize) -> &'n str) -> Option<usize> {
        self.typed_start_at(Instant::now(), typed, rows, from, name)
    }

    /// [`Self::typed_start`] for a key that came at `now`.
    fn typed_start_at<'n>(&mut self, now: Instant, typed: &str, rows: usize, from: Option<usize>, name: impl Fn(usize) -> &'n str) -> Option<usize> {
        // Keep the whole state, not the name's length. After a pause
        // `took` starts the name again, so the old length is no position
        // in the new name: truncating to it cut the one-letter name "é"
        // inside the letter and panicked (2026-12-17).
        let before = self.clone();
        let to = if self.took(typed, rows, now) { type_start(&self.prefix, rows, from, name) } else { None };
        if to.is_none() {
            *self = before;
        }
        to
    }

    /// `typed`, which came at `now`, joined to the name being typed
    /// (begun again after a pause). False where there's nothing to look
    /// for.
    fn took(&mut self, typed: &str, rows: usize, now: Instant) -> bool {
        if self.at.is_none_or(|at| now.duration_since(at).as_secs_f64() > TYPE_SELECT_PAUSE) {
            self.prefix.clear();
        }
        let typed = if self.prefix.is_empty() { typed.trim_start() } else { typed };
        if typed.is_empty() || rows == 0 {
            return false;
        }
        self.prefix.push_str(&typed.to_lowercase());
        self.at = Some(now);
        true
    }

    /// A name is being typed (a space now is part of it).
    pub fn typing(&self) -> bool {
        self.at.is_some_and(|at| at.elapsed().as_secs_f64() <= TYPE_SELECT_PAUSE)
    }
}

/// The row typing `prefix` (lower case) goes to ([`TypeSelect`]):
/// the first whose name starts so, else (the same letter typed again and
/// again) the next starting with it after `from`, else the first after
/// it in name order, as Finder does.
pub fn type_match<'n>(prefix: &str, rows: usize, from: Option<usize>, name: impl Fn(usize) -> &'n str) -> Option<usize> {
    let lower = |i: usize| name(i).to_lowercase();
    type_start(prefix, rows, from, &name).or_else(|| (0..rows).filter(|&i| lower(i).as_str() > prefix).min_by_key(|&i| lower(i)))
}

/// The row whose name starts with `prefix` (lower case): the first that
/// does, else (the same letter typed again and again) the next starting
/// with that letter after `from`.
fn type_start<'n>(prefix: &str, rows: usize, from: Option<usize>, name: impl Fn(usize) -> &'n str) -> Option<usize> {
    let lower = |i: usize| name(i).to_lowercase();
    let mut chars = prefix.chars();
    let first = chars.next()?;
    let repeated = prefix.chars().count() > 1 && chars.all(|c| c == first);
    if let Some(i) = (0..rows).find(|&i| lower(i).starts_with(prefix)) {
        return Some(i);
    }
    if repeated {
        let starts: Vec<usize> = (0..rows).filter(|&i| lower(i).starts_with(first)).collect();
        if !starts.is_empty() {
            let next = from.and_then(|f| starts.iter().find(|&&i| i > f)).unwrap_or(&starts[0]);
            return Some(*next);
        }
    }
    None
}

/// How long a pause ends what's typed to select (seconds).
pub const TYPE_SELECT_PAUSE: f64 = 0.9;

#[cfg(test)]
mod tests {
    use super::{ListState, Mods, TYPE_SELECT_PAUSE, TypeSelect, matching_rows, type_match};
    use std::collections::BTreeSet;
    use std::time::{Duration, Instant};

    fn list(selected: &[usize]) -> ListState {
        let mut l = ListState { multiple: true, ..Default::default() };
        l.selected = selected.iter().copied().collect();
        l
    }

    fn set(rows: &[usize]) -> BTreeSet<usize> {
        rows.iter().copied().collect()
    }

    const NONE: Mods = Mods { command: false, shift: false };
    const SHIFT: Mods = Mods { command: false, shift: true };
    const CMD: Mods = Mods { command: true, shift: false };
    const BOTH: Mods = Mods { command: true, shift: true };

    #[test]
    fn restoring_many_rows_indexes_the_selection_once() {
        use std::{
            cell::Cell,
            hash::{Hash, Hasher},
        };

        struct Key<'a> {
            index: usize,
            hashes: &'a Cell<usize>,
            comparisons: &'a Cell<usize>,
        }
        impl PartialEq for Key<'_> {
            fn eq(&self, other: &Self) -> bool {
                self.comparisons.set(self.comparisons.get() + 1);
                self.index == other.index
            }
        }
        impl Eq for Key<'_> {}
        impl Hash for Key<'_> {
            fn hash<H: Hasher>(&self, hasher: &mut H) {
                self.hashes.set(self.hashes.get() + 1);
                self.index.hash(hasher);
            }
        }

        const ROWS: usize = 4096;
        let (hashes, comparisons, visits) = (Cell::new(0), Cell::new(0), Cell::new(0));
        let keys: Vec<_> = (0..ROWS).map(|index| Key { index, hashes: &hashes, comparisons: &comparisons }).collect();
        let rows = keys.iter().rev().inspect(|_| visits.set(visits.get() + 1));
        assert!(matching_rows(&keys, rows).eq(0..ROWS));
        assert_eq!(visits.get(), ROWS);
        assert_eq!(hashes.get(), ROWS * 2);
        // A single bucket would still hash each key twice.
        assert!(comparisons.get() <= ROWS * 4, "{} key comparisons restoring {ROWS} selected rows", comparisons.get());
    }

    #[test]
    fn selection_clicks() {
        let mut l = list(&[]);
        l.click(3, NONE);
        assert_eq!(l.selected, set(&[3]));
        // ⇧: from the anchor, again from the same anchor.
        l.click(6, SHIFT);
        assert_eq!(l.selected, set(&[3, 4, 5, 6]));
        l.click(1, SHIFT);
        assert_eq!(l.selected, set(&[1, 2, 3]));
        assert_eq!((l.anchor, l.cursor()), (Some(3), Some(1)));
        // ⌘ adds one, and is the anchor for the next ⌘⇧ range, added.
        l.click(8, CMD);
        assert_eq!(l.selected, set(&[1, 2, 3, 8]));
        l.click(10, BOTH);
        assert_eq!(l.selected, set(&[1, 2, 3, 8, 9, 10]));
        // ⌘ takes one away.
        l.click(2, CMD);
        assert_eq!(l.selected, set(&[1, 3, 8, 9, 10]));
        // One row only: modifiers don't add.
        let mut one = ListState::default();
        one.click(2, NONE);
        one.click(5, SHIFT);
        assert_eq!(one.selected, set(&[5]));
    }

    #[test]
    fn selection_keys() {
        let mut l = list(&[]);
        // Nothing selected: down to the first, up to the last.
        assert_eq!((l.step(1, 10), l.step(-1, 10), l.step(1, 0)), (Some(0), Some(9), None));
        l.select(4);
        // ⇧↓ grows from the anchor, ⇧↑ takes it back and past.
        l.move_to(l.step(1, 10).unwrap(), true);
        l.move_to(l.step(1, 10).unwrap(), true);
        assert_eq!(l.selected, set(&[4, 5, 6]));
        for _ in 0..3 {
            l.move_to(l.step(-1, 10).unwrap(), true);
        }
        assert_eq!(l.selected, set(&[3, 4]));
        // A plain arrow: one, from where the keyboard was.
        l.move_to(l.step(-1, 10).unwrap(), false);
        assert_eq!(l.selected, set(&[2]));
        // Set in code (the anchor alone): moves on from that.
        l.selected = set(&[7]);
        l.anchor = Some(7);
        assert_eq!(l.step(1, 10), Some(8));
        l.select_all(10);
        assert_eq!(l.selected.len(), 10);
        l.selected = set(&[0, 2]);
        l.invert(4);
        assert_eq!(l.selected, set(&[1, 3]));
    }

    /// Windows' Ctrl with the arrows moves the keyboard alone, and Ctrl+
    /// Space picks rows apart from each other where it goes; ⇧ then
    /// ranges from the last picked.
    #[test]
    fn selection_by_the_cursor() {
        let mut l = list(&[]);
        l.select(2);
        l.move_cursor(l.step(1, 10).unwrap());
        l.move_cursor(l.step(1, 10).unwrap());
        assert_eq!((l.selected.clone(), l.cursor()), (set(&[2]), Some(4)));
        l.toggle_cursor();
        assert_eq!(l.selected, set(&[2, 4]));
        // Moved on again from the row picked, and that one taken away.
        l.move_cursor(l.step(-2, 10).unwrap());
        l.toggle_cursor();
        assert_eq!(l.selected, set(&[4]));
        l.move_to(l.step(2, 10).unwrap(), true);
        assert_eq!(l.selected, set(&[2, 3, 4]));
        // A plain arrow: one again, from where the keyboard was.
        l.move_to(l.step(1, 10).unwrap(), false);
        assert_eq!((l.selected.clone(), l.roving), (set(&[5]), false));
        // One row only: the keyboard's row is it.
        let mut one = ListState::default();
        one.select(1);
        one.move_cursor(3);
        assert_eq!(one.selected, set(&[3]));
    }

    #[test]
    fn remapping_preserves_both_ends_of_a_reversed_range() {
        let mut rows = list(&[]);
        rows.select(2);
        rows.move_to(1, true);
        rows.remap_rows(|i| Some(3 - i));
        assert_eq!((rows.anchor, rows.cursor()), (Some(1), Some(2)));
        rows.move_to(3, true);
        assert_eq!(rows.selected, set(&[1, 2, 3]));
    }

    #[test]
    fn remapping_tracks_an_unselected_cursor_until_its_item_disappears() {
        let mut rows = list(&[]);
        rows.select(0);
        rows.move_cursor(2);
        rows.remap_rows(|i| [Some(1), None, Some(0)][i]);
        assert_eq!((rows.anchor, rows.cursor()), (Some(1), Some(0)));
        assert_eq!(rows.selected, set(&[1]));
        rows.remap_rows(|i| i.checked_sub(1));
        assert!(!rows.roving);
        assert_eq!((rows.anchor, rows.cursor()), (Some(0), Some(0)));
        rows.remap_rows(|_| None);
        assert_eq!((rows.anchor, rows.cursor()), (None, None));
        assert!(rows.selected.is_empty());
    }

    #[test]
    fn selection_bands() {
        let l = list(&[1, 2]);
        assert_eq!(l.band(NONE).over([2, 3]), set(&[2, 3]));
        assert_eq!(l.band(SHIFT).over([2, 3]), set(&[1, 2, 3]));
        assert_eq!(l.band(CMD).over([2, 3]), set(&[1, 3]));
    }

    #[test]
    fn typing_selects() {
        let names = ["Apple", "apricot", "Banana", "berry", "Cherry", "Date"];
        let m = |p: &str, from: Option<usize>| type_match(p, names.len(), from, |i| names[i]);
        assert_eq!(m("ap", None), Some(0));
        assert_eq!(m("apr", None), Some(1));
        assert_eq!(m("be", None), Some(3));
        // None starts so: the first after it.
        assert_eq!(m("bz", None), Some(4));
        assert_eq!(m("zz", None), None);
        // One letter again and again: through the names starting with it.
        assert_eq!(m("bb", Some(2)), Some(3));
        assert_eq!(m("bbb", Some(3)), Some(2));
    }

    /// A menu's items, in the order a menu has them, and keys typed in
    /// it at the times given (seconds from the first).
    struct Typed {
        typing: TypeSelect,
        began: Instant,
    }

    const ITEMS: [&str; 4] = ["Close", "Save", "Select All", "Send"];

    impl Typed {
        fn new() -> Self {
            Typed { typing: TypeSelect::default(), began: Instant::now() }
        }

        fn key(&mut self, typed: &str, at: f64) -> Option<&'static str> {
            let now = self.began + Duration::from_secs_f64(at);
            self.typing.typed_start_at(now, typed, ITEMS.len(), None, |i| ITEMS[i]).map(|i| ITEMS[i])
        }
    }

    #[test]
    fn a_letter_no_menu_item_starts_with_leaves_the_name_as_it_was() {
        let (soon, later) = (TYPE_SELECT_PAUSE / 3.0, TYPE_SELECT_PAUSE * 2.0);

        // An accented letter after the pause. The name before it is one
        // byte long and the letter is two: cut back to the old length,
        // the new name was cut inside the letter and the menu's app
        // went down.
        let mut menu = Typed::new();
        assert_eq!(menu.key("s", 0.0), Some("Save"));
        assert_eq!(menu.key("é", later), None);
        assert_eq!(menu.key("c", later + soon), Some("Close"), "the next letter starts a name");

        // The same with a two letter name before the pause and a letter
        // of three bytes after it.
        let mut menu = Typed::new();
        assert_eq!(menu.key("s", 0.0), Some("Save"));
        assert_eq!(menu.key("e", soon), Some("Select All"));
        assert_eq!(menu.key("日", later), None);
        assert_eq!(menu.key("c", later + soon), Some("Close"));

        // Inside the pause the slip is forgiven: the name goes on from
        // the letters that were taken.
        let mut menu = Typed::new();
        assert_eq!(menu.key("s", 0.0), Some("Save"));
        assert_eq!(menu.key("é", soon), None);
        assert_eq!(menu.key("e", soon * 2.0), Some("Select All"), "s, a slip, then e is the name se");

        // Two letters in one key, the second accented, miss as one.
        let mut menu = Typed::new();
        assert_eq!(menu.key("s", 0.0), Some("Save"));
        assert_eq!(menu.key("xé", soon), None);
        assert_eq!(menu.key("en", soon * 2.0), Some("Send"));

        // A slip doesn't keep the name going: the pause is counted from
        // the last letter taken.
        let mut menu = Typed::new();
        assert_eq!(menu.key("s", 0.0), Some("Save"));
        assert_eq!(menu.key("é", soon * 2.0), None);
        assert_eq!(menu.key("e", soon * 4.0), None, "over a pause since s, so e starts a name no item has");
    }
}
