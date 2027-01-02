//! The desktop: a clear background layer showing volumes, Home, the
//! contents of ~/Desktop and the Trash, laid out as on BeOS (volumes down
//! the right-hand side next to the Deskbar, Trash in the bottom-right
//! corner).

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use olo_kit::{
    Bounds, Cx, DragAction, DropAccept, DropOffer, Dropped, Element, FocusHandle, InteractiveElement as _, IntoElement as _, KeyDownEvent, Keystroke, LayerKeyboard, LayerShellLayer, Menu, Messenger,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, Pixels, Point, Styled as _, View, WindowOptions, div, menu, metrics as m, point, px, size, style, theme,
    widgets::{TextFieldEvent, open_alert},
};
use olo_kit_base::list::SelectionBand;
use olo_protocol::deskbar::Spot;

use crate::{
    FolderAsk, JobKind, ToHub, WinInfo,
    fs::{self, Entry},
    items::{self, DropTarget, ICON_CELL, ItemLayout, Look, Rename, Spring},
    launchers, to_hub, undo, watch,
};

/// The grid starts on the right. Reserve two whole columns there so
/// opening Deskbar leaves every other column in place.
const RIGHT_COLUMNS: f32 = 2.0 * ICON_CELL.0;
const DESKBAR_WIDTH: f32 = 172.0;
/// Room left for the Deskbar as a row along the top or bottom (its height).
const DESKBAR_ROW: f32 = olo_kit::metrics::DESKBAR_ROW_HEIGHT;

/// Where Deskbar is, and whether it is folded away (app_server's
/// settings, updated through [`set_deskbar`]): the icons keep out of its
/// room, and folded it has none.
static DESKBAR: std::sync::Mutex<(Spot, bool)> = std::sync::Mutex::new((Spot::TopRight, false));

/// Records where Deskbar is now and whether it is folded
/// (`DeskbarSettings::is_folded`); returns `true` when either changed, so
/// the open desktop window can lay its icons out again.
pub fn set_deskbar(spot: Spot, folded: bool) -> bool {
    let mut at = DESKBAR.lock().unwrap_or_else(|e| e.into_inner());
    if *at == (spot, folded) {
        return false;
    }
    *at = (spot, folded);
    true
}

fn deskbar() -> (Spot, bool) {
    *DESKBAR.lock().unwrap_or_else(|e| e.into_inner())
}

/// Older servers report no free area. Allow for Deskbar's row here
/// only in that case.
fn free_part(screen: Bounds<Pixels>, free: Option<Bounds<Pixels>>, spot: Spot) -> Bounds<Pixels> {
    if let Some(free) = free.map(|f| f.intersect(&screen)).filter(|f| !f.is_empty()) {
        return free;
    }
    let mut r = screen;
    match spot {
        Spot::Top => {
            r.origin.y += px(DESKBAR_ROW);
            r.size.height -= px(DESKBAR_ROW);
        }
        Spot::Bottom => r.size.height -= px(DESKBAR_ROW),
        _ => {}
    }
    r
}

/// A panel can leave less room than one complete cell on a small screen.
fn cell_size(room: Bounds<Pixels>) -> olo_kit::Size<Pixels> {
    size(px(ICON_CELL.0).min(room.size.width).max(px(0.)), px(ICON_CELL.1).min(room.size.height).max(px(0.)))
}

/// Trash sits at the bottom right unless Deskbar takes that corner.
fn trash_cell(free: Bounds<Pixels>, spot: Spot) -> Bounds<Pixels> {
    let cell = cell_size(free);
    let right = match spot {
        Spot::BottomRight => free.right() - px(RIGHT_COLUMNS),
        _ => free.right(),
    };
    let x = (right - px(EDGE) - cell.width).max(free.left());
    let y = (free.bottom() - px(EDGE) - cell.height).max(free.top());
    Bounds { origin: point(x, y), size: cell }
}

/// A folded Deskbar leaves both columns free. The first icon starts
/// 36 points in from the right edge, 14 points clear of the 22 × 20
/// point button in the corner.
fn room(free: Bounds<Pixels>, spot: Spot, folded: bool) -> Bounds<Pixels> {
    if folded && spot.can_fold() {
        return free;
    }
    let width = if spot.is_left() { DESKBAR_WIDTH } else { RIGHT_COLUMNS };
    let w = px(width).min((free.size.width - px(ICON_CELL.0 + 2.0 * EDGE)).max(px(0.0)));
    let mut r = free;
    match spot {
        Spot::TopRight | Spot::BottomRight => r.size.width -= w,
        Spot::TopLeft | Spot::BottomLeft => {
            r.origin.x += w;
            r.size.width -= w;
        }
        Spot::Top | Spot::Bottom => {}
    }
    r
}
/// From the screen edge to the first column of icons.
const EDGE: f32 = m::SPACING;
const DRAG_SLOP: f32 = 3.0;

fn bounds_bits(r: Bounds<Pixels>) -> [u32; 4] {
    [r.origin.x, r.origin.y, r.size.width, r.size.height].map(|v| f32::from(v).to_bits())
}

/// Which of the items laid out in `hits` (in the order they're drawn) is
/// under `p`: the last, drawn over the others (where the grid goes round
/// between its cells, an icon can be over another; the first under the
/// pointer opened the one under the one seen: review, 2026-11-28).
fn top_hit(hits: impl DoubleEndedIterator<Item = Bounds<Pixels>> + ExactSizeIterator, p: Point<Pixels>) -> Option<usize> {
    let n = hits.len();
    // (Counted from the end: the index from the start.)
    hits.rev().position(|b| b.contains(&p)).map(|k| n - 1 - k)
}

/// The `k`th cell of the desktop's grid on `screen`: columns downward
/// from the top right, beside the Deskbar, wrapping leftward, each as
/// tall as the screen (the Trash is in a column of its own, under the
/// Deskbar: keeping its row free in every column put a 720 × 450
/// screen's fourth row out of use, and an icon a column past the left
/// edge with it: review, 2026-11-28). Past the last whole column the
/// grid goes round again between its cells, half a cell across and down,
/// so an icon is never put where nothing could reach it (there's no
/// scrolling the desktop).
fn grid_slot(k: usize, screen: Bounds<Pixels>) -> Bounds<Pixels> {
    let (rows, cols) = grid_size(screen);
    let (k, rows, half) = if k < rows * cols {
        (k, rows, (0.0, 0.0))
    } else {
        // (One fewer each way, so a cell between stays on the screen; none
        // fewer where there's only one.)
        let (r, c) = ((rows - 1).max(1), (cols - 1).max(1));
        ((k - rows * cols) % (r * c), r, (if cols > 1 { 0.5 } else { 0.0 }, if rows > 1 { 0.5 } else { 0.0 }))
    };
    let (col, row) = (k / rows, k % rows);
    let right = screen.right() - px(EDGE + (col as f32 + half.0) * ICON_CELL.0);
    let top = screen.top() + px(EDGE + (row as f32 + half.1) * ICON_CELL.1);
    let cell = cell_size(screen);
    let y = top.min(screen.bottom() - cell.height).max(screen.top());
    Bounds::new(point((right - cell.width).max(screen.left()), y), cell)
}

/// How many whole cells of the grid fit in `room`: its rows, then its
/// columns, at least one of each.
fn grid_size(room: Bounds<Pixels>) -> (usize, usize) {
    let fit = |space: Pixels, step: f32| (((f32::from(space) - 2.0 * EDGE) / step).floor() as usize).max(1);
    (fit(room.size.height, ICON_CELL.1), fit(room.size.width, ICON_CELL.0))
}

/// A cell made smaller by 4 points on each side. An icon covers a cell
/// of the grid only when it overlaps it by more than that, so an icon
/// placed by hand a few points off a cell leaves its neighbours free.
fn inner(b: Bounds<Pixels>) -> Bounds<Pixels> {
    Bounds { origin: point(b.left() + px(4.0), b.top() + px(4.0)), size: size(b.size.width - px(8.0), b.size.height - px(8.0)) }
}

/// The whole cells of the desktop's grid as laid out on a screen, and
/// the Trash's own corner. Snap to Grid and Clean Up put icons on these
/// cells. The cells past the last whole column, where the grid goes
/// round again between its cells, are left out.
struct Grid {
    /// Repack after a group drop with Deskbar as it was for the drop.
    bar: (Spot, bool),
    cells: Vec<Bounds<Pixels>>,
    corner: Bounds<Pixels>,
    corner_available: bool,
}

impl Grid {
    fn new(screen: Bounds<Pixels>, free: Option<Bounds<Pixels>>, spot: Spot, folded: bool) -> Grid {
        let free = free_part(screen, free, spot);
        let room = room(free, spot, folded);
        let (rows, cols) = grid_size(room);
        Grid { bar: (spot, folded), cells: (0..rows * cols).map(|k| grid_slot(k, room)).collect(), corner: trash_cell(free, spot), corner_available: true }
    }

    fn excluding(mut self, covered: &[Bounds<Pixels>]) -> Self {
        let clear = |cell: &Bounds<Pixels>| !covered.iter().any(|r| r.intersects(cell));
        self.cells.retain(clear);
        self.corner_available = clear(&self.corner);
        self
    }

    /// Where each icon of `wanted` goes: the free cell nearest to the
    /// top left of its cell (`at`), or None when no cell is free. A cell
    /// is free when no icon of `taken` covers it, and no icon of
    /// `wanted` was given it first. The Trash (`true`) can also go back
    /// to its corner. The icons nearest a cell choose first, so an icon
    /// already on a cell keeps it, and icons dropped together keep
    /// their arrangement as far as the free cells allow.
    fn nearest_free(&self, taken: &[Bounds<Pixels>], wanted: &[(Point<Pixels>, bool)]) -> Vec<Option<Bounds<Pixels>>> {
        let covers = |icon: &Bounds<Pixels>, cell: &Bounds<Pixels>| inner(*icon).intersects(cell);
        let far = |cell: &Bounds<Pixels>, at: Point<Pixels>| {
            let (x, y) = (f32::from(cell.left() - at.x), f32::from(cell.top() - at.y));
            x * x + y * y
        };
        let mut open: Vec<bool> = self.cells.iter().map(|c| !taken.iter().any(|t| covers(t, c))).collect();
        let mut corner_open = self.corner_available && !taken.iter().any(|t| covers(t, &self.corner));
        // (How far each is from the nearest cell, free or not.)
        let near: Vec<f32> =
            wanted.iter().map(|&(at, trash)| self.cells.iter().chain((trash && self.corner_available).then_some(&self.corner)).map(|c| far(c, at)).fold(f32::INFINITY, f32::min)).collect();
        let mut order: Vec<usize> = (0..wanted.len()).collect();
        order.sort_by(|&a, &b| near[a].total_cmp(&near[b]));
        let mut got = vec![None; wanted.len()];
        for i in order {
            let (at, trash) = wanted[i];
            // (Of cells equally near, the one the grid fills first.)
            let cell = self.cells.iter().zip(&open).filter(|(_, open)| **open).map(|(c, _)| *c).min_by(|a, b| far(a, at).total_cmp(&far(b, at)));
            let corner = (trash && corner_open).then_some(self.corner);
            let Some(cell) = (match (cell, corner) {
                (Some(cell), Some(corner)) => Some(if far(&corner, at) < far(&cell, at) { corner } else { cell }),
                (cell, corner) => cell.or(corner),
            }) else {
                continue;
            };
            for (c, open) in self.cells.iter().zip(open.iter_mut()) {
                *open &= !covers(&cell, c);
            }
            corner_open &= !covers(&cell, &self.corner);
            got[i] = Some(cell);
        }
        got
    }
}

/// Icons being moved, by [`place_key`], and where each cell was.
type Dragged = Vec<(String, Point<Pixels>)>;

/// An icon on the desktop, by [`place_key`], and its cell as laid out.
type Shown = (String, Bounds<Pixels>);

struct Item {
    entry: Entry,
    label: String,
    icon: String,
}

impl Item {
    fn file(entry: Entry) -> Self {
        Self { label: entry.label().to_owned(), icon: items::icon_of(&entry).to_owned(), entry }
    }
}

/// A setting can change a launcher's label and icon without a file event.
/// Tell the grid when a visible item changed.
fn refresh_launchers(launchers: &mut HashMap<PathBuf, Entry>, items: &mut [Item]) -> bool {
    let mut changed = false;
    if fs::refresh_launchers(launchers.values_mut()) {
        for item in items {
            if let Some(entry) = launchers.get(&item.entry.path)
                && item.entry.launcher != entry.launcher
            {
                *item = Item::file(entry.clone());
                changed = true;
            }
        }
    }
    changed
}

/// One Edit Name, Undo or Redo and the device and inode it started with.
/// A later edit of the same file has a different Arc.
pub type NameEdit = Arc<(u64, u64)>;

pub struct RenameSelection {
    pub edit: NameEdit,
    pub path: PathBuf,
    pub fuse: Option<Box<fs::FuseFile>>,
}

/// What the desktop is told: by the app, by itself later.
pub enum DesktopMsg {
    /// The first listing, taken after watch registration.
    First(Box<FirstListing>),
    /// Changes seen on disk.
    Changed(Arc<Vec<watch::Change>>),
    /// Only the listing requested by this rename may transfer its selection.
    Reload(Option<RenameSelection>),
    Select(Vec<PathBuf>),
    /// An Empty Trash chosen here left something: said over the desktop.
    Leftovers(crate::ops::Leftovers),
    /// The watch can remove the selected icon before Undo or Redo replies.
    UndoRename(PathBuf, NameEdit),
    /// A failed or canceled rename cannot change a later selection.
    ForgetRename(NameEdit),
    /// `from` is `to` now: its icon's place goes with it.
    Renamed(Vec<(PathBuf, PathBuf)>),
    /// The person dismissed the alert about this name.
    EditNameAgain(PathBuf, String, NameEdit),
    /// A rename warning is about to take focus or has just closed.
    RenameWarning(bool),
    /// Icons back where they were (Undo, Redo).
    PutPlaces(Placed),
    ReserveDrop {
        job: u64,
        count: usize,
        at: Point<Pixels>,
        snap: bool,
    },
    DropFinished {
        job: u64,
        created: Vec<PathBuf>,
    },
    /// Something it shows that isn't its own changed (a backup's marks).
    Refresh,
    /// Launchers read on a worker, by path (None: gone).
    Launchers(Vec<(PathBuf, Option<Entry>)>),
    /// A drag out of it is over.
    DragOver,
}

pub struct Desktop {
    /// The app's number for this window.
    id: u64,
    opening: Option<Opening>,
    items: Vec<Item>,
    /// Trash starts in the bottom right and can be dragged elsewhere.
    trash: Item,
    selected: BTreeSet<usize>,
    /// Selected paths temporarily missing from the grid during a launcher read.
    waiting: BTreeSet<PathBuf>,
    band: Option<Band>,
    /// A ~/Desktop item whose name is being edited in place.
    editing: Option<Rename>,
    name_edit: Option<NameEdit>,
    rename_warning: bool,
    focus_after_edit: bool,
    /// Where icons were put by hand (the rest fill the grid around them).
    places: Places,
    /// Cells for incoming files, by job. A name belongs to a cell only
    /// once the worker has created the file.
    pending_drops: HashMap<u64, Vec<Bounds<Pixels>>>,
    /// Current geometry. Until the next layout, old hit rectangles are stale.
    laid_deskbar: Option<(Spot, bool)>,
    screen: Bounds<Pixels>,
    /// Panel edges and the areas where Bottom surfaces take clicks.
    area: theme::DesktopArea,
    /// A drag of icons started here: where the button went down, and
    /// where they were then (to put them where they are dropped).
    dragging: Option<(Point<Pixels>, Dragged)>,
    press: Option<Press>,
    last_click: Option<PathBuf>,
    /// The items as last laid out, and what each was laid out from (a
    /// name's lines are measured: laid out again only when its cell,
    /// name, selection or the scale changes).
    layouts: RefCell<Vec<ItemLayout>>,
    laid: Vec<u64>,
    spring: Spring,
    /// The folder or Trash under a drag that would accept the drop.
    drop_on: Option<PathBuf>,
    focus: FocusHandle,
    /// What the app was last told of it.
    told: Option<WinInfo>,
    /// This desktop, for its workers to answer.
    me: Messenger<DesktopMsg>,
    /// Its `.desktop` files as a worker last read them, by path (a
    /// launcher's name, icon and program): what a listing shows while the
    /// file is as it was then. The desktop's own listing, made on its
    /// thread, reads none (`fs::list_quick`).
    launchers: HashMap<PathBuf, Entry>,
    launcher_generation: u64,
    /// Those a worker is reading now.
    reading: BTreeSet<PathBuf>,
}

struct Band {
    start: Point<Pixels>,
    now: Point<Pixels>,
    selection: SelectionBand,
    // A watch can change the indices while the band is being drawn.
    paths: BTreeSet<PathBuf>,
}

struct Press {
    at: Point<Pixels>,
    button: MouseButton,
    item: Option<PathBuf>,
    /// Keep the selected icons where the drag began, even if the list changes.
    icons: HashMap<PathBuf, Bounds<Pixels>>,
    was_selected: bool,
    ctrl: bool,
    shift: bool,
    dragging: bool,
    /// The second press of a double click: it opens at its release,
    /// unless dragged.
    opens: bool,
}

/// Icons placed by hand, by [`place_key`], as the top-left of each one's
/// cell from the screen's top-right corner (where the grid starts, so
/// they keep their place beside the Deskbar when the screen size
/// changes), and the Snap to Grid setting. Kept in
/// `~/.config/olo/desktop.json`, which agents can read too.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Places {
    #[serde(default)]
    icons: BTreeMap<String, [f32; 2]>,
    /// Snap to Grid: an icon dropped on the desktop goes to the free
    /// cell of the grid nearest to where it was let go. Off by default,
    /// and left out of the file while off, so a file written before the
    /// setting reads the same and a desktop without it is laid out as
    /// before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    snap_to_grid: bool,
}

/// What the Trash's place is kept under ([`place_key`]).
const TRASH_KEY: &str = "Trash";

/// Two places count as one when they are less than half a point apart
/// each way (a drop at a fractional scale lands between points).
fn same_place(a: Option<[f32; 2]>, b: Option<[f32; 2]>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => (a[0] - b[0]).abs() < 0.5 && (a[1] - b[1]).abs() < 0.5,
        (a, b) => a.is_none() && b.is_none(),
    }
}

fn places_path() -> PathBuf {
    olo_kit::config_dir().join("desktop.json")
}

impl Places {
    /// Items supply their path, displayed name and link style, with Trash
    /// last. A covered icon keeps its saved position for when it fits again.
    fn cells<'a>(
        &self,
        screen: Bounds<Pixels>,
        free: Option<Bounds<Pixels>>,
        spot: Spot,
        folded: bool,
        mut entries: impl DoubleEndedIterator<Item = (&'a Path, &'a str, bool)>,
    ) -> Vec<Bounds<Pixels>> {
        let free = free_part(screen, free, spot);
        let room = room(free, spot, folded);
        let cell = size(px(ICON_CELL.0), px(ICON_CELL.1));
        let saved = |path: &Path| {
            if self.icons.is_empty() {
                return None;
            }
            let p = self.icons.get(&place_key(path))?;
            Some(point(screen.right() - px(p[0]), screen.top() + px(p[1])))
        };
        let left = if free.left() > screen.left() { room.left() } else { free.left() };
        let right = if free.right() < screen.right() { room.right() } else { free.right() };
        let placed = |at: Point<Pixels>| {
            let x = at.x.clamp(screen.left(), (screen.right() - cell.width).max(screen.left()));
            let y = at.y.clamp(screen.top(), (screen.bottom() - cell.height).max(screen.top()));
            let bounds = Bounds { origin: point(x, y), size: cell };
            (x >= left && bounds.right() <= right && y >= free.top() && bounds.bottom() <= free.bottom()).then_some(bounds)
        };
        let (path, label, link) = entries.next_back().expect("the desktop always includes Trash");
        let trash = saved(path).and_then(placed).unwrap_or_else(|| trash_cell(free, spot));
        let mut trash_hit = None;
        let mut displaced = Vec::new();
        let mut icons: Vec<_> = entries
            .enumerate()
            .map(|(i, (path, name, is_link))| {
                let at = saved(path)?;
                // Two cells can overlap while the icons and names are well
                // apart. Only measure the names if the cells meet.
                let fits = placed(at).filter(|cell| {
                    if !cell.intersects(&trash) {
                        return true;
                    }
                    let hit = trash_hit.get_or_insert_with(|| items::layout_item(trash, label, Look::Icons, link).hit());
                    !items::layout_item(*cell, name, Look::Icons, is_link).hit().intersects(hit)
                });
                if fits.is_none() {
                    displaced.push((i, at));
                }
                fits
            })
            .collect();
        let mut fixed: Vec<_> = icons.iter().flatten().copied().chain([trash]).collect();
        if !displaced.is_empty() {
            // Give displaced icons the nearest free cells before filling
            // the grid with icons that have never been moved.
            let grid = Grid::new(screen, Some(free), spot, folded);
            let wanted: Vec<_> = displaced.iter().map(|&(_, at)| (at, false)).collect();
            for ((i, _), slot) in displaced.into_iter().zip(grid.nearest_free(&fixed, &wanted)) {
                if let Some(bounds) = slot {
                    icons[i] = Some(bounds);
                    fixed.push(bounds);
                }
            }
        }
        let mut k = 0;
        for slot in &mut icons {
            if slot.is_some() {
                continue;
            }
            while k < 4096 && fixed.iter().any(|c| inner(*c).intersects(&grid_slot(k, room))) {
                k += 1;
            }
            *slot = Some(grid_slot(k, room));
            k += 1;
        }
        icons.into_iter().flatten().chain([trash]).collect()
    }

    /// The place kept for an icon whose cell has its top left at `at`.
    fn offset(screen: Bounds<Pixels>, at: Point<Pixels>) -> [f32; 2] {
        [f32::from(screen.right() - at.x), f32::from(at.y - screen.top())]
    }

    /// For a drag within the desktop, `by` moves the original cells by
    /// the pointer's displacement. Incoming items already have a destination.
    /// Return the Undo step and the group members that snapped back to
    /// their displayed cell without a saved position there.
    fn put(&mut self, screen: Bounds<Pixels>, mut wanted: Dragged, by: Option<Point<Pixels>>, snap: Option<(&Grid, &[Shown])>) -> (Placed, BTreeSet<String>) {
        let mut at: Vec<_> = wanted.iter().map(|(_, p)| *p + by.unwrap_or_default()).collect();
        if let Some((grid, shown)) = snap {
            // The requested positions follow the grab. Compare the result
            // with what is on screen now, after any additions or removals.
            let mut moving: HashMap<_, _> = wanted.iter_mut().map(|(k, p)| (k.as_str(), p)).collect();
            let mut taken = Vec::new();
            for (key, cell) in shown {
                if let Some(origin) = moving.get_mut(key.as_str()) {
                    **origin = cell.origin;
                } else {
                    taken.push(*cell);
                }
            }
            let asks: Vec<(Point<Pixels>, bool)> = wanted.iter().zip(&at).map(|((k, _), p)| (*p, k == TRASH_KEY)).collect();
            for (p, cell) in at.iter_mut().zip(grid.nearest_free(&taken, &asks)) {
                if let Some(cell) = cell {
                    *p = cell.origin;
                }
            }
        }
        let group = snap.is_some() && wanted.len() > 1;
        let mut moved = Vec::new();
        let mut stayed = BTreeSet::new();
        for ((key, original), p) in wanted.into_iter().zip(at) {
            let (before, to) = (self.icons.get(&key).copied(), Places::offset(screen, p));
            if same_place(before, Some(to)) {
                continue;
            }
            if by.is_some() && same_place(Some(Places::offset(screen, original)), Some(to)) {
                if group {
                    stayed.insert(key);
                }
                continue;
            }
            self.icons.insert(key.clone(), to);
            moved.push((key, before, Some(to)));
        }
        (moved, stayed)
    }

    /// Clean Up: each icon placed by hand goes to the free cell of the
    /// grid nearest to it. A group can spread out at the edge.
    /// The icons that were never moved stay on the grid, and fill it
    /// around the others as before. Returns what would move, with each
    /// icon's place before and after, and changes nothing.
    fn tidied(&self, screen: Bounds<Pixels>, grid: &Grid, shown: &[Shown]) -> Placed {
        // An icon displaced by a panel, Trash or a smaller screen still
        // owns its original place. Reserve its temporary cell for now.
        let (placed, others): (Vec<_>, Vec<_>) = shown.iter().partition(|(k, c)| same_place(self.icons.get(k).copied(), Some(Places::offset(screen, c.origin))));
        if placed.is_empty() {
            return Vec::new();
        }
        let taken: Vec<Bounds<Pixels>> = others.iter().map(|(_, c)| *c).collect();
        let asks: Vec<(Point<Pixels>, bool)> = placed.iter().map(|(k, c)| (c.origin, k == TRASH_KEY)).collect();
        grid.nearest_free(&taken, &asks)
            .into_iter()
            .zip(placed)
            .filter_map(|(cell, (key, _))| {
                let (before, to) = (self.icons.get(key).copied(), Places::offset(screen, cell?.origin));
                (!same_place(before, Some(to))).then(|| (key.clone(), before, Some(to)))
            })
            .collect()
    }

    /// Clean Up All: every icon back on the grid, which fills from the
    /// top right in the desktop's order (the disks, Home, then the
    /// folders, then files by name). Returns where each one was.
    fn forget_all(&mut self) -> Placed {
        std::mem::take(&mut self.icons).into_iter().map(|(k, at)| (k, Some(at), None)).collect()
    }

    fn load() -> Places {
        olo_kit::store::load(&places_path()).unwrap_or_default()
    }

    /// Older files used the replacement character for invalid bytes.
    /// Move an old position only when exactly one item can own it.
    fn recover_names<'a>(&mut self, paths: impl Iterator<Item = &'a PathBuf>) {
        if !self.icons.keys().any(|name| name.contains(char::REPLACEMENT_CHARACTER)) {
            return;
        }
        let mut matches = HashMap::new();
        for path in paths {
            let old = place_name(path).to_string_lossy();
            if old.contains(char::REPLACEMENT_CHARACTER) && self.icons.contains_key(old.as_ref()) {
                matches.entry(old).and_modify(|candidate| *candidate = None).or_insert(Some(path));
            }
        }
        let mut changed = false;
        for (old, path) in matches {
            let Some(path) = path else { continue };
            let key = place_key(path);
            if !self.icons.contains_key(&key)
                && let Some(at) = self.icons.remove(old.as_ref())
            {
                self.icons.insert(key, at);
                changed = true;
            }
        }
        if changed {
            self.save();
        }
    }

    /// Written on a worker (nothing waits for the disk).
    fn save(&self) {
        olo_kit::store::save(places_path(), self);
    }
}

/// Icons whose places changed: each one's key, and its place before and
/// after (None: on the grid).
pub type Placed = Vec<(String, Option<[f32; 2]>, Option<[f32; 2]>)>;

/// Only the system Trash uses "Trash". Keep the full path for a desktop
/// item of that name, as for Home and volumes. Other items use their names.
fn place_name(path: &Path) -> &Path {
    // (Both found once: this is asked for each icon whenever the desktop
    // says what it shows, as a band is drawn at every move.)
    static DIRS: std::sync::OnceLock<(PathBuf, PathBuf)> = std::sync::OnceLock::new();
    let (trash, desktop) = DIRS.get_or_init(|| (fs::trash_files(), desktop_dir()));
    if path == trash {
        return Path::new(TRASH_KEY);
    }
    match path.strip_prefix(desktop) {
        Ok(name) if !name.as_os_str().is_empty() && name != Path::new(TRASH_KEY) => name,
        _ => path,
    }
}

/// A file URI preserves every byte and cannot be a basename or an absolute path.
fn place_key(path: &Path) -> String {
    place_name(path).to_str().map(str::to_owned).unwrap_or_else(|| olo_kit_base::files::file_uri(path))
}

/// The desktop's surface: a layer behind every window, over the whole
/// screen, taking the keyboard when clicked.
pub fn options() -> WindowOptions {
    WindowOptions::new("Desktop", 1.0, 1.0)
        .layer("desktop", LayerShellLayer::Background, (true, true, true, true))
        .layer_options(|l| {
            l.exclusive_zone = -1;
            l.keyboard = LayerKeyboard::OnDemand;
        })
        .no_panel()
}

/// The folders the desktop shows: ~/Desktop, and the Trash (for its icon).
pub fn watched() -> [PathBuf; 2] {
    [desktop_dir(), fs::trash_files()]
}

pub(super) fn desktop_dir() -> PathBuf {
    fs::home().join("Desktop")
}

fn pressed(k: &Keystroke, command: &str) -> bool {
    olo_kit_base::keys::shortcut(command).is_some_and(|s| olo_kit::keys::pressed(&s, k))
}

/// Disks and Home keep their order. Desktop folders come before files.
/// Within each group, sort by the name Tracker shows, including launchers.
fn in_order(items: &mut [Item]) {
    let desk = desktop_dir();
    let on_desk = |it: &Item| it.entry.path.parent() == Some(desk.as_path());
    items.sort_by(|a, b| match (on_desk(a), on_desk(b)) {
        (true, true) => b.entry.is_dir.cmp(&a.entry.is_dir).then_with(|| olo_kit_base::files::natural_cmp(&a.label, &b.label)).then_with(|| a.entry.name.cmp(&b.entry.name)),
        (a, b) => a.cmp(&b),
    });
}

// A reload can hide a changed launcher before either the watch or the
// worker supplies its new label. Keep its path until it has an index again.
fn desktop_selection<'a>(visible: impl Iterator<Item = &'a PathBuf>, selected: &[PathBuf], reading: &BTreeSet<PathBuf>, waiting: &mut BTreeSet<PathBuf>) -> BTreeSet<usize> {
    waiting.extend(selected.iter().filter(|p| reading.contains(*p)).cloned());
    let mut indices = BTreeSet::new();
    for (i, path) in visible.enumerate() {
        if waiting.remove(path) || selected.contains(path) {
            indices.insert(i);
        }
    }
    indices
}

struct Opening {
    selected: Vec<PathBuf>,
    pending: Vec<DesktopMsg>,
}

struct Listing {
    fixed: Vec<Item>,
    files: Option<Vec<Entry>>,
    trash: Item,
}

impl Listing {
    fn read() -> Self {
        let mut fixed = Vec::new();
        for (label, path, icon) in fs::volumes() {
            if let Some(entry) = fs::entry(&path) {
                fixed.push(Item { entry, label, icon: icon.into() });
            }
        }
        if let Some(entry) = fs::entry(&fs::home()) {
            fixed.push(Item { entry, label: "Home".into(), icon: "home".into() });
        }
        Self { fixed, files: fs::list_quick(&desktop_dir(), false).ok(), trash: trash_item() }
    }
}

pub struct FirstListing(Places, Listing);

pub fn first_listing() -> DesktopMsg {
    let _ = std::fs::create_dir_all(desktop_dir());
    DesktopMsg::First(Box::new(FirstListing(Places::load(), Listing::read())))
}

impl Desktop {
    pub fn new(id: u64, selected: Vec<PathBuf>, cx: &mut Cx<Self>) -> Self {
        Desktop {
            id,
            opening: Some(Opening { selected, pending: Vec::new() }),
            items: Vec::new(),
            trash: trash_icon(None, "trash-empty"),
            selected: BTreeSet::new(),
            waiting: BTreeSet::new(),
            band: None,
            editing: None,
            name_edit: None,
            rename_warning: false,
            focus_after_edit: false,
            places: Places::default(),
            pending_drops: HashMap::new(),
            screen: Bounds::default(),
            laid_deskbar: None,
            area: theme::DesktopArea::default(),
            dragging: None,
            press: None,
            last_click: None,
            layouts: RefCell::default(),
            laid: Vec::new(),
            spring: Spring::default(),
            drop_on: None,
            focus: FocusHandle::new(),
            told: None,
            me: cx.messenger(),
            launchers: HashMap::new(),
            launcher_generation: olo_xdg::experimental::generation(),
            reading: BTreeSet::new(),
        }
    }

    pub fn reload(&mut self) {
        self.reload_selecting(None);
    }

    fn reload_selecting(&mut self, renamed: Option<RenameSelection>) {
        self.listed(Listing::read(), renamed);
    }

    fn finish_name(&mut self, edit: &NameEdit) -> bool {
        self.name_edit.take_if(|current| Arc::ptr_eq(current, edit)).is_some()
    }

    fn listed(&mut self, Listing { fixed: mut items, files, trash }: Listing, renamed: Option<RenameSelection>) {
        let mut selected = self.selected_paths();
        let renamed = renamed.filter(|r| self.finish_name(&r.edit));
        if let Some(list) = files {
            // Match the worker's reply once, against the new listing. A
            // launcher may still be waiting for its icon and label.
            if let Some(RenameSelection { edit, path, fuse }) = renamed
                && list.iter().any(|e| e.path == path && fuse.as_ref().map_or(e.ident == Some(*edit), |file| file.matches(e)))
            {
                self.waiting.clear();
                selected = vec![path];
            }
            let mut unread = Vec::new();
            let present: std::collections::HashSet<_> = list.iter().map(|e| &e.path).collect();
            self.launchers.retain(|p, _| present.contains(p));
            self.waiting.retain(|p| present.contains(p));
            for entry in list {
                let Some(entry) = self.as_read(entry, &mut unread) else { continue };
                items.push(Item::file(entry));
            }
            self.read_launchers(unread);
        }
        // What Open With offers for the kinds here, worked out off the
        // UI thread so a menu finds it at once.
        let kinds: std::collections::BTreeSet<String> = items.iter().map(|it| olo_xdg::open::kind_of(&it.entry.name, it.entry.is_dir)).collect();
        std::thread::spawn(move || olo_xdg::open::warm(kinds));
        if self.press.is_some() || self.last_click.is_some() || self.drop_on.is_some() {
            let current: HashMap<_, _> = items.iter().map(|it| (&it.entry.path, it.entry.ident)).collect();
            for old in std::mem::take(&mut self.items) {
                if current.get(&old.entry.path) != Some(&old.entry.ident) {
                    self.cancel_gestures(&old.entry.path);
                }
            }
        }
        self.items = items;
        self.trash = trash;
        self.items_changed(&selected);
    }

    /// `listed` as the desktop shows it. A `.desktop` file is shown as a
    /// worker last read it. Wait for a fresh read if it changed so the
    /// old command cannot lend its name or icon to a new one.
    fn as_read(&self, listed: Entry, unread: &mut Vec<PathBuf>) -> Option<Entry> {
        if listed.is_dir || listed.broken || !launchers::may_be(&listed.path) {
            return Some(listed);
        }
        let read = self.launchers.get(&listed.path);
        if !read.is_some_and(|r| (r.ident, r.modified, r.size, r.is_link) == (listed.ident, listed.modified, listed.size, listed.is_link)) {
            unread.push(listed.path);
            return None;
        }
        read.cloned()
    }

    /// Reads the launchers at `paths` on a worker, which tells the desktop
    /// (`DesktopMsg::Launchers`).
    fn read_launchers(&mut self, paths: Vec<PathBuf>) {
        let paths: Vec<PathBuf> = paths.into_iter().filter(|p| self.reading.insert(p.clone())).collect();
        if paths.is_empty() {
            return;
        }
        let me = self.me.clone();
        std::thread::spawn(move || {
            let read = fs::worker_reader();
            me.send(DesktopMsg::Launchers(
                paths
                    .into_iter()
                    .map(|p| {
                        let entry = read(&p);
                        (p, entry)
                    })
                    .collect(),
            ));
        });
    }

    /// Launchers a worker read: kept, and the desktop listed again when
    /// one differs from what it shows (or wasn't shown yet). Returns
    /// whether it was.
    fn launchers_read(&mut self, mut read: Vec<(PathBuf, Option<Entry>)>) -> bool {
        fs::refresh_launchers(read.iter_mut().filter_map(|(_, e)| e.as_mut()));
        let mut differs = false;
        let shown: std::collections::HashMap<_, _> = self.items.iter().map(|it| (&it.entry.path, &it.entry)).collect();
        for (path, entry) in read {
            self.reading.remove(&path);
            let shown = shown.get(&path);
            match entry {
                Some(e) => {
                    differs |= shown.is_none_or(|s| s.ident != e.ident || s.launcher != e.launcher);
                    self.launchers.insert(path, e);
                }
                // (Gone: the watch says so.)
                None => {
                    self.waiting.remove(&path);
                    self.launchers.remove(&path);
                }
            }
        }
        if differs {
            self.reload();
        }
        differs
    }

    /// Splice in changes seen on disk: ~/Desktop items that came or went,
    /// the Trash filling or emptying, volumes (un)mounted. Returns whether
    /// anything shown changed.
    pub fn apply(&mut self, changes: &[watch::Change]) -> bool {
        let (desk, trash) = (desktop_dir(), fs::trash_files());
        if changes.iter().any(|c| matches!(c, watch::Change::Mounts) || matches!(c, watch::Change::Rescan(d) if *d == desk)) {
            self.reload();
            return true;
        }
        let mut changed = false;
        let selected: Vec<PathBuf> = self.selected_paths();
        for c in changes {
            match c {
                watch::Change::Rescan(d) | watch::Change::Item { dir: d, .. } if *d == trash => {
                    let t = trash_item();
                    if t.icon != self.trash.icon {
                        self.trash = t;
                        changed = true;
                    }
                }
                watch::Change::Item { dir, path, entry } if *dir == desk => {
                    // (Read on the watch's thread, a launcher's file too:
                    // what a listing shows of it from now.)
                    match entry {
                        Some(e) if launchers::may_be(path) => {
                            self.launchers.insert(path.clone(), e.clone());
                        }
                        _ => {
                            self.launchers.remove(path);
                        }
                    }
                    if entry.is_none() {
                        self.waiting.remove(path);
                    }
                    let at = self.items.iter().position(|it| it.entry.path == *path);
                    if let Some(i) = at
                        && entry.as_ref().is_none_or(|e| self.items[i].entry.ident != e.ident)
                    {
                        self.cancel_gestures(path);
                    }
                    match (at, entry) {
                        (Some(i), Some(e)) => {
                            // (An edited launcher name comes from its
                            // file, so the label is read again.)
                            self.items[i] = Item::file(e.clone());
                        }
                        (None, Some(e)) if !e.name.starts_with('.') => {
                            self.items.push(Item::file(e.clone()));
                        }
                        (Some(i), None) => {
                            self.items.remove(i);
                        }
                        _ => continue,
                    }
                    changed = true;
                }
                _ => {}
            }
        }
        if changed {
            refresh_launchers(&mut self.launchers, &mut self.items);
            self.items_changed(&selected);
        }
        changed
    }

    /// The watcher can coalesce removal and replacement into one update.
    /// A new file at the same path cannot inherit a click or join a drag.
    fn cancel_gestures(&mut self, path: &Path) {
        if let Some(band) = &mut self.band {
            band.paths.remove(path);
        }
        if self.drop_on.as_deref() == Some(path) {
            self.spring.rest(None);
        }
        if self.press.as_ref().and_then(|p| p.item.as_deref()) == Some(path) {
            self.press = None;
        } else if let Some(press) = &mut self.press {
            press.icons.remove(path);
        }
        if self.last_click.as_deref() == Some(path) {
            self.last_click = None;
        }
    }

    fn items_changed(&mut self, selected: &[PathBuf]) {
        in_order(&mut self.items);
        self.restore_selection(selected);
        if let Some(band) = &mut self.band {
            band.selection.base = self.items.iter().chain([&self.trash]).enumerate().filter_map(|(i, it)| band.paths.contains(&it.entry.path).then_some(i)).collect();
        }
        // The next layout will ask again about a stationary drag. Until
        // then, no old hit rectangle belongs to an item in the new list.
        self.invalidate_layout();
    }

    fn invalidate_layout(&mut self) {
        self.laid_deskbar = None;
        self.drop_on = None;
    }

    /// A timer can fire between a folder change and the next frame.
    /// Wait for that frame to confirm the folder under the pointer.
    fn open_resting_folder(&mut self) {
        if self.drop_on.is_some()
            && let Some(dir) = self.spring.due()
        {
            to_hub(FolderAsk::Open { path: dir, from: None });
        }
    }

    fn index(&self, path: &Path) -> Option<usize> {
        self.items.iter().chain([&self.trash]).position(|it| it.entry.path == path)
    }

    /// Items by index; the Trash comes last.
    fn item(&self, i: usize) -> Option<&Item> {
        if i == self.items.len() { Some(&self.trash) } else { self.items.get(i) }
    }

    /// Item `i`, as last laid out (its label left out while its name is
    /// edited).
    fn paint_icon(&self, g: &mut olo_kit::Painter, i: usize, label: bool) {
        let layouts = self.layouts.borrow();
        let (Some(it), Some(l)) = (self.item(i), layouts.get(i)) else { return };
        let p = theme::palette();
        let small = items::small(g, &it.entry);
        items::paint_item(g, l, &it.icon, small.as_ref(), self.selected.contains(&i) || self.drop_on.as_ref() == Some(&it.entry.path), true, label, it.entry.faded(), &p);
        if crate::backups::backed_up(&it.entry.path) {
            items::paint_mark(g, l.icon, &l.name, &p);
        }
    }

    pub fn select_paths(&mut self, paths: &[PathBuf]) {
        self.name_edit = None;
        self.waiting.clear();
        self.restore_selection(paths);
    }

    fn restore_selection(&mut self, paths: &[PathBuf]) {
        let visible = self.items.iter().chain([&self.trash]).map(|it| &it.entry.path);
        self.selected = desktop_selection(visible, paths, &self.reading, &mut self.waiting);
    }

    /// Select `p` and start editing its name in place.
    pub fn edit_name(&mut self, p: &Path, cx: &mut Cx<Self>) {
        if let Some(i) = self.items.iter().position(|it| it.entry.path == p) {
            self.waiting.clear();
            self.selected = BTreeSet::from([i]);
            let e = &self.items[i].entry;
            self.name_edit = e.ident.map(Arc::new);
            self.rename_warning = false;
            let rename = Rename::new(p.to_owned(), Some(e), cx);
            cx.subscribe(&rename.field, |d: &mut Desktop, e: &TextFieldEvent, cx| {
                if matches!(e, TextFieldEvent::Entered) {
                    d.end_rename(true, cx);
                } else {
                    cx.invalidate();
                }
            });
            self.editing = Some(rename);
            cx.invalidate();
        }
    }

    pub fn selected_paths(&self) -> Vec<PathBuf> {
        if let Some(opening) = &self.opening {
            return opening.selected.clone();
        }
        self.selected_entries().into_iter().map(|e| e.path).collect()
    }

    pub fn selected_entries(&self) -> Vec<Entry> {
        self.selected.iter().filter_map(|&i| self.item(i)).map(|it| it.entry.clone()).collect()
    }

    /// Selected items that are files or folders on the Desktop (not
    /// volumes, Home or the Trash, which can't be moved to the Trash).
    pub fn movable(&self) -> Vec<PathBuf> {
        let dir = desktop_dir();
        self.selected_paths().into_iter().filter(|p| p.parent() == Some(dir.as_path())).collect()
    }

    fn geometry(&mut self, cx: &Cx<Self>) -> (Spot, bool) {
        let screen = Bounds { origin: point(px(0.), px(0.)), size: cx.viewport_size() };
        let area = cx.display_bounds().map(theme::desktop_area_in).unwrap_or_default();
        let bar = deskbar();
        if screen != self.screen || area != self.area || self.laid_deskbar != Some(bar) {
            self.invalidate_layout();
            self.screen = screen;
            self.area = area;
        }
        bar
    }

    fn grid(&self, (spot, folded): (Spot, bool)) -> Grid {
        Grid::new(self.screen, self.area.free, spot, folded).excluding(&self.area.exclusions)
    }

    fn cells(&self, bar: (Spot, bool)) -> Vec<Bounds<Pixels>> {
        let entries = self.items.iter().chain([&self.trash]).map(|it| (it.entry.path.as_path(), it.label.as_str(), it.entry.is_link));
        let mut cells = self.places.cells(self.screen, self.area.free, bar.0, bar.1, entries);
        if self.area.exclusions.is_empty() {
            return cells;
        }
        // Move only icons under a surface. Keep the other icons in place
        // and leave the saved layout intact for when the surface moves.
        let mut fixed = Vec::new();
        let mut moving = Vec::new();
        let mut wanted = Vec::new();
        for (i, cell) in cells.iter().enumerate() {
            if self.area.exclusions.iter().any(|r| r.intersects(cell)) {
                moving.push(i);
                wanted.push((cell.origin, i == self.items.len()));
            } else {
                fixed.push(*cell);
            }
        }
        if !moving.is_empty() {
            for (i, slot) in moving.into_iter().zip(self.grid(bar).nearest_free(&fixed, &wanted)) {
                if let Some(slot) = slot {
                    cells[i] = slot;
                }
            }
        }
        cells
    }

    /// A watch, panel or display change can arrive before the next frame.
    /// Match paths to cells from the same layout, including Trash.
    fn placement(&self) -> (Grid, Vec<Shown>) {
        let bar = deskbar();
        let shown = self.items.iter().chain([&self.trash]).map(|it| place_key(&it.entry.path)).zip(self.cells(bar)).collect();
        (self.grid(bar), shown)
    }

    fn places_changed(&mut self) {
        self.invalidate_layout();
        self.places.save();
    }

    fn put(&mut self, icons: Dragged, by: Option<Point<Pixels>>, snap: bool) -> Placed {
        if icons.is_empty() || self.screen.is_empty() {
            return Vec::new();
        }
        let layout = snap.then(|| self.placement());
        let (mut moved, mut stayed) = self.places.put(self.screen, icons, by, layout.as_ref().map(|(grid, shown)| (grid, shown.as_slice())));
        if moved.is_empty() {
            return moved;
        }
        // Keeping one icon in its assigned cell can free a slot earlier
        // in the grid and move another. Each pass pins at least one more
        // member or leaves the remaining icons where they belong.
        if let Some((grid, shown)) = layout {
            while !stayed.is_empty() {
                let pending = stayed.len();
                for ((key, assigned), packed) in shown.iter().zip(self.cells(grid.bar)) {
                    if *assigned != packed && stayed.remove(key) {
                        let to = Places::offset(self.screen, assigned.origin);
                        let before = self.places.icons.insert(key.clone(), to);
                        moved.push((key.clone(), before, Some(to)));
                    }
                }
                if stayed.len() == pending {
                    break;
                }
            }
        }
        self.places_changed();
        moved
    }

    pub fn place_dragged(&mut self, at: Point<Pixels>, snap: bool) -> Placed {
        let Some((from, icons)) = self.dragging.take() else { return Vec::new() };
        self.put(icons, Some(at - from), snap)
    }

    /// Each icon of `moved` back where it was before it (Undo; Redo gives
    /// them the other way round): placed, or on the grid.
    pub fn put_places(&mut self, moved: &Placed) {
        let mut changed = false;
        for (key, before, _) in moved {
            let old = match before {
                Some(at) => self.places.icons.insert(key.clone(), *at),
                None => self.places.icons.remove(key),
            };
            changed |= old != *before;
        }
        if changed {
            self.places_changed();
        }
    }

    /// Shift a group left or up as a block to keep its last row and
    /// column on screen. The desktop grid handles any overflow.
    fn drop_slots(&self, count: usize, at: Point<Pixels>, snap: bool) -> Vec<Bounds<Pixels>> {
        if count == 0 || self.screen.is_empty() {
            return Vec::new();
        }
        let bar = deskbar();
        let free = free_part(self.screen, self.area.free, bar.0);
        let room = if count == 1 && !snap { free } else { room(free, bar.0, bar.1) };
        let (rows, columns) = grid_size(room);
        let count = count.min(rows * columns);
        let across = ((count as f32).sqrt().ceil() as usize).max(count.div_ceil(rows)).min(columns);
        let down = count.div_ceil(across);
        let (w, h) = ICON_CELL;
        let left = (at.x - px(w / 2.)).clamp(room.left(), (room.right() - px(w * across as f32)).max(room.left()));
        let top = (at.y - px(h / 2.)).clamp(room.top(), (room.bottom() - px(h * down as f32)).max(room.top()));
        let mut taken = self.cells(bar);
        taken.extend(self.pending_drops.values().flatten().copied());
        let mut slots = vec![None; count];
        let mut wanted = Vec::new();
        for (i, slot) in slots.iter_mut().enumerate() {
            let origin = point(left + px((i % across) as f32 * w), top + px((i / across) as f32 * h));
            let cell = Bounds::new(origin, size(px(w), px(h)));
            if snap || self.area.exclusions.iter().any(|r| r.intersects(&cell)) || taken.iter().any(|r| inner(*r).intersects(&cell)) {
                wanted.push((origin, false));
            } else {
                *slot = Some(cell);
                taken.push(cell);
            }
        }
        if !wanted.is_empty() {
            for (slot, dest) in slots.iter_mut().filter(|s| s.is_none()).zip(self.grid(bar).nearest_free(&taken, &wanted)) {
                *slot = dest;
            }
        }
        slots.into_iter().flatten().collect()
    }

    fn place_outputs(&mut self, paths: impl IntoIterator<Item = PathBuf>, slots: Vec<Bounds<Pixels>>) {
        let wanted = paths.into_iter().zip(slots).map(|(path, slot)| (place_key(&path), slot.origin)).collect();
        self.put(wanted, None, false);
    }

    /// A link from Deskbar already has its final name.
    fn place_new(&mut self, names: &[String], at: Point<Pixels>) {
        let desk = desktop_dir();
        let slots = self.drop_slots(names.len(), at, self.places.snap_to_grid);
        self.place_outputs(names.iter().map(|name| desk.join(name)), slots);
    }

    /// `from` is now `to`: its place goes with it.
    pub fn renamed(&mut self, from: &Path, to: &Path) {
        if from != to
            && let Some(at) = self.places.icons.remove(&place_key(from))
        {
            self.places.icons.insert(place_key(to), at);
            self.places_changed();
        }
    }

    /// What Clean Up would move ([`Places::tidied`]).
    fn tidied(&self) -> Placed {
        if self.places.icons.is_empty() || self.screen.is_empty() {
            return Vec::new();
        }
        let (grid, shown) = self.placement();
        self.places.tidied(self.screen, &grid, &shown)
    }

    /// Clean Up, as in Tracker: each icon placed by hand to the free cell
    /// of the grid nearest to it; where each was and is now.
    pub fn clean_up(&mut self) -> Placed {
        let moved = self.tidied();
        for (key, _, to) in &moved {
            if let Some(to) = to {
                self.places.icons.insert(key.clone(), *to);
            }
        }
        if !moved.is_empty() {
            self.places_changed();
        }
        moved
    }

    /// Clean Up All: every icon back on the grid from the top right, in
    /// the desktop's order; where each was.
    pub fn clean_up_all(&mut self) -> Placed {
        let moved = self.places.forget_all();
        if !moved.is_empty() {
            self.places_changed();
        }
        moved
    }

    /// Opens `e`: a folder's window, a file by what opens its kind.
    fn open(&self, e: &Entry) {
        if e.is_dir && !e.is_link {
            to_hub(FolderAsk::Open { path: e.path.clone(), from: None });
        } else {
            fs::open(e);
        }
    }

    fn error(&self, message: String, cx: &mut Cx<Self>) {
        let _ = open_alert(cx, "Tracker", "about", &message, &["OK"], |_, _| {});
    }

    fn end_rename(&mut self, commit: bool, cx: &mut Cx<Self>) {
        let Some(r) = self.editing.take() else { return };
        if commit
            && !r.target_changed()
            && let Some(name) = r.changed_text(cx)
        {
            crate::Hub::rename(None, r.path, name, None, self.name_edit.clone(), Some(r.edits_label));
        } else {
            self.name_edit = None;
        }
        self.focus_after_edit = true;
        cx.invalidate();
    }

    // Leaving a rejected name untouched dismisses the field. Return
    // remains an explicit request to try that name again.
    fn leave_name(&mut self, cx: &mut Cx<Self>) {
        let changed = self.editing.as_ref().is_some_and(|edit| !edit.retry_unchanged(cx));
        self.end_rename(changed, cx);
    }

    /// The desktop's commands (its menus' and its keys').
    pub fn command(&mut self, cmd: &str, cx: &mut Cx<Self>) {
        // One of a launcher's actions (a web app's page), from its menu.
        if let Some(action) = cmd.strip_prefix(launchers::ACTION) {
            if let [one] = self.selected_entries().as_slice()
                && one.active_launcher().is_some()
            {
                launchers::run_action(&one.path, action);
            }
            return;
        }
        match cmd {
            "clean-up" => {
                self.geometry(cx);
                let moved = self.clean_up();
                to_hub(ToHub::Done(olo_kit::words::tr("Clean Up").into(), undo::Change::Placed(moved)));
            }
            "clean-up-all" => {
                let moved = self.clean_up_all();
                to_hub(ToHub::Done(olo_kit::words::tr("Clean Up All").into(), undo::Change::Placed(moved)));
            }
            // (A setting, not a step to undo. It moves no icon.)
            "snap-to-grid" => {
                self.places.snap_to_grid = !self.places.snap_to_grid;
                self.places.save();
            }
            // (Files together, so links that can't be opened are said once.)
            "open" => {
                let (folders, files): (Vec<Entry>, Vec<Entry>) = self.selected_entries().into_iter().partition(|e| e.is_dir && !e.is_link);
                for e in &folders {
                    self.open(e);
                }
                fs::open_files(&files, None);
            }
            "new-window" => {
                if let Some(app) = self.selected_entries().first().and_then(fs::running_app) {
                    fs::new_window(app);
                }
            }
            "group-windows" => fs::toggle_grouping(self.selected_entries().first()),
            "trash" => {
                // Only items that live in ~/Desktop can go to the Trash.
                let dir = desktop_dir();
                self.selected.retain(|&i| self.items.get(i).is_some_and(|it| it.entry.path.parent() == Some(dir.as_path())));
                let paths = self.movable();
                if !paths.is_empty() {
                    to_hub(FolderAsk::Job { kind: JobKind::Trash, sources: paths, dest: None, origin: Some(self.id) });
                }
            }
            "rename" => {
                if let [p] = self.movable().as_slice() {
                    let p = p.clone();
                    self.edit_name(&p, cx);
                }
            }
            c if olo_kit::open_with::is_command(c) => crate::open_with(c, &self.selected_entries()),
            c if crate::folder::play_on(c, &self.selected_entries()) => {}
            "new-folder" => {
                let dir = desktop_dir();
                let _ = std::fs::create_dir_all(&dir);
                match fs::new_folder_recorded(&dir) {
                    Ok((p, metadata)) => {
                        to_hub(FolderAsk::Made(olo_kit::words::tr("New Folder").into(), vec![(p.clone(), metadata)]));
                        self.reload();
                        self.edit_name(&p, cx);
                    }
                    Err(e) => self.error(olo_kit::tr!("Couldn’t create a folder: {}", e), cx),
                }
            }
            "empty-trash" => crate::confirm_empty_trash(cx, self.id),
            "undo" => to_hub(FolderAsk::UndoRedo(false, Some(self.id))),
            "redo" => to_hub(FolderAsk::UndoRedo(true, Some(self.id))),
            "terminal" => fs::open_in_terminal(&desktop_dir()),
            "rex" => fs::open_in_rex([desktop_dir()]),
            // From the desktop: a window on Home.
            "new" => to_hub(FolderAsk::NewWindow(fs::home(), None)),
            "backgrounds" => {
                let _ = olo_xdg::spawn_detached("olo-preferences backgrounds");
            }
            "info" => to_hub(FolderAsk::GetInfo(self.selected_entries())),
            "older-versions" => {
                if let Some(e) = self.selected_entries().first() {
                    crate::backups::older_versions(&e.path);
                }
            }
            _ => {}
        }
        cx.invalidate();
    }

    /// The menu of the item at `hit`, or the desktop's own. With Shift
    /// held as it opens, the desktop's has Clean Up All in place of
    /// Clean Up, as Tracker's does.
    fn menu(&self, hit: Option<usize>, shift: bool) -> Menu {
        match hit {
            Some(i) if i == self.items.len() => Menu::new("").item("Open", "open").key("o").item("Empty Trash", "empty-trash").enabled(olo_kit::tracker::can_empty_trash() && !fs::trash_is_empty()),
            Some(i) => {
                let mut m = launchers::action_items(Menu::new("").item("Open", "open").key("o"), &self.selected_entries());
                // A running app of ours can open another window.
                if self.selected.len() <= 1 && self.item(i).and_then(|it| fs::running_app(&it.entry)).is_some() {
                    m = m.item("New Window", "new-window");
                }
                if self.selected.len() <= 1 {
                    m = fs::grouping_item(m, self.item(i).map(|it| &it.entry));
                }
                if let Some(open_with) = crate::folder::open_with_menu(&self.selected_entries()) {
                    m = m.submenu(open_with);
                }
                if let Some(play) = crate::folder::play_on_menu(&self.selected_entries()) {
                    m = m.submenu(play);
                }
                m = m.item("Get Info", "info").key("i");
                if crate::backups::on() {
                    let file = self.selected.len() <= 1 && self.item(i).is_some_and(|it| !it.entry.is_dir);
                    m = m.item("Older Versions…", "older-versions").enabled(file);
                }
                m.separator().item("Move to Trash", "trash").key("t").enabled(!self.movable().is_empty())
            }
            None => {
                let m = Menu::new("").item("New Window", "new").item("New Folder", "new-folder").item("Open in Terminal", "terminal").item("Open in Olo Rex Client", "rex").separator();
                let m = if shift { m.item("Clean Up All", "clean-up-all").enabled(!self.places.icons.is_empty()) } else { m.item("Clean Up", "clean-up").enabled(!self.tidied().is_empty()) };
                m.item("Snap to Grid", "snap-to-grid").checked(self.places.snap_to_grid).separator().item("Change Background…", "backgrounds")
            }
        }
    }

    // ---- input -------------------------------------------------------------

    fn layout_items(&mut self, cells: &[Bounds<Pixels>]) {
        let n = cells.len();
        let scale = olo_kit::scale_factor().to_bits();
        let (laid, layouts): (Vec<u64>, Vec<ItemLayout>) = {
            let old = self.layouts.borrow();
            (0..n)
                .map(|i| {
                    let it = self.item(i).expect("an item");
                    let selected = self.selected.contains(&i);
                    let key = style::key((bounds_bits(cells[i]), &it.label, selected, it.entry.is_link, scale));
                    let l = match (self.laid.get(i), old.get(i)) {
                        (Some(k), Some(l)) if *k == key => l.clone(),
                        _ => items::layout_item(cells[i], &it.label, Look::Icons, it.entry.is_link),
                    };
                    (key, l)
                })
                .unzip()
        };
        self.laid = laid;
        *self.layouts.get_mut() = layouts;
    }

    /// A press or a release can arrive after a watch and before redraw.
    /// Leave the pending frame to refresh any stationary drag.
    fn hit(&mut self, bar: (Spot, bool), p: Point<Pixels>) -> Option<usize> {
        if self.laid_deskbar.is_none() {
            self.layout_items(&self.cells(bar));
        }
        top_hit(self.layouts.borrow().iter().map(|l| l.hit()), p)
    }

    fn press(&mut self, e: &MouseDownEvent, cx: &mut Cx<Self>) {
        let previous = self.last_click.take();
        if !matches!(e.button, MouseButton::Left | MouseButton::Right) {
            self.press = None;
            self.band = None;
            return;
        }
        if self.editing.is_some() {
            self.leave_name(cx);
        }
        self.focus.focus(cx);
        let bar = self.geometry(cx);
        if self.screen.is_empty() {
            return;
        }
        let pos = e.position;
        let hit = self.hit(bar, pos);
        let item = hit.and_then(|i| self.item(i)).map(|it| it.entry.path.clone());
        let (ctrl, shift) = (e.modifiers.control || e.modifiers.platform, e.modifiers.shift);
        // Wayland counts clicks at a point. A new folder may have
        // taken the first click's place between clicks.
        let opens = e.button == MouseButton::Left && e.click_count >= 2 && item.is_some() && item == previous;
        let was_selected = hit.is_some_and(|i| self.selected.contains(&i));
        if !was_selected || ctrl || shift {
            self.name_edit = None;
        }
        match hit {
            // Kept for the menu, or a drag, if it's one of them; ⌘ or ⇧
            // adds it (icons placed anywhere have no order for a range).
            Some(i) if !was_selected => {
                if !(ctrl || shift) {
                    self.waiting.clear();
                    self.selected.clear();
                }
                self.selected.insert(i);
            }
            Some(_) => {}
            None => {
                // A band: with ⇧ adding to what's selected, with ⌘ flipping
                // what it covers.
                if e.button == MouseButton::Left {
                    let base = if ctrl || shift { self.selected.clone() } else { BTreeSet::new() };
                    let paths = base.iter().filter_map(|&i| self.item(i).map(|it| it.entry.path.clone())).collect();
                    self.band = Some(Band { start: pos, now: pos, selection: SelectionBand { base, flip: ctrl }, paths });
                }
                if !(ctrl || shift) {
                    self.waiting.clear();
                    self.selected.clear();
                }
            }
        }
        let mut icons = HashMap::new();
        if item.is_some() {
            let layouts = self.layouts.borrow();
            for &i in &self.selected {
                if let (Some(it), Some(layout)) = (self.item(i), layouts.get(i)) {
                    icons.insert(it.entry.path.clone(), layout.icon);
                }
            }
        }
        self.press = Some(Press { at: pos, button: e.button, item, icons, was_selected, ctrl, shift, dragging: false, opens });
        cx.invalidate();
    }

    fn moved(&mut self, e: &MouseMoveEvent, cx: &mut Cx<Self>) {
        let Some(press) = &mut self.press else { return };
        if e.pressed_button.is_none() {
            return;
        }
        let moved = (e.position - press.at).magnitude() >= DRAG_SLOP as f64;
        match &press.item {
            Some(path) if moved && !press.dragging => {
                let Some(i) = self.items.iter().chain([&self.trash]).position(|it| it.entry.path == *path) else { return };
                let Some(&icon) = press.icons.get(path) else { return };
                press.dragging = true;
                let (at, ask) = (press.at, press.button == MouseButton::Right);
                let mut icons = Vec::with_capacity(press.icons.len());
                let mut paths = Vec::new();
                let inset = point(px((ICON_CELL.0 - items::ICON) / 2.0), px(m::TIGHT));
                // Only start a drag for surviving members of the original
                // selection. Trash can move here but cannot leave the desktop.
                for (j, it) in self.items.iter().chain([&self.trash]).enumerate() {
                    if let Some((path, picture)) = press.icons.remove_entry(&it.entry.path) {
                        icons.push((place_key(&path), picture.origin - inset));
                        if j < self.items.len() {
                            paths.push(path);
                        }
                    }
                }
                self.dragging = Some((at, icons));
                let Some(it) = self.item(i) else { return };
                let d = items::Drag {
                    paths,
                    icon: it.icon.clone(),
                    size: f32::from(icon.size.width),
                    hotspot: point((at.x - icon.left()).clamp(px(0.0), icon.size.width), (at.y - icon.top()).clamp(px(0.0), icon.size.height)),
                    ask,
                    name: it.label.clone(),
                };
                items::start(cx, self.id, d, || DesktopMsg::DragOver);
                cx.invalidate();
            }
            None if press.button == MouseButton::Left && self.laid_deskbar.is_some() => {
                if let Some(band) = &mut self.band {
                    let start = band.start;
                    band.now = e.position;
                    let r = Bounds::from_corners(point(start.x.min(e.position.x), start.y.min(e.position.y)), point(start.x.max(e.position.x), start.y.max(e.position.y)));
                    let covered: Vec<usize> = self.layouts.borrow().iter().enumerate().filter(|(_, l)| l.hit().intersects(&r)).map(|(i, _)| i).collect();
                    self.selected = band.selection.over(covered);
                }
                cx.invalidate();
            }
            _ => {}
        }
    }

    fn released(&mut self, e: &MouseUpEvent, cx: &mut Cx<Self>) {
        let Some(press) = self.press.take() else { return };
        self.band = None;
        if press.dragging || press.button != e.button {
            cx.invalidate();
            return;
        }
        let hit = match &press.item {
            Some(path) => {
                let Some(i) = self.index(path) else { return };
                Some(i)
            }
            None => None,
        };
        let clicked = press.button == MouseButton::Left && (e.position - press.at).magnitude() < DRAG_SLOP as f64;
        if clicked {
            self.last_click = press.item;
        }
        if press.opens {
            if clicked && let Some(entry) = hit.and_then(|i| self.item(i)).map(|it| &it.entry) {
                self.open(entry);
            }
            cx.invalidate();
            return;
        }
        match (press.button, hit) {
            (MouseButton::Left, Some(i)) if press.was_selected => {
                if !(press.ctrl || press.shift) {
                    self.waiting.clear();
                    self.selected = BTreeSet::from([i]);
                } else {
                    self.selected.remove(&i);
                }
            }
            (MouseButton::Right, hit) => {
                self.geometry(cx);
                let me = cx.view_ref();
                menu::context_menu(cx, self.menu(hit, e.modifiers.shift), e.position, move |cmd, cx| {
                    let cmd = cmd.to_owned();
                    me.update(cx, move |d, cx| d.command(&cmd, cx));
                });
            }
            _ => {}
        }
        cx.invalidate();
    }

    /// Keys, when the desktop has the keyboard and no name is being
    /// edited: the menus' keys in the keyboard profile (⌘O opens, ⌘⌫
    /// trashes, ⌘I gets info, ⌘E edits a name, on a Mac), and Return, ⌘↓,
    /// Delete and F2 as well.
    fn key_down(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) {
        let k = &e.keystroke;
        if self.editing.is_some() {
            if k.key == "escape" {
                self.end_rename(false, cx);
                cx.stop_propagation();
            }
            return;
        }
        let ctrl = k.modifiers.control;
        let plain = !ctrl && !k.modifiers.alt && !k.modifiers.shift;
        let cmd = if pressed(k, "open") || (plain && k.key == "enter") || (ctrl && k.key == "down") {
            "open"
        } else if pressed(k, "trash") || (plain && k.key == "delete") {
            "trash"
        } else if pressed(k, "info") {
            "info"
        } else if pressed(k, "rename") || (plain && k.key == "f2") {
            "rename"
        } else if pressed(k, "new") {
            "new"
        } else if pressed(k, "new-folder") {
            "new-folder"
        } else if pressed(k, "redo") {
            "redo"
        } else if pressed(k, "undo") {
            "undo"
        } else {
            return;
        };
        if cmd == "trash" && self.movable().is_empty() {
            return;
        }
        cx.stop_propagation();
        self.command(cmd, cx);
    }

    /// What the app knows of the desktop, told when it changes: its one
    /// selected item (Quick Look follows it), what an upgrade keeps.
    fn tell_app(&mut self, surface: Option<u32>) {
        let mut sel = self.selected_entries().into_iter();
        let info = WinInfo { path: desktop_dir(), surface, watched: watched().to_vec(), selected: sel.next().filter(|_| sel.next().is_none()), folder: None, find: false };
        if self.told.as_ref().is_none_or(|t| !t.same(&info)) {
            crate::publish(self.id, info.clone());
            self.told = Some(info);
        }
    }
}

impl View for Desktop {
    type Message = DesktopMsg;

    fn message(&mut self, message: DesktopMsg, cx: &mut Cx<Self>) {
        if let Some(opening) = &mut self.opening
            && !matches!(message, DesktopMsg::First(_))
        {
            match message {
                DesktopMsg::Select(paths) => opening.selected = paths,
                // The watch thread sends the listing before it reads
                // any changes that came during or after that listing.
                DesktopMsg::Changed(_) | DesktopMsg::Refresh => {}
                other => opening.pending.push(other),
            }
            return;
        }
        match message {
            DesktopMsg::First(first) => {
                let Some(opening) = self.opening.take() else { return };
                let FirstListing(places, listing) = *first;
                self.places = places;
                self.listed(listing, None);
                self.places.recover_names(self.items.iter().map(|it| &it.entry.path).chain(&self.reading));
                self.select_paths(&opening.selected);
                for pending in opening.pending {
                    self.message(pending, cx);
                }
            }
            DesktopMsg::Changed(changes) => {
                if !self.apply(&changes) {
                    return;
                }
            }
            DesktopMsg::Reload(renamed) => self.reload_selecting(renamed),
            DesktopMsg::Select(paths) => self.select_paths(&paths),
            DesktopMsg::Leftovers(left) => crate::say_leftovers(cx, left),
            DesktopMsg::UndoRename(path, edit) => {
                if self.editing.is_none()
                    && self.selected.len() == 1
                    && let Some(item) = self.selected.first().and_then(|&i| self.items.get(i))
                    && item.entry.path == path
                    && item.entry.ident == Some(*edit)
                {
                    self.name_edit = Some(edit);
                }
                return;
            }
            DesktopMsg::ForgetRename(edit) => {
                self.finish_name(&edit);
                return;
            }
            DesktopMsg::Renamed(pairs) => {
                for (from, to) in &pairs {
                    self.renamed(from, to);
                }
            }
            DesktopMsg::RenameWarning(opening) => {
                self.rename_warning = opening && self.editing.is_some();
                return;
            }
            DesktopMsg::EditNameAgain(path, typed, edit) => {
                if self.editing.is_some() || !self.finish_name(&edit) {
                    return;
                }
                let Some(item) = self.selected.first().and_then(|&i| self.items.get(i)) else { return };
                if self.selected.len() != 1 || item.entry.path != path || item.entry.ident != Some(*edit) {
                    return;
                }
                self.edit_name(&path, cx);
                if let Some(rename) = self.editing.as_mut() {
                    rename.retry(typed, cx);
                }
            }
            DesktopMsg::PutPlaces(moved) => self.put_places(&moved),
            DesktopMsg::ReserveDrop { job, count, at, snap } => {
                self.geometry(cx);
                let slots = self.drop_slots(count, at, snap);
                self.pending_drops.insert(job, slots);
                return;
            }
            DesktopMsg::DropFinished { job, created } => {
                let Some(slots) = self.pending_drops.remove(&job) else { return };
                if created.is_empty() {
                    return;
                }
                self.place_outputs(created, slots);
            }
            DesktopMsg::Refresh => {}
            DesktopMsg::Launchers(read) => {
                if !self.launchers_read(read) {
                    return;
                }
            }
            DesktopMsg::DragOver => {
                self.last_click = None;
                self.press = None;
                self.dragging = None;
            }
        }
        cx.invalidate();
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if self.opening.is_some() {
            return false;
        }
        Desktop::command(self, command, cx);
        true
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        to_hub(FolderAsk::Closed(self.id));
    }

    /// The desktop stays.
    fn close_requested(&mut self, _: &mut Cx<Self>) -> bool {
        false
    }

    fn window_activated(&mut self, active: bool, cx: &mut Cx<Self>) {
        if active {
            return;
        }
        self.last_click = None;
        if !std::mem::take(&mut self.rename_warning) && self.editing.is_some() {
            self.leave_name(cx);
        }
    }

    fn save_state(&mut self, _: &mut Cx<Self>) -> Option<String> {
        serde_json::to_string(&crate::SavedWindow::Desktop(self.selected_paths())).ok()
    }

    fn takes_drops(&self) -> bool {
        self.opening.is_none()
    }

    fn drop_over(&mut self, offer: Option<&DropOffer>, at: Point<Pixels>, cx: &mut Cx<Self>) -> Option<DropAccept> {
        let bar = self.geometry(cx);
        if offer.is_some() && self.laid_deskbar.is_none() {
            return None;
        }
        let was = self.drop_on.take();
        let Some(o) = offer else {
            self.spring.rest(None);
            if was.is_some() {
                cx.invalidate();
            }
            return None;
        };
        // Onto a folder or the Trash, or onto the desktop (into
        // ~/Desktop).
        let over = self.hit(bar, at).and_then(|i| Some((i, &self.item(i)?.entry, self.selected.contains(&i))));
        let (mut accept, on) = items::item_drop(self.id, o, over, Some(&desktop_dir()));
        // Icons dragged from here and let go anywhere but on a folder or
        // the Trash: put them there. (Home and the volumes too, which
        // aren't in ~/Desktop: let go on the desktop they were taken as
        // going into it, and Home "can't go inside itself".)
        if on.is_none() && items::from_view(self.id) && self.dragging.is_some() && o.move_ && o.has("text/uri-list") {
            accept = Some(DropAccept { target: DropTarget::Place.name(), mime: "text/uri-list".into(), action: DragAction::Move, allow_copy: false });
        }
        let took = accept.is_some();
        self.drop_on = on.filter(|_| took).and_then(|i| self.item(i)).map(|it| it.entry.path.clone());
        if self.spring.rest(self.drop_on.as_deref()) {
            cx.after_do(items::SPRING + Duration::from_millis(10), |d, cx| {
                d.geometry(cx);
                d.open_resting_folder();
            });
        } else {
            self.open_resting_folder();
        }
        if self.drop_on != was {
            cx.invalidate();
        }
        accept
    }

    fn dropped(&mut self, drop: Dropped, cx: &mut Cx<Self>) {
        let Some(target) = DropTarget::parse(&drop.target) else { return };
        let bar = self.geometry(cx);
        if self.screen.is_empty() {
            return;
        }
        // The kit clears hover before it hands over the data. Check the
        // accepted path against the folder under the pointer at release,
        // even if the new layout has yet to reach the screen.
        let hit = self.hit(bar, drop.position);
        let folder = hit.and_then(|i| {
            let e = &self.item(i)?.entry;
            (e.is_dir && !(items::from_view(self.id) && self.selected.contains(&i))).then_some(&e.path)
        });
        let desk = desktop_dir();
        let matches = match &target {
            DropTarget::Folder(path) if *path == desk => folder.is_none(),
            DropTarget::Folder(path) => folder == Some(path),
            DropTarget::Trash => folder == Some(&self.trash.entry.path),
            DropTarget::Place => folder.is_none(),
        };
        if !matches {
            return;
        }
        let paths = items::dropped_paths(&drop);
        let dest = match target {
            DropTarget::Trash => {
                let trash = fs::trash_files();
                let paths: Vec<PathBuf> = paths.into_iter().filter(|p| !p.starts_with(&trash)).collect();
                if !paths.is_empty() {
                    to_hub(FolderAsk::Job { kind: JobKind::Trash, sources: paths, dest: None, origin: Some(self.id) });
                }
                return;
            }
            DropTarget::Place => {
                // The command key held as they're let go turns Snap to
                // Grid around for this drop: on, as Tracker's Alt pins
                // icons to the grid, or off, as Finder's ⌘ does. (The
                // desktop has the keyboard: its own icons are dragged.)
                let held = cx.modifiers();
                let moved = self.place_dragged(drop.position, self.places.snap_to_grid != (held.control || held.platform));
                if !moved.is_empty() {
                    to_hub(ToHub::Done(if moved.len() == 1 { "Move Icon" } else { "Move Icons" }.into(), undo::Change::Placed(moved)));
                }
                return cx.invalidate();
            }
            DropTarget::Folder(dest) => dest,
        };
        let origin = self.id;
        let at = drop.position;
        let snap = self.places.snap_to_grid;
        let on_desk = dest == desk;
        let result = if on_desk {
            olo_folder_view::dropped_into_with_job(&drop, paths, dest, Some(origin), cx, move |kind, sources, dest| {
                to_hub(ToHub::DesktopDrop { kind, sources, dest, origin, at, snap });
            })
        } else {
            crate::dropped_into(&drop, paths, dest, Some(origin), cx)
        };
        match result {
            Ok(links) if on_desk && !links.is_empty() => self.place_new(&links, at),
            Ok(_) => {}
            Err(e) => self.error(e, cx),
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        if self.opening.is_some() {
            return div().size_full().into_any_element();
        }
        let generation = olo_xdg::experimental::generation();
        if self.launcher_generation != generation {
            self.launcher_generation = generation;
            if self.editing.as_ref().is_some_and(Rename::target_changed) {
                self.end_rename(false, cx);
            }
            if refresh_launchers(&mut self.launchers, &mut self.items) {
                let selected = self.selected_paths();
                self.items_changed(&selected);
            }
        }
        if self.editing.is_none() && self.focus_after_edit {
            self.focus_after_edit = false;
            self.focus.focus(cx);
        }
        self.tell_app(cx.surface_id());
        let bar = self.geometry(cx);
        let screen = self.screen;
        let cells = self.cells(bar);
        if self.laid_deskbar.is_none() && cx.drop_offer().is_some() {
            cx.after_flush(|cx| cx.reconsider_drop());
        }
        self.laid_deskbar = Some(bar);
        let n = self.items.len() + 1;
        self.layout_items(&cells);
        let editing = self.editing.as_ref().and_then(|r| self.items.iter().position(|it| it.entry.path == r.path));
        if self.editing.is_some() && editing.is_none() {
            self.editing = None;
        }
        let field = editing.and_then(|i| {
            let layouts = self.layouts.borrow();
            let item = &layouts[i];
            let cell = cells[i];
            // Hand-placed cells can overlap even when their icons and labels
            // are clear. Keep the editor inside the item's own hit area there.
            let shared = cells.iter().enumerate().any(|(j, other)| i != j && cell.intersects(other));
            let right = if shared { cell.right().min(item.hit().right()) } else { cell.right() };
            Some(self.editing.as_ref()?.element_within(cx, item, Point::default(), Some(right - px(1.0))))
        });
        // Each item a drawing of its own, drawn again only when what it
        // shows changes (a step of the selection draws the two it's
        // between, a band's sweep only those it takes in or lets go).
        let icons: Vec<Element> = (0..n)
            .map(|i| {
                let it = self.item(i).expect("an item");
                let selected = self.selected.contains(&i);
                let lit = selected || self.drop_on.as_ref() == Some(&it.entry.path);
                // (A picture's icon is drawn again as pictures are made small.)
                let made = items::small_of(&it.entry).map(|_| crate::thumbs::made());
                let key = style::key((it.entry.look(), &it.label, &it.icon, selected, lit, editing == Some(i), crate::backups::backed_up(&it.entry.path), made));
                let c = cells[i];
                cx.canvas(move |d: &Desktop, g, _| d.paint_icon(g, i, editing != Some(i)))
                    .paint_key(key)
                    // (Its drawing kept as others come and go before it.)
                    .id(("icon", it.entry.look()))
                    .absolute()
                    .left(c.left())
                    .top(c.top())
                    .w(c.size.width)
                    .h(c.size.height)
            })
            .collect();
        // Over them: the band.
        let band = self
            .band
            .as_ref()
            .filter(|_| self.press.as_ref().is_some_and(|p| p.item.is_none()))
            .map(|b| Bounds::from_corners(point(b.start.x.min(b.now.x), b.start.y.min(b.now.y)), point(b.start.x.max(b.now.x), b.start.y.max(b.now.y))).intersect(&screen));
        let over = olo_kit::canvas(move |g, _| {
            if let Some(r) = band {
                style::selection_band(g, r, &theme::palette());
            }
        })
        .paint_key(style::key(band.map(bounds_bits)))
        .absolute()
        .inset_0();
        div()
            .size_full()
            .relative()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|d: &mut Desktop, e: &KeyDownEvent, cx| d.key_down(e, cx)))
            .on_any_mouse_down(cx.listener(|d: &mut Desktop, e: &MouseDownEvent, cx| d.press(e, cx)))
            .on_drag_move(cx.listener(|d: &mut Desktop, e: &MouseMoveEvent, cx| d.moved(e, cx)))
            .on_window_mouse_up(cx.listener(|d: &mut Desktop, e: &MouseUpEvent, cx| d.released(e, cx)))
            .children(icons)
            .child(over)
            .children(field)
            .into_any_element()
    }
}

fn trash_item() -> Item {
    let path = fs::trash_files();
    let _ = std::fs::create_dir_all(&path);
    let icon = if fs::trash_is_empty() { "trash-empty" } else { "trash-full" };
    trash_icon(fs::entry(&path), icon)
}

fn trash_icon(entry: Option<Entry>, icon: &str) -> Item {
    let entry = entry.unwrap_or_else(|| Entry {
        path: fs::trash_files(),
        name: "Trash".into(),
        is_dir: true,
        is_link: false,
        broken: false,
        size: 0,
        modified: None,
        mode: 0o40755,
        kind: fs::Kind::Folder,
        app_icon: None,
        downloading: None,
        leads_out: None,
        ident: None,
        launcher: None,
        shown: Default::default(),
    });
    Item { entry, label: "Trash".into(), icon: icon.into() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_updates_an_otalk_launcher_without_touching_the_file() {
        let dir = crate::test_dir::new("desktop-otalk");
        let test = "desktop::tests::desktop_updates_an_otalk_launcher_without_touching_the_file";
        if olo_kit::lint::own_program_with(test, |child| {
            for var in ["HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME", "XDG_DATA_DIRS"] {
                child.env(var, dir.path());
            }
            let apps = dir.path().join("applications");
            std::fs::create_dir(&apps).unwrap();
            std::fs::write(apps.join("olo.otalk.test.desktop"), "[Desktop Entry]\nType=Application\nName=Notebook\nExec=/bin/true\n").unwrap();
        })
        .is_some()
        {
            return;
        }
        let path = olo_xdg::user_data_home().unwrap().join("applications/olo.otalk.test.desktop");
        olo_xdg::experimental::set_otalk_enabled(true);
        let entry = fs::entry_on_worker(&path).unwrap();
        let mut cache = HashMap::from([(path.clone(), entry.clone())]);
        let mut items = [Item::file(entry.clone())];
        assert_eq!((items[0].label.as_str(), items[0].icon.as_str()), ("Notebook", "application"));
        olo_xdg::experimental::set_otalk_enabled(false);
        assert!(refresh_launchers(&mut cache, &mut items));
        assert!(!refresh_launchers(&mut cache, &mut items));
        assert!(cache[&path].launcher.is_none());
        assert_eq!((items[0].label.as_str(), items[0].icon.as_str()), ("olo.otalk.test.desktop", "text"));
        assert_eq!(items[0].entry.path, path);
        olo_xdg::experimental::set_otalk_enabled(true);
        let again = fs::entry_on_worker(&path).unwrap();
        assert_eq!(again.modified, entry.modified);
        assert_eq!(again.ident, entry.ident);
        assert_eq!(again.label(), "Notebook");
    }

    #[test]
    fn desktop_launcher_selection_survives_a_reread() {
        let launcher = PathBuf::from("Calendar.desktop");
        let other = PathBuf::from("notes");
        for watch_first in [true, false] {
            let mut reading = BTreeSet::from([launcher.clone()]);
            let mut waiting = BTreeSet::new();
            let paths = [launcher.clone(), other.clone()];
            let visible = desktop_selection([&other].into_iter(), &paths, &reading, &mut waiting);
            assert_eq!(visible, BTreeSet::from([0]));
            if !watch_first {
                reading.clear();
            }
            let visible = desktop_selection([&other, &launcher].into_iter(), &paths[1..], &reading, &mut waiting);
            assert_eq!(visible, BTreeSet::from([0, 1]));
            // A later worker reply cannot select it again after a click elsewhere.
            let visible = desktop_selection([&launcher, &other].into_iter(), &paths[1..], &BTreeSet::new(), &mut waiting);
            assert_eq!(visible, BTreeSet::from([1]));
        }
    }

    /// On the smallest screen the review measured (720 × 450 points) the
    /// grid has its four rows again, its twentieth slot (the last whole
    /// one) on the screen; and every slot after it, round after round,
    /// stays on the screen, clear of the Deskbar's column.
    #[test]
    fn the_icon_drawn_over_another_is_the_one_hit() {
        let at = |x: f32, y: f32| Bounds { origin: point(px(x), px(y)), size: size(px(96.0), px(100.0)) };
        let screen = room(Bounds { origin: point(px(0.0), px(0.0)), size: size(px(720.0), px(450.0)) }, Spot::TopRight, false);
        // Slots 20 and 32 go round onto the same place: the later, drawn
        // over the earlier, is the one a click there opens.
        let hits = [at(0.0, 0.0), grid_slot(20, screen), at(400.0, 0.0), grid_slot(32, screen)];
        assert_eq!(hits[1], hits[3]);
        assert_eq!(top_hit(hits.iter().copied(), hits[1].center()), Some(3));
        assert_eq!(top_hit(hits.iter().copied(), point(px(10.0), px(10.0))), Some(0));
        assert_eq!(top_hit(hits.iter().copied(), point(px(700.0), px(440.0))), None);
    }

    #[test]
    fn desktop_slots_stay_on_the_screen() {
        let whole = Bounds { origin: point(px(0.0), px(0.0)), size: size(px(720.0), px(450.0)) };
        // (Where Deskbar is in the top right: the grid in the room left of it.)
        let screen = room(whole, Spot::TopRight, false);
        let on_screen = |b: Bounds<Pixels>| b.left() >= whole.left() && b.top() >= whole.top() && b.right() <= whole.right() - px(RIGHT_COLUMNS) && b.bottom() <= whole.bottom();
        // Four rows: the fourth slot is the first column's last.
        assert_eq!(grid_slot(3, screen).left(), grid_slot(0, screen).left());
        assert_eq!(grid_slot(4, screen).top(), grid_slot(0, screen).top());
        let last = grid_slot(19, screen);
        assert!(on_screen(last), "the twentieth slot is at {last:?}");
        assert_eq!(f32::from(last.left()), 36.0);
        for k in 0..500 {
            let b = grid_slot(k, screen);
            assert!(on_screen(b), "slot {k} is at {b:?}");
        }
        // Going round, between the cells, not over them.
        let (first, again) = (grid_slot(0, screen), grid_slot(20, screen));
        assert_eq!(again.left(), first.left() - px(ICON_CELL.0 / 2.0));
        assert_eq!(again.top(), first.top() + px(ICON_CELL.1 / 2.0));
        // A screen with room for one row and one column.
        let tiny = room(Bounds { origin: point(px(0.0), px(0.0)), size: size(px(300.0), px(130.0)) }, Spot::TopRight, false);
        assert_eq!(grid_slot(7, tiny), grid_slot(0, tiny));
        // With Deskbar in a row, even that one cell can lose its margins.
        let tiny = Bounds::new(point(px(0.), px(0.)), size(px(120.), px(124.)));
        for spot in [Spot::Top, Spot::Bottom] {
            let free = free_part(tiny, None, spot);
            let grid = Grid::new(tiny, None, spot, false);
            let snapped = grid.nearest_free(&[], &[(tiny.center(), false)])[0].unwrap();
            for cell in [snapped, grid.corner] {
                assert_eq!(cell.intersect(&free), cell, "{spot:?}");
            }
        }
    }

    #[test]
    fn trash_stays_in_bottom_right_except_when_deskbar_takes_it() {
        let screen = Bounds { origin: point(px(0.0), px(0.0)), size: size(px(1280.0), px(800.0)) };
        let corner = Bounds { origin: point(px(1280.0 - EDGE - ICON_CELL.0), px(800.0 - EDGE - ICON_CELL.1)), size: size(px(ICON_CELL.0), px(ICON_CELL.1)) };

        // An older server omits the free area.
        let trash = |spot| trash_cell(free_part(screen, None, spot), spot);

        // Wherever Deskbar isn't in the bottom-right corner, Trash stays put.
        for spot in [Spot::TopRight, Spot::TopLeft, Spot::BottomLeft, Spot::Top] {
            assert_eq!(trash(spot), corner, "Trash should stay in bottom-right for {spot:?}");
        }
        // BottomRight: left of Deskbar's column, at the bottom.
        let br = trash(Spot::BottomRight);
        assert_eq!(br.right(), px(1280.0 - 192.0 - EDGE));
        assert_eq!(br.bottom(), px(800.0 - EDGE));
        // Bottom: above Deskbar's row, at the right.
        let b = trash(Spot::Bottom);
        assert_eq!(b.right(), px(1280.0 - EDGE));
        assert_eq!(b.bottom(), px(800.0 - DESKBAR_ROW - EDGE));
        let above = room(free_part(screen, None, Spot::Bottom), Spot::Bottom, false);
        assert_eq!(trash_cell(free_part(screen, Some(above), Spot::Bottom), Spot::Bottom), b);
    }

    fn test_icon(path: &Path) -> (&Path, &str, bool) {
        let label = if path == fs::trash_files() { "Trash" } else { path.file_name().unwrap().to_str().unwrap() };
        (path, label, false)
    }

    #[test]
    fn a_panel_moves_icons_apart_until_it_leaves() {
        let screen = Bounds::new(point(px(0.0), px(0.0)), size(px(1280.0), px(800.0)));
        let mut places = Places::default();
        let amber = desktop_dir().join("Amber");
        let blue = desktop_dir().join("Blue");
        let trash = fs::trash_files();
        places.icons.insert("Amber".into(), [104.0, 280.0]);
        places.icons.insert("Blue".into(), [206.0, 280.0]);
        let layout = |free| places.cells(screen, Some(free), Spot::TopRight, false, [&amber, &blue, &trash].into_iter().map(PathBuf::as_path).map(test_icon));
        let before = layout(screen);
        assert_eq!((before[0].left(), before[1].left()), (px(1176.0), px(1074.0)));

        let mut free = screen;
        free.size.width -= px(160.0);
        let during = layout(free);
        assert_eq!(during[2].right(), free.right() - px(EDGE));
        assert_eq!(during[1].origin, point(px(820.), px(312.)));
        assert_eq!(during[0].origin, point(px(820.), px(212.)));
        for (i, icon) in during[..2].iter().enumerate() {
            assert!(icon.right() <= free.right() - px(RIGHT_COLUMNS));
            assert!(during[i + 1..].iter().all(|other| !icon.intersects(other)));
        }
        assert_eq!(layout(screen), before);
    }

    /// A 1280 × 800 screen with Deskbar at the top right: the grid's
    /// column `col` (0 at the right) and row `row`, as the top left of a
    /// cell, and the place kept for an icon there.
    fn cell_at(col: usize, row: usize) -> Point<Pixels> {
        point(px(1280.0 - RIGHT_COLUMNS - EDGE - (col as f32 + 1.0) * ICON_CELL.0), px(EDGE + row as f32 * ICON_CELL.1))
    }

    fn kept(p: Point<Pixels>) -> [f32; 2] {
        Places::offset(Bounds::new(point(px(0.0), px(0.0)), size(px(1280.0), px(800.0))), p)
    }

    /// The icons as the desktop shows them, Deskbar at the top right and
    /// `folded` or not: each key with its cell.
    fn shown(places: &Places, screen: Bounds<Pixels>, folded: bool, names: &[&str]) -> Vec<Shown> {
        let mut paths: Vec<PathBuf> = names.iter().map(|n| desktop_dir().join(n)).collect();
        paths.push(fs::trash_files());
        let cells = places.cells(screen, Some(screen), Spot::TopRight, folded, paths.iter().map(PathBuf::as_path).map(test_icon));
        paths.iter().map(|p| place_key(p)).zip(cells).collect()
    }

    /// Clean Up moves each icon placed by hand to the free cell nearest
    /// to it, so icons kept on the left stay there. An icon already on a
    /// cell, the icons on the grid of their own and the Trash in its
    /// corner stay where they are, and a second Clean Up has nothing
    /// left to do (its item is dimmed).
    #[test]
    fn clean_up_keeps_icons_where_they_were_put() {
        let screen = Bounds::new(point(px(0.0), px(0.0)), size(px(1280.0), px(800.0)));
        let grid = Grid::new(screen, Some(screen), Spot::TopRight, false);
        let mut places = Places::default();
        let off = |p: Point<Pixels>, x: f32, y: f32| kept(point(p.x + px(x), p.y + px(y)));
        // Two near the same cell on the far left, one beside them, and
        // one already on a cell.
        places.icons.insert("Amber".into(), off(cell_at(10, 1), 6.0, 7.0));
        places.icons.insert("Coral".into(), off(cell_at(10, 1), 16.0, 22.0));
        places.icons.insert("Blue".into(), off(cell_at(9, 1), 10.0, 12.0));
        places.icons.insert("Dot".into(), kept(cell_at(5, 3)));
        // The Trash, a little out of its corner.
        let corner = trash_cell(screen, Spot::TopRight);
        places.icons.insert(TRASH_KEY.into(), off(corner.origin, -6.0, -2.0));
        let names = ["Amber", "Blue", "Coral", "Dot", "Never Moved"];
        let before = shown(&places, screen, false, &names);
        let moved = places.tidied(screen, &grid, &before);
        let to = |key: &str| moved.iter().find(|(k, ..)| k == key).and_then(|(_, _, to)| *to);
        assert_eq!(to("Amber"), Some(kept(cell_at(10, 1))));
        assert_eq!(to("Blue"), Some(kept(cell_at(9, 1))));
        // (Amber was nearer the cell both wanted: Coral takes the free
        // cell nearest to it after that one.)
        assert_eq!(to("Coral"), Some(kept(cell_at(10, 2))));
        assert_eq!(to(TRASH_KEY), Some(kept(corner.origin)));
        assert_eq!(moved.len(), 4, "only those off the grid move: {moved:?}");
        // Each step keeps where the icon was, for Undo.
        assert!(moved.iter().all(|(k, was, _)| *was == places.icons.get(k).copied()));
        for (key, _, at) in &moved {
            places.icons.insert(key.clone(), at.unwrap());
        }
        let after = shown(&places, screen, false, &names);
        assert_eq!(after.iter().find(|(k, _)| k == "Never Moved").map(|(_, c)| c.origin), Some(cell_at(0, 0)));
        assert!(places.tidied(screen, &grid, &after).is_empty());
    }

    /// With Snap to Grid, icons dragged together land on the cells
    /// nearest to where they were let go, side by side as they were. One
    /// whose cell is taken goes to the free cell nearest to it, never
    /// over another icon, and a drop that ends on the cells the icons
    /// came from changes nothing (no step to undo).
    #[test]
    fn a_snapped_drop_keeps_the_icons_arrangement() {
        let screen = Bounds::new(point(px(0.0), px(0.0)), size(px(1280.0), px(800.0)));
        let grid = Grid::new(screen, Some(screen), Spot::TopRight, false);
        let mut places = Places::default();
        places.icons.insert("Left".into(), kept(cell_at(3, 2)));
        places.icons.insert("Right".into(), kept(cell_at(2, 2)));
        places.icons.insert("Rock".into(), kept(cell_at(4, 4)));
        let names = ["Left", "Right", "Rock"];
        let drag = |places: &mut Places, by: (f32, f32)| {
            let shown = shown(places, screen, false, &names);
            let wanted = ["Left", "Right"].map(|k| (k.to_owned(), shown.iter().find(|(n, _)| n == k).unwrap().1.origin)).map(|(k, p)| (k, point(p.x + px(by.0), p.y + px(by.1)))).to_vec();
            places.put(screen, wanted, None, Some((&grid, shown.as_slice()))).0
        };
        // A little left and down: one column over, one row down.
        assert_eq!(drag(&mut places, (-110.0, 60.0)).len(), 2);
        assert_eq!((places.icons["Left"], places.icons["Right"]), (kept(cell_at(4, 3)), kept(cell_at(3, 3))));
        // Down again, onto the row of Rock. Left can't have Rock's cell,
        // so it takes the free one nearest to it, the next to the right,
        // and Right goes one further: they stay side by side.
        drag(&mut places, (10.0, 95.0));
        assert_eq!((places.icons["Left"], places.icons["Right"]), (kept(cell_at(3, 4)), kept(cell_at(2, 4))));
        assert_eq!(places.icons["Rock"], kept(cell_at(4, 4)));
        // Nudged less than half a cell: back on their own cells.
        let before = (places.icons["Left"], places.icons["Right"]);
        assert!(drag(&mut places, (30.0, -20.0)).is_empty());
        assert_eq!((places.icons["Left"], places.icons["Right"]), before);
    }

    /// The setting is kept in desktop.json beside the places. A file from
    /// before it reads with it off and its places kept, and while it's
    /// off the file is written as before.
    #[test]
    fn snap_to_grid_reads_and_writes_beside_the_places() {
        let old: Places = serde_json::from_str(r#"{"icons":{"Amber":[104.0,280.0]}}"#).unwrap();
        assert!(!old.snap_to_grid);
        assert_eq!(old.icons["Amber"], [104.0, 280.0]);
        assert_eq!(serde_json::to_string(&old).unwrap(), r#"{"icons":{"Amber":[104.0,280.0]}}"#);
        let on = Places { snap_to_grid: true, ..old };
        let back: Places = serde_json::from_str(&serde_json::to_string(&on).unwrap()).unwrap();
        assert!(back.snap_to_grid);
        assert_eq!(back.icons["Amber"], [104.0, 280.0]);
    }

    /// The grid fills in the desktop's order: the disks and Home first,
    /// then folders, then files, numbers by their value and a
    /// launcher by the name it shows. A file added later takes its place
    /// by name, as it does when the folder is read again.
    #[test]
    fn the_grid_fills_by_name_after_the_disks_and_home() {
        let item = |path: PathBuf, label: &str| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let entry = Entry {
                path,
                name,
                is_dir: false,
                is_link: false,
                broken: false,
                size: 0,
                modified: None,
                mode: 0o100644,
                kind: fs::Kind::Folder,
                app_icon: None,
                downloading: None,
                leads_out: None,
                ident: None,
                launcher: None,
                shown: Default::default(),
            };
            Item { entry, label: label.into(), icon: String::new() }
        };
        let desk = desktop_dir();
        let folder = |name: &str| {
            let mut it = item(desk.join(name), name);
            it.entry.is_dir = true;
            it
        };
        let mut items = vec![
            item(PathBuf::from("/run/media/olo/Zebra"), "Zebra"),
            folder("Trips"),
            item(fs::home(), "Home"),
            item(desk.join("notes 10.txt"), "notes 10.txt"),
            item(desk.join("zed.desktop"), "Calculator"),
            item(desk.join("Notes 2.txt"), "Notes 2.txt"),
            folder("Photos"),
        ];
        in_order(&mut items);
        let order = |items: &[Item]| items.iter().map(|it| it.label.clone()).collect::<Vec<_>>();
        assert_eq!(order(&items), ["Zebra", "Home", "Photos", "Trips", "Calculator", "Notes 2.txt", "notes 10.txt"]);
        items.push(item(desk.join("Apple"), "Apple"));
        in_order(&mut items);
        assert_eq!(order(&items), ["Zebra", "Home", "Photos", "Trips", "Apple", "Calculator", "Notes 2.txt", "notes 10.txt"]);
    }

    #[test]
    fn a_snapped_cell_above_trash_stays_put() {
        // 2560 × 1440 at 1.25×, with Deskbar across the top.
        let screen = Bounds::new(point(px(0.), px(0.)), size(px(2048.), px(1152.)));
        let free = Some(free_part(screen, None, Spot::Top));
        let grid = Grid::new(screen, free, Spot::Top, false);
        let paths = [desktop_dir().join("Notes"), fs::trash_files()];
        let above = grid.cells[9];
        assert_eq!(above.bottom() - grid.corner.top(), px(2.));
        for (cell, trash) in [(above, grid.corner)].into_iter().chain([0., 2., 4., 5.].map(|overlap| {
            let cell = grid.cells[3];
            let trash = Bounds::new(point(cell.left(), cell.bottom() - px(overlap)), cell.size);
            (cell, trash)
        })) {
            let overlap = cell.bottom() - trash.top();
            let mut places = Places::default();
            places.icons.insert(TRASH_KEY.into(), Places::offset(screen, trash.origin));
            let snapped = grid.nearest_free(&[trash], &[(cell.origin, false)])[0].unwrap();
            assert_eq!(snapped == cell, overlap <= px(4.));
            places.icons.insert("Notes".into(), Places::offset(screen, snapped.origin));
            let cells = places.cells(screen, free, Spot::Top, false, paths.iter().map(PathBuf::as_path).map(test_icon));
            assert_eq!(cells, [snapped, trash], "overlap {overlap:?}");
            places.icons.insert("Notes".into(), Places::offset(screen, cell.origin));
            assert_eq!(places.cells(screen, free, Spot::Top, false, paths.iter().map(PathBuf::as_path).map(test_icon))[0], cell);
        }
    }

    #[derive(Debug, PartialEq)]
    enum Request {
        Open(PathBuf),
        DropInto(PathBuf),
        JobFinished,
        WarningClosed,
        Refused(PathBuf, String, NameEdit),
        Drag(Vec<PathBuf>),
        Trash(Vec<PathBuf>),
    }

    // The headless window has no Wayland data device. Capture the paths
    // at the point where the folder view offers them for a drag.
    struct DragRecorder(std::sync::mpsc::Sender<Request>);

    impl olo_folder_view::Holder for DragRecorder {
        fn ask(&self, ask: FolderAsk) {
            crate::holder::Tracker { hosted: false }.ask(ask);
        }

        fn saved(&self, folder: olo_folder_view::SavedFolder) -> Option<String> {
            crate::holder::Tracker { hosted: false }.saved(folder)
        }

        fn drag_extra(&self, paths: &[PathBuf]) -> Vec<(String, Arc<[u8]>)> {
            let _ = self.0.send(Request::Drag(paths.to_vec()));
            Vec::new()
        }
    }

    // Run the desktop with a private home. Its window receives real watch
    // messages and drops. Record the requests it sends to Tracker.
    fn desktop_test(test: &str, names: &[&str], run: impl FnOnce(&olo_kit::WindowHandle<Desktop>, std::sync::mpsc::Receiver<Request>)) {
        desktop_test_with(
            test,
            || {
                for name in names {
                    std::fs::create_dir_all(desktop_dir().join(name)).unwrap();
                }
            },
            run,
        );
    }

    fn desktop_test_with(test: &str, prepare: impl FnOnce(), run: impl FnOnce(&olo_kit::WindowHandle<Desktop>, std::sync::mpsc::Receiver<Request>)) {
        let home = crate::test_dir::new("tracker-desktop-");
        if olo_kit::lint::own_program_with(&format!("desktop::tests::{test}"), |child| {
            child
                .env_clear()
                .env("HOME", home.path())
                .env("TMPDIR", home.path())
                .env("XDG_RUNTIME_DIR", home.path())
                .env("XDG_CONFIG_HOME", home.path().join("config"))
                .env("XDG_DATA_HOME", home.path().join("data"))
                .env("XDG_CACHE_HOME", home.path().join("cache"))
                .env("XDG_STATE_HOME", home.path().join("state"))
                .env("OLO_TRACKER_DEMO_VOLUME", "Olo");
        })
        .is_some()
        {
            return;
        }
        let (tx, heard) = std::sync::mpsc::channel();
        olo_folder_view::set_holder(DragRecorder(tx.clone()));
        let ended = olo_kit::lint::program_that_ends(move |app| {
            let mut jobs = None;
            olo_kit::message_handler(app, move |message, _| {
                // A test that registers its window can run real file jobs.
                if let Some(window) = message.downcast_ref::<olo_kit::WindowHandle<Desktop>>() {
                    let mut hub = crate::Hub::new(Default::default(), None, crate::Notifier::unconnected());
                    hub.windows.push(crate::Shown { id: 1, win: crate::Win::Desktop(window.clone()), path: None });
                    jobs = Some(hub);
                    return;
                }
                if let Some(hub) = &mut jobs {
                    let finished = matches!(message.downcast_ref::<ToHub>(), Some(ToHub::JobDone(..) | ToHub::Renamed { .. }));
                    let dismissed = matches!(message.downcast_ref::<ToHub>(), Some(ToHub::RenameWarningClosed(_)));
                    hub.message(message);
                    if finished {
                        let _ = tx.send(Request::JobFinished);
                    } else if dismissed {
                        let _ = tx.send(Request::WarningClosed);
                    }
                    return;
                }
                if let Some(ToHub::Renamed { request, old, again: Some(typed), result: Err(_), .. }) = message.downcast_ref::<ToHub>()
                    && let Some(edit) = &request.desktop
                {
                    let reply = Request::Refused(old.clone(), typed.clone(), edit.clone());
                    drop(message);
                    let _ = tx.send(reply);
                    return;
                }
                let Some(ToHub::Asked(ask)) = message.downcast_ref::<ToHub>() else { return };
                match ask {
                    FolderAsk::Open { path, .. } => {
                        let _ = tx.send(Request::Open(path.clone()));
                    }
                    FolderAsk::Job { kind: JobKind::Trash, sources, .. } => {
                        let _ = tx.send(Request::Trash(sources.clone()));
                    }
                    FolderAsk::Job { dest: Some(path), .. } => {
                        let _ = tx.send(Request::DropInto(path.clone()));
                    }
                    _ => {}
                }
            });
        });
        prepare();
        let first = first_listing();
        let window = olo_kit::open_window(WindowOptions::new("Desktop", 1280., 800.), move |cx| {
            let mut d = Desktop::new(1, vec![], cx);
            d.message(first, cx);
            d.items.retain(|it| it.entry.path.parent() == Some(&desktop_dir()));
            d
        });
        olo_kit::lint::settle(&window);
        run(&window, heard);
        window.close();
        ended.recv_timeout(GUARD).unwrap();
    }

    const GUARD: Duration = Duration::from_secs(60);

    fn on_desktop<R: Send + 'static>(window: &olo_kit::WindowHandle<Desktop>, f: impl FnOnce(&mut Desktop, &mut Cx<Desktop>) -> R + Send + 'static) -> R {
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |d, cx| {
            let _ = tx.send(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(d, cx))));
        });
        rx.recv_timeout(GUARD).unwrap().unwrap_or_else(|e| std::panic::resume_unwind(e))
    }

    fn arrived(entry: Entry) -> DesktopMsg {
        DesktopMsg::Changed(Arc::new(vec![watch::Change::Item { dir: desktop_dir(), path: entry.path.clone(), entry: Some(entry) }]))
    }

    fn new_folder(name: &str) -> DesktopMsg {
        let path = desktop_dir().join(name);
        std::fs::create_dir(&path).unwrap();
        arrived(fs::entry(&path).unwrap())
    }

    #[test]
    fn desktop_and_trash_include_changes_before_their_watches_start() {
        check_first_listing(false);
    }

    #[test]
    fn desktop_still_opens_when_the_trash_watch_is_refused() {
        check_first_listing(true);
    }

    fn check_first_listing(refuse_trash: bool) {
        use std::{fs as disk, sync::mpsc};
        let home = crate::test_dir::new("tracker-registration-");
        if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            let root = home.path();
            child.env_clear().env("HOME", root).env("TMPDIR", root).env("XDG_DATA_HOME", root.join("data")).env("XDG_RUNTIME_DIR", root).current_dir(root);
        })
        .is_some()
        {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        olo_folder_view::set_holder(crate::holder::Tracker { hosted: false });
        let [desk, trash] = watched();
        disk::create_dir_all(&desk).unwrap();
        disk::create_dir_all(&trash).unwrap();
        disk::write(desk.join("Old.txt"), "old").unwrap();
        let new = desk.join("Friday.txt");
        // Hold the watch thread on an earlier registration until the
        // desktop has drawn its first frame.
        let marker = fs::home().join("Hold");
        disk::create_dir(&marker).unwrap();
        let (send, events) = mpsc::channel();
        let (release, held) = mpsc::channel();
        let block = marker.clone();
        let mut watcher = watch::Watcher::new(move |batch| {
            if !batch.iter().any(|c| matches!(c, watch::Change::Watched(_))) {
                return;
            }
            let wait = batch.iter().any(|c| matches!(c, watch::Change::Watched(d) if d == &block));
            let _ = send.send(batch);
            if wait {
                held.recv_timeout(GUARD).unwrap();
            }
        })
        .unwrap();
        watcher.set([marker].into());
        events.recv_timeout(GUARD).unwrap();
        let mut hub = crate::Hub::new(Default::default(), Some(watcher), crate::Notifier::unconnected());
        hub.open_desktop(vec![new.clone()]);
        let window = hub.desktop().unwrap();
        olo_kit::lint::settle(window);
        disk::remove_file(desk.join("Old.txt")).unwrap();
        disk::write(&new, "Friday").unwrap();
        if refuse_trash {
            disk::remove_dir(&trash).unwrap();
            // IN_ONLYDIR refuses a regular file.
            disk::write(&trash, "not a folder").unwrap();
        } else {
            disk::write(trash.join("Notes"), "notes").unwrap();
        }
        release.send(()).unwrap();
        let batch = events.recv_timeout(GUARD).unwrap();
        assert!(batch.iter().any(|c| matches!(c, watch::Change::Watched(d) if d == &desk)));
        assert_eq!(batch.iter().any(|c| matches!(c, watch::Change::Watched(d) if d == &trash)), !refuse_trash);
        let (shown, icon, selected) = on_desktop(window, move |d, cx| {
            d.message(DesktopMsg::Changed(batch.into()), cx);
            let shown = d.items.iter().filter(|it| it.entry.path.parent() == Some(&desk)).map(|it| it.entry.path.clone()).collect::<Vec<_>>();
            (shown, d.trash.icon.clone(), d.selected_paths())
        });
        window.close();
        assert_eq!(shown, [new.clone()]);
        if !refuse_trash {
            assert_eq!(icon, "trash-full");
        }
        assert_eq!(selected, [new]);
    }

    #[test]
    fn only_the_drawn_icon_and_name_need_to_clear_trash() {
        let screen = Bounds::new(point(px(0.), px(0.)), size(px(1280.), px(800.)));
        let mut places = Places::default();
        let corner = trash_cell(screen, Spot::TopRight).origin;
        let left = point(px(80.), px(0.));
        let file = "Notes.txt";
        places.put(screen, vec![(file.into(), corner - left)], None, None);
        assert_eq!(shown(&places, screen, true, &[file])[0].1.origin, corner - left);

        let at = point(px(600.), px(308.));
        places.put(screen, vec![(file.into(), at)], None, None);
        places.put(screen, vec![(TRASH_KEY.into(), at + left)], None, None);
        let beside = shown(&places, screen, true, &[file]);
        assert_eq!(beside[0].1.origin, at);
        assert_eq!(beside[1].1.origin, at + left);
    }

    #[test]
    fn an_icon_over_trash_takes_the_nearest_free_cell_until_trash_moves() {
        let screen = Bounds::new(point(px(0.), px(0.)), size(px(1280.), px(800.)));
        let mut places = Places::default();
        let at = trash_cell(screen, Spot::TopRight).origin - point(px(24.), px(0.));
        places.put(screen, vec![("Notes.txt".into(), at)], None, None);
        let beside = point(px(1076.), px(612.));
        assert_eq!(shown(&places, screen, true, &["Notes.txt"])[0].1.origin, beside);
        places.icons.insert("Trips".into(), kept(beside));
        let blocked = shown(&places, screen, true, &["Notes.txt", "Trips"]);
        assert_eq!(blocked[0].1.origin, point(px(1172.), px(512.)));
        assert_eq!(blocked[1].1.origin, beside);
        places.icons.insert(TRASH_KEY.into(), kept(point(px(410.), px(360.))));
        assert_eq!(shown(&places, screen, true, &["Notes.txt"])[0].1.origin, at);
    }

    fn click(d: &mut Desktop, cx: &mut Cx<Desktop>, position: Point<Pixels>, click_count: usize) {
        d.press(&MouseDownEvent { position, click_count, button: MouseButton::Left, ..Default::default() }, cx);
        d.released(&MouseUpEvent { position, button: MouseButton::Left, ..Default::default() }, cx);
    }

    #[test]
    fn undo_new_folder_leaves_a_replacement_on_the_desktop() {
        desktop_test("undo_new_folder_leaves_a_replacement_on_the_desktop", &["Existing"], |window, heard| {
            olo_kit::proxy().send(window.clone());
            let create = || {
                on_desktop(window, |d, cx| {
                    d.command("new-folder", cx);
                    d.end_rename(false, cx);
                });
            };
            let undo = || {
                on_desktop(window, |d, cx| d.command("undo", cx));
                assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::JobFinished);
            };
            let path = desktop_dir().join("New Folder");
            create();
            assert!(path.is_dir());
            undo();
            assert!(!path.exists(), "the desktop's own folder can be undone");

            create();
            let saved = desktop_dir().join("Saved");
            std::fs::rename(&path, &saved).unwrap();
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("Notes"), "replacement").unwrap();
            undo();
            assert!(saved.is_dir());
            assert_eq!(std::fs::read(path.join("Notes")).unwrap(), b"replacement");
            let warnings = olo_kit::ask_windows_with(GUARD, |cx, found| {
                if cx.update_main_view(|_: &mut olo_kit::widgets::Alert, _| ()).is_some() {
                    let _ = found.send(());
                    cx.request_close();
                }
            });
            assert_eq!(warnings.len(), 1, "Tracker explains why it left the second folder alone");
            assert!(crate::shared().undo.lock().unwrap_or_else(|e| e.into_inner()).iter().all(|(_, enabled)| !enabled));
        });
    }

    #[test]
    fn a_new_folder_between_clicks_does_not_take_the_double_click() {
        desktop_test("a_new_folder_between_clicks_does_not_take_the_double_click", &["Photos"], |window, heard| {
            let change = new_folder("Albums");
            let at = on_desktop(window, move |d, cx| {
                let at = d.layouts.borrow()[0].icon.center();
                click(d, cx, at, 1);
                d.message(change, cx);
                at
            });
            olo_kit::lint::settle(window);
            on_desktop(window, move |d, cx| {
                click(d, cx, at, 2);
                assert_eq!(d.selected_paths(), [desktop_dir().join("Albums")]);
                // Only the next complete pair should open a folder.
                let photos = d.layouts.borrow()[1].icon.center();
                click(d, cx, photos, 1);
                click(d, cx, photos, 2);
            });
            assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::Open(desktop_dir().join("Photos")));
        });
    }

    #[test]
    fn a_click_before_repaint_hits_the_new_folder() {
        desktop_test("a_click_before_repaint_hits_the_new_folder", &["Photos"], |window, _| {
            let change = new_folder("Albums");
            on_desktop(window, move |d, cx| {
                let at = d.layouts.borrow()[0].icon.center();
                d.message(change, cx);
                click(d, cx, at, 1);
                assert_eq!(d.selected_paths(), [desktop_dir().join("Albums")]);
            });
        });
    }

    #[test]
    fn two_failed_renames_show_one_warning_at_a_time_and_retry_only_the_last_edit() {
        desktop_test("two_failed_renames_show_one_warning_at_a_time_and_retry_only_the_last_edit", &["Draft", "Taken", "Other"], |window, heard| {
            let held = crate::hosted_tests::hold_disk();
            olo_kit::proxy().send(window.clone());
            let submit = |name: &'static str| {
                on_desktop(window, move |d, cx| {
                    d.edit_name(&desktop_dir().join("Draft"), cx);
                    d.editing.as_ref().unwrap().field.update(cx, |f, cx| f.set_text(name, cx));
                    d.end_rename(true, cx);
                });
                held.recv_timeout(GUARD).expect("the rename started")
            };
            let dismiss = || {
                let warnings = olo_kit::ask_windows_with(GUARD, |cx, found| {
                    if cx.update_main_view(|_: &mut olo_kit::widgets::Alert, _| ()).is_some() {
                        let _ = found.send(cx.window_id());
                        cx.request_close();
                    }
                });
                assert_eq!(warnings.len(), 1);
                assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::WarningClosed);
                warnings[0]
            };
            #[derive(PartialEq, Eq, Clone, Copy)]
            enum Case {
                InOrder,
                Reversed,
                ChangedSelection,
                LaterEdit,
                Closed,
            }
            use Case::*;
            for case in [InOrder, Reversed, ChangedSelection, LaterEdit, Closed] {
                let mut attempts = [submit("Taken"), submit("Other")];
                if case == Reversed {
                    attempts.reverse();
                }
                for reply in attempts {
                    reply.send(()).unwrap();
                    assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::JobFinished);
                }
                if case == Closed {
                    window.close();
                } else {
                    on_desktop(window, move |d, cx| match case {
                        ChangedSelection => d.select_paths(&[desktop_dir().join("Taken")]),
                        LaterEdit => {
                            d.edit_name(&desktop_dir().join("Draft"), cx);
                            d.editing.as_ref().unwrap().field.update(cx, |f, cx| f.set_text("Pending", cx));
                        }
                        _ => {}
                    });
                }
                let first = dismiss();
                if case == Reversed {
                    on_desktop(window, |d, _| assert!(d.editing.is_none()));
                }
                assert_ne!(first, dismiss());
                if case == Closed {
                    break;
                }
                on_desktop(window, move |d, cx| {
                    match case {
                        ChangedSelection => {
                            assert_eq!(d.selected_paths(), [desktop_dir().join("Taken")]);
                            assert!(d.editing.is_none());
                        }
                        LaterEdit => assert_eq!(d.editing.as_ref().unwrap().text(cx), "Pending"),
                        _ => assert_eq!(d.editing.as_ref().unwrap().text(cx), "Other"),
                    }
                    d.end_rename(false, cx);
                });
            }
        });
    }

    #[test]
    fn a_late_return_of_focus_between_rename_alerts_never_submits_a_draft() {
        desktop_test("a_late_return_of_focus_between_rename_alerts_never_submits_a_draft", &["Draft", "Taken", "Other"], |window, heard| {
            let held = crate::hosted_tests::hold_disk();
            olo_kit::proxy().send(window.clone());
            let edit = |name: &'static str, submit| {
                on_desktop(window, move |d, cx| {
                    d.edit_name(&desktop_dir().join("Draft"), cx);
                    d.editing.as_ref().unwrap().field.update(cx, |f, cx| f.set_text(name, cx));
                    if submit {
                        d.end_rename(true, cx);
                    }
                });
            };
            let dismiss = || {
                // Only the desktop's looper is held. The warnings can
                // still close and hand the keyboard back to it.
                olo_kit::all_windows(|cx| {
                    if cx.update_main_view(|_: &mut olo_kit::widgets::Alert, _| ()).is_some() {
                        cx.request_close();
                    }
                });
                assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::WarningClosed);
            };
            for both_closed in [false, true] {
                edit("Taken", true);
                let first = held.recv_timeout(GUARD).unwrap();
                edit("Other", true);
                let second = held.recv_timeout(GUARD).unwrap();
                edit("Pending", false);
                for release in [first, second] {
                    release.send(()).unwrap();
                    assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::JobFinished);
                }
                if !both_closed {
                    on_desktop(window, |_, cx| cx.headless_active(false));
                    assert!(olo_kit::wait_for_display_input(GUARD));
                }

                // Queue real display notifications while this looper is
                // occupied. Deliver them during the second warning and,
                // on the next pass, after both warnings have closed.
                let (step, events) = std::sync::mpsc::channel();
                let (posted, ready) = std::sync::mpsc::channel();
                window.with(move |cx| {
                    posted.send(()).unwrap();
                    while let Ok(active) = events.recv_timeout(GUARD) {
                        cx.headless_active(active);
                        posted.send(()).unwrap();
                    }
                });
                ready.recv_timeout(GUARD).unwrap();
                let focus = |active| {
                    step.send(active).unwrap();
                    ready.recv_timeout(GUARD).unwrap();
                    assert!(olo_kit::wait_for_display_input(GUARD));
                };
                if both_closed {
                    focus(false);
                }
                dismiss();
                focus(true);
                focus(false);
                if both_closed {
                    dismiss();
                    focus(true);
                }
                drop(step);
                on_desktop(window, |d, cx| {
                    assert_eq!(d.editing.as_ref().unwrap().text(cx), "Pending");
                    assert!(!crate::HostedFolders::busy());
                });
                if !both_closed {
                    dismiss();
                    on_desktop(window, |d, cx| d.end_rename(false, cx));
                }
            }
            // The next ordinary switch still commits the changed name.
            on_desktop(window, |_, cx| cx.headless_active(false));
            held.recv_timeout(GUARD).expect("the actual switch submitted the draft").send(()).unwrap();
            assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::JobFinished);
            assert!(desktop_dir().join("Pending").is_dir());
            assert!(!desktop_dir().join("Draft").exists());
        });
    }

    #[test]
    fn a_rename_alert_leaves_a_later_desktop_name_open() {
        desktop_test("a_rename_alert_leaves_a_later_desktop_name_open", &["Draft", "Taken"], |window, heard| {
            let held = crate::hosted_tests::hold_disk();
            olo_kit::proxy().send(window.clone());
            on_desktop(window, |d, cx| {
                d.edit_name(&desktop_dir().join("Draft"), cx);
                d.editing.as_ref().unwrap().field.update(cx, |f, cx| f.set_text("Taken", cx));
                d.end_rename(true, cx);
            });
            let first = held.recv_timeout(GUARD).expect("the rename started");
            on_desktop(window, |d, cx| {
                d.edit_name(&desktop_dir().join("Draft"), cx);
                d.editing.as_ref().unwrap().field.update(cx, |f, cx| f.set_text("Partial", cx));
            });
            first.send(()).unwrap();
            assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::JobFinished);
            // The headless display leaves activation to the test.
            on_desktop(window, |d, cx| {
                d.window_activated(false, cx);
                assert_eq!(d.editing.as_ref().unwrap().text(cx), "Partial");
                // Returning to the desktop and leaving it again commits
                // normally, even with the earlier warning still open.
                d.window_activated(true, cx);
                d.window_activated(false, cx);
                assert!(d.editing.is_none());
            });
            held.recv_timeout(GUARD).expect("the second rename started").send(()).unwrap();
            assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::JobFinished);
            assert!(desktop_dir().join("Partial").is_dir());
            assert!(desktop_dir().join("Taken").is_dir());
            let warnings = olo_kit::ask_windows_with(GUARD, |cx, found| {
                if cx.update_main_view(|_: &mut olo_kit::widgets::Alert, _| ()).is_some() {
                    let _ = found.send(());
                    cx.request_close();
                }
            });
            assert_eq!(warnings.len(), 1);
        });
    }

    #[test]
    fn changing_otalk_after_return_never_switches_between_a_file_and_a_label() {
        use olo_xdg::experimental::set_otalk_enabled;

        desktop_test("changing_otalk_after_return_never_switches_between_a_file_and_a_label", &["Anchor"], |window, heard| {
            let disk = crate::hosted_tests::hold_disk();
            let apps = olo_xdg::user_data_home().unwrap().join("applications");
            std::fs::create_dir_all(&apps).unwrap();
            let text = "[Desktop Entry]\nType=Application\nName=Notebook\nExec=/bin/true\n";
            let name = "olo.otalk.notebook.desktop";
            std::fs::write(apps.join(name), text).unwrap();
            let path = desktop_dir().join(name);
            let moved = desktop_dir().join("Plans");
            olo_kit::proxy().send(window.clone());
            for (opened, applied) in [(true, false), (false, true), (true, true), (false, false)] {
                std::fs::write(&path, text).unwrap();
                set_otalk_enabled(opened);
                let entry = fs::entry_on_worker(&path).unwrap();
                on_desktop(window, move |d, cx| {
                    d.message(arrived(entry), cx);
                    d.edit_name(&desktop_dir().join(name), cx);
                    let rename = d.editing.as_ref().unwrap();
                    assert_eq!(rename.text(cx), if opened { "Notebook" } else { name });
                    rename.field.update(cx, |field, cx| field.set_text("Plans", cx));
                    d.end_rename(true, cx);
                });
                let release = disk.recv_timeout(GUARD).unwrap();
                set_otalk_enabled(applied);
                release.send(()).unwrap();
                assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::JobFinished);
                if opened != applied {
                    assert!(!moved.exists());
                    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
                    olo_kit::all_windows(|cx| {
                        if cx.update_main_view(|_: &mut olo_kit::widgets::Alert, _| ()).is_some() {
                            cx.request_close();
                        }
                    });
                    assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::WarningClosed);
                } else if opened {
                    assert!(!moved.exists());
                    assert_eq!(olo_xdg::launcher::read(&path).unwrap().name, "Plans");
                } else {
                    assert!(!path.exists());
                    assert_eq!(std::fs::read_to_string(&moved).unwrap(), text);
                }
            }
        });
    }

    #[test]
    fn accepting_an_unchanged_desktop_name_keeps_a_newer_launcher_label() {
        desktop_test("accepting_an_unchanged_desktop_name_keeps_a_newer_launcher_label", &["  First\nSecond  "], |window, heard| {
            let entry = |label: &str| format!("[Desktop Entry]\nType=Application\nName={label}\nExec=/bin/true notes\n");
            let apps = olo_xdg::user_data_home().unwrap().join("applications");
            std::fs::create_dir_all(&apps).unwrap();
            std::fs::write(apps.join("notes.desktop"), entry("Notes")).unwrap();
            let launcher = desktop_dir().join("shortcut.desktop");
            std::fs::write(&launcher, entry("Notes")).unwrap();
            let item = fs::entry_on_worker(&launcher).unwrap();
            let held = crate::hosted_tests::hold_disk();
            olo_kit::proxy().send(window.clone());
            on_desktop(window, move |d, cx| {
                d.edit_name(&desktop_dir().join("  First\nSecond  "), cx);
                assert_eq!(d.editing.as_ref().unwrap().field.read(cx).text(), "  First Second  ");
                d.leave_name(cx);
                assert!(!crate::HostedFolders::busy());
                d.message(arrived(item), cx);
                d.edit_name(&desktop_dir().join("shortcut.desktop"), cx);
                assert_eq!(d.editing.as_ref().unwrap().text(cx), "Notes");
            });
            // Another program changed the label while the field was open.
            std::fs::write(&launcher, entry("Updated")).unwrap();
            on_desktop(window, |d, cx| d.end_rename(true, cx));
            if crate::HostedFolders::busy() {
                held.recv_timeout(GUARD).unwrap().send(()).unwrap();
                assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::JobFinished);
            }
            assert_eq!(std::fs::read_to_string(launcher).unwrap(), entry("Updated"));
            assert!(desktop_dir().join("  First\nSecond  ").is_dir());
        });
    }

    #[test]
    fn a_long_desktop_name_stays_clear_of_the_next_icon() {
        use olo_kit::lint;

        const LONG: &str = "Kostenplanung zum Jahresabschluss mit den Korrekturen aus dem gemeinsamen Projekt im Dezember 2026";
        desktop_test("a_long_desktop_name_stays_clear_of_the_next_icon", &["Draft", "Notes"], |window, _| {
            let key = |key: &'static str| lint::drawn(window, move |cx| cx.headless_key(key)).recv_timeout(lint::DRAWN_GUARD).unwrap();
            // A clear row, then two hand-placed icons near the edge of the screen.
            for (x, neighbor) in [(410., 660.), (0., 58.)] {
                on_desktop(window, move |d, cx| {
                    d.places.icons.insert("Draft".into(), kept(point(px(x), px(94.))));
                    d.places.icons.insert("Notes".into(), kept(point(px(neighbor), px(94.))));
                    d.edit_name(&desktop_dir().join("Draft"), cx);
                    d.editing.as_mut().unwrap().retry(LONG.to_owned(), cx);
                });
                lint::settle(window);
                let click = lint::drawn(window, |cx| {
                    let nodes = cx.agent_nodes();
                    let field = nodes.iter().find(|n| n.role == "TextInput" && n.focused).unwrap();
                    let next = nodes.iter().find(|n| n.role == "ListItem" && n.name.as_ref().is_some_and(|s| s.as_str() == "Notes")).unwrap();
                    assert_eq!(field.value.as_ref().unwrap().as_str(), LONG);
                    assert!(!field.bounds.is_empty() && field.bounds.left() >= px(0.) && field.bounds.right() <= cx.viewport_size().width);
                    assert!(!field.bounds.intersects(&next.bounds));
                    // A click at the scrolled end should reach the last character.
                    cx.headless_click(point(field.bounds.right() - px(1.), field.bounds.center().y))
                });
                click.recv_timeout(lint::DRAWN_GUARD).unwrap();
                key("backspace");
                on_desktop(window, |d, cx| assert_eq!(d.editing.as_ref().unwrap().text(cx), LONG.strip_suffix('6').unwrap()));
                key("ctrl-z");
                on_desktop(window, |d, cx| assert_eq!(d.editing.as_ref().unwrap().text(cx), LONG));
                key("escape");
                on_desktop(window, |d, _| {
                    assert!(d.editing.is_none());
                    assert_eq!(d.selected_paths(), [desktop_dir().join("Draft")]);
                });
            }
        });
    }

    #[test]
    fn a_desktop_selection_follows_rename_undo_and_redo_until_another_click() {
        desktop_test("a_desktop_selection_follows_rename_undo_and_redo_until_another_click", &["Draft", "Photos"], |window, heard| {
            let held = crate::hosted_tests::hold_disk();
            olo_kit::proxy().send(window.clone());
            let start = |from: &'static str, to: &'static str| {
                on_desktop(window, move |d, cx| {
                    d.edit_name(&desktop_dir().join(from), cx);
                    d.editing.as_ref().unwrap().field.update(cx, |field, cx| field.set_text(to, cx));
                    d.end_rename(true, cx);
                });
                held.recv_timeout(GUARD).unwrap()
            };
            let finished = |name: &'static str, selected: &'static str| {
                assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::JobFinished);
                assert!(desktop_dir().join(name).is_dir());
                on_desktop(window, move |d, _| assert_eq!(d.selected_paths(), [desktop_dir().join(selected)]));
            };
            let release = start("Draft", "Reports");
            // The old row can disappear before the worker's reply.
            on_desktop(window, |d, cx| {
                let removed = watch::Change::Item { dir: desktop_dir(), path: desktop_dir().join("Draft"), entry: None };
                d.message(DesktopMsg::Changed(Arc::new(vec![removed])), cx);
                assert!(d.selected_paths().is_empty());
            });
            release.send(()).unwrap();
            finished("Reports", "Reports");
            on_desktop(window, |d, cx| d.command("undo", cx));
            finished("Draft", "Draft");
            on_desktop(window, |d, cx| d.command("redo", cx));
            finished("Reports", "Reports");
            let release = start("Reports", "Plans");
            olo_kit::lint::settle(window);
            on_desktop(window, |d, cx| {
                let i = d.index(&desktop_dir().join("Photos")).unwrap();
                let at = d.layouts.borrow()[i].icon.center();
                click(d, cx, at, 1);
            });
            release.send(()).unwrap();
            finished("Plans", "Photos");
            on_desktop(window, |d, cx| d.command("undo", cx));
            finished("Reports", "Photos");

            // Replace the destination after publication but before the
            // desktop can read it. The new occupant must stay unselected.
            let release = start("Reports", "Plans");
            let (resume, wait) = std::sync::mpsc::channel();
            window.with(move |_| {
                release.send(()).unwrap();
                wait.recv_timeout(GUARD).unwrap();
            });
            assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::JobFinished);
            let plans = desktop_dir().join("Plans");
            std::fs::rename(&plans, desktop_dir().join("Kept")).unwrap();
            std::fs::create_dir(plans).unwrap();
            resume.send(()).unwrap();
            on_desktop(window, |d, _| assert!(d.selected_paths().is_empty()));
        });
    }

    #[test]
    fn a_refused_desktop_name_waits_for_a_change_or_return() {
        desktop_test("a_refused_desktop_name_waits_for_a_change_or_return", &["Draft", "Taken"], |window, heard| {
            let held = crate::hosted_tests::hold_disk();
            let submit = || {
                on_desktop(window, |d, cx| {
                    d.edit_name(&desktop_dir().join("Draft"), cx);
                    d.editing.as_ref().unwrap().field.update(cx, |f, cx| f.set_text("  Taken  ", cx));
                    d.end_rename(true, cx);
                });
            };
            let refused = || {
                held.recv_timeout(GUARD).expect("the rename started").send(()).unwrap();
                let Request::Refused(path, typed, edit) = heard.recv_timeout(GUARD).unwrap() else { panic!("expected a name collision") };
                on_desktop(window, move |d, cx| d.message(DesktopMsg::EditNameAgain(path, typed, edit), cx));
            };
            submit();
            refused();
            on_desktop(window, |d, cx| {
                assert_eq!(d.editing.as_ref().unwrap().text(cx), "  Taken  ");
                click(d, cx, point(px(640.), px(400.)), 1);
                assert!(d.editing.is_none() && d.selected.is_empty());
                // A second request would be held on the worker.
                assert!(!crate::HostedFolders::busy());
            });
            submit();
            refused();
            on_desktop(window, |d, cx| d.editing.as_ref().unwrap().field.update(cx, |_, cx| cx.emit(TextFieldEvent::Entered)));
            refused();
            olo_kit::proxy().send(window.clone());
            on_desktop(window, |d, cx| {
                d.editing.as_ref().unwrap().field.update(cx, |f, cx| f.set_text("Final", cx));
                click(d, cx, point(px(640.), px(400.)), 1);
            });
            held.recv_timeout(GUARD).expect("the corrected name reached the disk").send(()).unwrap();
            assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::JobFinished);
            assert!(desktop_dir().join("Final").is_dir());
            assert!(desktop_dir().join("Taken").is_dir());
        });
    }

    #[test]
    fn a_refused_desktop_name_returns_only_to_the_same_selected_item() {
        desktop_test("a_refused_desktop_name_returns_only_to_the_same_selected_item", &["Draft", "Taken"], |window, heard| {
            for case in 0..4 {
                on_desktop(window, |d, cx| {
                    d.edit_name(&desktop_dir().join("Draft"), cx);
                    d.editing.as_ref().unwrap().field.update(cx, |field, cx| field.set_text("Taken", cx));
                    d.end_rename(true, cx);
                });
                let Request::Refused(path, typed, edit) = heard.recv_timeout(GUARD).unwrap() else { panic!("expected a refused rename") };
                on_desktop(window, move |d, cx| {
                    let other = desktop_dir().join("Taken");
                    match case {
                        0 => {}
                        1 => {
                            d.select_paths(std::slice::from_ref(&other));
                            d.select_paths(std::slice::from_ref(&path));
                        }
                        2 => d.edit_name(&other, cx),
                        _ => {
                            fs::rename_new(&path, &desktop_dir().join("Previous")).unwrap();
                            std::fs::create_dir(&path).unwrap();
                            d.reload();
                        }
                    }
                    d.message(DesktopMsg::EditNameAgain(path.clone(), typed, edit), cx);
                    match case {
                        0 => {
                            let field = d.editing.as_ref().unwrap();
                            assert_eq!(field.path, path);
                            assert_eq!(field.text(cx), "Taken");
                        }
                        2 => assert_eq!(d.editing.as_ref().unwrap().path, other),
                        _ => assert!(d.editing.is_none()),
                    }
                    d.end_rename(false, cx);
                });
            }
        });
    }

    #[test]
    fn a_drag_keeps_the_grab_point_when_a_new_folder_moves_the_selection() {
        desktop_test("a_drag_keeps_the_grab_point_when_a_new_folder_moves_the_selection", &["Photos", "Trips", "Work"], |window, _| {
            let change = new_folder("Albums");
            let at = on_desktop(window, move |d, cx| {
                let position = d.layouts.borrow()[0].icon.center();
                d.select_paths(&["Photos", "Trips", "Work"].map(|n| desktop_dir().join(n)));
                d.press(&MouseDownEvent { position, button: MouseButton::Left, ..Default::default() }, cx);
                d.message(change, cx);
                let removed = watch::Change::Item { dir: desktop_dir(), path: desktop_dir().join("Work"), entry: None };
                d.message(DesktopMsg::Changed(Arc::new(vec![removed])), cx);
                position
            });
            olo_kit::lint::settle(window);
            on_desktop(window, move |d, cx| {
                let position = at - point(px(96.), px(0.));
                d.moved(&MouseMoveEvent { position, pressed_button: Some(MouseButton::Left), ..Default::default() }, cx);
                let drag = d.dragging.clone();
                for snap in [false, true] {
                    d.dragging = drag.clone();
                    let moved = d.place_dragged(position, snap);
                    assert_eq!(moved.len(), 2);
                    assert_eq!(d.places.icons["Photos"], kept(cell_at(1, 0)));
                    assert_eq!(d.places.icons["Trips"], kept(cell_at(1, 1)));
                    d.put_places(&moved);
                }
            });
        });
    }

    #[test]
    fn a_rescan_drops_a_missing_drag_member_even_if_its_name_returns() {
        desktop_test("a_rescan_drops_a_missing_drag_member_even_if_its_name_returns", &["A", "B"], |window, heard| {
            let a = desktop_dir().join("A");
            let b = desktop_dir().join("B");
            let at = on_desktop(window, |d, cx| {
                let position = d.layouts.borrow()[0].icon.center();
                d.select_paths(&["A", "B"].map(|name| desktop_dir().join(name)));
                d.press(&MouseDownEvent { position, button: MouseButton::Left, ..Default::default() }, cx);
                position
            });
            std::fs::rename(&b, fs::home().join("Old B")).unwrap();
            let selected = on_desktop(window, |d, cx| {
                d.message(DesktopMsg::Changed(Arc::new(vec![watch::Change::Rescan(desktop_dir())])), cx);
                d.selected_paths()
            });
            assert_eq!(selected, std::slice::from_ref(&a));
            let replacement = new_folder("B");
            std::fs::write(b.join("note"), "new").unwrap();
            on_desktop(window, move |d, cx| d.message(replacement, cx));
            olo_kit::lint::settle(window);
            let icons = on_desktop(window, move |d, cx| {
                assert_eq!(d.selected_paths(), [desktop_dir().join("A")]);
                d.moved(&MouseMoveEvent { position: at - point(px(20.), px(0.)), pressed_button: Some(MouseButton::Left), ..Default::default() }, cx);
                d.dragging.as_ref().unwrap().1.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>()
            });
            let Request::Drag(paths) = heard.recv_timeout(GUARD).unwrap() else { panic!("expected a drag") };
            let (mime, data) = items::offered(&paths, false).types.into_iter().find(|(mime, _)| mime == "text/uri-list").unwrap();
            on_desktop(window, move |d, cx| {
                let position = d.layouts.borrow().last().unwrap().icon.center();
                d.dropped(Dropped { target: DropTarget::Trash.name(), mime, data: data.to_vec(), types: vec![], action: DragAction::Move, from_us: true, position }, cx);
            });
            let Request::Trash(sources) = heard.recv_timeout(GUARD).unwrap() else { panic!("expected a Trash request") };
            assert_eq!(sources, std::slice::from_ref(&a));
            assert_eq!(paths, sources);
            assert_eq!(icons, ["A"]);
            let (tx, rx) = std::sync::mpsc::channel();
            crate::ops::start(1, crate::ops::Kind::Trash, sources, None, Vec::new(), move |result| tx.send(result).unwrap());
            assert_eq!(rx.recv_timeout(GUARD).unwrap().error, None);
            assert!(!a.exists());
            assert_eq!(std::fs::read_to_string(b.join("note")).unwrap(), "new");
        });
    }

    #[test]
    fn a_blocked_member_of_a_snapped_group_keeps_its_cell_through_undo_and_redo() {
        desktop_test("a_blocked_member_of_a_snapped_group_keeps_its_cell_through_undo_and_redo", &["A", "B", "C", "D", "E", "F", "G"], |window, _| {
            on_desktop(window, |d, cx| {
                // Include the startup disk and Home, but no other mounts.
                d.reload();
                d.items.retain(|it| it.entry.path == Path::new("/") || it.entry.path == fs::home() || it.entry.path.parent() == Some(&desktop_dir()));
                d.places.icons.insert("G".into(), kept(cell_at(2, 0)));
                let before = d.places.icons.clone();
                let pair = |d: &Desktop| {
                    let cells = d.cells(deskbar());
                    ["A", "F"].map(|name| cells[d.index(&desktop_dir().join(name)).unwrap()].origin)
                };
                let start = [cell_at(0, 2), cell_at(1, 0)];
                let finish = [cell_at(1, 2), cell_at(1, 0)];
                assert_eq!(pair(d), start);
                let at = start[0] + point(px(48.), px(30.));
                let to = at - point(px(92.), px(0.));
                d.select_paths(&["A", "F"].map(|name| desktop_dir().join(name)));
                d.press(&MouseDownEvent { position: at, button: MouseButton::Left, ..Default::default() }, cx);
                d.moved(&MouseMoveEvent { position: to, pressed_button: Some(MouseButton::Left), ..Default::default() }, cx);
                let drag = d.dragging.clone();
                let moved = d.place_dragged(to, true);
                assert_eq!(pair(d), finish);
                assert_eq!(moved, [("A".into(), None, Some(kept(finish[0]))), ("F".into(), None, Some(kept(finish[1])))]);
                let after = d.places.icons.clone();

                d.put_places(&moved);
                assert_eq!(d.places.icons, before);
                assert_eq!(pair(d), start);
                // A nudge that leaves the whole group in place must not pin either icon.
                d.dragging = drag.clone();
                assert!(d.place_dragged(at - point(px(10.), px(0.)), true).is_empty());
                assert_eq!(d.places.icons, before);
                let undo::Change::Placed(redo) = undo::Change::swapped(&moved) else { unreachable!() };
                d.put_places(&redo);
                assert_eq!(d.places.icons, after);
                assert_eq!(pair(d), finish);

                // If G blocks A instead, moving F leaves A in its automatic cell.
                d.put_places(&moved);
                d.places.icons.insert("G".into(), kept(cell_at(1, 2)));
                d.dragging = drag;
                let moved = d.place_dragged(to, true);
                assert_eq!(pair(d), [start[0], cell_at(2, 0)]);
                assert_eq!(moved, [("F".into(), None, Some(kept(cell_at(2, 0))))]);
                assert!(!d.places.icons.contains_key("A"));
            });
        });
    }

    #[test]
    fn a_group_drop_rechecks_the_grid_after_pinning_a_displaced_icon() {
        desktop_test("a_group_drop_rechecks_the_grid_after_pinning_a_displaced_icon", &[], |window, _| {
            let files = ["A", "B", "C"].map(|name| desktop_dir().join(name));
            std::fs::create_dir_all(desktop_dir()).unwrap();
            for file in &files {
                std::fs::write(file, "").unwrap();
            }
            on_desktop(window, move |d, cx| {
                set_deskbar(Spot::Top, false);
                d.reload();
                d.items.retain(|it| it.entry.path == Path::new("/") || it.entry.path == fs::home() || files.contains(&it.entry.path));
                d.places.icons = BTreeMap::from([("A".into(), [108., 12.]), ("C".into(), [108., 112.])]);
                let before = d.places.icons.clone();
                let origins = |d: &Desktop| {
                    let cells = d.cells(deskbar());
                    files.each_ref().map(|path| cells[d.index(path).unwrap()].origin)
                };
                // Deskbar covers A. Snapping C frees the top cell for A.
                // Keeping A in its assigned cell then opens the top cell for the grid.
                let start = [point(px(1076.), px(42.)), point(px(1172.), px(442.)), point(px(1172.), px(112.))];
                let finish = [start[0], start[1], point(px(1172.), px(142.))];
                assert_eq!(origins(d), start);
                d.select_paths(&files);
                let at = start[1] + point(px(48.), px(30.));
                let to = at - point(px(10.), px(0.));
                d.press(&MouseDownEvent { position: at, button: MouseButton::Left, ..Default::default() }, cx);
                d.moved(&MouseMoveEvent { position: to, pressed_button: Some(MouseButton::Left), ..Default::default() }, cx);
                let moved = d.place_dragged(to, true);
                assert_eq!(origins(d), finish);
                assert_eq!(moved.len(), 3);
                let after = BTreeMap::from([("A".into(), kept(finish[0])), ("B".into(), kept(finish[1])), ("C".into(), kept(finish[2]))]);
                assert_eq!(d.places.icons, after);

                d.put_places(&moved);
                assert_eq!(d.places.icons, before);
                assert_eq!(origins(d), start);
                let undo::Change::Placed(redo) = undo::Change::swapped(&moved) else { unreachable!() };
                d.put_places(&redo);
                assert_eq!(d.places.icons, after);
                assert_eq!(origins(d), finish);
            });
        });
    }

    #[test]
    fn a_drop_can_reclaim_an_automatic_icons_vacated_cell() {
        desktop_test("a_drop_can_reclaim_an_automatic_icons_vacated_cell", &["Albums", "Photos"], |window, _| {
            on_desktop(window, |d, cx| {
                let at = cell_at(0, 1);
                d.dragging = Some((at, vec![("Photos".into(), at)]));
                let removed = watch::Change::Item { dir: desktop_dir(), path: desktop_dir().join("Albums"), entry: None };
                d.message(DesktopMsg::Changed(Arc::new(vec![removed])), cx);
                let moved = d.place_dragged(at + point(px(10.), px(0.)), true);
                assert_eq!(moved, [("Photos".into(), None, Some(kept(at)))]);
            });
        });
    }

    #[test]
    fn a_double_click_opens_the_folder_pressed_before_an_insertion() {
        desktop_test("a_double_click_opens_the_folder_pressed_before_an_insertion", &["Photos"], |window, heard| {
            let change = new_folder("Albums");
            on_desktop(window, move |d, cx| {
                let position = d.layouts.borrow()[0].icon.center();
                click(d, cx, position, 1);
                d.press(&MouseDownEvent { position, click_count: 2, button: MouseButton::Left, ..Default::default() }, cx);
                d.message(change, cx);
                d.released(&MouseUpEvent { position, button: MouseButton::Left, ..Default::default() }, cx);
            });
            assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::Open(desktop_dir().join("Photos")));
        });
    }

    #[test]
    fn a_launcher_sorting_ahead_does_not_take_the_selection() {
        desktop_test("a_launcher_sorting_ahead_does_not_take_the_selection", &[], |window, _| {
            let path = desktop_dir().join("Clock.desktop");
            std::fs::write(&path, "[Desktop Entry]\nType=Application\nName=Clock\nExec=clock\n").unwrap();
            let mut entry = fs::entry_on_worker(&path).unwrap();
            let notes = desktop_dir().join("Notes");
            std::fs::write(&notes, "").unwrap();
            let other = fs::entry(&notes).unwrap();
            Arc::make_mut(entry.launcher.as_mut().unwrap()).label = "World Clock".into();
            let first = arrived(entry.clone());
            Arc::make_mut(entry.launcher.as_mut().unwrap()).label = "Clock".into();
            on_desktop(window, move |d, cx| {
                d.message(first, cx);
                d.message(arrived(other), cx);
                d.select_paths(&[notes]);
            });
            olo_kit::lint::settle(window);
            let selected = on_desktop(window, move |d, cx| {
                let position = d.layouts.borrow()[0].icon.center();
                d.press(&MouseDownEvent { position, button: MouseButton::Left, ..Default::default() }, cx);
                d.message(arrived(entry), cx);
                d.released(&MouseUpEvent { position, button: MouseButton::Left, ..Default::default() }, cx);
                d.selected_paths()
            });
            assert_eq!(selected, [desktop_dir().join("Notes")]);
        });
    }

    #[test]
    fn a_selection_band_keeps_its_original_folders() {
        desktop_test("a_selection_band_keeps_its_original_folders", &["Photos"], |window, _| {
            let change = new_folder("Albums");
            on_desktop(window, move |d, cx| {
                d.select_paths(&[desktop_dir().join("Photos")]);
                let mut down = MouseDownEvent { position: point(px(10.), px(10.)), button: MouseButton::Left, ..Default::default() };
                down.modifiers.shift = true;
                d.press(&down, cx);
                d.message(change, cx);
            });
            olo_kit::lint::settle(window);
            let selected = on_desktop(window, |d, cx| {
                d.moved(&MouseMoveEvent { position: point(px(50.), px(50.)), pressed_button: Some(MouseButton::Left), ..Default::default() }, cx);
                d.selected_paths()
            });
            assert_eq!(selected, [desktop_dir().join("Photos")]);
            on_desktop(window, |d, cx| {
                let photos = desktop_dir().join("Photos");
                std::fs::rename(&photos, fs::home().join("Original")).unwrap();
                d.message(DesktopMsg::Changed(Arc::new(vec![watch::Change::Item { dir: desktop_dir(), path: photos, entry: None }])), cx);
                d.message(new_folder("Photos"), cx);
            });
            olo_kit::lint::settle(window);
            let selected = on_desktop(window, |d, cx| {
                d.moved(&MouseMoveEvent { position: point(px(60.), px(60.)), pressed_button: Some(MouseButton::Left), ..Default::default() }, cx);
                d.selected_paths()
            });
            assert!(selected.is_empty(), "A new folder inherited a band selection: {selected:?}");
        });
    }

    #[test]
    fn a_stationary_drag_opens_its_folder_only_once_across_unrelated_changes() {
        desktop_test("a_stationary_drag_opens_its_folder_only_once_across_unrelated_changes", &["Photos"], |window, heard| {
            let at = on_desktop(window, |d, _| d.layouts.borrow()[0].icon.center());
            let offer = DropOffer { types: vec!["text/uri-list".into()], copy: true, ..Default::default() };
            on_desktop(window, move |_, cx| cx.headless_drop(olo_kit::FileDropEvent::Offered { position: at, offer })).recv_timeout(GUARD).unwrap();
            assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::Open(desktop_dir().join("Photos")));
            let change = new_folder("Trips");
            on_desktop(window, move |d, cx| d.message(change, cx));
            olo_kit::lint::settle(window);
            assert_eq!(heard.recv_timeout(items::SPRING + Duration::from_millis(250)), Err(std::sync::mpsc::RecvTimeoutError::Timeout));
        });
    }

    #[test]
    fn a_stationary_drag_follows_the_folder_now_under_the_pointer() {
        desktop_test("a_stationary_drag_follows_the_folder_now_under_the_pointer", &["Photos"], |window, heard| {
            let at = on_desktop(window, |d, _| d.layouts.borrow()[0].icon.center());
            let offer = DropOffer { types: vec!["text/uri-list".into()], copy: true, ..Default::default() };
            on_desktop(window, move |_, cx| cx.headless_drop(olo_kit::FileDropEvent::Offered { position: at, offer })).recv_timeout(GUARD).unwrap();
            let change = new_folder("Albums");
            let cleared = on_desktop(window, move |d, cx| {
                assert!(d.drop_on.is_some());
                d.message(change, cx);
                d.drop_on.is_none()
            });
            olo_kit::lint::settle(window);
            let resting = on_desktop(window, move |d, cx| {
                let resting = d.drop_on.is_some() && !d.spring.rest(Some(&desktop_dir().join("Albums")));
                d.drop_over(None, at, cx);
                // The display can still send the previous acceptance.
                for name in ["Photos", "Albums"] {
                    d.dropped(
                        Dropped {
                            target: DropTarget::Folder(desktop_dir().join(name)).name(),
                            mime: "text/uri-list".into(),
                            data: b"file:///report.txt\r\n".to_vec(),
                            types: vec![],
                            action: DragAction::Copy,
                            from_us: false,
                            position: at,
                        },
                        cx,
                    );
                }
                resting
            });
            let dest = loop {
                if let Request::DropInto(path) = heard.recv_timeout(GUARD).unwrap() {
                    break path;
                }
            };
            assert_eq!((cleared, resting, dest), (true, true, desktop_dir().join("Albums")));
        });
    }

    #[test]
    fn clean_up_uses_the_new_panel_and_keeps_trash_after_an_insertion() {
        desktop_test("clean_up_uses_the_new_panel_and_keeps_trash_after_an_insertion", &["Photos"], |window, _| {
            let change = new_folder("Albums");
            on_desktop(window, move |d, cx| {
                d.places.icons.insert("Photos".into(), kept(point(px(112.), px(158.))));
                d.places.icons.insert(TRASH_KEY.into(), kept(point(px(500.), px(410.))));
                d.message(change, cx);
                d.screen.size.width = px(1440.);
                let mut free = d.screen;
                free.origin.y += px(30.);
                free.size.height -= px(30.);
                d.area.free = Some(free);
                let moved = d.clean_up();
                assert_eq!(moved.len(), 2, "{moved:?}");
                assert_eq!(d.places.icons["Photos"], [192. + EDGE + 10. * ICON_CELL.0, EDGE + 130.]);
                assert_eq!(d.places.icons[TRASH_KEY], [192. + EDGE + 6. * ICON_CELL.0, EDGE + 430.]);
                assert!(d.clean_up().is_empty());
            });
        });
    }

    #[test]
    fn a_drop_uses_the_live_grid_before_the_next_frame() {
        desktop_test("a_drop_uses_the_live_grid_before_the_next_frame", &["Photos"], |window, _| {
            let change = new_folder("Albums");
            on_desktop(window, move |d, cx| {
                d.message(change, cx);
                set_deskbar(Spot::Top, false);
                d.screen.size.width = px(1440.);
                d.area.free = None;
                d.places.snap_to_grid = true;
                let room = free_part(d.screen, None, Spot::Top);
                let (rows, _) = grid_size(room);
                let taken = grid_slot(1, room);
                // The next column is 96 points away, the next row 100.
                let beside = grid_slot(rows + 1, room);
                d.place_new(&["Notes".into()], taken.center());
                assert_eq!(d.places.icons["Notes"], Places::offset(d.screen, beside.origin));
                d.message(new_folder("Notes"), cx);
                // Ten points farther down, the closest free cell is below Notes.
                d.dragging = Some((taken.origin, vec![("Photos".into(), taken.origin)]));
                d.place_dragged(beside.origin + point(px(0.), px(10.)), true);
                assert_eq!(d.places.icons["Photos"], Places::offset(d.screen, grid_slot(rows + 2, room).origin));
                d.screen = Bounds::default();
                d.place_new(&["No screen".into()], taken.center());
                assert!(!d.places.icons.contains_key("No screen"));
            });
        });
    }

    #[test]
    fn nudging_an_automatic_icon_back_to_its_cell_preserves_redo() {
        desktop_test("nudging_an_automatic_icon_back_to_its_cell_preserves_redo", &["Photos"], |window, _| {
            on_desktop(window, |d, _| {
                let at = grid_slot(0, room(d.screen, Spot::TopRight, false)).origin;
                d.dragging = Some((at, vec![("Photos".into(), at)]));
                let moved = d.place_dragged(at + point(px(10.), px(0.)), true);
                assert!(moved.is_empty(), "{moved:?}");
                assert!(d.places.icons.is_empty());
                assert!(!d.menu(None, true).find_action("clean-up-all").unwrap().enabled);
                d.places.snap_to_grid = true;
                d.place_new(&["New".into()], at + point(px(10.), px(0.)));
                assert!(d.places.icons.contains_key("New"));
            });
        });
    }

    #[test]
    fn desktop_names_with_distinct_bytes_keep_their_own_positions() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let paths = || [b"file\xff".as_slice(), b"file\xfe", "file�".as_bytes(), b"old\xff"].map(|name| desktop_dir().join(OsStr::from_bytes(name)));
        desktop_test_with(
            "desktop_names_with_distinct_bytes_keep_their_own_positions",
            move || {
                for path in paths() {
                    std::fs::create_dir_all(path).unwrap();
                }
                std::fs::create_dir_all(places_path().parent().unwrap()).unwrap();
                std::fs::write(places_path(), r#"{"icons":{"file�":[350,400],"old�":[650,400]}}"#).unwrap();
            },
            move |window, _| {
                on_desktop(window, move |d, _| {
                    let origins = |d: &Desktop| {
                        let cells = d.cells(deskbar());
                        paths().map(|path| cells[d.index(&path).unwrap()].origin)
                    };
                    let before = origins(d);
                    let kept = [point(px(930.), px(400.)), point(px(630.), px(400.))];
                    assert_eq!(before[2..], kept);
                    let slots = [cell_at(4, 2), cell_at(6, 2)].map(|p| Bounds::new(p, size(px(ICON_CELL.0), px(ICON_CELL.1))));
                    d.place_outputs(paths().into_iter().take(2), slots.to_vec());
                    d.places = serde_json::from_str(&serde_json::to_string(&d.places).unwrap()).unwrap();
                    assert_eq!(origins(d), [slots[0].origin, slots[1].origin, kept[0], kept[1]]);
                });
            },
        );
    }

    #[test]
    fn a_desktop_folder_named_trash_has_its_own_place_through_undo() {
        desktop_test("a_desktop_folder_named_trash_has_its_own_place_through_undo", &["Trash"], |window, _| {
            on_desktop(window, |d, _| {
                let folder = desktop_dir().join("Trash");
                let key = folder.to_string_lossy().into_owned();
                d.places.icons.insert(TRASH_KEY.into(), kept(point(px(515.), px(409.))));
                d.place_new(&["Trash".into()], point(px(125.), px(112.)));
                let before = d.places.icons.clone();
                assert_eq!(before[TRASH_KEY], kept(point(px(515.), px(409.))));
                assert_eq!(before[&key], kept(point(px(77.), px(62.))));
                let first = d.clean_up();
                assert_eq!(first.len(), 2);
                assert!(d.clean_up().is_empty());
                assert_ne!(d.places.icons[&key], d.places.icons[TRASH_KEY]);
                d.put_places(&first);
                assert_eq!(d.places.icons, before);
                let other = desktop_dir().join("Bin");
                d.renamed(&folder, &other);
                assert_eq!(d.places.icons["Bin"], before[&key]);
                d.renamed(&other, &folder);
                assert_eq!(d.places.icons, before);
                let all = d.clean_up_all();
                assert_eq!(all.len(), 2);
                d.put_places(&all);
                assert_eq!(d.places.icons, before);
            });
        });
    }

    #[test]
    fn opening_deskbar_only_displaces_its_two_columns() {
        let screen = Bounds::new(point(px(0.), px(0.)), size(px(1280.), px(800.)));
        let folded = Grid::new(screen, Some(screen), Spot::TopRight, true);
        let open = Grid::new(screen, Some(screen), Spot::TopRight, false);
        let rows = grid_size(screen).0;
        let mut places = Places::default();
        for (col, name) in ["A", "B", "C", "D"].iter().enumerate() {
            let cell = folded.cells[col * rows + col];
            let at = cell.origin + point(px(7.), px(3.));
            let snapped = folded.nearest_free(&[], &[(at, false)])[0].unwrap();
            places.icons.insert(name.to_string(), kept(snapped.origin));
        }
        let visible = shown(&places, screen, false, &["A", "B", "C", "D"]);
        let changes = places.tidied(screen, &open, &visible);
        assert_eq!(changes.iter().map(|(k, ..)| k.as_str()).collect::<Vec<_>>(), ["A", "B"]);
        assert_eq!(folded.cells[2 * rows..], open.cells);
    }

    #[test]
    fn only_top_right_can_give_back_its_columns() {
        let screen = Bounds::new(point(px(0.), px(0.)), size(px(1280.), px(800.)));
        for spot in [Spot::BottomRight, Spot::TopLeft, Spot::BottomLeft] {
            let open = room(screen, spot, false);
            assert_eq!(room(screen, spot, true), open);
            assert_eq!(screen.size.width - open.size.width, px(if spot.is_left() { 172. } else { 192. }));
        }
    }

    #[test]
    fn a_folded_grid_respects_the_margin_above_trash_with_a_panel() {
        let screen = Bounds::new(point(px(0.), px(0.)), size(px(1280.), px(852.)));
        let paths = [desktop_dir().join("Notes"), fs::trash_files()];
        for overlap in [0., 2., 4., 5.] {
            let mut free = screen;
            free.size.height -= px(28. + overlap);
            let grid = Grid::new(screen, Some(free), Spot::TopRight, true);
            let above = grid.cells[6];
            assert_eq!(above.bottom() - grid.corner.top(), px(overlap));
            let mut places = Places::default();
            places.icons.insert("Notes".into(), Places::offset(screen, above.origin));
            let cells = places.cells(screen, Some(free), Spot::TopRight, true, paths.iter().map(PathBuf::as_path).map(test_icon));
            let snapped = grid.nearest_free(&[grid.corner], &[(above.origin, false)])[0];
            assert_eq!(snapped == Some(above), overlap <= 4.);
            assert_eq!(cells[0], above, "overlap {overlap}");
            assert_eq!(cells[1], grid.corner);
        }
    }

    #[test]
    fn a_smaller_screen_moves_an_icon_clear_of_trash_until_it_fits_again() {
        let large = Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1200.)));
        let small = Bounds::new(point(px(0.), px(0.)), size(px(1280.), px(1024.)));
        let grid = Grid::new(large, Some(large), Spot::TopRight, true);
        let at = grid.cells[9].origin;
        let mut places = Places::default();
        places.icons.insert("Notes".into(), Places::offset(large, at));
        let before = shown(&places, large, true, &["Notes"]);
        assert_eq!(before[0].1.origin, at);
        let during = shown(&places, small, true, &["Notes"]);
        assert_eq!(during[1].1, trash_cell(small, Spot::TopRight));
        assert!(!during[0].1.intersects(&during[1].1));
        assert_eq!(during[0].1.origin, point(px(1076.), px(912.)));
        assert_eq!(shown(&places, large, true, &["Notes"]), before);
    }

    #[test]
    fn a_fold_before_redraw_moves_the_automatic_icon_before_a_drop() {
        desktop_test("a_fold_before_redraw_moves_the_automatic_icon_before_a_drop", &["Photos"], |window, _| {
            on_desktop(window, |d, _| {
                set_deskbar(Spot::TopRight, true);
                let first = grid_slot(0, d.screen);
                let beside = grid_slot(grid_size(d.screen).0, d.screen);
                d.places.snap_to_grid = true;
                d.place_new(&["Notes".into()], first.center());
                assert_eq!(d.places.icons["Notes"], kept(beside.origin));
            });
        });
    }

    #[test]
    fn a_fold_refreshes_the_folder_under_a_stationary_drag() {
        desktop_test("a_fold_refreshes_the_folder_under_a_stationary_drag", &["Photos"], |window, _| {
            let offer = DropOffer { types: vec!["text/uri-list".into()], copy: true, ..Default::default() };
            on_desktop(window, move |d, cx| {
                let position = grid_slot(0, d.screen).origin + point(px(48.), px(30.));
                cx.headless_drop(olo_kit::FileDropEvent::Offered { position, offer })
            })
            .recv_timeout(GUARD)
            .unwrap();
            for folded in [true, false] {
                on_desktop(window, move |_, cx| {
                    set_deskbar(Spot::TopRight, folded);
                    cx.invalidate();
                });
                olo_kit::lint::settle(window);
                on_desktop(window, move |d, _| {
                    assert_eq!(d.drop_on.is_some(), folded);
                    assert_eq!(d.spring.rest(Some(&desktop_dir().join("Photos"))), !folded);
                });
            }
        });
    }

    #[test]
    fn a_moved_trash_has_the_same_margin_without_a_panel() {
        let screen = Bounds::new(point(px(0.), px(0.)), size(px(1680.), px(1050.)));
        let grid = Grid::new(screen, Some(screen), Spot::TopRight, false);
        let cell = grid.cells[32];
        let stays = [0., 2., 4., 5.].map(|overlap| {
            let trash = Bounds::new(point(cell.right() - px(overlap), cell.top()), cell.size);
            let mut places = Places::default();
            places.icons.insert(TRASH_KEY.into(), Places::offset(screen, trash.origin));
            places.icons.insert("Notes".into(), Places::offset(screen, cell.origin));
            let visible = shown(&places, screen, false, &["Notes"]);
            assert_eq!(visible[1].1, trash);
            let snapped = grid.nearest_free(&[trash], &[(cell.origin, false)])[0];
            (snapped == Some(cell), visible[0].1 == cell)
        });
        assert_eq!(stays, [(true, true), (true, true), (true, true), (false, true)]);
    }

    #[test]
    fn a_bottom_surface_only_moves_the_icons_it_covers_until_it_leaves() {
        desktop_test("a_bottom_surface_only_moves_the_icons_it_covers_until_it_leaves", &["A", "B", "C"], |window, _| {
            on_desktop(window, |d, _| {
                let bar = (Spot::TopRight, false);
                d.places.icons.insert("C".into(), [600., 300.]);
                let before = d.cells(bar);
                let corner = Bounds::new(d.screen.bottom_right() - point(px(200.), px(150.)), size(px(200.), px(150.)));
                d.area.exclusions = vec![corner];
                let with_clock = d.cells(bar);
                assert!(!with_clock[3].intersects(&corner));
                assert_eq!(with_clock[..3], before[..3]);

                d.area.exclusions = vec![before[0], before[2]];
                let moved = d.cells(bar);
                for (i, cell) in moved.iter().enumerate() {
                    assert!(!d.area.exclusions.iter().any(|r| r.intersects(cell)));
                    assert!(moved[..i].iter().all(|c| !c.intersects(cell)));
                }
                assert_eq!(moved[1], before[1]);
                assert_eq!(moved[3], before[3]);
                assert!(d.clean_up().is_empty(), "Clean Up saved a temporary position");
                d.area.exclusions.clear();
                assert_eq!(d.cells(bar), before);
                assert_eq!(d.places.icons["C"], [600., 300.]);
            });
        });
    }

    #[test]
    fn dropping_a_group_at_the_right_edge_keeps_each_icon_reachable() {
        desktop_test("dropping_a_group_at_the_right_edge_keeps_each_icon_reachable", &[], |window, _| {
            on_desktop(window, |d, cx| {
                let at = point(d.screen.right() - px(1.), d.screen.center().y);
                d.place_new(&["A", "B", "C", "D", "E"].map(String::from), at);
                for name in ["A", "B", "C", "D", "E"] {
                    d.message(new_folder(name), cx);
                }
                let cells = d.cells(deskbar());
                assert_eq!(cells[0].top(), cells[2].top());
                assert_eq!(cells[0].left(), cells[3].left());
                assert_eq!(cells[0].bottom(), cells[3].top());
                for (i, cell) in cells.iter().enumerate() {
                    assert_eq!(cell.intersect(&d.screen), *cell);
                    assert!(cells[..i].iter().all(|other| !cell.intersects(other)), "{cells:?}");
                }
            });
        });
    }

    #[test]
    fn a_drop_does_not_claim_an_existing_name_before_the_copy_finishes() {
        desktop_test("a_drop_does_not_claim_an_existing_name_before_the_copy_finishes", &[], |window, heard| {
            olo_kit::proxy().send(window.clone());
            let source = fs::home().join("report.txt");
            let existing = desktop_dir().join("report.txt");
            std::fs::write(&source, "copy").unwrap();
            std::fs::write(&existing, "original").unwrap();
            let (mime, data) = items::offered(&[source], false).types.into_iter().find(|(mime, _)| mime == "text/uri-list").unwrap();
            let existing = arrived(fs::entry(&existing).unwrap());
            on_desktop(window, move |d, cx| {
                d.message(existing, cx);
                let before = d.cells(deskbar());
                d.dropped(
                    Dropped {
                        target: DropTarget::Folder(desktop_dir()).name(),
                        mime,
                        data: data.to_vec(),
                        types: vec![],
                        action: DragAction::Copy,
                        from_us: false,
                        position: point(px(400.), px(300.)),
                    },
                    cx,
                );
                assert_eq!(d.cells(deskbar()), before);
                assert!(!d.places.icons.contains_key("report.txt"));
            });
            assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::JobFinished);
            assert_eq!(std::fs::read_to_string(desktop_dir().join("report.txt")).unwrap(), "original");
            assert_eq!(std::fs::read_to_string(desktop_dir().join("report 2.txt")).unwrap(), "copy");
            olo_kit::lint::until_drawn(window, "the copy on the desktop", |d, _| d.index(&desktop_dir().join("report 2.txt")).is_some());
            on_desktop(window, |d, _| {
                let copy = d.index(&desktop_dir().join("report 2.txt")).unwrap();
                assert_eq!(d.cells(deskbar())[copy].center(), point(px(400.), px(300.)));
                assert!(!d.places.icons.contains_key("report.txt"));
            });
        });
    }

    #[test]
    fn move_here_reserves_space_only_for_files_that_can_move() {
        desktop_test("move_here_reserves_space_only_for_files_that_can_move", &["Stays"], |window, heard| {
            olo_kit::proxy().send(window.clone());
            let source = fs::home().join("Notes.txt");
            std::fs::write(&source, "move").unwrap();
            let paths = [desktop_dir().join("Stays"), source];
            let (mime, data) = items::offered(&paths, true).types.into_iter().find(|(mime, _)| mime == "text/uri-list").unwrap();
            let at = on_desktop(window, move |d, cx| {
                // One item fits under the pointer. A two-item group would
                // have to move left to clear the right edge.
                let position = point(d.screen.right() - px(80.), px(360.));
                let drop = Dropped { target: DropTarget::Folder(desktop_dir()).name(), mime, data: data.to_vec(), types: vec![], action: DragAction::Ask, from_us: false, position };
                let rejected = olo_folder_view::dropped_into_with_job(&drop, vec![fs::home()], desktop_dir(), Some(d.id), cx, |_, _, _| panic!("cannot move Home into itself"));
                assert!(rejected.is_err());
                d.dropped(drop, cx);
                position
            });
            assert!(on_desktop(window, |_, cx| menu::choose_shown(cx, "move")));
            assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::JobFinished);
            assert!(desktop_dir().join("Stays").is_dir());
            assert_eq!(std::fs::read_to_string(desktop_dir().join("Notes.txt")).unwrap(), "move");
            on_desktop(window, move |d, _| {
                let moved = d.index(&desktop_dir().join("Notes.txt")).unwrap();
                assert_eq!(d.cells(deskbar())[moved].center(), at);
                assert!(!d.places.icons.contains_key("Stays"));
            });
        });
    }

    #[test]
    fn concurrent_drops_use_separate_slots_and_release_unfinished_ones() {
        desktop_test("concurrent_drops_use_separate_slots_and_release_unfinished_ones", &[], |window, _| {
            on_desktop(window, |d, cx| {
                let at = point(px(400.), px(300.));
                let reserve = |job, count| DesktopMsg::ReserveDrop { job, count, at, snap: true };
                let done = |job, names: &[&str]| DesktopMsg::DropFinished { job, created: names.iter().map(|n| desktop_dir().join(n)).collect() };
                d.message(reserve(1, 1), cx);
                d.message(reserve(2, 2), cx);
                d.message(done(2, &["B"]), cx);
                d.message(new_folder("B"), cx);
                let b = d.cells(deskbar())[0];
                d.message(done(1, &[]), cx);
                d.message(reserve(3, 1), cx);
                d.message(done(3, &["C"]), cx);
                d.message(new_folder("C"), cx);
                let cells = d.cells(deskbar());
                assert_eq!(cells[0], b);
                assert!(!b.intersects(&cells[1]));
                assert!(cells[1].contains(&at));
                assert_eq!(d.places.icons.len(), 2);
            });
        });
    }

    #[test]
    fn replacing_a_folder_cancels_the_double_click_even_without_a_removal_event() {
        desktop_test("replacing_a_folder_cancels_the_double_click_even_without_a_removal_event", &["Photos", "Trips"], |window, heard| {
            on_desktop(window, |d, cx| {
                let photos = desktop_dir().join("Photos");
                let position = d.layouts.borrow()[0].icon.center();
                click(d, cx, position, 1);
                std::fs::rename(&photos, fs::home().join("First")).unwrap();
                d.message(new_folder("Photos"), cx);
                click(d, cx, position, 2);
                click(d, cx, position, 1);
                d.press(&MouseDownEvent { position, click_count: 2, button: MouseButton::Left, ..Default::default() }, cx);
                std::fs::rename(&photos, fs::home().join("Second")).unwrap();
                std::fs::create_dir(&photos).unwrap();
                d.message(DesktopMsg::Changed(Arc::new(vec![watch::Change::Rescan(desktop_dir())])), cx);
                d.released(&MouseUpEvent { position, button: MouseButton::Left, ..Default::default() }, cx);
                let trips = d.index(&desktop_dir().join("Trips")).unwrap();
                let at = d.cells(deskbar())[trips].center();
                click(d, cx, at, 1);
                click(d, cx, at, 2);
            });
            assert_eq!(heard.recv_timeout(GUARD).unwrap(), Request::Open(desktop_dir().join("Trips")));
        });
    }

    #[test]
    fn removing_the_pressed_folder_cancels_the_click_even_if_its_name_returns() {
        desktop_test("removing_the_pressed_folder_cancels_the_click_even_if_its_name_returns", &["Photos", "Trips"], |window, _| {
            let selected = on_desktop(window, |d, cx| {
                let photos = desktop_dir().join("Photos");
                let position = d.layouts.borrow()[0].icon.center();
                d.select_paths(&[photos.clone(), desktop_dir().join("Trips")]);
                d.press(&MouseDownEvent { position, button: MouseButton::Left, ..Default::default() }, cx);
                let changes =
                    vec![watch::Change::Item { dir: desktop_dir(), path: photos.clone(), entry: None }, watch::Change::Item { dir: desktop_dir(), path: photos.clone(), entry: fs::entry(&photos) }];
                d.message(DesktopMsg::Changed(Arc::new(changes)), cx);
                d.released(&MouseUpEvent { position, button: MouseButton::Left, ..Default::default() }, cx);
                d.selected_paths()
            });
            assert_eq!(selected, [desktop_dir().join("Photos"), desktop_dir().join("Trips")]);
        });
    }

    /// Deskbar moving, folding or unfolding lays the desktop out again,
    /// and nothing else does.
    #[test]
    fn set_deskbar_reports_only_changes() {
        let _ = set_deskbar(Spot::TopRight, false);
        assert!(!set_deskbar(Spot::TopRight, false));
        assert!(set_deskbar(Spot::Bottom, false));
        assert!(!set_deskbar(Spot::Bottom, false));
        assert!(set_deskbar(Spot::TopRight, false));
        assert!(set_deskbar(Spot::TopRight, true));
        assert!(!set_deskbar(Spot::TopRight, true));
        assert!(set_deskbar(Spot::TopRight, false));
    }

    /// Folded away, Deskbar keeps no column: the icons never moved start
    /// at the screen's right edge, and Snap to Grid puts an icon dropped
    /// there in that column. Unfolded, the icons never moved go back
    /// beside Deskbar's column, the icon placed in it stays where it was
    /// put, and Clean Up moves it out to the nearest free cell.
    #[test]
    fn a_folded_deskbar_gives_the_grid_its_column() {
        let screen = Bounds::new(point(px(0.0), px(0.0)), size(px(1280.0), px(800.0)));
        let edge = |row: usize| point(px(1280.0 - EDGE - ICON_CELL.0), px(EDGE + row as f32 * ICON_CELL.1));
        let mut places = Places::default();
        let names = ["Dropped", "Never Moved"];
        let at = |shown: &[Shown], key: &str| shown.iter().find(|(k, _)| k == key).map(|(_, c)| c.origin);
        let folded = shown(&places, screen, true, &names);
        assert_eq!(at(&folded, "Dropped"), Some(edge(0)));
        assert_eq!(at(&folded, "Never Moved"), Some(edge(1)));
        // Dragged on its own, a little off the third row of that column.
        let grid = Grid::new(screen, Some(screen), Spot::TopRight, true);
        let only = folded.iter().filter(|(k, _)| k != "Dropped").cloned().collect::<Vec<_>>();
        let let_go = point(edge(2).x - px(20.0), edge(2).y + px(15.0));
        places.put(screen, vec![("Dropped".into(), let_go)], None, Some((&grid, only.as_slice())));
        assert_eq!(places.icons["Dropped"], kept(edge(2)));
        let unfolded = shown(&places, screen, false, &names);
        assert_eq!(at(&unfolded, "Never Moved"), Some(cell_at(0, 0)));
        assert_eq!(at(&unfolded, "Dropped"), Some(edge(2)));
        let grid = Grid::new(screen, Some(screen), Spot::TopRight, false);
        let moved = places.tidied(screen, &grid, &unfolded);
        assert_eq!(moved, vec![("Dropped".to_owned(), Some(kept(edge(2))), Some(kept(cell_at(0, 2))))]);
    }
}
