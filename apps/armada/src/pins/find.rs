//! Find in Pins (#166): ⌘F on Agent Pins opens the kit's find bar over the board. It finds
//! every word typed in titles, sections, the blocks' words, links' labels and addresses,
//! folded pins, folded sections, a list's folded items and folded bands too. While it is
//! open the words are marked wherever a match is drawn (`olo_kit::found`), in the one it is
//! on more strongly. What the person has folded over that match (its band, its pin, its
//! sections, its list) is held open while Find is on it, and folded again as they had it
//! when Find goes to another ([`Held`]). A fold of theirs changes only for what is held as
//! Find is closed, which stays open, and for a pin they press in or bring the keyboard into.
//! A grid's row is one match, whatever is in its cells: a list or a section in them that hides
//! some of the words is held open too, and the first of its parts with most of them is what is
//! brought into view.
//!
//! Its agent may change a pin while Find is on a match in it. Where the same words are still
//! in that section, or the same place still matches, Find stays on it. Else it is on no match:
//! nothing scrolls, what it held stays open, and Next and Previous go on from the place that
//! went.

use std::cell::Cell;
use std::collections::HashMap;

use olo_armada_proto::pin_board::{Group, RESOLVED_BAND, page_order};
use olo_armada_proto::pin_view::links::to_other_pins;
use olo_armada_proto::pin_view::moved::fold_at;
use olo_armada_proto::pin_view::outline::{self, Fold, Gathered, Kind, Thing};
use olo_kit::found::{Found, marking};
use olo_kit::widgets::{TextField, TextFieldEvent, find_row, find_said};
use serde::{Deserialize, Serialize};

use super::*;

/// The most matches Find counts.
const MOST_MATCHES: usize = 999;

/// Find's bar, open.
pub(crate) struct PinFind {
    field: Child<TextField>,
    query: String,
    matches: Vec<Match>,
    current: Option<usize>,
    /// The match it was on that is there no more (its pin changed; the pins went, in a reload
    /// or with a host away): gone back to as it comes again, and where the next step goes on
    /// from.
    was_on: Option<Match>,
    held: Option<Held>,
    /// What the person has folded again of that match's row or list: held open no more till Find
    /// goes to another.
    let_go: Vec<String>,
    /// As its pin came changed, where each of those and of what is held is that is kept by its
    /// place: none where it is gone ([`PinsPane::folds_placed`]). Read as the matches are found
    /// again.
    pub(super) placed: HashMap<String, Option<String>>,
    /// Each pin's place on the board, including the last match's
    /// position if the pin disappeared while Find was open.
    order: HashMap<String, usize>,
    /// What each pin's words are, kept until they may be others.
    gathered: HashMap<String, Words>,
}

/// A pin's words as they were gathered.
struct Words {
    of: Rc<Gathered>,
    /// How often the pin had changed ([`PinsPane::changes_of`]).
    changes: u64,
    /// Where it links to other pins, how often such a place had come or gone
    /// ([`PinsPane::places`]).
    places: Option<u64>,
    /// Where what is drawn of it is by its folds, how often one had changed
    /// ([`PinsPane::folds`]).
    folds: Option<u64>,
}

/// What a block shows of itself that Find may match: its part of what was gathered of its
/// pin, so that drawing it reads none of its words again.
#[derive(Default)]
pub(super) struct Own {
    of: Option<(Rc<Gathered>, std::ops::Range<usize>)>,
    /// They are of a block in a grid's cell ([`Gathered::cells`]).
    cells: bool,
}

impl std::ops::Deref for Own {
    type Target = [Thing];

    fn deref(&self) -> &[Thing] {
        let Some((pin, own)) = &self.of else { return &[] };
        &(if self.cells { &pin.cells } else { &pin.things })[own.clone()]
    }
}

/// The grid's row Find is on, while its cells are drawn.
pub(super) struct RowOn {
    /// The part of it brought into view: the first of those with most of the words.
    on: Option<Thing>,
    /// That is drawn.
    held: Cell<bool>,
}

/// What the fold of `fold` is kept by, as the drawing has it ([`PinsPane::fold_key`]).
pub(super) fn fold_key(fold: &Fold) -> String {
    fold.id.clone().filter(|_| !fold.cell).unwrap_or_else(|| rows::local_fold(&fold.path))
}

impl PinFind {
    pub(super) fn field(&self) -> &Child<TextField> {
        &self.field
    }

    /// The pin of its match, and what it holds open of that, or may no more, by its place.
    pub(super) fn places(&self) -> Option<(&str, Vec<String>)> {
        let parts = self.held.iter().flat_map(|held| &held.parts).chain(&self.let_go).filter(|part| part.starts_with(rows::LOCAL_FOLD));
        Some((self.on()?.pin.as_str(), parts.cloned().collect()))
    }

    /// The match it is on, or was on when that went.
    fn on(&self) -> Option<&Match> {
        self.current.and_then(|i| self.matches.get(i)).or(self.was_on.as_ref())
    }

    /// Where `m` is among the matches: its pin's place on the board, then its own in the pin.
    fn place<'a>(&self, m: &'a Match) -> (Option<usize>, &'a [usize], u8, Option<usize>) {
        let kind = match m.kind {
            Kind::Pin => 0,
            Kind::Section => 1,
            Kind::Block => 2,
        };
        (self.order.get(&m.pin).copied(), &m.path, kind, m.item)
    }

    /// The match `was` as the pins have it now: the same words in its section, where they were
    /// or else wherever they are, or what its place says now.
    fn still(&self, was: &Match) -> Option<usize> {
        let same_place = |m: &Match| m.path == was.path && m.item == was.item;
        let find = |test: &dyn Fn(&Match) -> bool| self.matches.iter().take(MOST_MATCHES).position(|m| m.pin == was.pin && m.kind == was.kind && m.sections == was.sections && test(m));
        find(&|m| same_place(m) && m.words == was.words).or_else(|| find(&|m| m.words == was.words)).or_else(|| find(&same_place))
    }

    /// The match a step goes to (`back`: the one before), of the `n` Find counts.
    fn step(&self, back: bool, n: usize) -> usize {
        // (From a match that went: how many are before the place it had.)
        let next = match (self.current, &self.was_on) {
            (Some(i), _) => i + 1,
            (None, Some(was)) => self.matches[..n].partition_point(|m| self.place(m) < self.place(was)),
            (None, None) => 0,
        };
        let back_by = if self.current.is_some() { 2 } else { 1 };
        if back { (next + 2 * n - back_by) % n } else { next % n }
    }
}

/// A match: the pin it is in, what it is and its words (as the outline says them), its block's
/// path and which of the block's items it is, the sections it shows in (the nearest last: a section's own
/// title and line show with it folded, so not itself) and the band its pin is in (Resolved:
/// `""`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Match {
    pin: String,
    kind: Kind,
    words: String,
    path: Vec<usize>,
    item: Option<usize>,
    sections: Vec<String>,
    band: Option<String>,
}

impl Match {
    /// Whether it is `thing` of the block at `path` of pin `pin`.
    fn is(&self, pin: &str, path: &[usize], thing: &Thing) -> bool {
        self.pin == pin && self.kind == thing.kind && self.item == thing.item && self.path == path && self.words == thing.words
    }

    /// Where it is, as the paths of what is in it begin: a grid's row's place after its grid's.
    fn inside(&self) -> Vec<usize> {
        self.path.iter().copied().chain(self.item).collect()
    }

    /// Of `folds`, its pin's, those of its own: the list it is an item of, or what folds in the
    /// cells of the row it is.
    fn folds<'a>(&self, folds: &'a [Fold]) -> impl Iterator<Item = &'a Fold> {
        let (path, inside) = (self.path.clone(), self.inside());
        let item = self.item;
        folds.iter().filter(move |f| item.is_some() && ((f.shows.is_some() && f.path == path) || (f.cell && f.path.starts_with(&inside))))
    }
}

/// What Find holds open for the match it is on: what the person has folded over it, drawn
/// open and folded still as far as they, and the host, are concerned.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Held {
    pin: String,
    /// The pin itself was folded.
    whole: bool,
    band: Option<String>,
    /// Its sections and the list, each by what its fold is kept by.
    parts: Vec<String>,
}

impl Held {
    /// This, where it holds anything open.
    fn some(self) -> Option<Held> {
        (self.whole || self.band.is_some() || !self.parts.is_empty()).then_some(self)
    }
}

/// Find's bar as the window was left: its words, the match it was on and what it held open.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SavedFind {
    query: String,
    on: Option<Match>,
    held: Option<Held>,
    let_go: Vec<String>,
}

/// What the person folds.
pub(super) enum Folding<'a> {
    /// These pins (none: all).
    Pins(&'a [String]),
    /// A pin's section or list, by what its fold is kept by.
    Part(&'a str, &'a str),
    Band(&'a str),
}

/// What the board's drawing marks as Find has it.
pub(crate) struct Marks {
    /// The words looked for, in lowercase, and as the kit marks them.
    words: Vec<String>,
    found: Found,
    /// The match Find is on. Marked once a drawing.
    current: Option<Match>,
    taken: bool,
    /// A list that hides that match, or in its row a list or a section that hides some of it,
    /// is held open as the board is next drawn: Find has just gone to it, or its pin changed
    /// while it was drawn.
    opens: bool,
    /// Find has gone to its match, and hasn't brought it into view yet. (Never for a title,
    /// which its pin brings into view.)
    seek: Rc<Cell<bool>>,
}

/// A section's title as the app shows it: in the person's language where its block's words
/// are the app's.
fn title_shown(block: &Value, data: Option<&Value>) -> String {
    blocks::in_app_words(block, block.get("title")).unwrap_or_else(|| outline::plain_title(block, data))
}

/// The block at `path` in `view`, not in a grid's cell.
fn block_at<'a>(view: &'a Value, path: &[usize]) -> Option<&'a Value> {
    path.iter().try_fold(view, |block, i| block.get("children")?.get(*i))
}

/// The section whose own title and line `place` is, by its id.
fn own_section<'a>(view: &'a Value, place: &outline::Place) -> Option<&'a str> {
    let outline::Place::Block(path) = place else { return None };
    let block = block_at(view, path)?;
    let id = block.get("id").and_then(Value::as_str).filter(|id| olo_armada_proto::pin_view::is_id(id))?;
    (block.get("type").and_then(Value::as_str) == Some("section")).then_some(id)
}

#[derive(Clone)]
pub enum FindMsg {
    Open,
    Close,
    /// To the next match, or (`true`) the one before.
    Step(bool),
    Typed,
    /// The match Find went to is in none of what the board drew: its pin is shown.
    Hidden(String),
    /// A press in the pin Find holds open, heard once it is dispatched.
    Pressed,
}

impl PinsPane {
    /// Pin `pin`'s words as the app draws them among the project's `pins`, its own words in the
    /// person's language and what they have folded folded: what Find matches, and Copy as Text
    /// copies.
    pub(super) fn words_shown(&self, pin: &PinInfo, pins: &[PinInfo]) -> Gathered {
        outline::gather_shown(pin, pins, &outline::Shown { title: &title_shown, block: &blocks::app_block, folded: &|section, cell| self.has_folded(pin, section, cell) })
    }

    /// [`Self::words_shown`], kept while Find is open and gathered again only where the pin has
    /// changed, or what it links to may have come or gone, or a fold may show other words.
    fn gathered(&mut self, pin: &PinInfo, pins: &[PinInfo]) -> Rc<Gathered> {
        let (changes, places, folds) = (self.changes_of(&pin.name), self.places, self.folds);
        let fresh = |w: &&Words| w.changes == changes && w.places.is_none_or(|at| at == places) && w.folds.is_none_or(|at| at == folds);
        if let Some(words) = self.find.as_ref().and_then(|f| f.gathered.get(&pin.name)).filter(fresh) {
            return words.of.clone();
        }
        let of = Rc::new(self.words_shown(pin, pins));
        let words = Words { of: of.clone(), changes, places: to_other_pins(pin).then_some(places), folds: of.by_folds.then_some(folds) };
        if let Some(find) = &mut self.find {
            find.gathered.insert(pin.name.clone(), words);
        }
        of
    }

    /// How many of Find's matches are in band `band` (Resolved: `""`).
    pub(super) fn matches_in_band(&self, band: &str) -> usize {
        self.find.as_ref().map_or(0, |f| f.matches.iter().filter(|m| m.band.as_deref() == Some(band)).count())
    }

    /// The pin Find holds something of open.
    pub(super) fn find_held_pin(&self) -> Option<&str> {
        self.find.as_ref()?.held.as_ref().map(|h| h.pin.as_str())
    }

    /// What Find holds open, where it is in pin `pin`.
    fn held_in(&self, pin: &str) -> Option<&Held> {
        self.find.as_ref()?.held.as_ref().filter(|h| h.pin == pin)
    }

    /// Whether Find holds pin `pin` open.
    pub(super) fn holds_pin(&self, pin: &str) -> bool {
        self.held_in(pin).is_some_and(|h| h.whole)
    }

    /// Whether Find holds pin `pin`'s section or list `part` open.
    pub(super) fn holds_part(&self, pin: &str, part: &str) -> bool {
        self.held_in(pin).is_some_and(|h| h.parts.iter().any(|p| p == part))
    }

    /// Whether Find holds band `band` (Resolved: `""`) open.
    pub(super) fn holds_band(&self, band: &str) -> bool {
        self.find.as_ref().and_then(|f| f.held.as_ref()).is_some_and(|h| h.band.as_deref() == Some(band))
    }

    /// Whether folding pin `pin`'s section or list `part` hides the match Find holds it open
    /// for: a press on that latch is no press in the pin.
    fn part_over_match(&self, pin: &str, part: &str) -> bool {
        self.holds_part(pin, part) || (self.held_in(pin).is_some() && self.find.as_ref().and_then(PinFind::on).is_some_and(|m| m.pin == pin && m.sections.iter().any(|s| s == part)))
    }

    /// `latch`, the one that folds pin `pin`'s section or list `part`: a press on it told
    /// from a press in the pin ([`FindMsg::Pressed`]).
    pub(super) fn part_latch(&self, pin: &str, part: &str, latch: Element) -> Element {
        if !self.part_over_match(pin, part) {
            return latch;
        }
        let pressed = self.latch_pressed.clone();
        latch.on_any_mouse_down(move |_, _| pressed.set(true))
    }

    /// Pin `pin`, or (`part`) a section or list of it, folded by the person: Find holds it,
    /// and what is in it, open no more. Whether that alone folds it.
    pub(super) fn let_go(&mut self, pin: &str, part: Option<&str>) -> bool {
        let Some(find) = &mut self.find else { return false };
        if let Some(part) = part.filter(|_| find.on().is_some_and(|m| m.pin == pin)) {
            find.let_go.push(part.to_owned());
        }
        let around = part.and_then(|part| find.on().filter(|m| m.pin == pin).and_then(|m| m.sections.iter().position(|s| s == part).map(|at| m.sections[..at].to_vec())));
        let Some(held) = find.held.as_mut().filter(|h| h.pin == pin) else { return false };
        let was = match part {
            None => {
                held.parts.clear();
                std::mem::take(&mut held.whole)
            }
            Some(part) => {
                let was = held.parts.iter().any(|p| p == part);
                match around {
                    Some(around) => held.parts.retain(|p| around.contains(p)),
                    None => held.parts.retain(|p| p != part),
                }
                was
            }
        };
        if !held.whole && held.band.is_none() && held.parts.is_empty() {
            find.held = None;
        }
        was
    }

    /// Band `band` (Resolved: `""`) folded by the person, with the pin Find holds open in it
    /// or not (`has_it`): whether Find held the band open, so that alone folds it.
    fn let_go_band(&mut self, band: &str, has_it: bool) -> bool {
        let was = self.holds_band(band);
        if let Some(find) = self.find.as_mut().filter(|_| was || has_it) {
            find.held = None;
        }
        was
    }

    /// The board about to be drawn: the match Find is on not yet marked.
    pub(super) fn find_drawing(&mut self) {
        if let Some(marks) = &mut self.find_marks {
            marks.taken = false;
        }
    }

    /// What the block of `pin` being drawn shows of itself that Find may match, or in a grid's
    /// row, that its match may be in. Nothing while nothing is looked for.
    pub(super) fn find_things(&mut self, pin: &PinInfo) -> Own {
        if self.find.is_none() || self.find_marks.as_ref().is_none_or(|m| m.words.is_empty()) {
            return Own::default();
        }
        let words = self.gathered(pin, &self.project.clone());
        let cells = self.row.is_some();
        let own = if cells { words.of_cell_block(&self.path) } else { words.of_block(&self.path) };
        Own { of: Some((words, own)), cells }
    }

    /// The cells of the row at `path` of `pin`'s are drawn next, `found` marked in them: where
    /// it is the one Find is on, which part of it is brought into view.
    pub(super) fn find_row(&mut self, pin: &PinInfo, path: &[usize], found: Option<&Found>) {
        self.row_on = None;
        if !found.is_some_and(|f| f.current) {
            return;
        }
        let words = self.gathered(pin, &self.project.clone());
        let Some(marks) = &self.find_marks else { return };
        let mut most = (0, None);
        for thing in words.in_cells(path) {
            let holds = outline::holds(thing, &marks.words);
            if holds > most.0 {
                most = (holds, Some(thing.clone()));
            }
        }
        self.row_on = Some(RowOn { on: most.1, held: Cell::new(false) });
    }

    /// Whether the cell of plain words being drawn is what is brought into view of the row Find
    /// is on.
    pub(super) fn finds_cell(&self) -> bool {
        self.row_on.as_ref().and_then(|row| row.on.as_ref()).is_some_and(|on| on.path == self.path)
    }

    /// The row's `cells` drawn: the first is brought into view where nothing in them was to be.
    pub(super) fn find_row_done(&mut self, found: Option<&Found>, cells: &mut [Option<Element>]) {
        if self.row_on.take().is_some_and(|row| !row.held.get())
            && let Some(first) = cells.iter_mut().find(|cell| cell.is_some())
        {
            *first = first.take().map(|cell| self.find_held(found, cell));
        }
    }

    /// What the kit marks in what is drawn of `things`, parts of pin `pin`: the words looked
    /// for, where one of them is a match; more strongly where it is the one Find is on. In a
    /// grid's row, which is marked whole, only the part of it brought into view.
    pub(super) fn found_in<'a>(&mut self, pin: &PinInfo, things: impl IntoIterator<Item = &'a Thing>) -> Option<Found> {
        if self.row.is_some() {
            let on = self.row_on.as_ref()?.on.as_ref()?;
            let is = |t: &Thing| t.path == on.path && t.item == on.item && t.kind == on.kind;
            return things.into_iter().any(is).then(olo_kit::found::now).flatten();
        }
        let path = &self.path;
        let marks = self.find_marks.as_mut()?;
        let mut found: Option<Found> = None;
        for thing in things {
            if !outline::matches(thing, &marks.words) {
                continue;
            }
            let found = found.get_or_insert_with(|| marks.found.clone());
            if !marks.taken && marks.current.as_ref().is_some_and(|m| m.is(&pin.name, path, thing)) {
                (marks.taken, found.current) = (true, true);
            }
        }
        found
    }

    /// [`Self::found_in`] a block's item `item`.
    pub(super) fn found_in_item(&mut self, pin: &PinInfo, things: &[Thing], item: usize) -> Option<Found> {
        let from = things.partition_point(|t| t.item < Some(item));
        self.found_in(pin, things[from..].iter().take_while(|t| t.item == Some(item)))
    }

    /// What `draw` makes, with `found` marked in it; in a grid's row, with what the row has
    /// marked.
    pub(super) fn marked<R>(&mut self, found: Option<Found>, draw: impl FnOnce(&mut Self) -> R) -> R {
        if self.row.is_some() { draw(self) } else { marking(found, || draw(self)) }
    }

    /// `drawn`, with what is marked in it: where that is the match Find is on, held so that
    /// it is brought into view as it is first laid out after Find goes to it.
    pub(super) fn find_held(&self, found: Option<&Found>, drawn: Element) -> Element {
        let Some(marks) = self.find_marks.as_ref().filter(|_| found.is_some_and(|f| f.current)) else { return drawn };
        if let Some(row) = &self.row_on {
            row.held.set(true);
        }
        let (seek, scroll) = (marks.seek.clone(), self.scroll.clone());
        div()
            .id(format!("pin-find-match {}", self.reveals))
            .w_full()
            .on_bounds_changed(move |b: &Bounds<Pixels>, cx| {
                if seek.replace(false) {
                    let top = b.origin.y - scroll.bounds().origin.y - scroll.offset().y;
                    scroll.reveal_in_middle(cx, top, top + b.size.height);
                }
            })
            .child(drawn)
            .into_element()
    }

    /// `boxed`, the box of `pin`, with its title marked where Find matches it.
    pub(super) fn title_marked(&mut self, pin: &PinInfo, boxed: BBox) -> Element {
        let found = if self.find_marks.is_some() { self.found_in(pin, [&outline::title_thing(pin)]) } else { None };
        marking(found, || boxed.into_element())
    }

    /// The board drawn, and the match Find has gone to in none of it: what is to be done
    /// about it, once.
    pub(super) fn find_hidden(&mut self) -> Option<FindMsg> {
        let marks = self.find_marks.as_mut()?;
        marks.opens = false;
        if marks.taken || !marks.seek.get() {
            return None;
        }
        marks.seek.set(false);
        Some(FindMsg::Hidden(marks.current.as_ref()?.pin.clone()))
    }

    /// Of a list's `things`, how many matches are in the items from its `from`th (in a grid's
    /// row that is a match, whether some of it is). Where the one Find is on is among them, to
    /// be shown ([`Marks::opens`]), and the list, whose fold is kept by `list`, is `folded`, Find
    /// holds the list open, in this drawing already.
    pub(super) fn found_past(&mut self, pin: &PinInfo, things: &[Thing], from: usize, list: &str, folded: &mut bool) -> usize {
        let Some(marks) = &self.find_marks else { return 0 };
        if self.row.is_some() {
            let hides = olo_kit::found::now().is_some() && things.iter().any(|t| t.item.is_some_and(|i| i >= from) && outline::holds(t, &marks.words) > 0);
            *folded &= !(hides && self.find_opens(pin, list));
            return usize::from(hides);
        }
        let past: Vec<&Thing> = things.iter().filter(|t| t.item.is_some_and(|i| i >= from) && outline::matches(t, &marks.words)).collect();
        let on = |t: &&Thing| marks.current.as_ref().is_some_and(|m| m.is(&pin.name, &self.path, t));
        if *folded
            && marks.opens
            && !marks.taken
            && past.iter().any(on)
            && let Some(find) = &mut self.find
        {
            find.held.get_or_insert_with(|| Held { pin: pin.name.clone(), ..Held::default() }).parts.push(list.to_owned());
            *folded = false;
        }
        past.len()
    }

    /// Whether Find opens the section of `pin` being drawn in a grid's cell, whose fold is kept
    /// by `key`: it hides some of the row Find is on. Held open from this drawing on.
    pub(super) fn find_opens_section(&mut self, pin: &PinInfo, key: &str) -> bool {
        if self.row_on.is_none() {
            return false;
        }
        let words = self.gathered(pin, &self.project.clone());
        let Some(marks) = &self.find_marks else { return false };
        // (Not its title and line, which show with it folded.)
        let hides = words.in_cells(&self.path).iter().any(|t| t.path.len() > self.path.len() && outline::holds(t, &marks.words) > 0);
        hides && self.find_opens(pin, key)
    }

    /// Whether Find opens `part` of `pin`, folded over some of the row it is on: where it has
    /// just gone there, or the pin changed while the row was drawn and the person didn't fold
    /// that part themselves.
    fn find_opens(&mut self, pin: &PinInfo, part: &str) -> bool {
        let Some(marks) = self.find_marks.as_ref().filter(|m| m.opens && self.row_on.is_some()) else { return false };
        let opens = marks.seek.get() || !self.folded_by_me(pin, part);
        let Some(find) = self.find.as_mut().filter(|f| opens && !f.let_go.iter().any(|p| p == part)) else { return false };
        find.held.get_or_insert_with(|| Held { pin: pin.name.clone(), ..Held::default() }).parts.push(part.to_owned());
        true
    }

    /// The first of a command's `things` that has a word looked for, a line of it, where it is
    /// in the row Find is on.
    pub(super) fn first_in_row(&self, things: &[Thing]) -> Option<usize> {
        let marks = self.find_marks.as_ref().filter(|_| self.row_on.is_some())?;
        things.iter().find(|t| t.item.is_some() && outline::holds(t, &marks.words) > 0)?.item
    }

    /// Where in `line` the first word looked for is: bytes of it.
    pub(super) fn first_found(&self, line: &str) -> Option<std::ops::Range<usize>> {
        self.find_marks.as_ref()?.found.ranges(line).into_iter().next()
    }

    /// What is marked in each of a table's `rows` rows, as its cells' drawing has them, and
    /// which row is the match Find is on, or in the grid's row that is, the part of it brought
    /// into view.
    pub(super) fn found_in_rows(&mut self, pin: &PinInfo, things: &[Thing], rows: usize) -> (Rc<[Option<Found>]>, Option<usize>) {
        if things.is_empty() {
            return (Rc::new([]), None);
        }
        // (In a grid's row, its words are marked as all of the row's are: as strongly in each of
        // its rows, whichever is brought into view.)
        let of_row = if self.row.is_some() { olo_kit::found::now() } else { None };
        let (mut found, mut on) = (vec![None; rows], None);
        for thing in things {
            let Some(row) = thing.item.filter(|row| *row < rows) else { continue };
            let own = self.found_in(pin, [thing]);
            if own.as_ref().is_some_and(|own| own.current) {
                on = on.or(Some(row));
            }
            found[row] = match &of_row {
                Some(found) => self.find_marks.as_ref().filter(|m| outline::holds(thing, &m.words) > 0).map(|_| found.clone()),
                None => own,
            };
        }
        (found.into(), on)
    }

    /// Whether Find has gone to its match and not brought it into view yet.
    pub(super) fn find_seeks(&self) -> bool {
        self.find_marks.as_ref().is_some_and(|m| m.seek.get())
    }
}

impl ArmadaApp {
    /// The find bar, where it is open, `width` across.
    pub(super) fn pins_find_bar(&mut self, cx: &mut Cx<Self>, width: f32) -> Option<Element> {
        let find = self.pins_pane.find.as_ref()?;
        let said = find_said(&find.query, find.matches.len().min(MOST_MATCHES), find.current, None);
        let said = if find.matches.len() > MOST_MATCHES { format!("{said}+") } else { said };
        let found = !find.matches.is_empty();
        Some(find_row(cx, width, &find.field, said, found, cx.msg_with(|back: &bool| Msg::Pins(PinsMsg::Find(FindMsg::Step(*back)))), cx.msg_with(|_: &()| Msg::Pins(PinsMsg::Find(FindMsg::Close)))))
    }

    pub(super) fn find_message(&mut self, msg: FindMsg, cx: &mut Cx<Self>) {
        match msg {
            FindMsg::Open => {
                // (Its bar is the board's.)
                self.board_back(cx);
                self.find_open(cx);
                if let Some(find) = &self.pins_pane.find {
                    find.field.update(cx, |f, cx| f.select_all_text(cx));
                    find.field.focus(cx);
                }
            }
            FindMsg::Close => {
                self.find_keep(cx);
                self.pins_pane.find = None;
                self.pins_pane.find_marks = None;
            }
            FindMsg::Typed => {
                let Some(find) = &self.pins_pane.find else { return };
                let query = find.field.read(cx).text().to_owned();
                self.find_again(query);
                if let Some(find) = &mut self.pins_pane.find {
                    (find.current, find.was_on) = ((!find.matches.is_empty()).then_some(0), None);
                }
                self.go_to_match(cx);
            }
            FindMsg::Step(back) => {
                let Some(find) = &mut self.pins_pane.find else { return };
                let n = find.matches.len().min(MOST_MATCHES);
                if n == 0 {
                    return;
                }
                (find.current, find.was_on) = (Some(find.step(back, n)), None);
                self.go_to_match(cx);
            }
            FindMsg::Hidden(pin) => self.pin_asked_for(pin, cx),
            FindMsg::Pressed => {
                if !self.pins_pane.latch_pressed.take() {
                    self.find_keep(cx);
                }
            }
        }
        cx.invalidate();
    }

    /// Whether Find's bar is open (⌘G goes on to the next match).
    pub(crate) fn pins_finding(&self) -> bool {
        self.pins_pane.find.is_some()
    }

    /// Find's bar there, made where it isn't.
    fn find_open(&mut self, cx: &mut Cx<Self>) {
        if self.pins_pane.find.is_some() {
            return;
        }
        let field = cx.new_view(|_| TextField::new().name("Find in Pins").hint("Find in Pins").keeps_enter());
        cx.subscribe(&field, |this, event: &TextFieldEvent, cx| match event {
            TextFieldEvent::Changed => this.message(Msg::Pins(PinsMsg::Find(FindMsg::Typed)), cx),
            TextFieldEvent::Entered => this.message(Msg::Pins(PinsMsg::Find(FindMsg::Step(false))), cx),
            TextFieldEvent::Typed(_) => {}
        });
        self.pins_pane.find = Some(PinFind {
            field,
            query: String::new(),
            matches: Vec::new(),
            current: None,
            was_on: None,
            held: None,
            let_go: Vec::new(),
            placed: HashMap::new(),
            order: HashMap::new(),
            gathered: HashMap::new(),
        });
    }

    /// Find's bar, while it is open: kept with the window.
    pub(crate) fn find_saved(&self) -> Option<SavedFind> {
        self.pins_pane.find.as_ref().map(|f| SavedFind { query: f.query.clone(), on: f.on().cloned(), held: f.held.clone(), let_go: f.let_go.clone() })
    }

    /// Find's bar open again as the window was left, on the match it was on once the pins
    /// come ([`Self::find_kept`]).
    pub(crate) fn find_restored(&mut self, saved: SavedFind, cx: &mut Cx<Self>) {
        self.find_open(cx);
        if let Some(find) = &mut self.pins_pane.find {
            find.field.update(cx, |f, cx| f.set_text(saved.query.clone(), cx));
            (find.query, find.was_on, find.held, find.let_go) = (saved.query, saved.on, saved.held, saved.let_go);
        }
        self.find_kept();
    }

    /// The pins changed under Find: its matches found again, on the one it was on where that
    /// is still there ([`PinFind::still`]), else on none till the person steps on. Nothing is
    /// opened, folded or scrolled, but where that match was drawn, what now hides it is held
    /// open ([`Self::still_held`]).
    pub(crate) fn find_kept(&mut self) {
        let Some(find) = &mut self.pins_pane.find else { return };
        let (query, was, placed) = (find.query.clone(), find.on().cloned(), std::mem::take(&mut find.placed));
        find.was_on.clone_from(&was);
        let seeks = self.pins_pane.find_seeks();
        let drawn = self.pins_pane.find_marks.as_ref().is_some_and(|m| m.taken || m.opens);
        self.find_again(query);
        let Some(find) = &mut self.pins_pane.find else { return };
        find.current = match &was {
            Some(was) => find.still(was),
            None => (!find.matches.is_empty()).then_some(0),
        };
        if let Some(on) = find.current.map(|i| find.matches[i].clone()) {
            find.was_on = None;
            if let Some(was) = was {
                let mut held = find.held.take().unwrap_or_else(|| Held { pin: on.pin.clone(), ..Held::default() });
                // (What is kept by its place is where its block went, else where the match is now,
                // and only while it folds.)
                let own: Vec<String> = find.gathered.get(&on.pin).map(|words| on.folds(&words.of.folds).map(fold_key).collect()).unwrap_or_default();
                let over = |part: &String| on.sections.contains(part) || own.contains(part);
                let moved = |part: &String| match rows::local_path(part) {
                    None => part.clone(),
                    Some(path) if path == was.path => rows::local_fold(&on.path),
                    Some(path) => path.strip_prefix(was.inside().as_slice()).map_or_else(|| part.clone(), |rest| rows::local_fold(&[on.inside().as_slice(), rest].concat())),
                };
                for parts in [&mut held.parts, &mut find.let_go] {
                    *parts = parts.iter().map(|part| placed.get(part).cloned().flatten().filter(over).unwrap_or_else(|| moved(part))).filter(over).collect();
                }
                let held = self.still_held(held, &was, &on, drawn);
                if let Some(find) = &mut self.pins_pane.find {
                    find.held = held.some();
                }
            }
        }
        self.find_parts_kept(&placed);
        self.mark_current(seeks);
        if let Some(marks) = &mut self.pins_pane.find_marks {
            marks.opens |= drawn;
        }
    }

    /// The match Find was on went, and what it holds open stays till the person steps on: where
    /// that is now (`placed`), and only what its pin still folds. (Kept by its place alone, it
    /// held open another list that came there.)
    fn find_parts_kept(&mut self, placed: &HashMap<String, Option<String>>) {
        let Self { pins, pins_pane, .. } = self;
        let Some(find) = pins_pane.find.as_mut().filter(|f| f.current.is_none()) else { return };
        let Some(pin) = find.was_on.as_ref().and_then(|was| pins.iter().find(|p| p.name == was.pin)) else { return };
        let mut held = find.held.take().unwrap_or_default();
        if !held.parts.is_empty() || !find.let_go.is_empty() {
            let ids = olo_armada_proto::pin_view::section_ids(&pin.view);
            let folds = |part: &String| match rows::local_path(part) {
                Some(path) => fold_at(&pin.view, &pin.data, &path).is_some_and(|fold| fold_key(&fold) == *part),
                None => ids.contains(part),
            };
            for parts in [&mut held.parts, &mut find.let_go] {
                *parts = parts.iter().filter_map(|part| placed.get(part).cloned().unwrap_or_else(|| Some(part.clone()))).filter(folds).collect();
            }
        }
        find.held = held.some();
    }

    /// What Find holds open for its match, `was` till the pins changed and `on` now, of what
    /// it held till then and still is over it (`held`). What the person has closed over it stays
    /// closed: their own fold, or what they let go of. Where the match was `drawn`, what others
    /// have closed over it since is held too: a band its pin was put in, and a fold of its band,
    /// its pin or a section it is in. (Another list that hides it is held as the board is drawn:
    /// [`PinsPane::found_past`].)
    fn still_held(&self, mut held: Held, was: &Match, on: &Match, drawn: bool) -> Held {
        let Some(pin) = self.pins.iter().find(|p| p.name == on.pin) else { return held };
        let pane = &self.pins_pane;
        if was.band != on.band {
            let shown = drawn || held.band.is_some();
            held.band = on.band.clone().filter(|band| shown && self.band_folded(band));
        }
        if !drawn {
            return held;
        }
        if let Some(band) = on.band.as_ref().filter(|band| self.band_folded(band) && !self.band_folded_by_me(band)) {
            held.band = Some(band.clone());
        }
        // (A pin folded shows its title.)
        held.whole |= on.kind != Kind::Pin && pane.own_folded(pin) && !pane.folded_by_me(pin, "");
        for id in &on.sections {
            let folded = olo_armada_proto::pin_view::section_of(&pin.view, id).is_some_and(|block| pane.own_section_folded(pin, block));
            if folded && !pane.folded_by_me(pin, id) && !held.parts.contains(id) {
                held.parts.push(id.clone());
            }
        }
        held
    }

    /// The person folds `what`: where the match Find is on is in it, whether that still shows is
    /// known once the board is next drawn. (The pins may come again before that. A fold of
    /// anything else leaves it drawn as it was.)
    pub(super) fn find_folded_over(&mut self, what: Folding) {
        let Some(find) = &self.pins_pane.find else { return };
        let Some(on) = find.on() else { return };
        let hides = match what {
            Folding::Pins(names) => names.is_empty() || names.contains(&on.pin),
            // (A row still shows with something in its cells folded.)
            Folding::Part(pin, part) => {
                let past_fold = |f: &Fold| !f.cell && fold_key(f) == part && f.shows.is_some_and(|n| on.item >= Some(n));
                on.pin == pin && (on.sections.iter().any(|s| s == part) || find.gathered.get(pin).is_some_and(|words| on.folds(&words.of.folds).any(past_fold)))
            }
            Folding::Band(band) => on.band.as_deref() == Some(band),
        };
        if let Some(marks) = self.pins_pane.find_marks.as_mut().filter(|_| hides) {
            (marks.taken, marks.opens) = (false, false);
        }
    }

    /// A section or list of pin `pin` folded or opened, for the person: where its words are by
    /// its folds, Find's matches found again.
    pub(super) fn part_folded(&mut self, pin: &str) {
        self.pins_pane.folds += 1;
        if self.pins_pane.find.as_ref().and_then(|f| f.gathered.get(pin)).is_some_and(|words| words.folds.is_some()) {
            self.find_kept();
        }
    }

    /// The pin Find held open was taken away: held no more.
    pub(super) fn find_held_kept(&mut self) {
        if let Some(find) = &mut self.pins_pane.find
            && find.held.as_ref().is_some_and(|h| !self.pins.iter().any(|p| p.name == h.pin))
        {
            find.held = None;
        }
    }

    /// Another project's pins take the board, or another host's: what Find held open here is
    /// folded as the person had it, and neither the match it was on nor the words it gathered
    /// are of the other's, whose pins may have the same names.
    pub(crate) fn find_left(&mut self) {
        if let Some(find) = &mut self.pins_pane.find {
            (find.current, find.was_on, find.held) = (None, None, None);
            find.let_go.clear();
            find.placed.clear();
            find.order.clear();
            find.gathered.clear();
        }
    }

    /// What Find holds open, opened for the person as if they had: kept by the host as any
    /// fold of theirs is, and its changes seen once it has shown a moment.
    pub(super) fn find_keep(&mut self, cx: &mut Cx<Self>) {
        let Some(Held { pin, whole, band, parts }) = self.pins_pane.find.as_mut().and_then(|f| f.held.take()) else { return };
        let Some(info) = self.pins.iter().find(|p| p.name == pin) else { return };
        // (Those it still has: its agent may have taken one away since.)
        let known = olo_armada_proto::pin_view::section_ids(&info.view);
        let parts: Vec<String> = parts.into_iter().filter(|part| part.starts_with(rows::LOCAL_FOLD) || known.contains(part)).collect();
        if let Some(band) = band {
            self.fold_band(band, false, cx);
        }
        self.open_for_me(&pin, whole, parts, cx);
        self.changed_seen(cx);
    }

    /// The keyboard came into pin `pin`.
    pub(super) fn pin_entered(&mut self, pin: &str, cx: &mut Cx<Self>) {
        if self.pins_pane.held_in(pin).is_some() {
            self.find_keep(cx);
        }
    }

    /// A press on the board: in the pin Find holds open, that is said once every part of the
    /// board has heard it, its latches too. (Asked by the pin under the pointer: a link's
    /// press goes no further than the link.)
    pub(super) fn board_pressed(&mut self, e: &MouseDownEvent, cx: &mut Cx<Self>) {
        self.pins_pane.latch_pressed.set(false);
        if e.button == MouseButton::Left && self.pins_pane.pointer.as_ref().is_some_and(|pin| self.pins_pane.held_in(pin).is_some()) {
            cx.messenger().send(Msg::Pins(PinsMsg::Find(FindMsg::Pressed)));
        }
    }

    /// The person folded band `band` (Resolved: `""`): whether Find held it open, so that
    /// folds it and nothing is kept.
    pub(super) fn find_lets_go_band(&mut self, band: &str) -> bool {
        self.find_folded_over(Folding::Band(band));
        let pin = self.pins_pane.find.as_ref().and_then(|f| f.held.as_ref()).map(|h| h.pin.clone());
        let has_it = pin.and_then(|name| self.pins.iter().find(|p| p.name == name)).and_then(board::band_of).as_deref() == Some(band);
        self.pins_pane.let_go_band(band, has_it)
    }

    /// Every pin folded by the person: Find holds none open.
    pub(super) fn find_lets_go(&mut self) {
        if let Some(find) = &mut self.pins_pane.find {
            find.held = None;
        }
    }

    /// The match Find is on, marked as the board is next drawn, and (`seek`) brought into
    /// view.
    fn mark_current(&mut self, seek: bool) {
        let on = self.pins_pane.find.as_ref().and_then(|f| f.matches.get(f.current?)).cloned();
        if let Some(marks) = &mut self.pins_pane.find_marks {
            marks.seek.set(seek && on.as_ref().is_some_and(|m| m.kind != Kind::Pin));
            marks.opens = seek;
            marks.current = on;
        }
    }

    /// The matches of `query` found again, in the board's order: each pin's title, its
    /// sections and its blocks' words, in its view's order.
    fn find_again(&mut self, query: String) {
        let Self { pins, pin_bands, pins_pane, .. } = self;
        let Some(find) = &mut pins_pane.find else { return };
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        find.query = query;
        let groups = page_order(pins, pin_bands);
        // Leave room between pins for a missing match. Next and
        // Previous use the nearest surviving pin that came before it.
        let mut order: HashMap<_, _> = groups.iter().flat_map(|group| group.pins()).enumerate().map(|(i, pin)| (pin.name.clone(), 2 * i + 1)).collect();
        find.gathered.retain(|name, _| order.contains_key(name));
        if let Some(was) = &find.was_on
            && !order.contains_key(&was.pin)
        {
            let before = find.order.get(&was.pin).copied().unwrap_or(usize::MAX);
            let after = find.order.iter().filter(|(_, old)| **old < before).filter_map(|(name, old)| order.get(name).map(|now| (*old, *now))).max_by_key(|(old, _)| *old).map_or(0, |(_, now)| now + 1);
            order.insert(was.pin.clone(), after);
        }
        find.order = order;
        let mut matches = Vec::new();
        'found: for group in groups {
            let band = match &group {
                Group::Loose(_) => None,
                Group::Band(band, _) => Some(band.name.clone()),
                Group::Resolved(_) => Some(RESOLVED_BAND.to_owned()),
            };
            for pin in group.pins() {
                let gathered = pins_pane.gathered(pin, pins);
                for thing in gathered.things.iter().filter(|t| outline::matches(t, &words)) {
                    let mut sections = thing.in_sections.clone();
                    if sections.last().is_some_and(|last| own_section(&pin.view, &thing.place) == Some(last.as_str())) {
                        sections.pop();
                    }
                    matches.push(Match { pin: pin.name.clone(), kind: thing.kind, words: thing.words.clone(), path: thing.path.clone(), item: thing.item, sections, band: band.clone() });
                    if matches.len() > MOST_MATCHES {
                        break 'found;
                    }
                }
            }
        }
        if let Some(find) = &mut pins_pane.find {
            find.matches = matches;
        }
        let found = Found::new(words.iter().map(String::as_str), false);
        pins_pane.find_marks = Some(Marks { words, found, current: None, taken: false, opens: false, seek: Rc::default() });
    }

    /// What the person has folded over match `on`, for Find to hold open.
    fn over_match(&self, on: &Match) -> Option<Held> {
        let pin = self.pins.iter().find(|p| p.name == on.pin)?;
        let folded = |id: &&String| olo_armada_proto::pin_view::section_of(&pin.view, id).is_some_and(|b| self.pins_pane.own_section_folded(pin, b));
        Held { pin: on.pin.clone(), whole: self.pins_pane.own_folded(pin), band: on.band.clone().filter(|b| self.band_folded(b)), parts: on.sections.iter().filter(folded).cloned().collect() }.some()
    }

    /// The match Find is on, shown: what the person has folded over it held open, the last
    /// one's folded again, and it brought into view, marked as the one it is on. (A list
    /// that hides it, and what does in its row, is held as the board is drawn: `found_past`,
    /// `find_opens`.)
    fn go_to_match(&mut self, cx: &mut Cx<Self>) {
        self.mark_current(true);
        let on = self.pins_pane.find.as_ref().and_then(|f| f.matches.get(f.current?)).cloned();
        let held = on.as_ref().and_then(|on| self.over_match(on));
        if let Some(find) = &mut self.pins_pane.find {
            find.held = held;
            find.let_go.clear();
        }
        let Some(found) = on else { return };
        // (A title, by its pin; what is in one, by itself, in a holder of its own: `find_held`.)
        self.board_back(cx);
        self.pin_asked_for(found.pin, cx);
        if found.kind != Kind::Pin {
            self.pins_pane.reveal = None;
        }
    }
}
