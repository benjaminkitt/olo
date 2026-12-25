//! Where what stood at a place in a pin's view stands once the pin has changed, for what is kept
//! by its place there: the fold of a list with no id, or of anything in a grid's cell.
//!
//! A block goes with what it is: the same block, else the one of its kind and id. Of several the
//! same it is the one under its heading still, headings the same each paired in their order; else
//! the one beside what stayed beside it, after it before one before it; or, where what is under
//! its heading now is like it, that one, however many the same are elsewhere. Else it is the one
//! that has words of its own that no other has, all of them paired so that they keep the most,
//! else the one where it stood. What is looked at is the view outside its grids' cells, and of a
//! grid the rows a place asked about is in, so a row is only ever its own grid's.

use std::borrow::Cow;
use std::cell::{Cell, OnceCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::rc::Rc;

use serde_json::Value;

use super::outline::Fold;
use super::{CELL_BLOCKS, DEEPEST, GRID_COLUMNS, GRID_ROWS, is_id, kind_of, lookup, path_alone, said};

/// A pin's view and data as they were and as they are now.
pub struct Moved<'a> {
    view: Rc<Part<'a>>,
    /// Each grid asked about, by its place as it was: which of its rows now each then is.
    rows: HashMap<Vec<usize>, Vec<Option<usize>>>,
    /// The blocks in each row asked about, by its place as it was: none where the row is gone.
    cells: HashMap<Vec<usize>, Option<Rc<Part<'a>>>>,
    /// How many times [`most_kept`] has looked at what two would keep, in all of these.
    looks: Cell<usize>,
}

impl<'a> Moved<'a> {
    /// `was` and `now`: each a view and the data it reads.
    pub fn new(was: (&'a Value, &'a Value), now: (&'a Value, &'a Value)) -> Moved<'a> {
        let looks = Cell::new(0);
        Moved { view: Rc::new(Part::of(Side::view(was), Side::view(now), &[Some(0)], &looks)), rows: HashMap::new(), cells: HashMap::new(), looks }
    }

    /// Where the block that was at `path` is now: none where it is gone.
    pub fn to(&mut self, path: &[usize]) -> Option<Vec<usize>> {
        let mut part = self.view.clone();
        loop {
            let at = part.was.over(path)?;
            let (was, now) = (&part.was.blocks[at], &part.now.blocks[part.to[at]?]);
            let Some(&row) = path.get(was.path.len()) else { return Some(now.path.clone()) };
            // (Below it is a row of a grid: looked for among that grid's.)
            let key = &path[..=was.path.len()];
            if !self.cells.contains_key(key) {
                let (from, to) = (rows_of(was.block, part.was.data), rows_of(now.block, part.now.data));
                let rows = self.rows.entry(was.path.clone()).or_insert_with(|| items_to(from, to, false, &self.looks));
                let row = rows.get(row).copied().flatten().map(|to_row| {
                    let side = |of: &Side<'a>, block: &At<'a>, rows: &'a [Value], row: usize| Side::row(block, row, &rows[row], cells_data(block.block, of.data));
                    let columns = items_to(columns_of(was.block), columns_of(now.block), true, &self.looks);
                    Rc::new(Part::of(side(&part.was, was, from, row), side(&part.now, now, to, to_row), &columns, &self.looks))
                });
                self.cells.insert(key.to_vec(), row);
            }
            part = self.cells[key].clone()?;
        }
    }
}

/// What folds at `path` in a pin's `view`, with its `data`.
pub fn fold_at(view: &Value, data: &Value, path: &[usize]) -> Option<Fold> {
    let (mut block, mut data, mut rest, mut cell) = (view, Some(data), path, false);
    while let Some((&at, below)) = rest.split_first() {
        if kind_of(block) == "grid" {
            let &[column, nth, ref below @ ..] = below else { return None };
            let row = rows_of(block, data).get(at)?;
            let held = held_in(cells_of(row).1.get(column).filter(|_| column < across(block))?);
            (block, data, rest, cell) = (held.get(nth)?, cells_data(block, data), below, true);
        } else {
            (block, rest) = (children(block).get(at)?, below);
        }
    }
    Fold::of(block, path, cell)
}

/// The view outside its grids' cells, or one row of a grid: as it was, as it is, and which of
/// its blocks now (`now.blocks`) each one then (`was.blocks`) is.
struct Part<'a> {
    was: Side<'a>,
    now: Side<'a>,
    to: Vec<Option<usize>>,
}

impl<'a> Part<'a> {
    /// `lists`: which of `now.lists` each of `was.lists` is.
    fn of(was: Side<'a>, now: Side<'a>, lists: &[Option<usize>], looks: &Cell<usize>) -> Part<'a> {
        let mut pairs = Pairs::new(&was, &now, |block| id(block).map(Cow::from), looks);
        for (from, to) in was.lists.iter().zip(lists) {
            if let Some(to) = to.and_then(|to| now.lists.get(to)) {
                pairs.siblings(from, to);
            }
        }
        // (Then what went from the blocks it stood in, wherever it is, before what only folds is
        // looked for where it stood.)
        let all = |of: &Side| (0..of.blocks.len()).filter(|&at| holds(of.blocks[at].block) || folds(of.blocks[at].block)).collect::<Vec<_>>();
        let (from, to) = (all(&was), all(&now));
        pairs.alike(&from, &to, ONE, Some);
        pairs.alike(&from, &to, NO_FEWER, Some);
        pairs.named(&from, &to);
        let lists = std::mem::take(&mut pairs.lists);
        for (from, to) in &lists {
            pairs.beside(from, to, folds);
            pairs.by_words(from, to, folds, false);
        }
        pairs.by_words(&from, &to, folds, true);
        for (from, to) in lists {
            pairs.by_place(from, to, folds, false);
        }
        let to = pairs.to;
        Part { was, now, to }
    }
}

struct Side<'a> {
    data: Option<&'a Value>,
    /// How much of each block's path is the row's.
    row: usize,
    blocks: Vec<At<'a>>,
    /// Those nothing here holds: the view, or each of the row's cells' own.
    lists: Vec<Vec<usize>>,
}

struct At<'a> {
    block: &'a Value,
    path: Vec<usize>,
    held: Vec<usize>,
    /// Its words, once they were asked for: read once, however many it is compared with.
    words: OnceCell<Words<'a>>,
}

impl<'a> At<'a> {
    fn new(block: &'a Value, path: Vec<usize>) -> At<'a> {
        At { block, path, held: Vec::new(), words: OnceCell::new() }
    }

    fn words(&self) -> &Words<'a> {
        self.words.get_or_init(|| Words::of(self.block))
    }
}

impl<'a> Side<'a> {
    fn view((view, data): (&'a Value, &'a Value)) -> Side<'a> {
        let mut side = Side { data: Some(data), row: 0, blocks: Vec::new(), lists: Vec::new() };
        side.add(view, Vec::new());
        side.lists.push(vec![0]);
        side
    }

    /// A grid's rows or its columns themselves, side by side.
    fn items(items: &'a [Value]) -> Side<'a> {
        let blocks = items.iter().enumerate().map(|(nth, block)| At::new(block, vec![nth])).collect();
        Side { data: None, row: 0, blocks, lists: vec![(0..items.len()).collect()] }
    }

    /// Row `nth` (`row`) of `grid`, its cells read with `data`.
    fn row(grid: &At<'a>, nth: usize, row: &'a Value, data: Option<&'a Value>) -> Side<'a> {
        let place = [grid.path.as_slice(), &[nth]].concat();
        let mut side = Side { data, row: place.len(), blocks: Vec::new(), lists: Vec::new() };
        for (column, cell) in cells_of(row).1.iter().take(across(grid.block)).enumerate() {
            let held = held_in(cell).iter().enumerate().map(|(i, block)| side.add(block, [place.as_slice(), &[column, i]].concat())).collect();
            side.lists.push(held);
        }
        side
    }

    fn add(&mut self, block: &'a Value, path: Vec<usize>) -> usize {
        let at = self.blocks.len();
        self.blocks.push(At::new(block, path.clone()));
        // (As deep as is drawn, wherever that is counted from: a cell's place is two steps.)
        if path.len() - self.row < DEEPEST + 2 {
            self.blocks[at].held = children(block).iter().enumerate().map(|(i, child)| self.add(child, [path.as_slice(), &[i]].concat())).collect();
        }
        at
    }

    /// Whether the one at `place` of `all` (blocks side by side) is a heading, of what is after
    /// it: nothing in it folds, and what is before it has what does.
    fn begins(&self, all: &[usize], place: usize) -> bool {
        let folded = |place: usize| self.blocks[all[place]].words().folded();
        place > 0 && !folded(place) && folded(place - 1)
    }

    /// The block at `path`, else the grid a row of which that is in.
    fn over(&self, path: &[usize]) -> Option<usize> {
        let (mut at, mut rest) = match path.get(self.row..)? {
            rest if self.row == 0 => (0, rest),
            [column, i, rest @ ..] => (*self.lists.get(*column)?.get(*i)?, rest),
            _ => return None,
        };
        while let Some((&i, below)) = rest.split_first().filter(|_| kind_of(self.blocks[at].block) != "grid") {
            (at, rest) = (*self.blocks[at].held.get(i)?, below);
        }
        Some(at)
    }
}

/// The blocks of a [`Part`] as they are paired: `to` and `taken` by their places in `was.blocks`
/// and `now.blocks`.
struct Pairs<'s, 'a> {
    was: &'s Side<'a>,
    now: &'s Side<'a>,
    /// What each is called, where it says: a block's id, a row's key.
    name: fn(&'a Value) -> Option<Cow<'a, str>>,
    to: Vec<Option<usize>>,
    taken: Vec<bool>,
    /// The blocks side by side, then and now, of each two that hold them; and by their places in
    /// `was.blocks`, those of each one.
    lists: Vec<(&'s [usize], &'s [usize])>,
    among: Vec<Option<(&'s [usize], &'s [usize])>>,
    /// What each is still by where it stood under its heading ([`Pairs::still_under`]), and
    /// whether it is left to what is under that now ([`Pairs::alike`]).
    stands: Vec<Option<usize>>,
    changed: Vec<bool>,
    /// [`Moved::looks`].
    looks: &'s Cell<usize>,
}

impl<'s, 'a> Pairs<'s, 'a> {
    fn new(was: &'s Side<'a>, now: &'s Side<'a>, name: fn(&'a Value) -> Option<Cow<'a, str>>, looks: &'s Cell<usize>) -> Pairs<'s, 'a> {
        let were = was.blocks.len();
        Pairs { was, now, name, to: vec![None; were], taken: vec![false; now.blocks.len()], lists: Vec::new(), among: vec![None; were], stands: vec![None; were], changed: vec![false; were], looks }
    }

    /// `was` is `now`, where neither is another, and so is what they hold.
    fn pair(&mut self, was: usize, now: usize) {
        if self.to[was].is_some() || self.taken[now] {
            return;
        }
        (self.to[was], self.taken[now]) = (Some(now), true);
        let (from, to) = (self.was, self.now);
        self.siblings(&from.blocks[was].held, &to.blocks[now].held);
    }

    /// The blocks `was` side by side are among those that are there `now`. (What only folds is
    /// left till all that is the same has been found, wherever that went.)
    fn siblings(&mut self, was: &'s [usize], now: &'s [usize]) {
        if was.is_empty() || now.is_empty() {
            return;
        }
        for &at in was {
            self.among[at] = Some((was, now));
        }
        self.named(was, now);
        self.alike(was, now, ONE, Some);
        self.headings(was, now);
        self.alike(was, now, AS_MANY, Some);
        self.beside(was, now, holds);
        self.by_words(was, now, holds, false);
        self.by_place(was, now, holds, false);
        self.lists.push((was, now));
    }

    /// The headings (those with nothing in them that folds) of what there were and are as many of;
    /// then what is the same under each one that stayed, or next to it. Before the rest, which
    /// each is under.
    fn headings(&mut self, was: &[usize], now: &[usize]) {
        if was.iter().all(|&at| self.to[at].is_some()) {
            return;
        }
        let headings = |of: &Side, all: &[usize]| all.iter().copied().filter(|&at| !of.blocks[at].words().folded()).collect::<Vec<_>>();
        self.alike(&headings(self.was, was), &headings(self.now, now), AS_MANY, Some);
        self.still_under(was, now);
        self.beside(was, now, |_| false);
    }

    /// Under each heading that stayed, what is there still, in its order, whatever else is there
    /// now. Then what each of the rest is there if it was written anew: what is like it right
    /// after the one before it, or where that would be.
    fn still_under(&mut self, was: &[usize], now: &[usize]) {
        let (from, to) = (self.was, self.now);
        // (Which heading's each is, by how many begin before it.)
        let headed = |of: &Side, all: &[usize]| {
            let mut nth = 0;
            let each = (0..all.len()).map(|place| {
                nth += usize::from(of.begins(all, place));
                nth
            });
            each.collect::<Vec<_>>()
        };
        let (then, there) = (headed(from, was), headed(to, now));
        let mut places: HashMap<usize, usize> = HashMap::new();
        let mut free: HashMap<(usize, &Value), VecDeque<usize>> = HashMap::new();
        for (place, (&at, &heading)) in now.iter().zip(&there).enumerate() {
            places.insert(at, place);
            if !self.taken[at] {
                free.entry((heading, to.blocks[at].block)).or_default().push_back(at);
            }
        }
        let mut is: HashMap<usize, usize> = HashMap::new();
        for (&at, &heading) in was.iter().zip(&then).filter(|&(&at, _)| !from.blocks[at].words().folded()) {
            is.extend(self.to[at].and_then(|at| places.get(&at)).map(|&place| (heading, there[place])));
        }
        for (&at, heading) in was.iter().zip(&then) {
            if self.to[at].is_none()
                && let Some(&heading) = is.get(heading)
                && let Some(same) = free.get_mut(&(heading, from.blocks[at].block)).and_then(VecDeque::pop_front)
            {
                self.pair(at, same);
            }
        }
        // (By heading, the place there of the next one.)
        let mut next: HashMap<usize, usize> = HashMap::new();
        for (&at, heading) in was.iter().zip(&then) {
            let Some(&heading) = is.get(heading) else { continue };
            let next = next.entry(heading).or_insert_with(|| there.partition_point(|&other| other < heading));
            if let Some(&place) = self.to[at].and_then(|at| places.get(&at)).filter(|&&place| there[place] == heading) {
                *next = place + 1;
            } else if there.get(*next) == Some(&heading) && !self.taken[now[*next]] && self.like(at, now[*next]) {
                self.stands[at] = Some(now[*next]);
                *next += 1;
            }
        }
    }

    /// Those of a kind and a name, in their order.
    fn named(&mut self, was: &[usize], now: &[usize]) {
        let name = self.name;
        self.alike(was, now, ANY, |block| name(block).map(|name| (kind(block), name)));
    }

    /// Whether one of those that were, and one that is, neither with a name, are of a kind, with at
    /// least half of its words.
    fn like(&self, was: usize, now: usize) -> bool {
        let (one, other) = (&self.was.blocks[was], &self.now.blocks[now]);
        kind(one.block) == kind(other.block) && (self.name)(one.block).or((self.name)(other.block)).is_none() && one.words().mostly(other.words())
    }

    /// What `was` is by where it was: of those like it right after the one it was after, as under
    /// its heading (or first, as it was), that are no other's, the same one, else the first; else
    /// what it is still by where it stood there. None where it is a heading itself.
    fn under(&self, was: usize) -> Option<usize> {
        self.after(was).or(self.stands[was].filter(|&at| !self.taken[at]))
    }

    fn after(&self, was: usize) -> Option<usize> {
        let (then, now) = self.among[was]?;
        let first = match *self.was.blocks[was].path.last()? {
            0 => 0,
            nth if self.was.begins(then, nth) => return None,
            nth => {
                let over = self.to[then[nth - 1]]?;
                let place = *self.now.blocks[over].path.last()?;
                (now.get(place) == Some(&over)).then_some(place + 1)?
            }
        };
        let mut there = now[first..].iter().copied().take_while(|&at| !self.taken[at] && self.like(was, at)).peekable();
        let next = there.peek().copied();
        there.find(|&at| self.now.blocks[at].block == self.was.blocks[was].block).or(next)
    }

    /// Those alike in what `of` says of them (as they were: all of them), in their order: of
    /// what there were and are as `many` of. One of several the same is the one under its heading
    /// now, else is left to what is like it there: the rest are other headings'.
    fn alike<K: std::hash::Hash + Eq>(&mut self, was: &[usize], now: &[usize], many: fn(usize, usize) -> bool, of: impl Fn(&'a Value) -> Option<K>) {
        /// How many there were and are; how many of those that were are to be paired, with which.
        #[derive(Default)]
        struct Alike {
            were: usize,
            are: usize,
            left: usize,
            free: VecDeque<usize>,
        }
        let (from, to) = (self.was, self.now);
        let mut left: Vec<usize> = was.iter().copied().filter(|&at| self.to[at].is_none()).collect();
        if left.is_empty() {
            return;
        }
        // (Each with the same one under its heading.)
        let mut under_its_own: Vec<(usize, usize)> = Vec::new();
        let mut there: HashMap<K, Alike> = HashMap::new();
        for key in was.iter().filter_map(|&at| of(from.blocks[at].block)) {
            there.entry(key).or_default().were += 1;
        }
        for &at in now {
            if let Some(alike) = of(to.blocks[at].block).and_then(|key| there.get_mut(&key)) {
                alike.are += 1;
                alike.free.extend((!self.taken[at]).then_some(at));
            }
        }
        left.retain(|&at| {
            let block = from.blocks[at].block;
            let Some(alike) = of(block).and_then(|key| there.get_mut(&key)).filter(|alike| !alike.free.is_empty()) else { return false };
            let under = if (alike.were, alike.are) == (1, 1) { None } else { self.under(at) };
            self.changed[at] = under.is_some_and(|under| to.blocks[under].block != block);
            under_its_own.extend(under.filter(|_| !self.changed[at]).map(|under| (at, under)));
            alike.left += usize::from(!self.changed[at]);
            !self.changed[at]
        });
        there.retain(|_, alike| many(alike.left, alike.free.len()));
        for (at, under) in under_its_own {
            if of(from.blocks[at].block).is_some_and(|key| there.contains_key(&key)) {
                self.pair(at, under);
            }
        }
        for at in left {
            let block = from.blocks[at].block;
            let Some(alike) = of(block).and_then(|key| there.get_mut(&key)) else { continue };
            // (What it is under may be paired by now: one of these, in its turn.)
            if (alike.were, alike.are) != (1, 1)
                && self.to[at].is_none()
                && let Some(under) = self.under(at)
            {
                self.changed[at] = to.blocks[under].block != block;
                if self.changed[at] {
                    continue;
                }
                self.pair(at, under);
            }
            while self.to[at].is_none()
                && let Some(now) = alike.free.pop_front()
            {
                self.pair(at, now);
            }
        }
    }

    /// Those next to one that stayed, and so on from them: the same block, or one that `which` is
    /// of, with no name and at least half its words. Those after each one first, as what is under
    /// a heading: one before it may be another's, and is left to that where what is after it now
    /// is like it.
    fn beside(&mut self, was: &[usize], now: &[usize], which: fn(&Value) -> bool) {
        let (from, to) = (self.was, self.now);
        let places: HashMap<usize, usize> = now.iter().enumerate().map(|(place, &at)| (at, place)).collect();
        let stayed: Vec<(usize, usize)> = was.iter().enumerate().filter_map(|(place, &at)| Some((place, *places.get(&self.to[at]?)?))).collect();
        for step in [1, -1] {
            for &(stood, stands) in &stayed {
                let (mut then, mut there) = (stood, stands);
                while let (Some(a), Some(b)) = (then.checked_add_signed(step), there.checked_add_signed(step))
                    && let (Some(&one), Some(&other)) = (was.get(a), now.get(b))
                    && self.to[one].is_none()
                    && !self.taken[other]
                {
                    let (block, other_block) = (from.blocks[one].block, to.blocks[other].block);
                    if block != other_block && !(which(block) && which(other_block) && self.like(one, other)) {
                        break;
                    }
                    if step < 0 && self.under(one).is_some_and(|under| under != other) {
                        break;
                    }
                    self.pair(one, other);
                    (then, there) = (a, b);
                }
            }
        }
    }

    /// Those that `which` is of, with no name: each with one that has words that it alone had and
    /// that one alone has (`mostly`: and at least half of its words), so that together they keep
    /// the most of them ([`most_kept`]).
    fn by_words(&mut self, was: &[usize], now: &[usize], which: fn(&Value) -> bool, mostly: bool) {
        let (from, to, name) = (self.was, self.now, self.name);
        let free = |block: &'a Value| which(block) && name(block).is_none();
        if !was.iter().any(|&at| self.to[at].is_none() && free(from.blocks[at].block)) || !now.iter().any(|&at| !self.taken[at] && free(to.blocks[at].block)) {
            return;
        }
        let words = |of: &'s Side<'a>, all: &[usize]| all.iter().filter(|&&at| which(of.blocks[at].block)).map(|&at| (at, of.blocks[at].words())).collect::<Vec<_>>();
        let (then, there) = (words(from, was), words(to, now));
        let (then_of, there_of) = (words_of_one(&then), words_of_one(&there));
        let mut shared: BTreeMap<(usize, usize), Kept> = BTreeMap::new();
        for (word, &(a, had)) in &then_of {
            if let Some(&(b, has)) = there_of.get(word) {
                let kept = shared.entry((a, b)).or_insert(Kept { pairs: 1, ..Kept::default() });
                *(if had.folded || has.folded { &mut kept.folded } else { &mut kept.said }) += 1;
                kept.first += i32::from(had.nth == 0 && has.nth == 0);
            }
        }
        shared.retain(|&(a, b), _| {
            let ((one, words), (other, words_now)) = (&then[a], &there[b]);
            let (block, other_block) = (from.blocks[*one].block, to.blocks[*other].block);
            self.to[*one].is_none() && !self.taken[*other] && free(block) && free(other_block) && kind(block) == kind(other_block) && (!mostly || words.mostly(words_now))
        });
        for (a, b) in most_kept(&shared, self.looks) {
            self.pair(then[a].0, there[b].0);
        }
    }

    /// Those with no name that `which` is of, by where they stand from the nearest that stayed
    /// before them (else from the first place) or after them: where the two differ, the one
    /// there that is more like it. (With none after, by the last place, only where it has a word
    /// of it still. `said`: nor is one that has none of its words it, where both have words
    /// outside their lists: those say what a row is of.) Those left to what is under their heading
    /// are that first.
    fn by_place(&mut self, was: &[usize], now: &[usize], which: fn(&Value) -> bool, said: bool) {
        let (from, to, name) = (self.was, self.now, self.name);
        for &at in was.iter().filter(|&&at| which(from.blocks[at].block)) {
            if self.changed[at]
                && self.to[at].is_none()
                && let Some(under) = self.under(at)
            {
                self.pair(at, under);
            }
        }
        if !was.iter().any(|&at| self.to[at].is_none() && which(from.blocks[at].block)) {
            return;
        }
        let places: HashMap<usize, usize> = now.iter().enumerate().map(|(place, &at)| (at, place)).collect();
        let stayed = |pairs: &Self, place: usize| pairs.to[was[place]].and_then(|at| places.get(&at)).map(|&now| (place, now));
        let mut after: Vec<Option<(usize, usize)>> = vec![None; was.len()];
        for place in (0..was.len().saturating_sub(1)).rev() {
            after[place] = stayed(self, place + 1).or(after[place + 1]);
        }
        let mut before = None;
        for (place, &at) in was.iter().enumerate() {
            let block = from.blocks[at].block;
            if self.to[at].is_none() && which(block) && name(block).is_none() {
                let words = from.blocks[at].words();
                let on = before.map_or(place, |(was, now)| now + (place - was));
                let (stood, stands) = after[place].unwrap_or((was.len(), now.len()));
                let back = stands.checked_sub(stood - place);
                let may = |there: usize| {
                    let &at = now.get(there)?;
                    let other = to.blocks[at].block;
                    let free = !self.taken[at] && kind(other) == kind(block) && name(other).is_none();
                    let other = free.then(|| to.blocks[at].words())?;
                    let like = words.shared(other);
                    let here = there == on || after[place].is_some();
                    (like > 0 || (here && !(said && words.said() && other.said()))).then_some((at, like))
                };
                let there = [back, Some(on)].into_iter().flatten().filter_map(may).max_by_key(|(_, like)| *like);
                if let Some((there, _)) = there {
                    self.pair(at, there);
                }
            }
            before = stayed(self, place).or(before);
        }
    }
}

/// How many of what is alike there were, and are, for each to be the one in its place
/// ([`Pairs::alike`]).
const ONE: fn(usize, usize) -> bool = |were, are| (were, are) == (1, 1);
const AS_MANY: fn(usize, usize) -> bool = |were, are| were == are;
const NO_FEWER: fn(usize, usize) -> bool = |were, are| were <= are;
const ANY: fn(usize, usize) -> bool = |_, _| true;

/// What is kept by pairing what was with what is ([`Pairs::by_words`]), the first that differs
/// deciding: the words outside what folds and in it, how many are paired, and how many of them by
/// their first word, which is what a row is mostly called by.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Kept {
    said: i32,
    folded: i32,
    pairs: i32,
    first: i32,
}

impl Kept {
    /// This with `more`, less what is `lost` for it.
    fn with(self, more: Kept, lost: Kept) -> Kept {
        Kept { said: self.said + more.said - lost.said, folded: self.folded + more.folded - lost.folded, pairs: self.pairs + more.pairs - lost.pairs, first: self.first + more.first - lost.first }
    }
}

/// How many times [`most_kept`] looks at what two would keep, in a pin's view and its grids' rows
/// together, before it stops changing pairs for more: past what any view that is drawn whole
/// takes, and a few milliseconds.
const MOST_LOOKS: usize = 250_000;

/// What more is kept with one left with none, by the best way there, and the pair that takes its
/// place.
type Freed = (Kept, Option<(usize, usize)>);

/// Of `shared` (what each two would keep), the pairs that together keep the most, none in two of
/// them. Each that was is let in in its turn, by whatever change of those before it keeps the most:
/// it takes one that is, else the place of another, which takes one in its turn or is left with
/// none. So only what it shares words with, and those with what they share, are looked at: a view
/// of many lists, each like few others, takes as long as it has lists. Each look is counted in
/// `looks`. (After [`MOST_LOOKS`] each still to come has the one it keeps the most of that is left,
/// for one look at each two that share words.)
fn most_kept(shared: &BTreeMap<(usize, usize), Kept>, looks: &Cell<usize>) -> Vec<(usize, usize)> {
    let mut may: BTreeMap<usize, Vec<(usize, Kept)>> = BTreeMap::new();
    let mut most = (0, 0);
    for (&(a, b), &keeps) in shared {
        may.entry(a).or_default().push((b, keeps));
        most = (most.0.max(a + 1), most.1.max(b + 1));
    }
    // (Whose each is now, and what is kept so.)
    let mut whose: Vec<Option<(usize, Kept)>> = vec![None; most.1];
    let mut freed: Vec<Option<Freed>> = vec![None; most.0];
    for &new in may.keys() {
        freed[new] = Some((Kept::default(), None));
        let (mut reached, mut next) = (vec![new], VecDeque::from([new]));
        // (The best of all, and the last pair on the way to it.)
        let mut best = Freed::default();
        while let Some(a) = next.pop_front().filter(|&a| a == new || looks.get() < MOST_LOOKS) {
            let Some((so_far, by)) = freed[a] else { continue };
            if so_far > best.0 {
                best = (so_far, by);
            }
            for &(b, keeps) in &may[&a] {
                looks.set(looks.get() + 1);
                match whose[b] {
                    None => {
                        let kept = so_far.with(keeps, Kept::default());
                        if kept > best.0 {
                            best = (kept, Some((a, b)));
                        }
                    }
                    Some((other, lost)) if other != a && looks.get() < MOST_LOOKS => {
                        let kept = so_far.with(keeps, lost);
                        if freed[other].is_none_or(|(most, _)| kept > most) {
                            freed[other] = Some((kept, Some((a, b))));
                            reached.push(other);
                            next.push_back(other);
                        }
                    }
                    Some(_) => {}
                }
            }
        }
        while let Some((a, b)) = best.1 {
            whose[b] = Some((a, shared[&(a, b)]));
            best.1 = freed[a].and_then(|(_, by)| by);
        }
        for a in reached {
            freed[a] = None;
        }
    }
    whose.iter().enumerate().filter_map(|(b, whose)| Some((whose.as_ref()?.0, b))).collect()
}

#[cfg(test)]
thread_local! {
    /// How many values were read for their words.
    static READ: Cell<usize> = const { Cell::new(0) };
}

/// The words of a block and of what it holds, or of a grid's row, each as it is there.
#[derive(Default)]
struct Words<'a>(HashMap<&'a Value, Word>);

#[derive(Clone, Copy)]
struct Word {
    /// How many others come before it.
    nth: usize,
    /// It is only in what folds.
    folded: bool,
}

impl<'a> Words<'a> {
    fn of(block: &'a Value) -> Words<'a> {
        let mut words = Words::default();
        words.add(block, false);
        words
    }

    fn add(&mut self, value: &'a Value, folded: bool) {
        #[cfg(test)]
        READ.set(READ.get() + 1);
        match value {
            Value::String(_) | Value::Number(_) => {
                let nth = self.0.len();
                self.0.entry(value).and_modify(|word| word.folded &= folded).or_insert(Word { nth, folded });
            }
            Value::Array(items) => items.iter().for_each(|item| self.add(item, folded)),
            Value::Object(block) => {
                let folded = folded || folds(value);
                ["title", "label", "text", "detail", "note", "value", "command", "items", "columns", "rows", "cells", "children"]
                    .iter()
                    .filter_map(|part| block.get(*part))
                    .for_each(|part| self.add(part, folded));
            }
            Value::Null | Value::Bool(_) => {}
        }
    }

    /// Whether it has any that is only in what folds.
    fn folded(&self) -> bool {
        self.0.values().any(|word| word.folded)
    }

    /// Whether it has any outside what folds.
    fn said(&self) -> bool {
        self.0.values().any(|word| !word.folded)
    }

    /// How many of them `now` has.
    fn shared(&self, now: &Words) -> usize {
        self.0.keys().filter(|word| now.0.contains_key(*word)).count()
    }

    /// Whether `now` has at least half of them. (Fewer than that in all, it has not: so what is
    /// compared with many takes no longer than their words do.)
    fn mostly(&self, now: &Words) -> bool {
        now.0.len() * 2 >= self.0.len() && self.shared(now) * 2 >= self.0.len()
    }
}

/// The words that one alone of `all` has: whose, by its place there, and as it is in it.
fn words_of_one<'a>(all: &[(usize, &Words<'a>)]) -> HashMap<&'a Value, (usize, Word)> {
    let mut of: HashMap<&Value, Option<(usize, Word)>> = HashMap::new();
    for (whose, (_, words)) in all.iter().enumerate() {
        for (&word, &as_it_is) in &words.0 {
            of.entry(word).and_modify(|of| *of = None).or_insert(Some((whose, as_it_is)));
        }
    }
    of.into_iter().filter_map(|(word, of)| Some((word, of?))).collect()
}

/// Which of a grid's rows `now` each of those it had (`was`) is, by its key, where it has one;
/// or, as `columns`, which of its columns.
fn items_to<'a>(was: &'a [Value], now: &'a [Value], columns: bool, looks: &Cell<usize>) -> Vec<Option<usize>> {
    let (was, now) = (Side::items(was), Side::items(now));
    let mut pairs = Pairs::new(&was, &now, if columns { |_| None } else { |row| cells_of(row).0.map(Cow::from) }, looks);
    let (from, to) = (&was.lists[0], &now.lists[0]);
    pairs.siblings(from, to);
    pairs.by_words(from, to, |_| true, false);
    pairs.by_place(from, to, |_| true, !columns);
    pairs.to
}

/// Whether `block` holds others, a grid's cells aside.
fn holds(block: &Value) -> bool {
    matches!(kind_of(block), "column" | "row" | "section")
}

/// Whether `block` may fold itself, or have what folds in its cells.
fn folds(block: &Value) -> bool {
    matches!(kind_of(block), "list" | "steps" | "grid")
}

/// What `block` is, where one may be made the other and be the same to who reads it.
fn kind(block: &Value) -> &str {
    match kind_of(block) {
        "row" => "column",
        "steps" => "list",
        kind => kind,
    }
}

fn id(block: &Value) -> Option<&str> {
    block.get("id").and_then(Value::as_str).filter(|id| is_id(id))
}

fn children(block: &Value) -> &[Value] {
    let held = holds(block).then(|| block.get("children")).flatten();
    held.and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default()
}

/// A grid's rows where they are, as many as are drawn: its own, or those in the data it reads
/// whole.
fn rows_of<'a>(block: &'a Value, data: Option<&'a Value>) -> &'a [Value] {
    let rows = match block.get("rows").filter(|_| kind_of(block) == "grid") {
        Some(Value::String(text)) => data.zip(path_alone(text)).and_then(|(data, path)| lookup(data, path)),
        rows => rows,
    };
    let rows = rows.and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    &rows[..rows.len().min(GRID_ROWS)]
}

/// A grid's row: its key, where it has one of its own, and its cells.
fn cells_of(row: &Value) -> (Option<String>, &[Value]) {
    let key = row.get("key").map(said).filter(|key| !key.is_empty());
    let cells = if row.is_array() { Some(row) } else { row.get("cells") };
    (key, cells.and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default())
}

/// A cell's blocks, as many as are drawn.
fn held_in(cell: &Value) -> &[Value] {
    let blocks = cell.as_array().map_or(std::slice::from_ref(cell), Vec::as_slice);
    &blocks[..blocks.len().min(CELL_BLOCKS)]
}

/// The data a grid's cells are read with: none where its rows came out of the data, whose
/// words are as they are (`items_in`'s rule).
pub(super) fn cells_data<'a>(block: &Value, data: Option<&'a Value>) -> Option<&'a Value> {
    if data.is_none() || matches!(block.get("rows"), Some(Value::String(_))) { None } else { data }
}

/// How many columns of a grid are drawn.
pub(super) fn across(block: &Value) -> usize {
    columns_of(block).len()
}

fn columns_of(block: &Value) -> &[Value] {
    let columns = block.get("columns").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    &columns[..columns.len().min(GRID_COLUMNS)]
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::Moved;

    fn list(items: &[&str]) -> Value {
        json!({ "type": "list", "show": 1, "items": items })
    }

    fn text(words: &str) -> Value {
        json!({ "type": "text", "text": words })
    }

    fn column(children: Vec<Value>) -> Value {
        json!({ "type": "column", "children": children })
    }

    fn grid(rows: Vec<Value>) -> Value {
        json!({ "type": "grid", "columns": [{}, {}, {}], "rows": rows })
    }

    /// What a person opened of a pin is found where its agent put it since: the same block
    /// wherever it went, one written anew where it stood, a row's by its key or by what is still
    /// in it; and nothing where it was taken out. Faults caught: another list came open in its
    /// place, or it folded again.
    #[test]
    fn a_block_is_found_where_it_went() {
        let (ana, bo) = (list(&["Call Ana", "Ask Ana"]), list(&["Call Bo", "Ask Bo"]));
        let (called, called_ana) = (list(&["Called Bo", "Ask Bo"]), list(&["Called Ana", "Ask Ana"]));
        let (week, team) = (list(&["Week"]), list(&["Team"]));
        let section = |id: &str, list: &Value| json!({ "type": "section", "id": id, "children": [list] });
        let held = |list: &Value| json!({ "type": "section", "title": "Calls", "children": [list] });
        let row = |key: &str, cells: Vec<Value>| json!({ "key": key, "cells": cells });
        let said = |who: &str, when: &str, list: &Value| json!([who, [text(when), list]]);
        let timed = |who: &str, when: &str, list: &Value| json!([who, when, list]);
        let shifts = grid(vec![json!([bo.clone()])]);
        let (same, days) = (bo.clone(), |am: &Value, pm: &Value, when: &str| column(vec![text("AM"), am.clone(), text("PM"), pm.clone(), text(when)]));
        /// What was done, the view as it was, a block's place in it, the view now, and its place.
        type Case<'a> = (&'a str, Value, &'a [usize], Value, Option<&'a [usize]>);
        let cases: Vec<Case> = vec![
            ("one put before it", column(vec![bo.clone()]), &[0], column(vec![ana.clone(), bo.clone()]), Some(&[1])),
            ("the first of two alike taken out", column(vec![bo.clone(), text("Then"), bo.clone()]), &[0], column(vec![text("Then"), bo.clone()]), None),
            ("written anew, a list before it", column(vec![bo.clone(), text("Then")]), &[0], column(vec![ana.clone(), called.clone(), text("Then")]), Some(&[1])),
            ("in a section made for it", column(vec![text("Now"), bo.clone()]), &[1], column(vec![text("Now"), section("bo", &bo)]), Some(&[1, 0])),
            ("its section gone, another in its place", section("bo", &bo), &[0], section("ana", &ana), None),
            (
                "its column second, words in that new",
                column(vec![column(vec![bo.clone(), text("1 min")])]),
                &[0, 0],
                column(vec![column(vec![ana.clone()]), column(vec![bo.clone(), text("2 min")])]),
                Some(&[1, 0]),
            ),
            (
                "its row moved, and it written anew",
                grid(vec![row("bo", vec![bo.clone()]), row("ana", vec![ana.clone()])]),
                &[0, 0, 0],
                grid(vec![row("ana", vec![ana.clone()]), row("bo", vec![called.clone()])]),
                Some(&[1, 0, 0]),
            ),
            ("a row with no key, one put before it", grid(vec![said("Bo", "1 min", &bo)]), &[0, 1, 1], grid(vec![said("Ana", "Now", &ana), said("Bo", "2 min", &bo)]), Some(&[1, 1, 1])),
            ("another list, after words put in its place", column(vec![bo.clone()]), &[0], column(vec![text("Now"), ana.clone()]), None),
            (
                "a column put before its own, and it written anew",
                json!({ "type": "grid", "columns": ["Jobs"], "rows": [row("bo", vec![bo.clone()])] }),
                &[0, 0, 0],
                json!({ "type": "grid", "columns": ["Shifts", "Jobs"], "rows": [row("bo", vec![ana.clone(), called.clone()])] }),
                Some(&[0, 1, 0]),
            ),
            (
                "its row put after another and written anew",
                grid(vec![timed("Bo", "1 min", &bo), timed("Ana", "2 min", &ana)]),
                &[0, 2, 0],
                grid(vec![timed("Ana", "2 min", &ana), timed("Bo", "3 min", &bo)]),
                Some(&[1, 2, 0]),
            ),
            (
                "the row put before it",
                grid(vec![timed("Bo", "1 min", &bo), timed("Ana", "2 min", &ana)]),
                &[1, 2, 0],
                grid(vec![timed("Ana", "2 min", &ana), timed("Bo", "3 min", &bo)]),
                Some(&[0, 2, 0]),
            ),
            (
                "its row and another each in the other's place, both written anew",
                grid(vec![timed("Bo", "1 min", &bo), timed("Ana", "2 min", &ana)]),
                &[0, 2, 0],
                grid(vec![timed("Ana", "3 min", &ana), timed("Bo", "4 min", &called)]),
                Some(&[1, 2, 0]),
            ),
            (
                "the same, their times each the other's",
                grid(vec![timed("Bo", "1 min", &bo), timed("Ana", "2 min", &ana)]),
                &[0, 2, 0],
                grid(vec![timed("Ana", "1 min", &ana), timed("Bo", "2 min", &bo)]),
                Some(&[1, 2, 0]),
            ),
            (
                "the same, a row between them that stays",
                grid(vec![timed("Bo", "1 min", &bo), timed("Cy", "2 min", &list(&["Call Cy"])), timed("Ana", "3 min", &ana)]),
                &[0, 2, 0],
                grid(vec![timed("Ana", "4 min", &ana), timed("Cy", "2 min", &list(&["Call Cy"])), timed("Bo", "5 min", &bo)]),
                Some(&[2, 2, 0]),
            ),
            (
                "another's row in its place",
                grid(vec![timed("Bo", "1 min", &bo), timed("Ana", "2 min", &ana)]),
                &[0, 2, 0],
                grid(vec![timed("Cy", "3 min", &list(&["Call Cy"])), timed("Ana", "2 min", &ana)]),
                None,
            ),
            ("of two alike under headings, the other and what is last written anew", days(&same, &same, "1 min"), &[3], days(&called, &same, "2 min"), Some(&[3])),
            ("of two alike under headings, it and what is last written anew", days(&same, &same, "1 min"), &[1], days(&called, &same, "2 min"), Some(&[1])),
            (
                "of two alike under one heading twice, the other written anew",
                column(vec![text("Team"), same.clone(), text("Team"), same.clone(), text("1 min")]),
                &[3],
                column(vec![text("Team"), called.clone(), text("Team"), same.clone(), text("2 min")]),
                Some(&[3]),
            ),
            (
                "most of another's under its heading, what it keeps of its own first",
                days(&list(&["Rest"]), &list(&["Build", "Test", "Ship"]), "1 min"),
                &[1],
                days(&list(&["Rest", "Build", "Test"]), &list(&["Ship"]), "1 min"),
                Some(&[1]),
            ),
            (
                "columns with no id each in the other's place, both written anew",
                column(vec![column(vec![text("AM"), bo.clone(), text("1 min")]), column(vec![text("PM"), ana.clone(), text("2 min")])]),
                &[0, 1],
                column(vec![column(vec![text("PM"), ana.clone(), text("3 min")]), column(vec![text("AM"), called.clone(), text("4 min")])]),
                Some(&[1, 1]),
            ),
            (
                "of three grids alike under headings, one whose heading went before another's",
                column(vec![text("AM"), shifts.clone(), text("PM"), shifts.clone(), text("Night"), shifts.clone(), text("1 min")]),
                &[5, 0, 0, 0],
                column(vec![text("AM"), grid(vec![json!([bo.clone(), "Bo"])]), text("Night"), shifts.clone(), text("PM"), shifts.clone(), text("2 min")]),
                Some(&[3, 0, 0, 0]),
            ),
            (
                "of two alike under headings, both written anew, one like them put under a heading of its own between",
                column(vec![text("AM"), bo.clone(), text("PM"), bo.clone(), text("1 min")]),
                &[1],
                column(vec![text("AM"), called.clone(), text("Noon"), bo.clone(), text("PM"), called.clone(), text("2 min")]),
                Some(&[1]),
            ),
            (
                "the same, the other not written anew",
                column(vec![text("AM"), bo.clone(), text("PM"), bo.clone(), text("1 min")]),
                &[1],
                column(vec![text("AM"), called.clone(), text("Noon"), bo.clone(), text("PM"), bo.clone(), text("2 min")]),
                Some(&[1]),
            ),
            (
                "the same, each in a section",
                column(vec![text("AM"), held(&bo), text("PM"), held(&bo), text("1 min")]),
                &[1, 0],
                column(vec![text("AM"), held(&called), text("Noon"), held(&bo), text("PM"), held(&bo), text("2 min")]),
                Some(&[1, 0]),
            ),
            (
                "the same, each a row of a grid",
                grid(vec![json!(["AM"]), json!([bo.clone()]), json!(["PM"]), json!([bo.clone()])]),
                &[1, 0, 0],
                grid(vec![json!(["AM"]), json!([called.clone()]), json!(["Noon"]), json!([bo.clone()]), json!(["PM"]), json!([bo.clone()])]),
                Some(&[1, 0, 0]),
            ),
            (
                "the same, it first of all, under none",
                column(vec![bo.clone(), text("PM"), bo.clone(), text("1 min")]),
                &[0],
                column(vec![called.clone(), text("Noon"), bo.clone(), text("PM"), bo.clone(), text("2 min")]),
                Some(&[0]),
            ),
            (
                "of two alike under headings, one like them put before it",
                column(vec![text("AM"), bo.clone(), text("PM"), bo.clone(), text("1 min")]),
                &[1],
                column(vec![text("AM"), called.clone(), bo.clone(), text("PM"), bo.clone(), text("2 min")]),
                Some(&[2]),
            ),
            (
                "the same, another under a heading of its own put before both",
                column(vec![text("AM"), bo.clone(), text("PM"), bo.clone()]),
                &[1],
                column(vec![text("Noon"), bo.clone(), text("AM"), called.clone(), bo.clone(), text("Note"), text("PM"), bo.clone()]),
                Some(&[4]),
            ),
            (
                "the one there was, under a heading of its own, one like it in its place",
                column(vec![text("AM"), bo.clone(), text("1 min")]),
                &[1],
                column(vec![text("AM"), called.clone(), text("Noon"), bo.clone(), text("2 min")]),
                Some(&[3]),
            ),
            (
                "of two rows alike but for their words, it second, the other with the time it had",
                grid(vec![timed("Bo", "1 min", &bo), timed("Ana", "2 min", &bo)]),
                &[0, 2, 0],
                grid(vec![timed("Ana", "1 min", &bo), timed("Bo", "3 min", &bo)]),
                Some(&[1, 2, 0]),
            ),
            (
                "the same, the other's place looked for",
                grid(vec![timed("Bo", "1 min", &bo), timed("Ana", "2 min", &bo)]),
                &[1, 2, 0],
                grid(vec![timed("Ana", "1 min", &bo), timed("Bo", "3 min", &bo)]),
                Some(&[0, 2, 0]),
            ),
            (
                "the same, the time first",
                grid(vec![timed("1 min", "Bo", &bo), timed("2 min", "Ana", &bo)]),
                &[0, 2, 0],
                grid(vec![timed("1 min", "Ana", &bo), timed("3 min", "Bo", &bo)]),
                Some(&[1, 2, 0]),
            ),
            (
                "the same, their times each the other's",
                grid(vec![timed("Bo", "1 min", &bo), timed("Ana", "2 min", &bo)]),
                &[0, 2, 0],
                grid(vec![timed("Ana", "1 min", &bo), timed("Bo", "2 min", &bo)]),
                Some(&[1, 2, 0]),
            ),
            (
                "of two alike under one heading twice, a heading of its own put before both with one like them, the last written anew",
                column(vec![text("Team"), bo.clone(), text("Team"), bo.clone()]),
                &[1],
                column(vec![text("Noon"), bo.clone(), text("Team"), bo.clone(), text("Team"), called.clone()]),
                Some(&[3]),
            ),
            (
                "the same, the last",
                column(vec![text("Team"), bo.clone(), text("Team"), bo.clone()]),
                &[3],
                column(vec![text("Noon"), bo.clone(), text("Team"), bo.clone(), text("Team"), called.clone()]),
                Some(&[5]),
            ),
            (
                "the same, each a row of a grid",
                grid(vec![json!(["Team"]), json!([bo.clone()]), json!(["Team"]), json!([bo.clone()])]),
                &[1, 0, 0],
                grid(vec![json!(["Noon"]), json!([bo.clone()]), json!(["Team"]), json!([bo.clone()]), json!(["Team"]), json!([called.clone()])]),
                Some(&[3, 0, 0]),
            ),
            (
                "the same, under lists in the headings' place",
                column(vec![ana.clone(), bo.clone(), ana.clone(), bo.clone()]),
                &[3],
                column(vec![list(&["Call Cy"]), bo.clone(), ana.clone(), bo.clone(), ana.clone(), called.clone()]),
                Some(&[5]),
            ),
            (
                "the same, under two headings each, the second gone from the last",
                column(vec![text("Week"), text("Team"), bo.clone(), text("Week"), text("Team"), bo.clone()]),
                &[2],
                column(vec![text("Night"), text("Team"), bo.clone(), text("Week"), text("Team"), bo.clone(), text("Week"), text("Rest"), called.clone()]),
                Some(&[5]),
            ),
            (
                "under one heading twice, one like it put under a heading of its own after it",
                column(vec![text("Team"), ana.clone(), text("Team"), bo.clone()]),
                &[1],
                column(vec![text("Team"), ana.clone(), text("Noon"), ana.clone(), text("Team"), bo.clone()]),
                Some(&[1]),
            ),
            (
                "of two alike under one heading three times, the first's now like it was put under a heading of its own between them",
                column(vec![text("Team"), ana.clone(), text("Team"), bo.clone(), text("Team"), bo.clone()]),
                &[3],
                column(vec![text("Team"), called_ana.clone(), text("Team"), bo.clone(), text("Noon"), ana.clone(), text("Team"), bo.clone()]),
                Some(&[3]),
            ),
            (
                "second under its heading, the first written anew, one like it put under a heading of its own",
                column(vec![text("Team"), bo.clone(), ana.clone(), text("Team"), ana.clone()]),
                &[2],
                column(vec![text("Team"), called.clone(), ana.clone(), text("Noon"), ana.clone(), text("Team"), called_ana.clone()]),
                Some(&[2]),
            ),
            (
                "the same list a row over it twice, what is under both written anew, one like it put under another between them",
                grid(vec![json!([week.clone()]), json!([bo.clone()]), json!([team.clone()]), json!([bo.clone()]), json!([team.clone()]), json!([bo.clone()])]),
                &[3, 0, 0],
                grid(vec![json!([week]), json!([bo.clone()]), json!([team.clone()]), json!([called.clone()]), json!([list(&["Noon"])]), json!([bo.clone()]), json!([team]), json!([called.clone()])]),
                Some(&[3, 0, 0]),
            ),
            (
                "the last under its heading, all like it written anew, one like it put under a heading of its own",
                column(vec![text("Week"), bo.clone(), ana.clone(), text("Week"), ana.clone(), text("Team"), bo.clone()]),
                &[2],
                column(vec![text("Week"), called.clone(), called_ana.clone(), text("Week"), called_ana.clone(), text("Noon"), ana.clone(), text("Team"), bo.clone()]),
                Some(&[2]),
            ),
            (
                "the same, the first now under a heading of its own too, and one like that in its place",
                column(vec![text("Week"), bo.clone(), ana.clone(), text("Week"), ana.clone(), text("Team"), ana.clone()]),
                &[2],
                column(vec![text("Noon"), bo.clone(), text("Week"), called.clone(), called_ana.clone(), text("Week"), called_ana.clone(), text("Night"), ana.clone(), text("Team"), ana.clone()]),
                Some(&[4]),
            ),
            (
                "the same under its heading, something else before it now, and one like it under the heading before",
                column(vec![text("Week"), text("Team"), bo.clone()]),
                &[2],
                column(vec![text("Week"), bo.clone(), text("Team"), list(&["Milk", "Bread", "Eggs"]), bo.clone()]),
                Some(&[4]),
            ),
            ("its row gone", grid(vec![row("bo", vec![bo.clone()])]), &[0, 0, 0], grid(vec![row("ana", vec![bo.clone()])]), None),
        ];
        for (what, was, path, now, to) in cases {
            assert_eq!(Moved::new((&was, &Value::Null), (&now, &Value::Null)).to(path).as_deref(), to, "{what}");
        }
    }

    /// In a view of thousands of lists each is found as it would be with none but those it shares
    /// words with, and nothing else is looked at for it: were they, the looks would run out long
    /// before the last ([`super::MOST_LOOKS`]). Fault caught: every other list looked at again for
    /// each one, for seconds, with the window waiting.
    #[test]
    fn each_of_thousands_of_lists_is_found_by_its_own_words() {
        let pairs = 2000;
        let words = |k: usize, of: &[&str]| list(&of.iter().map(|word| format!("{word} {k}")).collect::<Vec<_>>().iter().map(String::as_str).collect::<Vec<_>>());
        // (The first of each two keeps as much in either, and is called by its first word in the
        // one that all of the second went to.)
        let was = column((0..pairs).flat_map(|k| [words(k, &["Build", "Test"]), words(k, &["Pack", "Ship"])]).collect());
        let now = column((0..pairs).rev().flat_map(|k| [words(k, &["Build", "Pack", "Ship"]), words(k, &["Test"])]).collect());
        let mut moved = Moved::new((&was, &Value::Null), (&now, &Value::Null));
        for k in 0..pairs {
            let there = 2 * (pairs - 1 - k);
            assert_eq!((moved.to(&[2 * k]), moved.to(&[2 * k + 1])), (Some(vec![there + 1]), Some(vec![there])), "of {pairs}, {k}");
        }
    }

    /// A list is read for its words once for each block that holds it, however many are like it
    /// under its heading now. Fault caught: a long list read whole again for each of hundreds of
    /// others, with the window waiting.
    #[test]
    fn a_long_list_is_read_once_however_many_are_like_it() {
        let (long, short) = (list(&["Build"; 2000]), list(&["Build"]));
        let was = column(vec![text("AM"), long.clone(), text("PM"), long.clone()]);
        let now = column([vec![text("AM")], vec![short; 500], vec![text("Noon"), long.clone(), text("PM"), long]].concat());
        let read = |what: &dyn Fn()| {
            super::READ.set(0);
            what();
            super::READ.get()
        };
        let whole = read(&|| [&was, &now].into_iter().for_each(|view| _ = super::Words::of(view)));
        let read = read(&|| assert_eq!(Moved::new((&was, &Value::Null), (&now, &Value::Null)).to(&[1]), Some(vec![1])));
        assert!(read <= 2 * whole, "{read} values read, of {whole} in both views");
    }

    /// However many groups of lists went each into all the others of its group, what is looked at
    /// to pair them is bounded for the view as a whole, and each list is still found. Fault caught:
    /// as many looks again for each group, with the window waiting.
    #[test]
    fn the_looks_at_what_two_lists_share_are_the_views_together() {
        let (groups, lists) = (5, 64);
        let view = |word: fn(usize, usize, usize) -> String| {
            let of = |group: usize| (0..lists).map(|a| json!({ "type": "list", "show": 1, "items": (0..lists).map(|b| word(group, a, b)).collect::<Vec<_>>() })).collect::<Vec<_>>();
            column((0..groups).map(|group| json!({ "type": "section", "title": format!("Group {group}"), "children": of(group) })).collect())
        };
        let (was, now) = (view(|group, a, b| format!("{group}-{a}-{b}")), view(|group, a, b| format!("{group}-{b}-{a}")));
        let mut moved = Moved::new((&was, &Value::Null), (&now, &Value::Null));
        for group in 0..groups {
            let mut there: Vec<_> = (0..lists).map(|a| moved.to(&[group, a])).collect();
            there.sort();
            assert_eq!(there, (0..lists).map(|b| Some(vec![group, b])).collect::<Vec<_>>());
        }
        let (looks, most) = (moved.looks.get(), super::MOST_LOOKS + groups * lists * lists);
        assert!(looks <= most, "{looks} looks, {most} at most");
    }
}
