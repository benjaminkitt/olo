//! BColumnListView: a sunken list with a header of columns (a click
//! sorts, again reverses, where the app sorts it: [`ColumnListView::on_sort`],
//! and a title with none takes no press; the dividers drag to resize; a title dragged
//! sideways moves its column, the others making room as it goes, as
//! BColumnListView's did; the order and widths kept for the app by the
//! list's id), the selection every file manager has ([`ListState`]: a
//! click, ⇧ for a range, ⌘ to add or take away, a band dragged over
//! rows, the arrows, Page Up and Down, Home and End, ⇧ with them to grow
//! it, ⌘A all, typing to go to a name), a double click or Return to
//! open, a right click for a context menu, and BeOS scroll bars
//! (sideways too, when the columns are wider together than the view).
//!
//! The app's view keeps the list's state in a [`ListModel`] and draws
//! each cell itself ([`Cell`]). Only the rows near what shows exist
//! (`uniform_rows`): each is an element of its own in the window's
//! tree, drawn once and kept (while its [`ColumnListView::row_key`]
//! says it shows the same), and the window's stage scrolls them with
//! nothing drawn again; the window makes more, a run at a time, as they
//! come near, without the app's view saying what it shows again. Agents read each row
//! (`Row`, named by its cells' text, selected or not) and each column
//! (`ColumnHeader`, sorted or not, which way as its value, and clickable
//! where a click sorts by it).

use std::{
    cell::{Ref, RefCell, RefMut},
    collections::HashMap,
    rc::Rc,
};

use olo_interface::{
    Bounds, ContentMask, CursorStyle, Cx, Element, FocusHandle, Font, FontWeight, Hsla, InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Painter, ParentElement as _, PathBuilder, Pixels, Point, ScrollHandle, SharedString, Styled as _, TextRun, View, WindowCx, agent, canvas, control_canvas, div, point, px, size, uniform_rows,
    view_canvas,
};
use olo_kit_base::{
    list::{ListState, Mods, SelectionBand, TypeSelect},
    metrics as m,
};

use super::scroll::{SCROLL_BAR, ScrollBar};
use crate::{style, theme};

/// The header's height.
pub const HEADER_HEIGHT: f32 = 18.0;

/// How tall a column list is that shows exactly `rows` rows of
/// `row_height`, with its header (or without) and its frame, at the
/// scale things are drawn at now: the height to give a list that is to
/// fit so many. Worked out as the list places its own parts, on device
/// pixels. (`HEADER_HEIGHT` + the rows + the frame, added up by an app,
/// came a fraction of a pixel short at 1.25× and 1.75×, where the
/// header's foot rounds up: a list whose rows all showed had a knob in
/// its scroll bar and arrows to press. Both reviewers, of Rex's Hosts
/// and Ports, 2026-11-23.)
pub fn list_height(rows: usize, row_height: f32, header: bool) -> f32 {
    let s = olo_interface::scale_factor();
    let dev = |v: f32| (v * s).round() / s;
    let edge = style::line_pixels(s) * 2.0 / s;
    let head = if header { dev(edge + HEADER_HEIGHT) } else { edge };
    head + rows as f32 * row_height + edge
}
/// A column: its title, width, and which side its text keeps to.
#[derive(Clone, Debug)]
pub struct Column {
    pub title: SharedString,
    source: SharedString,
    pub width: f32,
    pub align: style::Align,
    pub min_width: f32,
    /// A click on its title sorts by it, where the list sorts
    /// ([`ColumnListView::on_sort`]).
    pub sorts: bool,
}

impl Column {
    pub fn new(title: impl Into<SharedString>, width: f32) -> Column {
        let source = title.into();
        Column { title: crate::words::of(source.clone()), source, width, align: style::Align::Left, min_width: 24.0, sorts: true }
    }

    /// Its title takes no press, in a list that sorts by the others: a
    /// narrow column of marks with no title, which has no room for the
    /// arrow and nothing to say what it would sort by.
    pub fn no_sort(mut self) -> Self {
        self.sorts = false;
        self
    }

    /// Its text on the right (numbers).
    pub fn right(mut self) -> Self {
        self.align = style::Align::Right;
        self
    }

    /// Its text in the middle (marks, checkmarks).
    pub fn center(mut self) -> Self {
        self.align = style::Align::Center;
        self
    }

    /// No narrower than its title needs in the person's language: for a
    /// column of a set width, whose title a longer language would cut
    /// ("Program", 70 points, read "Progra…" in German). Called after
    /// the width is given, and after [`Column::no_sort`] where it has
    /// one; the column beside it that has the rest is worked out from
    /// these. A column that sorts is measured as its title is drawn
    /// when the list is sorted by it: bold, with the arrow beside it
    /// (the Jobs view's "Locks" read "Lo…" so).
    pub fn fits_title(mut self) -> Self {
        let (weight, arrow) = if self.sorts { (FontWeight::BOLD, SORT_ARROW_ROOM) } else { (FontWeight::NORMAL, 0.0) };
        let title = f32::from(style::text_width(self.title.clone(), style::PLAIN_SIZE, style::ui_font(weight)));
        self.width = self.width.max((title + 2.0 * m::CELL_INSET + arrow).ceil() + 1.0);
        self
    }
}

/// What a row has in a column, to sort by as a person means it
/// ([`ListModel::sort_rows`]).
#[derive(Clone, Debug, PartialEq)]
pub enum SortKey {
    /// Words, as names are sorted: case not counting, nor the accents of
    /// the Latin alphabet's letters ("Ärger" with the A's, "é" with "e"),
    /// but "ñ" after "n", a letter of its own in Spanish; "ё" with "е";
    /// any other letter by its code ("й" after "и", Hindi's vowel signs,
    /// Chinese, Japanese and Korean). Where two differ by nothing else,
    /// the plain one first ("Arger" before "Ärger", both before "Zug").
    /// Runs of digits by their value ("host-2" before "host-10":
    /// `files::natural_cmp`).
    Text(String),
    /// A number, a size, a count.
    Number(f64),
    /// A time, in one clock's units (seconds or milliseconds since the
    /// epoch): the earliest first, ascending.
    Time(i64),
    /// A state, by how much it wants the person: the most first,
    /// ascending (0 a fault, then what waits on them, then what runs).
    Rank(u32),
    /// Nothing to sort by: last, whichever way the column is turned.
    None,
}

impl SortKey {
    /// The order of `self` and `other`, ascending, neither
    /// [`SortKey::None`] (which goes last either way). Two of different
    /// kinds, in a column that mixes them, by kind (numbers before
    /// words): a whole order, which a sort needs (one that called them
    /// alike can panic in the standard library's).
    fn cmp(&self, other: &SortKey) -> std::cmp::Ordering {
        let kind = |key: &SortKey| match key {
            SortKey::Number(_) => 0,
            SortKey::Time(_) => 1,
            SortKey::Rank(_) => 2,
            SortKey::Text(_) => 3,
            SortKey::None => 4,
        };
        match (self, other) {
            (SortKey::Text(a), SortKey::Text(b)) => olo_kit_base::files::natural_cmp(a, b),
            (SortKey::Number(a), SortKey::Number(b)) => a.total_cmp(b),
            (SortKey::Time(a), SortKey::Time(b)) => a.cmp(b),
            (SortKey::Rank(a), SortKey::Rank(b)) => a.cmp(b),
            (a, b) => kind(a).cmp(&kind(b)),
        }
    }
}

/// `text` as the languages Olo speaks sort it, to compare by: a Latin
/// letter's accents taken off ("Ä" with "A", "é" with "e", "ç" with "c"),
/// but "ñ", a letter of its own after "n" in Spanish, kept as "n" and its
/// tilde (which comes after every letter of the Latin alphabet); "ё" as
/// "е"; every other letter as it comes, composed ("й", a letter of its own,
/// after "и"; Devanagari's vowel signs and virama; Chinese, Japanese and
/// Korean), compared by its code.
fn unaccented(text: &str) -> String {
    use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
    let mut out = String::with_capacity(text.len());
    // (Whether the last letter written is one of the Latin alphabet's: a mark
    // that didn't compose with it is one of its accents.)
    let mut latin = false;
    for c in text.nfc() {
        match c {
            'ñ' | 'Ñ' => {
                out.push(if c == 'ñ' { 'n' } else { 'N' });
                out.push('\u{303}');
                latin = false;
            }
            'ё' => out.push('е'),
            'Ё' => out.push('Е'),
            c if is_combining_mark(c) && latin => {}
            c if !c.is_ascii() => {
                let mut parts = std::iter::once(c).nfd();
                match parts.next() {
                    // (A Latin letter with accents: the letter alone.)
                    Some(letter) if letter.is_ascii_alphabetic() && parts.all(is_combining_mark) => {
                        out.push(letter);
                        latin = true;
                    }
                    _ => {
                        out.push(c);
                        latin = false;
                    }
                }
            }
            c => {
                out.push(c);
                latin = c.is_ascii_alphabetic();
            }
        }
    }
    out
}

/// What the pointer is doing to the list.
#[derive(Clone)]
enum Drag {
    /// A press on the rows: where (in the content, so a band stays put
    /// as it scrolls, and in the window), on which row, the selection a
    /// band would start from, whether it has become one and where the
    /// pointer is; `defer`: a press on a selected row leaves the
    /// selection (to drag it) and takes the row alone at the release;
    /// `open`: the second press of a double click, which opens the row
    /// at its release unless it was dragged; `click`: a press alone, no
    /// key held with it, which hasn't moved ([`ColumnListView::on_click`]).
    Press { from: Point<Pixels>, at: Point<Pixels>, row: Option<usize>, base: SelectionBand, band: bool, now: Point<Pixels>, defer: bool, open: bool, click: bool },
    /// A column's title held (by its own index, wherever it shows): it
    /// sorts at the release over it, or, dragged sideways (`moved`), it
    /// moves the column.
    Title { column: usize, x: Pixels, moved: bool },
    /// A divider dragged: which column's, from where, at what width.
    Divider { column: usize, x: Pixels, width: f32 },
}

struct Model {
    state: ListState,
    scroll: ScrollHandle,
    focus: FocusHandle,
    /// A command can put the list's keyboard on a title. It never
    /// creates another Tab stop.
    header_cursor: Option<usize>,
    sortable: Option<Rc<[Column]>>,
    /// The widths the person dragged columns to, by their keys (a
    /// table whose columns come and go, as Activity's GPUs', keeps them).
    widths: HashMap<SharedString, f32>,
    fit_columns: bool,
    /// The columns left to right, by their keys, as the person moved
    /// them (empty: as given; a column not in it where it was given).
    order: Vec<SharedString>,
    /// The order and widths kept for the list's id were read.
    arranged: bool,
    /// Old headings that haven't appeared yet, as on a narrow screen.
    old_headings: bool,
    /// Where something dragged over the list would go
    /// ([`ListModel::mark_drop`]).
    mark: Option<Option<usize>>,
    typing: TypeSelect,
    drag: Option<Drag>,
    /// The row the left button last went down on (None: past the rows).
    pressed: Option<usize>,
    // A cancelled band gets no mouse-up to repaint the overlay.
    band_cancellations: u64,
    rows_revision: u64,
    /// How many rows it had and how tall each was, as last shown.
    rows: usize,
    row_height: f32,
    // Most recent viewport tall enough to show a complete row.
    viewport: Option<(Pixels, Pixels)>,
    /// The cells something is over (`ColumnListView::over_cell`), in the
    /// content: a press on one is that thing's.
    over: Vec<Bounds<Pixels>>,
    /// What draws the rows' cells, as the view last said (a
    /// `RowPainter<V>`): every row draws with it, so one kept from an
    /// earlier `body` (its key unchanged) never draws with what that
    /// `body` captured.
    painter: Option<Rc<dyn std::any::Any>>,
    /// The app's rows in the order shown, where it sorts them
    /// ([`ListModel::sort_rows`]).
    sorted: Option<Sorted>,
    /// In a bare list ([`ColumnListView::bare`]): whether the pointer is
    /// over its rows, the row under it, which is lit, and the drawing
    /// behind the rows that lights it.
    pointed: bool,
    lit: Option<usize>,
    lit_by: Option<olo_interface::NodeRef>,
    /// It may take the keyboard (unless [`ColumnListView::keyboard`]
    /// said not, as last shown).
    keyboard: bool,
    /// Each shown row's cells that are links, as it was last drawn
    /// ([`Cell::link`]); the one under the pointer (its row and column),
    /// and the one a press began on.
    links: HashMap<usize, LinkSpots>,
    link_lit: Option<(usize, usize)>,
    link_pressed: Option<(usize, usize)>,
    /// The layer over the rows that draws the lit link's underline.
    link_by: Option<olo_interface::NodeRef>,
}

impl Model {
    fn cancel_row_press(&mut self) {
        self.link_pressed = None;
        self.pressed = None;
        if let Some(Drag::Press { band, .. }) = &self.drag {
            if *band {
                self.band_cancellations += 1;
            }
            self.drag = None;
        }
    }
}

/// A cell that is a link, as its row last drew it: its column, where its
/// words are across the row and its underline down it (from the row's
/// corner), and its tip.
#[derive(Clone)]
struct LinkSpot {
    column: usize,
    x0: f32,
    x1: f32,
    under: f32,
    tip: SharedString,
}

type LinkSpots = smallvec::SmallVec<[LinkSpot; 1]>;

/// The app's rows in the order shown, and the sort that made it.
struct Sorted {
    order: Rc<[usize]>,
    by: Option<(usize, bool)>,
}

/// The cell painter and the columns, as the view last said.
struct RowPainter<V> {
    cell: Rc<dyn Fn(&V, &mut Cell, &mut Painter)>,
    columns: Rc<[Column]>,
}

/// A list's state, kept by the app's view from one `body` to the next
/// (a handle: clones are the same list).
#[derive(Clone)]
pub struct ListModel(Rc<RefCell<Model>>);

impl ListModel {
    /// A list's state; `multiple`: more than one row may be selected.
    pub fn new(multiple: bool) -> ListModel {
        ListModel(Rc::new(RefCell::new(Model {
            state: ListState { multiple, ..Default::default() },
            scroll: ScrollHandle::new(),
            focus: FocusHandle::new(),
            header_cursor: None,
            sortable: None,
            widths: HashMap::new(),
            fit_columns: false,
            order: Vec::new(),
            arranged: false,
            old_headings: false,
            mark: None,
            typing: TypeSelect::default(),
            drag: None,
            pressed: None,
            band_cancellations: 0,
            rows_revision: 0,
            rows: 0,
            row_height: m::LIST_ROW,
            viewport: None,
            over: Vec::new(),
            painter: None,
            sorted: None,
            pointed: false,
            lit: None,
            lit_by: None,
            keyboard: true,
            links: HashMap::new(),
            link_lit: None,
            link_pressed: None,
            link_by: None,
        })))
    }

    /// The link cell at `position` (in the window): its row as shown and its column, where
    /// the pointer is over its words ([`Cell::link`]).
    pub fn link_at(&self, position: Point<Pixels>) -> Option<(usize, usize)> {
        self.link_in(position, self.rows_bounds())
    }

    fn link_in(&self, p: Point<Pixels>, body: Bounds<Pixels>) -> Option<(usize, usize)> {
        let row = self.row_at(p, body)?;
        let m = self.0.borrow();
        let x = f32::from(p.x - body.left() - m.scroll.offset().x);
        m.links.get(&row)?.iter().find(|s| (s.x0..=s.x1).contains(&x)).map(|s| (row, s.column))
    }

    /// Row `row`'s first link cell from the left (as shown), its column and where its words
    /// begin, under them (in the window): where Return opens a row's link and the Menu key
    /// opens its menu.
    pub fn first_link(&self, row: usize) -> Option<(usize, Point<Pixels>)> {
        let body = self.rows_bounds();
        let m = self.0.borrow();
        let spot = m.links.get(&row)?.iter().min_by(|a, b| a.x0.total_cmp(&b.x0))?;
        let off = m.scroll.offset();
        Some((spot.column, point(body.left() + off.x + px(spot.x0), body.top() + off.y + px(row as f32 * m.row_height + spot.under + 2.0))))
    }

    /// Where cell (`row`, `column`: the column's own index of `columns`)
    /// is in the rows, from the first row's top left (as the list was
    /// last laid out, the columns as the person arranged them): what an
    /// element put over it (`ColumnListView::over_cell`) has to fit in.
    pub fn cell_bounds(&self, columns: &[Column], row: usize, column: usize) -> Bounds<Pixels> {
        let m = self.0.borrow();
        let order = order(&m, columns);
        let widths = shown_widths(&m, columns);
        let total: f32 = widths.iter().sum();
        let view = m.scroll.bounds().size.width;
        let sideways = view > px(0.0) && total > f32::from(view) + 0.5;
        let right = if sideways { px(total) } else { view };
        let at = order.iter().position(|&c| c == column).unwrap_or(0);
        let (x0, x1) = spans(&widths, px(0.0), right, sideways).get(at).copied().unwrap_or_default();
        Bounds::from_corners(point(x0, px(row as f32 * m.row_height)), point(x1, px((row + 1) as f32 * m.row_height)))
    }

    /// The cell in window coordinates at the current scroll position.
    /// For [`ColumnListView::on_press`], use the row as shown and the
    /// column's original index. The cell can extend past [`Self::rows_bounds`].
    pub fn cell_window_bounds(&self, columns: &[Column], row: usize, column: usize) -> Bounds<Pixels> {
        let cell = self.cell_bounds(columns, row, column);
        let scroll = &self.0.borrow().scroll;
        cell + (scroll.bounds().origin + scroll.offset())
    }

    /// What's selected, and how it's sorted.
    pub fn state(&self) -> Ref<'_, ListState> {
        Ref::map(self.0.borrow(), |m| &m.state)
    }

    /// The same, to change (the view says what it shows again after:
    /// `cx.invalidate()`).
    pub fn state_mut(&self) -> RefMut<'_, ListState> {
        RefMut::map(self.0.borrow_mut(), |m| &mut m.state)
    }

    /// The row a double click's second press is held on, as `on_open`
    /// will say it when the press is let go there; none while no such
    /// press is held.
    pub fn pending_open_row(&self) -> Option<usize> {
        match &self.0.borrow().drag {
            Some(Drag::Press { row: Some(r), open: true, band: false, .. }) => Some(*r),
            _ => None,
        }
    }

    /// Forgets the double click [`Self::pending_open_row`] says is held:
    /// let go, it opens, selects and drags nothing. For rows changed under
    /// the press, its row showing another item now (the one pressed gone,
    /// or moved), which its release would otherwise open, and take alone.
    /// Between the two presses, the second is a click on what is there now.
    pub fn cancel_pending_open(&self) {
        let mut m = self.0.borrow_mut();
        m.pressed = None;
        if matches!(m.drag, Some(Drag::Press { open: true, band: false, .. })) {
            m.drag = None;
        }
    }

    /// The list’s scroll position. Use set_offset_once_laid_out to
    /// restore a visit after replacing the rows.
    pub fn scroll(&self) -> ScrollHandle {
        self.0.borrow().scroll.clone()
    }

    /// Scrolls so `row` shows, in the middle when it didn't (a selection
    /// made in code: what's round it shows too).
    /// (Once its rows are laid out: a list that hasn't been shown yet,
    /// or whose rows changed in the same turn, has its view and ends
    /// only then.)
    pub fn reveal(&self, cx: &mut WindowCx, row: usize) {
        let (scroll, row_h) = (self.scroll(), self.0.borrow().row_height);
        scroll.reveal_in_middle(cx, px(row as f32 * row_h), px((row + 1) as f32 * row_h));
    }

    /// Keeps `row`, if any of it shows now, wholly in sight once the
    /// list is next laid out, by the least scroll: for a view that says
    /// something of the row chosen under its list, which is shorter for
    /// it. A row scrolled out of sight stays there. Said each time the
    /// view builds the list.
    pub fn keep_in_sight(&self, row: usize) {
        let (scroll, row_h) = (self.scroll(), self.0.borrow().row_height);
        let (top, bottom) = (row as f32 * row_h, (row + 1) as f32 * row_h);
        let from = -f32::from(scroll.offset().y);
        if bottom > from && top < from + f32::from(scroll.bounds().size.height) {
            scroll.reveal_span(px(top), px(bottom));
        }
    }

    /// Whether its last row shows (scrolled to the end, or all fit): a
    /// list that follows what's added (Log Viewer's live lines) keeps
    /// following only then.
    pub fn at_end(&self) -> bool {
        let h = self.scroll();
        f32::from(h.offset().y) <= -f32::from(h.max_offset().height) + 1.0
    }

    /// Scrolls to its last row, once the rows it has now are laid out.
    pub fn scroll_to_end(&self, cx: &mut WindowCx) {
        self.scroll().scroll_to_bottom(cx);
    }

    /// `columns` left to right, by their own indices: as the person
    /// moved them, else as given. What an agent reads as the order of
    /// the `ColumnHeader`s.
    pub fn column_order(&self, columns: &[Column]) -> Vec<usize> {
        order(&self.0.borrow(), columns)
    }

    /// Show `columns` in `order` (their own indices, left to right): an
    /// app's arrangement.
    pub fn set_column_order(&self, columns: &[Column], order: &[usize]) {
        self.0.borrow_mut().order = order.iter().copied().filter(|&i| i < columns.len()).map(|i| column_key(columns, i)).collect();
    }

    /// Show where something dragged over the list would go: `Some(row)`
    /// into that row (framed), `Some(None)` into what the list shows (its
    /// rows outlined), None nowhere. Said by the view before it says the
    /// list (in its `body`, from what its `drop_over` found with
    /// [`ListModel::row_under`]); the list draws it over its rows, with
    /// its band.
    pub fn mark_drop(&self, mark: Option<Option<usize>>) {
        self.0.borrow_mut().mark = mark;
    }

    /// Where the rows show in the window, as the list was last laid
    /// out (under the header, beside the scroll bar).
    pub fn rows_bounds(&self) -> Bounds<Pixels> {
        self.0.borrow().scroll.bounds()
    }

    /// The app's `rows` rows (by its own indices) in the order to show
    /// them: by the column the list is sorted by (`state().sort`, set by
    /// a click on a title where the list has [`ColumnListView::on_sort`]),
    /// `key` saying what row `row` has in column `column` (the column's
    /// own index of those given), ascending or turned; as the app has
    /// them where it isn't sorted, and among rows alike. Kept for the
    /// list: the view draws the app's row [`ListModel::app_row`] each
    /// row shown, and reads the selection as its own rows
    /// ([`ListModel::selected_rows`]). Where the order changes, what is
    /// selected, the ⇧ range's anchor and the row the keyboard is on
    /// stay on the same rows of the app's, and where the sort changed,
    /// the keyboard's row is scrolled into view. If the pressed row
    /// moves or disappears, the list cancels the press. Call this in
    /// the view's `body`, before the list.
    pub fn sort_rows(&self, cx: &mut WindowCx, rows: usize, key: impl Fn(usize, usize) -> SortKey) -> Rc<[usize]> {
        use std::cmp::Ordering;
        let sort = self.0.borrow().state.sort;
        let mut order: Vec<usize> = (0..rows).collect();
        if let Some((column, ascending)) = sort {
            // (Words with their accents taken off once a row, to compare by first.)
            let keys: Vec<(SortKey, Option<String>)> = (0..rows)
                .map(|row| {
                    let key = key(row, column);
                    let plain = match &key {
                        SortKey::Text(text) => Some(unaccented(text)),
                        _ => None,
                    };
                    (key, plain)
                })
                .collect();
            // (Stable: rows alike keep the app's order, whichever way.)
            order.sort_by(|&a, &b| {
                let o = match (&keys[a], &keys[b]) {
                    ((SortKey::None, _), (SortKey::None, _)) => return Ordering::Equal,
                    ((SortKey::None, _), _) => return Ordering::Greater,
                    (_, (SortKey::None, _)) => return Ordering::Less,
                    ((x, Some(p)), (y, Some(q))) => olo_kit_base::files::natural_cmp(p, q).then_with(|| x.cmp(y)),
                    ((x, _), (y, _)) => x.cmp(y),
                };
                if ascending { o } else { o.reverse() }
            });
        }
        let order: Rc<[usize]> = order.into();
        let mut m = self.0.borrow_mut();
        let (before, sorted_by) = match m.sorted.take() {
            Some(Sorted { order, by }) => (Some(order), by),
            None => (None, None),
        };
        let reveal = before.is_some() && sorted_by != sort;
        // (What was selected, as the app's rows, put where they are now: as the app has them
        // before any order was kept.)
        let moved = before.as_deref().map_or(order.iter().enumerate().any(|(shown, &row)| shown != row), |before| *before != *order);
        if moved {
            let mut shown_of = vec![usize::MAX; rows];
            for (shown, &row) in order.iter().enumerate() {
                shown_of[row] = shown;
            }
            let follow = |shown: usize| {
                let row = before.as_deref().map_or(Some(shown), |before| before.get(shown).copied())?;
                shown_of.get(row).copied().filter(|&s| s != usize::MAX)
            };
            m.state.remap_rows(follow);
            // The first click may already have ended. Its position
            // counts toward a double click only while it names that row.
            m.pressed = m.pressed.filter(|&row| follow(row) == Some(row));
            if let Some(Drag::Press { row, base: selection, .. }) = &mut m.drag {
                if row.is_some_and(|r| follow(r) != Some(r)) {
                    m.cancel_row_press();
                } else {
                    selection.base = selection.base.iter().filter_map(|&s| follow(s)).collect();
                }
            }
        }
        let cursor = m.state.cursor();
        m.sorted = Some(Sorted { order: order.clone(), by: sort });
        drop(m);
        if reveal && let Some(row) = cursor {
            self.reveal(cx, row);
        }
        order
    }

    /// The app's row shown `shown`th (as [`ListModel::sort_rows`] last
    /// ordered them; the same where the app doesn't sort).
    pub fn app_row(&self, shown: usize) -> usize {
        self.0.borrow().sorted.as_ref().and_then(|sorted| sorted.order.get(shown).copied()).unwrap_or(shown)
    }

    /// Where the app's `row` is shown, as the list is ordered now.
    pub fn shown_row(&self, row: usize) -> Option<usize> {
        match &self.0.borrow().sorted {
            Some(sorted) => sorted.order.iter().position(|&r| r == row),
            None => Some(row),
        }
    }

    /// The app's rows selected, in the order shown.
    pub fn selected_rows(&self) -> Vec<usize> {
        let shown: Vec<usize> = self.0.borrow().state.selected.iter().copied().collect();
        shown.into_iter().map(|s| self.app_row(s)).collect()
    }

    /// The app's row selected (the first shown, where there are more).
    pub fn selected_row(&self) -> Option<usize> {
        let shown = self.0.borrow().state.single()?;
        Some(self.app_row(shown))
    }

    /// The app's `row` selected alone, the keyboard on it.
    pub fn select_row(&self, row: usize) {
        if let Some(shown) = self.shown_row(row) {
            self.0.borrow_mut().state.select(shown);
        }
    }

    /// What of the rows is at `at` (in the window), as the list was last
    /// laid out: None outside where the rows show; `Some(None)` there
    /// but on no row (below the last); the row. For what's dragged over
    /// a list (onto a row, or into what the list shows).
    pub fn row_under(&self, at: Point<Pixels>) -> Option<Option<usize>> {
        let body = self.rows_bounds();
        body.contains(&at).then(|| self.row_at(at, body))
    }

    /// Where row `row` is in the window, as the list was last laid out
    /// and is scrolled now (it may be out of sight: clip to
    /// [`ListModel::rows_bounds`]).
    pub fn row_bounds(&self, row: usize) -> Bounds<Pixels> {
        let m = self.0.borrow();
        let body = m.scroll.bounds();
        Bounds { origin: point(body.left(), body.top() + m.scroll.offset().y + px(row as f32 * m.row_height)), size: size(body.size.width, px(m.row_height)) }
    }

    /// Cancels a press on a row or link, or a selection band. Use this
    /// when replacing rows while the user may still be dragging a column
    /// title or divider. [`Self::let_go`] ends those drags too.
    pub fn cancel_row_press(&self) {
        self.0.borrow_mut().cancel_row_press();
    }

    /// Forgets what a held button is doing to the list (a press on a row
    /// waiting for its release, a band, a column's title or divider
    /// held), so its moves and its release do nothing, and the row last
    /// pressed, so a quick press now is the first on whatever is there: for a
    /// list whose rows or columns are replaced under it (another file shown
    /// in the same list).
    pub fn let_go(&self) {
        let mut m = self.0.borrow_mut();
        m.cancel_row_press();
        m.drag = None;
    }

    /// Put away the held interaction and invalidate input handlers built
    /// for the previous rows. The view redraws after replacing them.
    pub(crate) fn rows_replaced(&self) {
        self.let_go();
        self.0.borrow_mut().rows_revision += 1;
    }

    fn has_rows_revision(&self, revision: u64) -> bool {
        self.0.borrow().rows_revision == revision
    }

    /// Gives the list the keyboard (none, where it never takes it:
    /// [`ColumnListView::keyboard`]).
    pub fn focus(&self, cx: &mut WindowCx) {
        let mut m = self.0.borrow_mut();
        if !m.keyboard {
            return;
        }
        if m.header_cursor.take().is_some() {
            cx.invalidate_owner();
        }
        let focus = m.focus.clone();
        drop(m);
        focus.focus(cx);
    }

    /// Whether the last view of the list had a sortable header.
    pub fn has_sortable_header(&self) -> bool {
        self.0.borrow().sortable.is_some()
    }

    /// Give the keyboard to the sorted column or the first visible
    /// sortable column. Call this from a command on the list's view.
    /// Return and Space sort. Escape and Down return to the rows.
    pub fn focus_header<V: View>(&self, cx: &mut Cx<V>) -> bool {
        let mut m = self.0.borrow_mut();
        if !m.keyboard {
            return false;
        }
        let columns = header_choices(&m);
        let Some(&first) = columns.first() else { return false };
        m.header_cursor = Some(m.state.sort.map(|(i, _)| i).filter(|i| columns.contains(i)).unwrap_or(first));
        m.typing = TypeSelect::default();
        let focus = m.focus.clone();
        drop(m);
        focus.focus(cx);
        cx.invalidate();
        true
    }

    /// Whether the list has the keyboard.
    pub fn is_focused(&self, cx: &WindowCx) -> bool {
        self.0.borrow().focus.is_focused(cx)
    }

    /// A name is being typed to select (a space now is part of it, not
    /// Quick Look's).
    pub fn typing(&self) -> bool {
        self.0.borrow().typing.typing()
    }

    /// Scrolls the least that shows `row` (the keyboard moving).
    fn scroll_to(&self, cx: &mut WindowCx, row: usize) {
        let (scroll, rows, row_h) = {
            let m = self.0.borrow();
            (m.scroll.clone(), m.rows, m.row_height)
        };
        let view = f32::from(scroll.bounds().size.height);
        let top_now = -f32::from(scroll.offset().y);
        let (top, bottom) = (row as f32 * row_h, (row + 1) as f32 * row_h);
        let to = if top < top_now {
            top
        } else if bottom > top_now + view {
            bottom - view
        } else {
            return;
        };
        let max = (rows as f32 * row_h - view).max(0.0);
        scroll.set_offset(cx, point(scroll.offset().x, px(-to.clamp(0.0, max))));
    }

    /// The row at `p` (in the window), the rows showing in `body`.
    fn row_at(&self, p: Point<Pixels>, body: Bounds<Pixels>) -> Option<usize> {
        let m = self.0.borrow();
        let y = f32::from(p.y - body.top() - m.scroll.offset().y);
        (y >= 0.0 && body.contains(&p)).then(|| (y / m.row_height) as usize).filter(|&r| r < m.rows)
    }

    /// `p` (in the window) in the content's coordinates.
    fn content(&self, p: Point<Pixels>, body: Bounds<Pixels>) -> Point<Pixels> {
        let off = self.scroll().offset();
        point(p.x - body.left() - off.x, p.y - body.top() - off.y)
    }

    /// A band from where it started to the pointer selects the rows it
    /// covers (with what it started from); whether that changed.
    fn band_over(&self, body: Bounds<Pixels>) -> bool {
        let (from, now, base) = match &self.0.borrow().drag {
            Some(Drag::Press { from, now, base, .. }) => (*from, *now, base.clone()),
            _ => return false,
        };
        let now_y = f32::from(self.content(now, body).y);
        let mut m = self.0.borrow_mut();
        let row_h = m.row_height;
        let (top, bottom) = (f32::from(from.y).min(now_y), f32::from(from.y).max(now_y));
        let first = (top / row_h).floor().max(0.0) as usize;
        let end = ((bottom / row_h).ceil().max(0.0) as usize).min(m.rows);
        let selected = base.over(first..end.max(first));
        let changed = selected != m.state.selected;
        m.state.selected = selected;
        changed
    }
}

/// A cell being drawn: where, which, and how its text is coloured.
pub struct Cell<'a> {
    pub bounds: Bounds<Pixels>,
    pub row: usize,
    pub column: usize,
    pub selected: bool,
    pub text_color: Hsla,
    /// What the row is drawn on, for an ink worked out to be read there
    /// ([`style::secondary_on`]).
    pub ground: olo_theme::Rgba,
    pub align: style::Align,
    texts: &'a mut RowTexts,
    /// Its row's corner, and its row's link cells ([`Cell::link`]).
    corner: Point<Pixels>,
    spots: &'a mut LinkSpots,
}

impl Cell<'_> {
    /// Its text, inset, kept to its side, cut short with "…" when it
    /// doesn't fit.
    pub fn text(&mut self, g: &mut Painter, text: impl Into<SharedString>) {
        let color = self.text_color;
        self.text_with(g, text, style::ui_font(FontWeight::NORMAL), color);
    }

    /// Its text in runs (a log line's colours, what a search found marked
    /// behind), cut short with "…" when it doesn't fit.
    pub fn text_runs(&mut self, g: &mut Painter, text: impl Into<SharedString>, runs: &[TextRun]) {
        let text = text.into();
        let inset = px(m::CELL_INSET);
        let x = match self.align {
            style::Align::Left => self.bounds.left() + inset,
            style::Align::Center => self.bounds.center().x,
            style::Align::Right => self.bounds.right() - inset,
        };
        style::label_runs_fit(g, x, self.bounds.center().y, self.align, text.clone(), style::PLAIN_SIZE, runs, self.bounds.size.width - inset * 2.0);
        self.texts.push(text);
    }

    /// Its words a link to `target`: in the link ink (blue, readable on
    /// the list), cut as any cell's text; in a selected row in the row's
    /// ink, underlined. Under the pointer it is underlined, the pointer a
    /// hand, and `tip` shows (the whole words first where they are cut);
    /// a click on the words opens it ([`ColumnListView::on_link`]) as it
    /// selects the row, and the row's menu is the link's
    /// ([`ListModel::link_at`]). Agents read it as a `Link`, `target`
    /// its value.
    pub fn link(&mut self, g: &mut Painter, words: impl Into<SharedString>, target: impl Into<SharedString>, tip: impl Into<SharedString>) {
        let (words, target, tip) = (words.into(), target.into(), tip.into());
        let p = theme::palette();
        let ink = if self.selected { self.text_color } else { style::c(olo_theme::readable(p.hue(olo_theme::Hue::Blue), p.list_background, 4.5)) };
        let font = style::ui_font(FontWeight::NORMAL);
        let inset = px(m::CELL_INSET);
        let room = self.bounds.size.width - inset * 2.0;
        let x = match self.align {
            style::Align::Left => self.bounds.left() + inset,
            style::Align::Center => self.bounds.center().x,
            style::Align::Right => self.bounds.right() - inset,
        };
        let cut = style::text_width(words.clone(), style::PLAIN_SIZE, font.clone()) > room;
        let r = style::label_fit(g, x, self.bounds.center().y, self.align, words.clone(), style::PLAIN_SIZE, font, ink, room);
        // (A device pixel under its baseline, a device pixel thick, as a text's link.)
        let s = g.scale_factor();
        let under = px((f32::from(style::baseline_at(g, self.bounds.center().y, style::PLAIN_SIZE)) * s).round() / s + 1.0 / s);
        if self.selected {
            g.paint_quad(olo_interface::fill(Bounds::from_corners(point(style::snap_coord(g, r.left()), under), point(style::snap_coord(g, r.right()), under + px(1.0 / s))), ink));
        }
        g.set_cursor_style(olo_interface::CursorStyle::PointingHand, r);
        g.agent(agent::Node { role: "Link", name: Some(words.clone()), value: Some(target), bounds: r, enabled: true, clickable: true, ..Default::default() });
        let tip = if cut { format!("{words}\n{tip}").into() } else { tip };
        self.spots.push(LinkSpot { column: self.column, x0: f32::from(r.left() - self.corner.x), x1: f32::from(r.right() - self.corner.x), under: f32::from(under - self.corner.y), tip });
        self.texts.push(words);
    }

    /// What agents read of a cell the caller draws itself (its row is
    /// named by its cells' text).
    pub fn say(&mut self, text: impl Into<SharedString>) {
        self.texts.push(text.into());
    }

    /// Its text in `font` and `color`.
    pub fn text_with(&mut self, g: &mut Painter, text: impl Into<SharedString>, font: Font, color: Hsla) {
        let text = text.into();
        cell_text(g, self.bounds, self.align, text.clone(), font, color, px(0.));
        self.texts.push(text);
    }

    /// Its text in `font` and `color`, which agents read as `read`, where
    /// that says what the cell shows beside it too: "Cedar Market, Teal"
    /// for a project's name drawn after its accent colour's chip.
    pub fn text_read_as(&mut self, g: &mut Painter, text: impl Into<SharedString>, read: impl Into<SharedString>, font: Font, color: Hsla) {
        cell_text(g, self.bounds, self.align, text.into(), font, color, px(0.));
        self.texts.push(read.into());
    }

    /// A file's name in `font` and `color`: too long, it is cut in its
    /// middle, so what tells two long names apart stays — the number a
    /// second one of the same name got, the extension ("MMMM…MM 2.txt",
    /// not "MMMMMMM…" twice).
    pub fn name_with(&mut self, g: &mut Painter, text: impl Into<SharedString>, font: Font, color: Hsla) {
        let text = text.into();
        let inset = px(m::CELL_INSET);
        let x = match self.align {
            style::Align::Left => self.bounds.left() + inset,
            style::Align::Center => self.bounds.center().x,
            style::Align::Right => self.bounds.right() - inset,
        };
        style::label_fit_middle(g, x, self.bounds.center().y, self.align, text.clone(), style::PLAIN_SIZE, font, color, self.bounds.size.width - inset * 2.0);
        self.texts.push(text);
    }

    /// Its text, `head` then `tail`, set left: where both don't fit,
    /// `head` is cut short with "…" (to "…" alone, where a letter won't
    /// fit) and `tail` kept whole, the part that tells a row from others
    /// alike ("Staging l… (username)": cut at its end, two rows read
    /// "Staging login (use…"). Only where `tail` doesn't fit beside a
    /// "…" is the whole cut at its end. Its whole is what agents read,
    /// and the tip of the pointer resting on it.
    pub fn text_keeping(&mut self, g: &mut Painter, head: &str, tail: &str) {
        let whole: SharedString = format!("{head}{tail}").into();
        let font = style::ui_font(FontWeight::NORMAL);
        let room = self.bounds.size.width - px(m::CELL_INSET) * 2.0;
        let tail_w = style::text_width(tail.to_owned(), style::PLAIN_SIZE, font.clone());
        let head_room = room - tail_w;
        if self.align != style::Align::Left || head_room < style::text_width("…", style::PLAIN_SIZE, font.clone()) || style::text_width(whole.clone(), style::PLAIN_SIZE, font.clone()) <= room {
            let color = self.text_color;
            return self.text_with(g, whole, font, color);
        }
        let (x, y) = (self.bounds.left() + px(m::CELL_INSET), self.bounds.center().y);
        let shown =
            if head_room < style::text_width("M…", style::PLAIN_SIZE, font.clone()) { SharedString::from("…") } else { style::fit(g, head.to_owned().into(), style::PLAIN_SIZE, &font, head_room) };
        let at = style::label(g, x, y, style::Align::Left, shown, style::PLAIN_SIZE, font.clone(), self.text_color);
        let end = style::label(g, at.right(), y, style::Align::Left, tail.to_owned(), style::PLAIN_SIZE, font, self.text_color);
        g.note_cut(whole.clone(), Bounds::from_corners(at.origin, end.bottom_right()));
        self.texts.push(whole);
    }

    /// A 16-point icon at its left (`icon`, else `fallback`), then its
    /// text: an app's or a file's name.
    pub fn icon_text(&mut self, g: &mut Painter, icon: &str, fallback: &str, text: impl Into<SharedString>) {
        let text = text.into();
        let at = Bounds::centered_at(point(self.bounds.left() + px(m::CELL_INSET + 8.0), self.bounds.center().y), size(px(16.0), px(16.0)));
        if !crate::icons::paint(g, at, icon) {
            crate::icons::paint(g, at, fallback);
        }
        let rest = Bounds::from_corners(point(at.right() + px(2.0), self.bounds.top()), self.bounds.bottom_right());
        let color = self.text_color;
        cell_text(g, rest, style::Align::Left, text.clone(), style::ui_font(FontWeight::NORMAL), color, px(0.));
        self.texts.push(text);
    }
}

/// Text in a cell `b`: inset, kept to `align`'s side, cut short to fit.
fn cell_text(g: &mut Painter, b: Bounds<Pixels>, align: style::Align, text: SharedString, font: Font, color: Hsla, shift: Pixels) -> Bounds<Pixels> {
    let inset = px(m::CELL_INSET);
    let x = match align {
        // The stage shifts rows after snapping their text. Do the same
        // for a fixed header. With a half-pixel inset, adding the shift
        // before rounding can move the title a pixel away from its cells.
        style::Align::Left if shift != px(0.) => style::snap_coord(g, b.left() + inset),
        style::Align::Left => b.left() + inset,
        style::Align::Center => b.center().x,
        style::Align::Right => b.right() - inset,
    } + shift;
    style::label_fit(g, x, b.center().y, align, text, style::PLAIN_SIZE, font, color, b.size.width - inset * 2.0)
}

type RowFn = Rc<dyn Fn(&usize, &mut WindowCx)>;
type AtFn = Rc<dyn Fn(&(usize, Point<Pixels>), &mut WindowCx)>;
type PointFn = Rc<dyn Fn(&Point<Pixels>, &mut WindowCx)>;
type PressFn = Rc<dyn Fn(&(usize, Point<Pixels>), &mut WindowCx) -> Option<bool>>;
type Handler = Rc<dyn Fn(&(), &mut WindowCx)>;
type EndFn = Rc<dyn Fn(&bool, &mut WindowCx)>;

/// What the app is told.
#[derive(Clone, Default)]
struct Handlers {
    open: Option<RowFn>,
    /// A row dragged out of the list (Disk Usage's Collector, Tracker).
    drag: Option<RowFn>,
    context: Option<AtFn>,
    /// A right click past the rows ([`ColumnListView::on_context_past_rows`]).
    context_past: Option<PointFn>,
    /// A press on a row, before it selects: taken (true) or not.
    press: Option<PressFn>,
    /// A row pressed and let go ([`ColumnListView::on_click`]).
    click: Option<RowFn>,
    select: Option<Handler>,
    sort: Option<Handler>,
    /// ↑ on the first row or ↓ on the last ([`ColumnListView::on_past_end`]).
    past_end: Option<EndFn>,
    /// A click on a link cell's words ([`ColumnListView::on_link`]).
    link: Option<LinkFn>,
}

type LinkFn = Rc<dyn Fn(&(usize, usize), &mut WindowCx)>;

impl Handlers {
    fn sort_by(&self, model: &ListModel, column: usize, cx: &mut WindowCx) {
        let Some(sort) = &self.sort else { return };
        let mut m = model.0.borrow_mut();
        let sorted = m.state.sort.filter(|(col, _)| *col == column);
        m.state.sort = Some((column, sorted.is_none_or(|(_, ascending)| !ascending)));
        drop(m);
        sort(&(), cx);
    }

    /// The selection changed: the app hears, and the view that holds
    /// the list says what it shows again (its rows' look).
    fn selected(&self, cx: &mut WindowCx) {
        cx.invalidate_owner();
        if let Some(f) = &self.select {
            f(&(), cx);
        }
    }
}

/// The list, drawn from its [`ListModel`], for a view of type `V` (its
/// cells are drawn from the view as it is when they're wanted).
pub struct ColumnListView<V> {
    id: SharedString,
    model: ListModel,
    columns: Rc<[Column]>,
    rows: usize,
    row_height: f32,
    cell: Rc<dyn Fn(&V, &mut Cell, &mut Painter)>,
    names: Option<Rc<dyn Fn(&V, usize) -> SharedString>>,
    empty: Option<SharedString>,
    header: bool,
    handlers: Handlers,
    row_key: Option<Rc<dyn Fn(&V, usize) -> u64>>,
    /// What is over cells: each one's row and column, and it.
    over: Vec<(usize, usize, Element)>,
    /// The list has the keyboard (as its view's `body` found it).
    focused: bool,
    /// Without its well ([`ColumnListView::bare`]).
    bare: bool,
    /// Tab passes it by ([`ColumnListView::tab_stop`]).
    passed: bool,
    /// In its sunken frame ([`ColumnListView::border`]).
    framed: bool,
    /// It takes the keyboard ([`ColumnListView::keyboard`]).
    keyboard: bool,
    /// What moves its selection has it ([`ColumnListView::driven`]).
    driven: bool,
    fit_columns: bool,
}

impl<V: View> ColumnListView<V> {
    /// `rows` rows of `columns`, each cell drawn by `cell` from the
    /// view.
    pub fn new(cx: &Cx<V>, id: impl Into<SharedString>, model: &ListModel, columns: impl Into<Rc<[Column]>>, rows: usize, cell: impl Fn(&V, &mut Cell, &mut Painter) + 'static) -> ColumnListView<V> {
        ColumnListView {
            id: id.into(),
            model: model.clone(),
            columns: columns.into(),
            rows,
            row_height: m::LIST_ROW,
            cell: Rc::new(cell),
            names: None,
            empty: None,
            header: true,
            handlers: Handlers::default(),
            row_key: None,
            over: Vec::new(),
            focused: model.is_focused(cx),
            bare: false,
            passed: false,
            framed: true,
            keyboard: true,
            driven: false,
            fit_columns: false,
        }
    }

    /// Keep the columns in view as the window or a divider moves.
    /// Later columns yield space down to [`Column::min_width`]. The list
    /// scrolls sideways only when even those widths don't fit. A wider
    /// window restores the widths the person chose.
    pub fn fit_columns(mut self) -> Self {
        self.fit_columns = true;
        self
    }

    /// What row `row` shows, as a number that changes when it does (its
    /// line's id and what a search marks in it, say): a row whose key,
    /// and whose look (selected, the columns' widths), are as they were
    /// is kept as it is when the view says what it shows again, not made
    /// or drawn (`Element::row_key_by`: a step of the selection makes two
    /// rows). So the key covers everything the row shows, what the cell
    /// painter captures included. Without it every row near what shows
    /// is made and drawn again each time.
    pub fn row_key(mut self, key: impl Fn(&V, usize) -> u64 + 'static) -> Self {
        self.row_key = Some(Rc::new(key));
        self
    }

    pub fn row_height(mut self, h: f32) -> Self {
        self.row_height = h;
        self
    }

    /// No header: a list of things rather than a table (Passwords'
    /// items), its one column as wide as the list.
    pub fn no_header(mut self) -> Self {
        self.header = false;
        self
    }

    /// Without its well: no frame and no ground of its own, its rows on
    /// what is behind it. For a list on a sidebar's ground, under the
    /// sidebar's own rows (Agent Armada's agents under its pages): a row
    /// is selected, and lit under the pointer, as a `Sidebar`'s is
    /// (`sidebar::row_ground`, `sidebar::row_text`, which its cells get
    /// as `Cell::text_color`), so the two read as one list. Scrolled off
    /// its top it draws the sidebar's edge line across it, where a well
    /// would have had its frame. Its scroll
    /// bar shows only while its rows don't fit, so give its last column
    /// the least width its rows need: that column takes the rest of the
    /// list's width, beside the bar or without it. Give it `no_header()`
    /// too, and with `Sidebar::chosen(None)`, `Sidebar::on_past_end` and
    /// [`Self::on_past_end`] the two share one selection and the arrow
    /// keys.
    pub fn bare(mut self) -> Self {
        self.bare = true;
        self
    }

    /// Whether Tab stops at it (it does, unless told). A bare list under
    /// a sidebar's rows is one stop with them: the one that holds the
    /// selection takes Tab (`Sidebar::tab_stop` is the rows'). A press
    /// and the arrow keys still give it the keyboard.
    pub fn tab_stop(mut self, stop: bool) -> Self {
        self.passed = !stop;
        self
    }

    /// Whether it has its sunken frame (it does, unless told). Without,
    /// the header runs to the list's edges and the rows and the scroll
    /// bar to its foot, in the list's own colours (unlike
    /// [`Self::bare`]): a list that fills a pane edge to edge, as a
    /// preview's folder listing does under its window's title.
    pub fn border(mut self, framed: bool) -> Self {
        self.framed = framed;
        self
    }

    /// Whether it takes the keyboard (it does, unless told). Without, the
    /// list itself never has it: a press selects a row and the keyboard
    /// stays where it was, or goes to a view round the list that takes it
    /// on a press (a window's own view, coming from a search field beside
    /// the list). Tab passes it by, and the keys go to the view that holds
    /// it: a preview's listing, whose arrows are its window's (Quick
    /// Look's step through Tracker's files; Viewer's scroll the list where
    /// it is taller or wider than the window in the arrow's direction,
    /// else open the next file). A
    /// selected row is drawn as in a list without the keyboard, and the
    /// header never takes it either.
    pub fn keyboard(mut self, takes: bool) -> Self {
        self.keyboard = takes;
        self
    }

    /// For a list whose selection follows the keys of a field beside it,
    /// which keeps the keyboard ([`Self::keyboard`] is off): whether that
    /// field has it now. A selected row is then drawn as in a list with
    /// the keyboard, as Return would use it.
    pub fn driven(mut self, by_the_field: bool) -> Self {
        self.driven = by_the_field;
        self
    }

    /// ↑ pressed with the keyboard on its first row (false) or ↓ on its
    /// last (true), and either with no rows: the app gives the keyboard
    /// to what is there (a sidebar over it, whose own `on_past_end` is
    /// the other way). Without this the keys stop at its ends.
    pub fn on_past_end(mut self, f: impl Fn(&bool, &mut WindowCx) + 'static) -> Self {
        self.handlers.past_end = Some(Rc::new(f));
        self
    }

    /// Typing goes to the row whose name (`name(view, row)`) starts so.
    pub fn type_select(mut self, name: impl Fn(&V, usize) -> SharedString + 'static) -> Self {
        self.names = Some(Rc::new(name));
        self
    }

    /// Said in the middle while there are no rows ("No lines match.").
    pub fn empty_text(mut self, text: impl Into<SharedString>) -> Self {
        self.empty = Some(crate::words::of(text));
        self
    }

    /// A row double-clicked, or Return on it
    /// (`cx.msg_with(|row: &usize| Msg::Open(*row))`). Both presses and the
    /// second's release are on that row, with neither ⌘ nor ⇧, which choose
    /// rows: two quick clicks over the edge of two rows are a click on each.
    pub fn on_open(mut self, f: impl Fn(&usize, &mut WindowCx) + 'static) -> Self {
        self.handlers.open = Some(Rc::new(f));
        self
    }

    /// A row right-clicked, where (for a context menu); the selection is
    /// it, or the rows selected with it.
    pub fn on_context(mut self, f: impl Fn(&(usize, Point<Pixels>), &mut WindowCx) + 'static) -> Self {
        self.handlers.context = Some(Rc::new(f));
        self
    }

    /// A right click past the rows (under the last, or anywhere in a
    /// list with none), where: for a context menu of what the list can
    /// be given (the Armada app's side list offers what its New ▾
    /// makes). The selection stays as it is.
    pub fn on_context_past_rows(mut self, f: impl Fn(&Point<Pixels>, &mut WindowCx) + 'static) -> Self {
        self.handlers.context_past = Some(Rc::new(f));
        self
    }

    /// Rows can be dragged out: a press on a selected row, or on a
    /// row's first column, that moves starts a drag of it (selected, if
    /// it wasn't), which `f` takes on (following the pointer, dropping
    /// it); elsewhere a press that moves draws a band.
    pub fn on_drag(mut self, f: impl Fn(&usize, &mut WindowCx) + 'static) -> Self {
        self.handlers.drag = Some(Rc::new(f));
        self
    }

    /// A row pressed (the left button), where: `f` takes it (`Some(true)`:
    /// an outline's disclosure triangle, say) or leaves it to select
    /// (`cx.asks(..)` makes one that asks the view).
    pub fn on_press(mut self, f: impl Fn(&(usize, Point<Pixels>), &mut WindowCx) -> Option<bool> + 'static) -> Self {
        self.handlers.press = Some(Rc::new(f));
        self
    }

    /// A row clicked: pressed (the left button, with no key held) and let
    /// go on, not dragged, the row selected by then. For a list that goes
    /// on to the row a click chooses (one pane at a time, where the item
    /// comes in front of its list), also when it was the one selected.
    /// Not the second click of two quick ones, which is
    /// [`on_open`](Self::on_open)'s. (The row by its number: a list whose
    /// rows change by themselves notes what was in it in
    /// [`on_press`](Self::on_press).)
    pub fn on_click(mut self, f: impl Fn(&usize, &mut WindowCx) + 'static) -> Self {
        self.handlers.click = Some(Rc::new(f));
        self
    }

    /// The selection changed (`cx.msg(Msg::Selected)`).
    pub fn on_select(mut self, f: impl Fn(&(), &mut WindowCx) + 'static) -> Self {
        self.handlers.select = Some(Rc::new(f));
        self
    }

    /// The sort changed (the model's `state().sort`): sort the rows
    /// again. Only a list with it sorts: in one without, a title takes
    /// no press (it shows none and sets no sort), and agents read its
    /// `ColumnHeader` as not clickable. A list sorted as it is drawn,
    /// from `state().sort`, has it too (its view says what it shows
    /// again after a sort in any case).
    pub fn on_sort(mut self, f: impl Fn(&(), &mut WindowCx) + 'static) -> Self {
        self.handlers.sort = Some(Rc::new(f));
        self
    }

    /// A click on a link cell's words ([`Cell::link`]): its row (as
    /// shown, as [`Cell::row`]) and column. The row is selected as by any
    /// click; a double click on the words opens nothing more.
    pub fn on_link(mut self, f: impl Fn(&(usize, usize), &mut WindowCx) + 'static) -> Self {
        self.handlers.link = Some(Rc::new(f));
        self
    }

    /// `element` over cell (`row`, `column`: the column's own index), in
    /// the rows (it scrolls with them): a name edited in place (Tracker's
    /// Edit Name, a `TextField`), or a row's own button (the Edit
    /// Account… of an IMAP account that can't sign in). It's laid out in
    /// a box where the cell is, as big ([`ListModel::cell_bounds`]: keep
    /// it inside), and a press on the cell is its, not the list's.
    /// Called again, another cell gets one too.
    pub fn over_cell(mut self, row: usize, column: usize, element: impl IntoElement) -> Self {
        self.over.push((row, column, element.into_element()));
        self
    }
}

/// A title as written, before translation, and its occurrence in the
/// declared columns. Two columns can both have blank headings. The NUL
/// separates these keys from the headings saved by older versions.
fn column_key(columns: &[Column], i: usize) -> SharedString {
    let source = &columns[i].source;
    let n = columns[..i].iter().filter(|c| &c.source == source).count();
    format!("\0{n}:{source}").into()
}

fn column_for(columns: &[Column], key: &str) -> Option<usize> {
    let (n, source) = key.strip_prefix('\0')?.split_once(':')?;
    columns.iter().enumerate().filter(|(_, c)| c.source.as_str() == source).nth(n.parse().ok()?).map(|(i, _)| i)
}

/// The columns' widths, by their own indices: as dragged, else as given.
fn widths(model: &Model, columns: &[Column]) -> Vec<f32> {
    let mut wanted: Vec<f32> = columns.iter().map(|c| c.width).collect();
    for (key, &width) in &model.widths {
        if let Some(i) = column_for(columns, key) {
            wanted[i] = width.max(columns[i].min_width);
        }
    }
    if model.fit_columns {
        let room = f32::from(model.scroll.bounds().size.width);
        for (w, column) in wanted.iter_mut().zip(columns) {
            *w = w.max(column.min_width);
        }
        let mut over = wanted.iter().sum::<f32>() - room;
        if room > 0.0 && over > 0.0 {
            // Work from the trailing edge so the divider under the
            // pointer moves until the columns after it reach their limits.
            for i in order(model, columns).into_iter().rev() {
                let give = over.min(wanted[i] - columns[i].min_width);
                wanted[i] -= give;
                over -= give;
                if over <= 0.0 {
                    break;
                }
            }
        }
    }
    wanted
}

/// The columns left to right, by their own indices: as moved, those
/// not moved (new since) where they were given.
fn order(model: &Model, columns: &[Column]) -> Vec<usize> {
    if model.order.is_empty() {
        return (0..columns.len()).collect();
    }
    let mut used = vec![false; columns.len()];
    let mut out: Vec<usize> = model
        .order
        .iter()
        .filter_map(|t| {
            let c = column_for(columns, t)?;
            if used[c] {
                return None;
            }
            used[c] = true;
            Some(c)
        })
        .collect();
    // (A column new since goes after the one given before it.)
    for c in 0..columns.len() {
        if !used[c] {
            let at = if c == 0 { 0 } else { out.iter().position(|&o| o == c - 1).map_or(out.len(), |p| p + 1) };
            out.insert(at, c);
            used[c] = true;
        }
    }
    out
}

/// The columns' widths left to right.
fn shown_widths(model: &Model, columns: &[Column]) -> Vec<f32> {
    let w = widths(model, columns);
    order(model, columns).into_iter().map(|c| w[c]).collect()
}

/// Older tables saved the headings as shown. Recognize those in English
/// or in the current language. Leave an unmatched heading in place until
/// its column is visible in a language we can match.
fn arrange(model: &mut Model, id: &str, columns: &[Column]) {
    if !model.arranged {
        model.arranged = true;
        let Some(kept) = crate::kept::table(id) else { return };
        model.order = kept.order.into_iter().map(SharedString::from).collect();
        model.widths = kept.widths.into_iter().map(|(k, w)| (SharedString::from(k), w)).collect();
        model.old_headings = model.order.iter().any(|k| !k.starts_with('\0'));
    }
    if !model.old_headings {
        return;
    }

    let mut changed = false;
    for (i, c) in columns.iter().enumerate() {
        let old = |title: &SharedString| model.order.iter().position(|t| !t.starts_with('\0') && t == title);
        let Some(at) = old(&c.title).or_else(|| old(&c.source)) else { continue };
        let key = column_key(columns, i);
        let old = if model.order.contains(&key) {
            // A repeated heading still belongs to the next column with that
            // name. A translation we can read now may predate a later drag.
            // Keep the newer position and any width chosen in the meantime.
            if model.order[at] == c.source {
                continue;
            }
            model.order.remove(at)
        } else {
            std::mem::replace(&mut model.order[at], key.clone())
        };
        // The old width belonged to every occurrence of this heading.
        if let Some(&width) = model.widths.get(&old) {
            model.widths.entry(key).or_insert(width);
            if !model.order.contains(&old) {
                model.widths.remove(&old);
            }
        }
        changed = true;
    }
    if changed {
        model.old_headings = model.order.iter().any(|k| !k.starts_with('\0'));
        save_layout(model, id);
    }
}

/// A temporarily hidden column keeps its place after its neighbor.
fn with_hidden(model: &Model, columns: &[Column], visible: &[usize]) -> Vec<SharedString> {
    let mut order: Vec<_> = visible.iter().map(|&i| column_key(columns, i)).collect();
    let mut after = 0;
    for key in &model.order {
        if key.starts_with('\0')
            && let Some(i) = order.iter().position(|o| o == key)
        {
            after = i + 1;
        } else {
            order.insert(after, key.clone());
            after += 1;
        }
    }
    order
}

fn save_layout(model: &Model, id: &str) {
    let order = model.order.iter().map(ToString::to_string).collect();
    let widths = model.widths.iter().map(|(t, w)| (t.to_string(), *w)).collect();
    crate::kept::note_table(id, crate::kept::TableLayout { order, widths });
}

/// Each column's left and right, from `left`: the last fills to `right`
/// unless they scroll sideways.
fn spans(widths: &[f32], left: Pixels, right: Pixels, sideways: bool) -> Vec<(Pixels, Pixels)> {
    let last = widths.len().saturating_sub(1);
    let mut x = left;
    widths
        .iter()
        .enumerate()
        .map(|(i, w)| {
            let end = if i == last && !sideways { right.max(x) } else { x + px(*w) };
            let span = (x, end);
            x = end;
            span
        })
        .collect()
}

/// Space beside the sorted column's title.
const SORT_ARROW_ROOM: f32 = 12.0;

/// Draw the sorted title and return the arrow's center. A right-aligned
/// title keeps its edge over the numbers. Put the arrow just before
/// the first letter of the title that actually fits.
fn sort_arrow_place(g: &mut Painter, mut b: Bounds<Pixels>, col: &Column, color: Hsla, shift: Pixels) -> Option<Pixels> {
    let font = style::ui_font(FontWeight::BOLD);
    let room = b.size.width - px(SORT_ARROW_ROOM + 2.0 * m::CELL_INSET);
    if col.title.is_empty() || (room < style::text_width("…", style::PLAIN_SIZE, font.clone()) && room < style::text_width(col.title.clone(), style::PLAIN_SIZE, font.clone())) {
        // Even an ellipsis would overlap the arrow. Keep the title in
        // the tip and leave a point on either side of the 7-point arrow.
        b.origin.x += shift;
        g.note_cut(col.title.clone(), b);
        return (b.size.width >= px(9.0)).then(|| b.center().x);
    }
    let right = b.right() + shift;
    let before = col.align == style::Align::Right;
    b.size.width -= px(SORT_ARROW_ROOM);
    if before {
        b.origin.x += px(SORT_ARROW_ROOM);
    }
    let label = cell_text(g, b, col.align, col.title.clone(), font, color, shift);
    Some(if before { label.left() - px(8.0) } else { right - px(10.0) })
}

/// The sort arrow, centred on (`x`, `y`): its point up when ascending.
pub fn sort_arrow(g: &mut Painter, x: Pixels, y: Pixels, ascending: bool, color: Hsla) {
    let (tip, base) = if ascending { (y - px(2.0), y + px(2.0)) } else { (y + px(2.0), y - px(2.0)) };
    let mut path = PathBuilder::fill();
    path.move_to(point(x - px(3.5), base));
    path.line_to(point(x + px(3.5), base));
    path.line_to(point(x, tip));
    path.close();
    if let Ok(path) = path.build() {
        g.paint_path(path, color);
    }
}

/// How far a band held near or past the top or bottom of the rows `b`
/// scrolls them a frame (none away from them).
fn band_step(b: Bounds<Pixels>, y: Pixels, row_h: f32) -> f32 {
    let edge = px(row_h / 2.0);
    if y > b.bottom() - edge {
        (f32::from(y - b.bottom() + edge) / 2.0).clamp(2.0, row_h * 2.0)
    } else if y < b.top() + edge {
        -(f32::from(b.top() + edge - y) / 2.0).clamp(2.0, row_h * 2.0)
    } else {
        0.0
    }
}

/// Where the list's parts go, in points on device pixels.
#[derive(Clone, Copy)]
struct Parts {
    /// Inside the sunken frame's two lines.
    edge: f32,
    /// The header's bottom (the frame's edge, with none).
    head: f32,
    /// The scroll bars' inner edges, from the list's right and bottom.
    bar: f32,
}

impl<V: View> IntoElement for ColumnListView<V> {
    fn into_element(self) -> Element {
        let model = self.model.clone();
        // (The person's arrangement of its columns, as they left it.)
        {
            let mut m = model.0.borrow_mut();
            if self.header && (!m.arranged || m.old_headings) {
                arrange(&mut m, &self.id, &self.columns);
            }
            if self.rows < m.rows && m.sorted.is_none() {
                // sort_rows follows the selected and pressed items when
                // the order changes. A plain list has only row numbers.
                m.state.remap_rows(|r| (r < self.rows).then_some(r));
                m.cancel_row_press();
                m.rows_revision += 1;
            }
            m.rows = self.rows;
            m.row_height = self.row_height;
            m.fit_columns = self.fit_columns;
            m.keyboard = self.keyboard;
            m.sortable = (self.header && self.handlers.sort.is_some() && self.columns.iter().any(|c| c.sorts)).then(|| self.columns.clone());
            if !self.focused || m.sortable.is_none() {
                m.header_cursor = None;
            }
        }
        let (rows, row_h, columns, handlers, focused, bare) = (self.rows, self.row_height, self.columns.clone(), self.handlers.clone(), self.driven || (self.focused && self.keyboard), self.bare);
        // (A bare list has no frame, nor one told it has none.)
        let framed = self.framed && !bare;
        let (scroll, focus, revision) = {
            let m = model.0.borrow();
            (m.scroll.clone(), m.focus.clone(), m.rows_revision)
        };
        let total: f32 = widths(&model.0.borrow(), &columns).iter().sum();
        let first_width = shown_widths(&model.0.borrow(), &columns).first().copied().unwrap_or(0.0);
        // Columns wider together than the view scroll sideways (as the
        // view was last laid out: it says so again when that changes).
        let view = scroll.bounds().size;
        let sideways = view.width > px(0.0) && total > f32::from(view.width) + 0.5;
        // Inside the sunken frame's two lines, on device pixels; the
        // header's bottom and the bars' edges too (layout rounds a box's
        // offset from its parent but its size from where it ends, so a
        // header 22.5 device pixels tall at 1.25× and rows 24.5 down
        // round a pixel apart).
        let s = olo_interface::scale_factor();
        let dev = |v: f32| (v * s).round() / s;
        // (A bare list has its bar only while its rows don't fit, as the
        // view was last laid out.)
        let edge = if framed { style::line_pixels(s) * 2.0 / s } else { 0.0 };
        let tall = move |view: olo_interface::Size<Pixels>| view.height > px(0.0) && rows as f32 * row_h > f32::from(view.height) + 0.5;
        let barred = !bare || tall(view);
        // (Scrolled off its top, a bare list draws the sidebar's edge
        // line across it. With no well nothing else says where its rows
        // stop, and a row cut there read as crumbs under what stands
        // over the list. None at rest. As the view was last scrolled:
        // it says so again when that changes.)
        let lined = bare && scroll.offset().y < px(-0.5);
        let parts = Parts { edge, head: if self.header { dev(edge + HEADER_HEIGHT) } else { edge }, bar: if barred { dev(edge + SCROLL_BAR) } else { edge } };
        let hbar = if sideways { parts.bar } else { edge };

        // The rows, each an element of its own drawing its cells: made
        // by the window as they come near what shows. Each draws with the
        // cell painter the view gave last.
        model.0.borrow_mut().painter = Some(Rc::new(RowPainter { cell: self.cell.clone(), columns: columns.clone() }));
        let make = {
            let (model, columns, row_key, id) = (model.clone(), columns.clone(), self.row_key.clone(), self.id.clone());
            move |near: std::ops::Range<usize>| -> Vec<Element> {
                let m = model.0.borrow();
                let (widths, order) = (Rc::<[f32]>::from(shown_widths(&m, &columns)), Rc::<[usize]>::from(order(&m, &columns)));
                let look = style::key((&id, widths.iter().map(|w| w.to_bits()).collect::<Vec<u32>>(), &order, sideways));
                near.map(|row| {
                    let selected = m.state.selected.contains(&row);
                    let (model, widths, order) = (model.clone(), widths.clone(), order.clone());
                    let mut row_el = view_canvas::<V>(move |view, g, r| {
                        let painter = model.0.borrow().painter.clone().and_then(|p| p.downcast::<RowPainter<V>>().ok());
                        if let Some(p) = painter {
                            let mut spots = LinkSpots::new();
                            paint_row(view, g, r, row, selected, focused, bare, sideways, &p.columns, &widths, &order, &*p.cell, &mut spots);
                            // (Where its link cells are, for the pointer: kept only by a list that has them.)
                            let mut m = model.0.borrow_mut();
                            if spots.is_empty() {
                                if !m.links.is_empty() {
                                    m.links.remove(&row);
                                }
                            } else {
                                m.links.insert(row, spots);
                            }
                        }
                    });
                    if let Some(key) = row_key.clone() {
                        // (Focus shows only in a selected row.)
                        row_el = row_el.key_by::<V>(move |view| style::key((look, key(view, row), selected, selected && focused)));
                    }
                    let row_el = row_el.id(row);
                    if sideways { row_el.w(px(total)) } else { row_el.w_full() }
                })
                .collect()
            }
        };
        let mut content = uniform_rows(rows, px(row_h), make);
        // Rows whose key and look are as they were: kept as they are.
        if let Some(key) = self.row_key.clone() {
            let look = {
                let m = model.0.borrow();
                style::key((&self.id, shown_widths(&m, &columns).iter().map(|w| w.to_bits()).collect::<Vec<u32>>(), order(&m, &columns), sideways))
            };
            let model = model.clone();
            content = content.row_key_by::<V>(move |view, row| {
                let selected = model.0.borrow().state.selected.contains(&row);
                style::key((look, key(view, row), selected, selected && focused))
            });
        }
        if sideways {
            content = content.w(px(total));
        }
        let mut list = div().absolute().inset_0().track_scroll(&scroll);
        list = if sideways { list.overflow_scroll() } else { list.overflow_y_scroll() };
        // Something over a cell, where the cell is in the rows. The whole
        // cell is its: a press on it beside the thing (above a field
        // shorter than the row) reaches nothing behind (it would give the
        // list the keyboard), and the rows' own handler leaves it alone.
        let over: Vec<_> = self
            .over
            .into_iter()
            .map(|(row, column, element)| {
                let b = model.cell_bounds(&columns, row, column);
                (b, div().absolute().left(b.left()).top(b.top()).w(b.size.width).h(b.size.height).occlude().child(element))
            })
            .collect();
        model.0.borrow_mut().over = over.iter().map(|(b, _)| *b).collect();
        // The last column stretches to the right edge. Place its controls
        // again before paint if layout changed that edge, even when the
        // list still fits without a horizontal bar.
        let placed_at = (self.fit_columns || !over.is_empty()).then_some(view.width);
        let (near_scroll, near_columns, near_model) = (scroll.clone(), columns.clone(), model.clone());
        list = list.on_scroll(move |offset, cx| {
            let view = near_scroll.bounds().size;
            // A toolbar or footer may grow on the second layout pass. Keep
            // the selected row visible if it was fully in view before the
            // list shrank. Leave a deliberate scroll in either pass alone.
            if view.height >= px(row_h) {
                let mut m = near_model.0.borrow_mut();
                let before = m.viewport.replace((view.height, offset.y));
                let state = &m.state;
                if let Some((height, y)) = before
                    && view.height < height
                    // The extent rounds to hundredths of a point and
                    // the display snaps its origin to a device pixel.
                    && (y - offset.y).abs() <= px(0.5 / s + 0.01)
                    && state.selected.len() == 1
                    && !state.roving
                    && m.drag.is_none()
                    && m.header_cursor.is_none()
                    && let Some(i) = state.single().filter(|&i| i < rows)
                {
                    let top = y + px(i as f32 * row_h);
                    let bottom = top + px(row_h);
                    let slack = px(0.5 / s + 0.01);
                    if top >= -slack && bottom <= height + slack && bottom > view.height + slack {
                        drop(m);
                        near_model.scroll_to(cx, i);
                    }
                }
            }
            let total: f32 = widths(&near_model.0.borrow(), &near_columns).iter().sum();
            let scrolled = bare && near_scroll.offset().y < px(-0.5);
            if placed_at.is_some_and(|width| width != view.width) || (view.width > px(0.0) && total > f32::from(view.width) + 0.5) != sideways || (bare && tall(view) != barred) || scrolled != lined {
                cx.invalidate_owner();
            }
            // (Its rows moved under a still pointer: another is under it,
            // and their edges are elsewhere.)
            if bare {
                relight(&near_model, near_scroll.bounds(), true, cx);
            }
            if near_model.0.borrow().link_lit.is_some() {
                let body = near_scroll.bounds();
                let at = near_model.link_in(cx.mouse_position(), body);
                light_link(&near_model, at, body, cx);
            }
        });

        // Over the rows: the pointer (a press, a band, a right click) and
        // the band drawn.
        let (band_model, down_model, move_model, up_model) = (model.clone(), model.clone(), model.clone(), model.clone());
        let (down_handlers, move_handlers, up_handlers) = (handlers.clone(), handlers.clone(), handlers.clone());
        let pointer = canvas(move |g, b| {
            crate::review::scroll_area(g, b);
            let m = band_model.0.borrow();
            // The link cell under the pointer, underlined (a selected row's always is).
            if let Some((row, column)) = m.link_lit
                && !m.state.selected.contains(&row)
                && let Some(spot) = m.links.get(&row).and_then(|spots| spots.iter().find(|s| s.column == column))
            {
                let p = theme::palette();
                let ink = style::c(olo_theme::readable(p.hue(olo_theme::Hue::Blue), p.list_background, 4.5));
                let off = m.scroll.offset();
                let (top, s) = (b.top() + off.y + px(row as f32 * m.row_height + spot.under), g.scale_factor());
                let line = Bounds::from_corners(point(b.left() + off.x + px(spot.x0), top), point(b.left() + off.x + px(spot.x1), top + px(1.0 / s)));
                g.with_content_mask(Some(ContentMask { bounds: b }), |g| g.paint_quad(olo_interface::fill(style::snap(g, line), ink)));
            }
            if let Some(Drag::Press { from, now, band: true, .. }) = &m.drag {
                let off = m.scroll.offset();
                let start = point(b.left() + off.x + from.x, b.top() + off.y + from.y);
                let r = Bounds::from_corners(point(start.x.min(now.x), start.y.min(now.y)), point(start.x.max(now.x), start.y.max(now.y)));
                let p = theme::palette();
                g.with_content_mask(Some(ContentMask { bounds: b }), |g| style::selection_band(g, r, &p));
            }
            // Where what's dragged over the list would go: a row framed,
            // or the rows outlined.
            if let Some(mark) = m.mark {
                let ink = style::c(theme::palette().keyboard_navigation);
                match mark {
                    Some(row) => {
                        let r = Bounds { origin: point(b.left(), b.top() + m.scroll.offset().y + px(row as f32 * m.row_height)), size: size(b.size.width, px(m.row_height)) };
                        g.with_content_mask(Some(ContentMask { bounds: b }), |g| style::frame_rect(g, r, ink));
                    }
                    None => {
                        style::frame_rect(g, b, ink);
                        let inner = style::inset(g, b, 1.0);
                        style::frame_rect(g, inner, ink);
                    }
                }
            }
        })
        .paint_key({
            let m = model.0.borrow();
            style::key((m.mark, m.band_cancellations))
        })
        .absolute()
        .inset_0()
        .on_any_mouse_down(move |e, cx| {
            if down_model.has_rows_revision(revision) {
                rows_pressed(&down_model, &down_handlers, e, cx);
            }
        })
        .on_drag_move(move |e, cx| {
            if move_model.has_rows_revision(revision) {
                rows_dragged(&move_model, &move_handlers, revision, first_width, e, cx);
            }
        })
        .on_window_mouse_up(move |e, cx| {
            if up_model.has_rows_revision(revision) {
                rows_released(&up_model, &up_handlers, e, cx);
            }
        });
        // (Over a list with link cells: which one the pointer is over, at
        // their edges, which their hands note.)
        let pointer = if model.0.borrow().links.is_empty() && self.handlers.link.is_none() {
            pointer
        } else {
            let (link_model, leave_model) = (model.clone(), model.clone());
            pointer
                .moves_matter_at_edges()
                .on_mouse_move(move |e: &olo_interface::MouseMoveEvent, cx| {
                    let body = cx.listener_bounds();
                    link_model.0.borrow_mut().link_by = cx.listener_node();
                    let at = link_model.link_in(e.position, body);
                    light_link(&link_model, at, body, cx);
                })
                .on_hover(move |over, cx| {
                    if !*over {
                        let body = cx.listener_bounds();
                        light_link(&leave_model, None, body, cx);
                    }
                })
        };

        // Behind the rows (where layout put them, as it put the header):
        // what's said when there are none.
        let empty = (rows == 0).then(|| self.empty.clone()).flatten();
        let mut ground = canvas({
            let (empty, model) = (empty.clone(), model.clone());
            move |g, b| {
                let p = theme::palette();
                if bare {
                    // The row under the pointer, lit as a sidebar's is
                    // (a selected one draws its own ground over it); and
                    // each row's edges, which the pointer's moves across
                    // are heard at.
                    let m = model.0.borrow();
                    let top = b.top() + m.scroll.offset().y;
                    let first = (f32::from(b.top() - top) / m.row_height).floor().max(0.0) as usize;
                    let end = (first + (f32::from(b.size.height) / m.row_height).ceil() as usize + 1).min(m.rows);
                    for row in first..end {
                        let r = Bounds { origin: point(b.left(), top + px(row as f32 * m.row_height)), size: size(b.size.width, px(m.row_height)) }.intersect(&b);
                        g.note_pointer_edge(r);
                        if m.lit == Some(row)
                            && let Some(lit) = super::sidebar::row_ground(&p, false, false, true)
                        {
                            style::fill_rect(g, r, lit);
                        }
                    }
                }
                if let Some(text) = &empty {
                    let under = if bare { super::sidebar::row_behind(&p, false, false) } else { p.list_background };
                    let dim = style::secondary_on(&p, under);
                    let font = style::ui_font(FontWeight::NORMAL);
                    let at = style::label_fit(g, b.center().x, b.center().y, style::Align::Center, text.clone(), style::PLAIN_SIZE, font, dim, b.size.width - px(2.0 * m::SPACING));
                    if !text.is_empty() {
                        g.agent(agent::Node::label(text.clone(), at));
                    }
                }
            }
        })
        .paint_key(style::key((&empty, bare.then(|| model.0.borrow().lit))))
        .absolute()
        .inset_0();
        if bare {
            let (move_model, hover_model) = (model.clone(), model.clone());
            ground = ground
                .moves_matter_at_edges()
                .on_mouse_move(move |_: &olo_interface::MouseMoveEvent, cx| {
                    let body = cx.listener_bounds();
                    {
                        let mut m = move_model.0.borrow_mut();
                        (m.pointed, m.lit_by) = (true, cx.listener_node());
                    }
                    relight(&move_model, body, false, cx);
                })
                .on_hover(move |over, cx| {
                    let body = cx.listener_bounds();
                    {
                        let mut m = hover_model.0.borrow_mut();
                        (m.pointed, m.lit_by) = (*over, cx.listener_node());
                    }
                    // (Drawn again as the pointer comes: its rows may have
                    // been scrolled since their edges were last noted.)
                    relight(&hover_model, body, *over, cx);
                });
        }

        // The list's own ground and frame, inside the frame's two lines
        // as it draws them (on device pixels from the list's own edges);
        // the header and bars go over it. It has the keyboard, unless it
        // never takes it.
        let focus_model = model.clone();
        let in_header = model.0.borrow().header_cursor.is_some();
        let mut root = control_canvas(move |g, b, state| {
            let p = theme::palette();
            // Its rows sit where their own row height and scroll put them,
            // not on the grid of what sits beside the list (as Sidebar
            // marks its own); header and cells inside the list still share
            // this grid so column edges and row baselines are checked.
            crate::review::own_grid(g, b);
            if framed {
                style::fill_rect(g, style::inset(g, b, 2.0), style::c(p.list_background));
                style::sunken(g, b, &p, state.focused && !in_header);
            } else if !bare {
                style::fill_rect(g, b, style::c(p.list_background));
            }
        })
        .paint_key(style::key((bare, framed, in_header)))
        .relative()
        .size_full();
        if self.keyboard {
            root = root.track_focus(&focus);
            if !self.passed {
                root = root.tab_stop();
            }
            // (A selected row shows whether the list has the keyboard.)
            root = root.on_focus_changed(move |focused, cx| {
                if !focused {
                    focus_model.0.borrow_mut().header_cursor = None;
                }
                cx.invalidate_owner();
            });
        }
        root = root.child(
            div()
                .absolute()
                .left(px(edge))
                .top(px(parts.head))
                .right(px(parts.bar))
                .bottom(px(hbar))
                .child(ground)
                .child(list.child(content).children(over.into_iter().map(|(_, e)| e)))
                .child(pointer),
        );
        if self.header {
            root = root.child(div().absolute().left(px(edge)).top(px(edge)).right(px(edge)).h(px(parts.head - edge)).child(header(&self.id, &model, &columns, &handlers, parts, sideways)));
        }
        if lined {
            let line = canvas(|g, b| style::hline(g, b.left(), b.right(), b.top(), super::sidebar::edge(&theme::palette()))).paint_key(0).size_full();
            root = root.child(div().absolute().left(px(0.0)).top(px(parts.head)).right(px(parts.bar)).h(px(2.0)).child(line));
        }
        if barred {
            root = root.child(div().absolute().top(px(parts.head)).right(px(edge)).bottom(px(hbar)).w(px(parts.bar - edge)).child(ScrollBar::vertical(&scroll)));
        }
        if sideways {
            let corner = canvas(|g, b| style::fill_rect(g, b, style::c(theme::palette().panel_background))).paint_key(0).size_full();
            root = root
                .child(div().absolute().left(px(edge)).right(px(parts.bar)).bottom(px(edge)).h(px(parts.bar - edge)).child(ScrollBar::horizontal(&scroll)))
                .child(div().absolute().right(px(edge)).bottom(px(edge)).w(px(parts.bar - edge)).h(px(parts.bar - edge)).child(corner));
        }

        // Keys: moving (with ⇧, growing from the anchor), opening, all,
        // typing to a name. (None reach a list that never takes the
        // keyboard: they are its view's.)
        if !self.keyboard {
            return root;
        }
        let names = self.names.clone();
        let key_model = model.clone();
        root.on_key_down(move |e: &KeyDownEvent, cx| {
            let k = &e.keystroke;
            let key = k.key.as_str();
            let command = k.modifiers.control || k.modifiers.platform;
            let on_header = !command && !k.modifiers.alt && key_model.0.borrow().header_cursor.is_some();
            if !key_model.has_rows_revision(revision) {
                // A stale activation must not fall through to the window's
                // default button. Leave keys the list does not own alone.
                let taken = if on_header {
                    matches!(key, "left" | "right" | "down" | "enter" | "space")
                } else {
                    match (key, command, k.modifiers.alt) {
                        ("up" | "down" | "pageup" | "pagedown" | "home" | "end", false, false) => true,
                        ("enter", false, false) => !k.modifiers.shift && handlers.open.is_some(),
                        ("space", false, false) => names.is_some() && key_model.typing(),
                        ("a", true, false) => !k.modifiers.shift,
                        _ => false,
                    }
                };
                if taken {
                    cx.stop_propagation();
                }
                return;
            }
            if on_header {
                header_key(&key_model, &handlers, key, cx);
                return;
            }
            let page = ((f32::from(key_model.scroll().bounds().size.height) - 4.0) / row_h).floor().max(1.0) as isize;
            let last = rows.saturating_sub(1);
            // `by` rows on, or to a row.
            // (Past its first row or its last: the app's, where it hands
            // the keyboard on.)
            if let Some(f) = &handlers.past_end
                && !command
                && !k.modifiers.alt
                && !k.modifiers.shift
            {
                let at = key_model.state().cursor();
                let past = match k.key.as_str() {
                    "up" if rows == 0 || at == Some(0) => Some(false),
                    "down" if rows == 0 || at == Some(last) => Some(true),
                    _ => None,
                };
                if let Some(down) = past {
                    f(&down, cx);
                    cx.stop_propagation();
                    return;
                }
            }
            let (by, to): (Option<isize>, Option<usize>) = match (key, command, k.modifiers.alt) {
                ("down", false, false) => (Some(1), None),
                ("up", false, false) => (Some(-1), None),
                ("pagedown", false, false) => (Some(page), None),
                ("pageup", false, false) => (Some(-page), None),
                ("home", false, false) => (None, Some(0)),
                ("end", false, false) => (None, Some(last)),
                ("enter", false, false) if !k.modifiers.shift => {
                    let at = key_model.state().cursor();
                    if let (Some(r), Some(f)) = (at, &handlers.open) {
                        f(&r, cx);
                        cx.stop_propagation();
                    }
                    return;
                }
                ("a", true, false) if !k.modifiers.shift => {
                    key_model.state_mut().select_all(rows);
                    handlers.selected(cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {
                    // Typing goes to the row whose name starts so. (⌘,
                    // Ctrl and Alt with a key are shortcuts.)
                    let Some(names) = &names else { return };
                    if command || k.modifiers.alt {
                        return;
                    }
                    let Some(typed) = k.key_char.clone() else { return };
                    let Some(all) = cx.owner_view::<V>().map(|view| (0..rows).map(|r| names(view, r)).collect::<Vec<SharedString>>()) else { return };
                    let to = {
                        let mut m = key_model.0.borrow_mut();
                        let from = m.state.cursor();
                        m.typing.typed(&typed, rows, from, |i| all[i].as_ref())
                    };
                    if let Some(to) = to {
                        move_to(&key_model, &handlers, to, false, cx);
                        cx.stop_propagation();
                    }
                    return;
                }
            };
            let target = to.or_else(|| by.and_then(|d| key_model.state().step(d, rows)));
            if let Some(n) = target.filter(|&n| n < rows) {
                move_to(&key_model, &handlers, n, k.modifiers.shift, cx);
            }
            cx.stop_propagation();
        })
    }
}

/// The link cell under the pointer is `at` (its row as shown, its
/// column): underlined, its tip shown, the list's pointer layer drawn
/// again where that changed.
fn light_link(model: &ListModel, at: Option<(usize, usize)>, body: Bounds<Pixels>, cx: &mut WindowCx) {
    let was = std::mem::replace(&mut model.0.borrow_mut().link_lit, at);
    if was == at {
        return;
    }
    let by = model.0.borrow().link_by;
    if let Some(node) = by {
        cx.repaint_node(node);
    }
    let key = |(row, column): (usize, usize)| SharedString::from(format!("list link {row} {column}"));
    if let Some(was) = was {
        crate::tip::hover(cx, key(was), "", Bounds::default(), false);
    }
    let m = model.0.borrow();
    if let Some((row, column)) = at
        && let Some(spot) = m.links.get(&row).and_then(|spots| spots.iter().find(|s| s.column == column))
    {
        let off = m.scroll.offset();
        let top = body.top() + off.y + px(row as f32 * m.row_height);
        let anchor = Bounds::from_corners(point(body.left() + off.x + px(spot.x0), top), point(body.left() + off.x + px(spot.x1), top + px(m.row_height)));
        let tip = spot.tip.clone();
        drop(m);
        crate::tip::hover(cx, key((row, column)), tip, anchor, true);
    }
}

/// A bare list's row under the pointer is lit: which one is worked out
/// again from where the pointer is, in `body`, where the rows show (none
/// while the pointer is elsewhere), and what lights it is drawn again
/// when that changed or the rows `moved` under it.
fn relight(model: &ListModel, body: Bounds<Pixels>, moved: bool, cx: &mut WindowCx) {
    let lit = if model.0.borrow().pointed { model.row_at(cx.mouse_position(), body) } else { None };
    let (was, by) = {
        let mut m = model.0.borrow_mut();
        (std::mem::replace(&mut m.lit, lit), m.lit_by)
    };
    if (moved || was != lit)
        && let Some(node) = by
    {
        cx.repaint_node(node);
    }
}

/// The keyboard goes to row `n` (growing the selection, `extend`), which
/// is scrolled into view.
fn move_to(model: &ListModel, handlers: &Handlers, n: usize, extend: bool, cx: &mut WindowCx) {
    let changed = {
        let mut m = model.0.borrow_mut();
        let before = m.state.selected.clone();
        m.state.move_to(n, extend);
        m.state.selected != before
    };
    model.scroll_to(cx, n);
    if changed {
        handlers.selected(cx);
    }
}

/// Draws a row: its ground when it's selected, then each cell, by its
/// column's own index wherever the column shows.
#[allow(clippy::too_many_arguments)]
fn paint_row<V>(
    view: &V,
    g: &mut Painter,
    r: Bounds<Pixels>,
    row: usize,
    selected: bool,
    focused: bool,
    bare: bool,
    sideways: bool,
    columns: &[Column],
    widths: &[f32],
    order: &[usize],
    cell: &dyn Fn(&V, &mut Cell, &mut Painter),
    spots: &mut LinkSpots,
) {
    let p = theme::palette();
    let (text_color, ground) = if bare {
        // (On a sidebar's ground, as the sidebar's own rows.)
        if let Some(ground) = super::sidebar::row_ground(&p, selected, focused, false) {
            style::fill_rect(g, r, ground);
        }
        (super::sidebar::row_text(&p, selected, focused), super::sidebar::row_behind(&p, selected, focused))
    } else if selected {
        let ground = style::selection_ground(&p, p.list_background, focused);
        style::fill_rect(g, r, style::c(ground));
        (style::c(style::selection_text(&p, p.list_item_text, focused)), ground)
    } else {
        (style::c(p.list_item_text), p.list_background)
    };
    let mut texts = RowTexts::new();
    for (at, (x0, x1)) in spans(widths, r.left(), r.right(), sideways).into_iter().enumerate() {
        let i = order[at];
        let b = Bounds::from_corners(point(x0, r.top()), point(x1, r.bottom()));
        g.with_content_mask(Some(ContentMask { bounds: b }), |g| {
            cell(view, &mut Cell { bounds: b, row, column: i, selected, text_color, ground, align: columns[i].align, texts: &mut texts, corner: r.origin, spots }, g);
        });
    }
    let name = row_name(&texts);
    g.agent(agent::Node { role: "Row", name: Some(name.into()), bounds: r, enabled: true, clickable: true, selected: Some(selected), ..Default::default() });
}

/// A row's cells' texts, as it's drawn (on the stack: a row's few).
type RowTexts = smallvec::SmallVec<[SharedString; 6]>;

/// What agents read a row as: its cells' texts, two spaces between. (One
/// cell's is that text itself, shared; more are joined in a buffer kept
/// for it and copied out once: a row drawn costs one allocation for its
/// name, not a list, a joined text and its copy.)
fn row_name(texts: &[SharedString]) -> SharedString {
    if let [one] = texts {
        return one.clone();
    }
    thread_local! {
        static JOINED: RefCell<String> = const { RefCell::new(String::new()) };
    }
    JOINED.with_borrow_mut(|joined| {
        joined.clear();
        for (i, t) in texts.iter().enumerate() {
            if i > 0 {
                joined.push_str("  ");
            }
            joined.push_str(t);
        }
        SharedString::new(joined.as_str())
    })
}

/// A button went down over the rows.
fn rows_pressed(model: &ListModel, h: &Handlers, e: &MouseDownEvent, cx: &mut WindowCx) {
    let body = cx.listener_bounds();
    // A press on the cell something's over is that thing's (a name being
    // edited: the caret put where it was clicked).
    let at = model.content(e.position, body);
    if model.0.borrow().over.iter().any(|b| b.contains(&at)) {
        return;
    }
    model.focus(cx);
    let mods = Mods { command: e.modifiers.control || e.modifiers.platform, shift: e.modifiers.shift };
    let row = model.row_at(e.position, body);
    match e.button {
        MouseButton::Left => {
            // The second press of a double click opens its row at the
            // release, where it wasn't dragged: a press that moves is a
            // drag (or a band), the second of two quick ones too. It
            // opened at the press, so a row clicked and then dragged at
            // once opened and never dragged.
            // (With ⌘ or ⇧ the first chose rows: the next opens nothing.)
            let first = std::mem::replace(&mut model.0.borrow_mut().pressed, row.filter(|_| !mods.command && !mods.shift));
            let open = e.click_count >= 2 && row.is_some() && first == row && !mods.command && !mods.shift;
            // (A press on a link cell's words opens it at the release, where
            // it is let go on them; the second of a double click is
            // nothing more.)
            let link = h.link.as_ref().and_then(|_| model.link_in(e.position, body));
            model.0.borrow_mut().link_pressed = link.filter(|_| !open);
            if open && link.is_some() {
                return;
            }
            if !open
                && let (Some(r), Some(f)) = (row, &h.press)
                && f(&(r, e.position), cx) == Some(true)
            {
                cx.invalidate_owner();
                return;
            }
            let from = model.content(e.position, body);
            let changed = {
                let mut m = model.0.borrow_mut();
                let base = m.state.band(mods);
                let before = m.state.selected.clone();
                let alone = !(mods.command || mods.shift);
                let defer = row.is_some_and(|r| alone && m.state.selected.contains(&r));
                match row {
                    Some(r) if !defer => m.state.click(r, mods),
                    None if alone => {
                        m.state.selected.clear();
                        m.state.anchor = None;
                        m.state.cursor = None;
                        m.state.roving = false;
                    }
                    _ => {}
                }
                m.drag = Some(Drag::Press { from, at: e.position, row, base, band: false, now: e.position, defer, open, click: !open && !e.modifiers.modified() });
                m.state.selected != before
            };
            if changed {
                h.selected(cx);
            }
        }
        MouseButton::Right => {
            // (A menu comes up over a press still held: its release is no
            // click, nor does it open the row.)
            if model.0.borrow_mut().drag.take().is_some() {
                cx.repaint();
            }
            let Some(r) = row else {
                if let Some(f) = &h.context_past {
                    f(&e.position, cx);
                }
                return;
            };
            // A selection of several is kept for the menu.
            if !model.state().selected.contains(&r) {
                model.state_mut().select(r);
                h.selected(cx);
            }
            if let Some(f) = &h.context {
                f(&(r, e.position), cx);
            }
        }
        _ => {}
    }
}

/// The pointer moved with something of the rows held.
fn rows_dragged(model: &ListModel, h: &Handlers, revision: u64, first_width: f32, e: &MouseMoveEvent, cx: &mut WindowCx) {
    if !e.dragging() {
        return;
    }
    let body = cx.listener_bounds();
    let drag = model.0.borrow().drag.clone();
    // A press on a selected row, or on a row's first column, that moves:
    // the row dragged out (a row the list still has).
    if let (Some(dragged), Some(Drag::Press { at, row: Some(r), band: false, .. })) = (&h.drag, &drag)
        && *r < model.0.borrow().rows
    {
        let on_item = model.state().selected.contains(r) || at.x < body.left() + px(first_width);
        if on_item && dragged_off(*at, e.position) {
            let fresh = {
                let mut m = model.0.borrow_mut();
                m.drag = None;
                let fresh = !m.state.selected.contains(r);
                if fresh {
                    m.state.select(*r);
                }
                fresh
            };
            if fresh {
                h.selected(cx);
            }
            dragged(r, cx);
            return;
        }
    }
    let band = {
        let mut m = model.0.borrow_mut();
        let multiple = m.state.multiple;
        let Some(Drag::Press { at, band, now, click, .. }) = m.drag.as_mut() else { return };
        *now = e.position;
        // A band once it has moved a little, and a click no more.
        if !*band {
            let moved = dragged_off(*at, e.position);
            *band = multiple && moved;
            *click &= !moved;
        }
        *band
    };
    if band {
        if model.band_over(body) {
            h.selected(cx);
        }
        cx.repaint();
        band_scroll(model, h, revision, cx);
    }
}

/// A band held near or past the top or bottom of the rows: on they
/// scroll, a step a frame, while it is.
fn band_scroll(model: &ListModel, h: &Handlers, revision: u64, cx: &mut WindowCx) {
    if !model.has_rows_revision(revision) {
        return;
    }
    let Some(node) = cx.listener_node() else { return };
    let body = cx.listener_bounds();
    let (now, scroll, row_h) = {
        let m = model.0.borrow();
        let Some(Drag::Press { now, band: true, .. }) = &m.drag else { return };
        (*now, m.scroll.clone(), m.row_height)
    };
    let step = band_step(body, now.y, row_h);
    let top_now = -f32::from(scroll.offset().y);
    let to = (top_now + step).clamp(0.0, f32::from(scroll.max_offset().height));
    if to == top_now {
        return;
    }
    scroll.set_offset(cx, point(scroll.offset().x, px(-to)));
    if model.band_over(body) {
        h.selected(cx);
    }
    cx.repaint();
    let (model, h) = (model.clone(), h.clone());
    cx.on_next_frame(move |cx| cx.with_node(node, |cx| band_scroll(&model, &h, revision, cx)));
}

/// Whether a press at `at` has moved far enough, at `now`, to be a drag.
fn dragged_off(at: Point<Pixels>, now: Point<Pixels>) -> bool {
    let d = now - at;
    f32::from(d.x).hypot(f32::from(d.y)) > 3.0
}

/// The left button came up, wherever.
fn rows_released(model: &ListModel, h: &Handlers, e: &MouseUpEvent, cx: &mut WindowCx) {
    if e.button != MouseButton::Left {
        return;
    }
    let link = model.0.borrow_mut().link_pressed.take();
    let Some(Drag::Press { row, band, defer, open, at, click, .. }) = model.0.borrow().drag.clone() else { return };
    model.0.borrow_mut().drag = None;
    // (Let go on the words it was pressed on: the link opens, once its
    // row is selected.)
    let link = link.filter(|&(r, c)| !band && model.link_in(e.position, cx.listener_bounds()) == Some((r, c)) && r < model.0.borrow().rows);
    // On the row it was pressed on, by where it is let go: near its edge a
    // point or two is another row, or none.
    let on_row = row.filter(|&r| !dragged_off(at, e.position) && model.row_at(e.position, cx.listener_bounds()) == Some(r));
    // A double click let go where it was pressed: its row opens (a row
    // the list still has).
    if open {
        if let (Some(r), false, Some(f)) = (on_row, band, &h.open)
            && r < model.0.borrow().rows
        {
            f(&r, cx);
        }
        if band {
            cx.repaint();
        }
        return;
    }
    // A press on a selected row, not dragged: it alone (a row the list
    // still has).
    if let (Some(r), false, true) = (row, band, defer)
        && r < model.0.borrow().rows
    {
        let changed = {
            let mut m = model.0.borrow_mut();
            let before = m.state.selected.clone();
            m.state.select(r);
            m.state.selected != before
        };
        if changed {
            h.selected(cx);
        }
    }
    if band {
        cx.repaint();
    }
    if let (Some(at), Some(f)) = (link, &h.link) {
        f(&at, cx);
        return;
    }
    if let (Some(r), true, Some(f)) = (on_row, click, &h.click) {
        f(&r, cx);
    }
}

// Walk the columns in the order the user sees. A list can omit a
// column or scroll a title completely out of view.
fn header_choices(m: &Model) -> Vec<usize> {
    let Some(columns) = &m.sortable else { return Vec::new() };
    let bounds = m.scroll.bounds();
    let widths = shown_widths(m, columns);
    let sideways = widths.iter().sum::<f32>() > f32::from(bounds.size.width) + 0.5;
    let shift = m.scroll.drawn_offset(olo_interface::scale_factor()).x;
    let cells = spans(&widths, bounds.left(), bounds.right(), sideways);
    order(m, columns).into_iter().zip(cells).filter_map(|(i, (left, right))| (columns[i].sorts && right + shift > bounds.left() && left + shift < bounds.right()).then_some(i)).collect()
}

fn header_key(model: &ListModel, handlers: &Handlers, key: &str, cx: &mut WindowCx) {
    let mut m = model.0.borrow_mut();
    let choices = header_choices(&m);
    let at = choices.iter().position(|&c| Some(c) == m.header_cursor).unwrap_or(0);
    match key {
        "escape" | "down" => m.header_cursor = None,
        "left" => m.header_cursor = choices.get(at.saturating_sub(1)).copied(),
        "right" => m.header_cursor = choices.get(at + 1).or_else(|| choices.last()).copied(),
        "enter" | "space" => {
            drop(m);
            if let Some(&column) = choices.get(at) {
                handlers.sort_by(model, column, cx);
            }
        }
        _ => return,
    }
    cx.stop_propagation();
    cx.invalidate_owner();
}

/// The header: each column's title, sorted or not; dividers to drag;
/// titles to drag sideways.
fn header(id: &SharedString, model: &ListModel, columns: &Rc<[Column]>, handlers: &Handlers, parts: Parts, sideways: bool) -> Element {
    let revision = model.0.borrow().rows_revision;
    // What shows of it: above the rows, to the edge they end on, so a
    // column's title keeps to its cells' edge at any scale.
    let shown_of = move |b: Bounds<Pixels>| Bounds::from_corners(b.origin, point(b.right() - px(parts.bar - parts.edge), b.bottom()));
    let paint_geometry = {
        let (model, columns) = (model.clone(), columns.clone());
        move |b: Bounds<Pixels>| {
            let m = model.0.borrow();
            let shown = shown_of(b);
            let shift = m.scroll.drawn_offset(olo_interface::scale_factor()).x;
            (spans(&shown_widths(&m, &columns), b.left(), shown.right(), sideways), order(&m, &columns), shown, shift)
        }
    };
    let geometry = {
        let positions = paint_geometry.clone();
        move |b| {
            let (mut cells, order, shown, shift) = positions(b);
            for (left, right) in &mut cells {
                *left += shift;
                *right += shift;
            }
            (cells, order, shown)
        }
    };
    // (A title the list sorts by: one held shows it pressed at once; one
    // that sorts nothing shows it only once it is dragged to move its
    // column, and a click on it does nothing.)
    let sorting = handlers.sort.is_some();
    let sorts = move |columns: &[Column], i: usize| sorting && columns.get(i).is_some_and(|c| c.sorts);
    let key = {
        let m = model.0.borrow();
        let pressed = if let Some(Drag::Title { column, moved, .. }) = m.drag { Some(column).filter(|&c| moved || sorts(columns, c)) } else { None };
        let titles: Vec<(&SharedString, u8, bool)> = columns.iter().enumerate().map(|(i, c)| (&c.title, c.align as u8, sorts(columns, i))).collect();
        let widths: Vec<u32> = shown_widths(&m, columns).iter().map(|w| w.to_bits()).collect();
        style::key((titles, widths, order(&m, columns), m.state.sort, m.header_cursor, pressed, sideways))
    };
    let (paint_model, paint_columns) = (model.clone(), columns.clone());
    let (down_model, down_columns, down_geometry) = (model.clone(), columns.clone(), geometry.clone());
    let (move_model, move_columns, move_geometry) = (model.clone(), columns.clone(), geometry.clone());
    let (up_model, up_columns, up_geometry, up_handlers, up_id) = (model.clone(), columns.clone(), geometry, handlers.clone(), id.clone());
    canvas(move |g, b| {
        let p = theme::palette();
        let (spans, order, shown, shift) = paint_geometry(b);
        let m = paint_model.0.borrow();
        let sort = m.state.sort;
        let cursor = m.header_cursor.and_then(|at| {
            let visible = |i: usize| sorts(&paint_columns, order[i]) && spans[i].1 + shift > shown.left() && spans[i].0 + shift < shown.right();
            order.iter().enumerate().find(|&(i, &column)| column == at && visible(i)).or_else(|| order.iter().enumerate().find(|&(i, _)| visible(i))).map(|(_, &column)| column)
        });
        let pressed = if let Some(Drag::Title { column, moved, .. }) = m.drag { Some(column).filter(|&c| moved || sorts(&paint_columns, c)) } else { None };
        let colors = p.column_heading();
        style::vgradient(g, b, style::c(colors.gradient.0), style::c(colors.gradient.1));
        style::hline_above(g, b.left(), b.right(), b.bottom(), style::c(colors.rule));
        // (It scrolls sideways with the rows: what it cuts is out of
        // sight, as theirs.)
        crate::review::scroll_area(g, shown);
        let last = spans.len().saturating_sub(1);
        g.with_content_mask(Some(ContentMask { bounds: shown }), |g| {
            for (at, &(x0, x1)) in spans.iter().enumerate() {
                let i = order[at];
                let col = &paint_columns[i];
                let r = Bounds::from_corners(point(x0 + shift, b.top()), point(x1 + shift, b.bottom() - px(1.0)));
                if pressed == Some(i) {
                    style::fill_rect(g, r, style::c(colors.pressed));
                }
                // Light leading edge, dark trailing edge. (But for the
                // title that ends at the scroll bar: its trailing edge
                // is drawn below, in line with the bar's own.)
                style::vline(g, r.left(), r.top(), r.bottom(), style::c(p.shine));
                if f32::from(r.right() - shown.right()).abs() >= 0.5 {
                    style::vline_left_of(g, r.right(), r.top() + px(2.0), r.bottom() - px(2.0), style::c(colors.divider));
                }
                let sorted = sort.filter(|(c, _)| *c == i);
                let ink = style::c(p.panel_text);
                let text = Bounds::from_corners(point(x0, r.top()), point(x1, r.bottom()));
                if let Some((_, ascending)) = sorted {
                    if let Some(x) = sort_arrow_place(g, text, col, ink, shift) {
                        let y = style::snap_coord(g, r.center().y);
                        sort_arrow(g, x, y, ascending, ink);
                    }
                } else {
                    cell_text(g, text, col.align, col.title.clone(), style::ui_font(FontWeight::NORMAL), ink, shift);
                }
                // (One scrolled out of view is there, none wide, at the
                // view's edge: not to be clicked.)
                let seen = r.intersect(&shown);
                let seen = Bounds { origin: seen.origin, size: size(seen.size.width.max(px(0.0)), seen.size.height.max(px(0.0))) };
                let clickable = seen.size.width > px(0.0) && sorts(&paint_columns, i);
                let (value, selected) = (sorted.map(|(_, ascending)| SharedString::from(if ascending { "ascending" } else { "descending" })), Some(sorted.is_some()));
                let focused = cursor == Some(i);
                if focused && seen.size.width > px(4.0) {
                    style::frame_rect(g, style::inset(g, seen, 1.0), style::c(p.keyboard_navigation));
                }
                g.agent(agent::Node { role: "ColumnHeader", name: Some(col.title.clone()), value, bounds: seen, enabled: true, clickable, selected, focused, ..Default::default() });
                // Each divider resizes the column left of it.
                if at != last && r.right() >= shown.left() && r.right() <= shown.right() {
                    g.set_cursor_style(CursorStyle::ResizeColumn, divider_at(r.right(), b));
                }
            }
        });
        // Above the scroll bar: a blank header cell, begun where the
        // bar begins: the dark line that ends the titles is the bar's
        // own left line carried up, and the cell's light edge is beside
        // it. (The last title's dark edge was its own last point, one
        // left of the bar's line under it: a jog of a point where the
        // header met the bar, in every list. Gemini's looks at Rex's
        // Hosts and Ports, 2026-11-23.)
        style::vline(g, shown.right(), b.top() + px(2.0), b.bottom() - px(3.0), style::c(colors.divider));
        style::vline(g, shown.right() + style::hairline(g), b.top(), b.bottom() - px(1.0), style::c(p.shine));
    })
    .paint_key(key)
    .size_full()
    .cursor(CursorStyle::Arrow)
    .watch_scroll_x(&model.scroll())
    .on_mouse_down(MouseButton::Left, move |e, cx| {
        if !down_model.has_rows_revision(revision) {
            return;
        }
        let b = cx.listener_bounds();
        if down_model.0.borrow_mut().header_cursor.take().is_some() {
            cx.invalidate_owner();
        }
        let (spans, order, shown) = down_geometry(b);
        if !shown.contains(&e.position) {
            return;
        }
        let last = spans.len().saturating_sub(1);
        let divider = spans.iter().enumerate().find(|&(at, &(_, x1))| at != last && x1 >= shown.left() && x1 <= shown.right() && divider_at(x1, b).contains(&e.position)).map(|(at, _)| order[at]);
        let drag = match divider {
            Some(column) => Drag::Divider { column, x: e.position.x, width: widths(&down_model.0.borrow(), &down_columns)[column] },
            None => match spans.iter().position(|&(x0, x1)| e.position.x >= x0 && e.position.x < x1) {
                Some(at) => Drag::Title { column: order[at], x: e.position.x, moved: false },
                None => return,
            },
        };
        // (A title that sorts nothing shows nothing till it is dragged.)
        let shown = !matches!(drag, Drag::Title { column, .. } if !sorts(&down_columns, column));
        down_model.0.borrow_mut().drag = Some(drag);
        if shown {
            cx.invalidate_owner();
        }
        cx.stop_propagation();
    })
    .on_drag_move(move |e, cx| {
        if !move_model.has_rows_revision(revision) {
            return;
        }
        let drag = move_model.0.borrow().drag.clone();
        match drag {
            // (A column the list has: its columns can change while the
            // button is held.)
            Some(Drag::Divider { column, x, width }) => {
                let Some(dragged) = move_columns.get(column) else { return };
                let w = (width + f32::from(e.position.x - x)).max(dragged.min_width);
                move_model.0.borrow_mut().widths.insert(column_key(&move_columns, column), w);
                cx.invalidate_owner();
            }
            // A title dragged sideways: its column moves past a neighbour
            // once the pointer is past the neighbour's middle (so it
            // doesn't swing back between columns of other widths).
            Some(Drag::Title { column, x, moved }) => {
                if !moved && (e.position.x - x).abs() <= px(4.0) {
                    return;
                }
                let (spans, mut ord, _) = move_geometry(cx.listener_bounds());
                let mid = |(x0, x1): (Pixels, Pixels)| (x0 + x1) / 2.0;
                if let Some(at) = ord.iter().position(|&c| c == column) {
                    if at + 1 < ord.len() && e.position.x > mid(spans[at + 1]) {
                        ord.swap(at, at + 1);
                    } else if at > 0 && e.position.x < mid(spans[at - 1]) {
                        ord.swap(at, at - 1);
                    }
                }
                let mut m = move_model.0.borrow_mut();
                m.order = with_hidden(&m, &move_columns, &ord);
                m.drag = Some(Drag::Title { column, x, moved: true });
                drop(m);
                cx.invalidate_owner();
            }
            _ => {}
        }
    })
    .on_window_mouse_up(move |e, cx| {
        if !up_model.has_rows_revision(revision) || e.button != MouseButton::Left {
            return;
        }
        let drag = up_model.0.borrow().drag.clone();
        match drag {
            Some(Drag::Title { moved: true, .. }) | Some(Drag::Divider { .. }) => {
                let mut m = up_model.0.borrow_mut();
                m.drag = None;
                m.order = with_hidden(&m, &up_columns, &order(&m, &up_columns));
                save_layout(&m, &up_id);
                drop(m);
                cx.invalidate_owner();
            }
            Some(Drag::Title { column, moved: false, .. }) if !sorts(&up_columns, column) => up_model.0.borrow_mut().drag = None,
            Some(Drag::Title { column, moved: false, .. }) => {
                up_model.0.borrow_mut().drag = None;
                // Released over the title still: sorted by it (again:
                // the other way).
                let b = cx.listener_bounds();
                let (spans, order, _) = up_geometry(b);
                let over = order.iter().position(|&c| c == column).map(|at| spans[at]);
                if let Some((x0, x1)) = over
                    && e.position.x >= x0
                    && e.position.x < x1
                    && b.contains(&e.position)
                {
                    up_handlers.sort_by(&up_model, column, cx);
                }
                cx.invalidate_owner();
            }
            _ => {}
        }
    })
}

/// Where the divider at `x` in a header `b` takes the pointer.
fn divider_at(x: Pixels, b: Bounds<Pixels>) -> Bounds<Pixels> {
    Bounds { origin: point(x - px(3.0), b.top()), size: size(px(6.0), b.size.height) }
}

#[cfg(all(test, feature = "lint"))]
mod live_tests;

#[cfg(test)]
mod tests;
