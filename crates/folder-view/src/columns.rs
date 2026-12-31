//! Column view (macOS-style "Miller columns"): the window's folder in the
//! first column, each selected folder's contents in the next, and a
//! preview of a selected file at the end. Browsing happens in place; the
//! keyboard moves through the hierarchy (←/→ between columns).

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
};

use olo_kit::{
    Bounds, Cx, DropAccept, DropOffer, Element, FontWeight, InteractiveElement as _, IntoElement as _, KeyDownEvent, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Painter,
    ParentElement as _, PathBuilder, Pixels, Point, ScrollHandle, Styled as _, WindowCx, div, icons, metrics as m, point, px, size,
    style::{self, Align},
    theme,
    widgets::{SCROLL_BAR, ScrollBar, ScrollView},
};
use olo_kit_base::list::{ListState, SelectionBand};
use olo_protocol::TrackerSettings;
use olo_theme::mix;

use crate::{
    FolderAsk, ask,
    folder::{EntryIdentity, FolderMsg, FolderWin, mods, plain_extra},
    fs::{self, Entry, Kind},
    items,
};

/// Width of the preview after the last column.
const PREVIEW_WIDTH: f32 = 260.0;

/// How wide a column is, in points, where its folder's own width isn't
/// kept (`widths`): the person's to set in Tracker's settings
/// (`tracker.column_width`), for all its windows. Each column is sized on
/// its own: the line after it dragged, its folder's width kept for that
/// folder, and a double click on the line giving it back this one (Ben,
/// 2026-11-25: "change how the column resizing works so that columns can
/// be independently resized and don't all change as one and remember the
/// size for specific folders where their column width is resized"; one
/// width had been every column's, 2026-11-21). Kept here for all the
/// windows of this Tracker, from the settings as they are read and as
/// they change.
static COLUMN_WIDTH: AtomicU32 = AtomicU32::new(TrackerSettings::COLUMN_WIDTH as u32);
/// How wide the line between two columns is to the pointer (the kit's
/// own grip, as a side pane's edge has).
const LINE_GRIP: f32 = olo_kit::widgets::side_pane::GRIP;
/// The lines' ids among a window's elements (apart from the rows').
const LINE_ID: usize = 1 << 24;
/// What always shows beside a column in its window, however wide the
/// columns are set: its own line, with room to take hold of it, and the
/// next column as far as its names begin (its icons whole, their inset
/// on both sides), which says more than a scroll bar does that a folder
/// opened there. No further: four points more showed the first stroke of
/// every name, cut by the window's edge (both design reviews).
const BESIDE: f32 = m::CELL_INSET + items::MINI + m::MARK_GAP;

/// The line at a column's right edge, in points at `scale`: one of the
/// kit's lines (a point drawn on whole device pixels: one at 1.5×, two
/// at 2×).
fn line_width(scale: f32) -> f32 {
    style::line_pixels(scale) / scale
}

/// The columns' width now.
pub fn column_width() -> f32 {
    COLUMN_WIDTH.load(Ordering::Relaxed) as f32
}

/// The settings' word on the columns' width (as they are read, and each
/// time they change): whether there is anything to draw again.
pub fn follow_settings(s: &TrackerSettings) -> bool {
    let w = u32::from(s.column());
    COLUMN_WIDTH.swap(w, Ordering::Relaxed) != w
}

/// The width that dragging the line after a column `by` points comes to,
/// from `from`: that column alone grows, so the line stays under the
/// pointer. In whole points, within the least and the most a column may
/// be.
fn dragged_width(from: f32, by: f32) -> u16 {
    (from + by).round().clamp(f32::from(TrackerSettings::COLUMN_WIDTH_LEAST), f32::from(TrackerSettings::COLUMN_WIDTH_MOST)) as u16
}

/// How wide folder `dir`'s column is to be, in points: its own width, else
/// the settings'.
fn width_of(dir: &std::path::Path) -> f32 {
    crate::widths::of(dir).map_or_else(column_width, f32::from)
}

// A hosted browser can share space with other controls. Keep room
// for both names, unless even two minimum columns would need scrolling.
fn paired_width(visible: f32, scale: f32) -> Option<f32> {
    // Keep the last resize handle clear of the window frame.
    let half = ((visible - m::WINDOW_INSET) * scale / 2.).floor() / scale;
    (half >= f32::from(TrackerSettings::COLUMN_WIDTH_LEAST)).then_some(half)
}

/// The preview's image (or icon) box.
const PREVIEW_IMAGE: f32 = 200.0;
const PREVIEW_ICON: f32 = 96.0;
/// The ▸ marking folders: its size, and the room left for it at the right.
const DISCLOSURE: (f32, f32) = (4.0, 8.0);
const DISCLOSURE_ROOM: f32 = m::CELL_INSET + 4.0 + m::MARK_GAP;
const DRAG_SLOP: f32 = 3.0;

/// The column view's own state: its scrolls and what the pointer is
/// doing.
#[derive(Default)]
pub struct Cols {
    /// Across the columns.
    scroll: ScrollHandle,
    visible_width: Pixels,
    /// Down each column, by its folder.
    lists: HashMap<PathBuf, ScrollHandle>,
    press: Option<ColPress>,
    /// A band: its column, where it began (down the column's rows) and
    /// across, what was selected, and where it reaches now (in the
    /// window).
    band: Option<(usize, Pixels, SelectionBand, Point<Pixels>)>,
    /// The line between two columns, held: the column it comes after,
    /// where the pointer took hold of it (across the window), how wide
    /// that column then was, and its folder.
    sizing: Option<(usize, Pixels, f32, PathBuf)>,
    /// Each column's width in this window, as they are laid out
    /// (`FolderWin::fit_columns`; none before the first time).
    widths: Vec<f32>,
    /// The line the pointer is over (the column it comes after): drawn
    /// stronger, as the one held is, so that what can be taken hold of
    /// shows.
    hot: Option<usize>,
}

impl Cols {
    /// The pointer's press is over (a drag it began ended elsewhere).
    pub fn end_press(&mut self) {
        self.press = None;
        self.band = None;
    }
}

impl FolderWin {
    /// A column's width in this window, set as its columns are laid
    /// out: the one for all; no wider than the window less `BESIDE` (in
    /// a narrow tile a column at its most filled the window from frame
    /// to frame: no line to take hold of, and what a folder opened out
    /// of sight); and a whole number of device pixels, so that every
    /// column's edge and the line on it are on one (a width set by hand
    /// is any number of points: 221 of them are 331 and a half pixels
    /// at 1.5×). By the window's width as it is now: by what the columns
    /// were given the frame before, a window just tiled into a third
    /// kept a column wider than itself.
    fn fit_columns(&mut self, cx: &mut Cx<Self>) {
        let (shows, scale) = (f32::from(cx.viewport_size().width), cx.scale_factor());
        let n = 1 + self.panes.len();
        let paired = if n >= 2 && crate::holder().hosted() { paired_width(f32::from(self.cols.visible_width), scale) } else { None };
        self.cols.widths = (0..n)
            .map(|k| {
                let w = crate::widths::of(self.column(k).0).map_or_else(|| paired.map_or_else(column_width, |limit| column_width().min(limit)), f32::from);
                let w = if shows > 0.0 { w.min((shows - BESIDE).max(f32::from(TrackerSettings::COLUMN_WIDTH_LEAST))) } else { w };
                (w * scale).round() / scale
            })
            .collect();
    }

    /// Column `k`'s width in this window (`fit_columns`).
    pub fn col_w(&self, k: usize) -> f32 {
        self.cols.widths.get(k).copied().unwrap_or_else(|| width_of(self.column(k).0))
    }

    /// Where column `k` begins across the columns: the widths of those
    /// before it.
    fn col_left(&self, k: usize) -> f32 {
        (0..k).map(|j| self.col_w(j)).sum()
    }

    /// The line after column `k` taken hold of; twice: that column as wide
    /// as the settings' width again, its own forgotten.
    fn line_press(&mut self, k: usize, e: &MouseDownEvent, cx: &mut Cx<Self>) {
        cx.stop_propagation();
        let dir = self.column(k).0.to_owned();
        if e.click_count >= 2 {
            self.cols.sizing = None;
            if crate::widths::set(&dir, None, true) {
                cx.invalidate();
                ask(FolderAsk::Refresh);
            }
        } else {
            self.cols.sizing = Some((k, e.position.x, self.col_w(k), dir));
        }
    }

    /// The pointer moved with a line held: that column, wherever its folder
    /// shows, as wide as that makes it.
    fn line_move(&mut self, e: &MouseMoveEvent, cx: &mut Cx<Self>) {
        let Some((_, from, here, dir)) = self.cols.sizing.clone() else { return };
        if e.pressed_button != Some(MouseButton::Left) {
            // (Let go where this window didn't see it.)
            return self.line_release();
        }
        if crate::widths::set(&dir, Some(dragged_width(here, f32::from(e.position.x - from))), false) {
            cx.invalidate();
            ask(FolderAsk::Refresh);
        }
    }

    /// Whether the line after column `k` is the one under the pointer or
    /// the one held.
    fn line_is_hot(&self, k: usize) -> bool {
        self.cols.hot == Some(k) || self.cols.sizing.as_ref().is_some_and(|(held, ..)| *held == k)
    }

    /// The pointer over the line after column `k`, or gone from it.
    fn line_hover(&mut self, k: usize, over: bool, cx: &mut Cx<Self>) {
        let hot = if over { Some(k) } else { self.cols.hot.filter(|&h| h != k) };
        if hot != self.cols.hot {
            self.cols.hot = hot;
            cx.invalidate();
        }
    }

    /// The line let go: its folder's width kept, if it was moved.
    fn line_release(&mut self) {
        if let Some((_, _, before, dir)) = self.cols.sizing.take()
            && let Some(w) = crate::widths::of(&dir)
            && f32::from(w) != before
        {
            crate::widths::set(&dir, Some(w), true);
        }
    }

    /// The line after column `k`, for the pointer to take hold of: over
    /// the line at the column's right edge, a grip wide. Agents
    /// read it as a Splitter whose value is the width (and set the
    /// width through the settings, `tracker.column_width`).
    fn column_line(&self, k: usize, w: f32, cx: &mut Cx<Self>) -> Element {
        let mut line = olo_kit::canvas(move |g, b| {
            // (To agents the line is the line itself, between the rows
            // of one column and the next: the grip reaches over both,
            // which the layout review rightly calls an overlap of
            // things to click.)
            // (A point wide there, ending at the column's edge, whatever
            // the scale: a line of one device pixel at 1.5× is two
            // thirds of a point, which the review takes for something
            // that collapsed.)
            let line = Bounds { origin: point(b.left() + px(LINE_GRIP / 2.0) + style::hairline(g) / 2.0 - px(1.0), b.top()), size: size(px(1.0), b.size.height) };
            olo_kit::agent::record(
                g,
                olo_kit::agent::Node {
                    role: "Splitter",
                    name: Some("Column width".into()),
                    value: Some(format!("{:.0}", w).into()),
                    bounds: line,
                    enabled: true,
                    clickable: true,
                    ..Default::default()
                },
            );
        })
        .size_full()
        // (The pointer of a column's edge, as over the kit list's.)
        .cursor(olo_kit::CursorStyle::ResizeColumn)
        .id(LINE_ID + k)
        .on_hover(cx.listener(move |f: &mut FolderWin, over: &bool, cx| f.line_hover(k, *over, cx)))
        .on_mouse_down(MouseButton::Left, cx.listener(move |f: &mut FolderWin, e: &MouseDownEvent, cx| f.line_press(k, e, cx)));
        if k == 0 {
            // (One line follows the pointer for them all, past its own
            // few points and past the window's edge.)
            line = line.on_drag_move(cx.listener(|f: &mut FolderWin, e: &MouseMoveEvent, cx| f.line_move(e, cx))).on_window_mouse_up(cx.listener(|f: &mut FolderWin, e: &MouseUpEvent, _| {
                if e.button == MouseButton::Left {
                    f.line_release();
                }
            }));
        }
        // (The line is the last of the column: the grip is centred on
        // it.)
        div().absolute().left(px(self.col_left(k) + w - line_width(cx.scale_factor()) / 2.0 - LINE_GRIP / 2.0)).top_0().bottom_0().w(px(LINE_GRIP)).child(line).into_any_element()
    }
}

/// A column where it is in the window now (`FolderWin::col_geo`): where
/// its content and its rows start (it scrolls, down and across), what of
/// it shows, and how many rows it has.
#[derive(Clone, Copy, Default)]
struct ColGeo {
    /// The content's top left.
    origin: Point<Pixels>,
    top: Pixels,
    view: Bounds<Pixels>,
    rows: usize,
}

impl ColGeo {
    fn row_at(&self, p: Point<Pixels>) -> Option<usize> {
        let r = (f32::from(p.y - self.top) / m::LIST_ROW).floor();
        (r >= 0.0 && (r as usize) < self.rows && self.view.contains(&p)).then_some(r as usize)
    }
}

struct ColPress {
    col: usize,
    dir: PathBuf,
    item: Option<(PathBuf, EntryIdentity)>,
    stamp: u64,
    row: Option<usize>,
    at: Point<Pixels>,
    button: MouseButton,
    mods: Modifiers,
    dragging: bool,
    /// The second press of a double click: it opens at its release,
    /// unless dragged.
    opens: bool,
}

impl ColPress {
    fn refresh(&mut self, view: &FolderWin) -> bool {
        if view.view != crate::ViewMode::Columns || self.col > view.panes.len() {
            return false;
        }
        let (dir, entries, _) = view.column(self.col);
        if dir != self.dir {
            return false;
        }
        let Some((path, identity)) = &self.item else {
            // A band remembers row numbers from one listing.
            return self.row.is_none() && self.stamp == view.stamp;
        };
        let matches = |e: &Entry| e.path == *path && EntryIdentity::from(e) == *identity;
        if !self.row.and_then(|i| entries.get(i)).is_some_and(matches) {
            self.row = entries.iter().position(matches);
        }
        self.row.is_some()
    }
}

impl FolderWin {
    /// Column `k`'s folder, items and selection (0: the root).
    fn column(&self, k: usize) -> (&std::path::Path, &[Entry], &ListState) {
        if k == 0 {
            (&self.path, &self.entries, &self.list)
        } else {
            let p = &self.panes[k - 1];
            (&p.path, &p.entries, &p.list)
        }
    }

    pub(crate) fn begin_active_selection(&mut self) -> (&mut Vec<Entry>, &mut ListState) {
        if self.view != crate::ViewMode::Columns {
            self.cancel_old_selection();
            return self.current_mut();
        }
        if self.active_pane().is_none() {
            self.active = 0;
        }
        self.begin_column_selection(self.active)
    }

    // A new choice supersedes any pending selection here or below.
    // Parent columns may still be waiting to highlight this folder.
    fn begin_column_selection(&mut self, k: usize) -> (&mut Vec<Entry>, &mut ListState) {
        self.cancel_rename_reply();
        if k == 0 {
            self.pending_select.clear();
            (&mut self.entries, &mut self.list)
        } else {
            let p = &mut self.panes[k - 1];
            p.first = false;
            self.pending_select.retain(|(dir, _)| !fs::starts_with_dir(dir, &p.path));
            (&mut p.entries, &mut p.list)
        }
    }

    /// Select `row` in column `k` and show what it holds in the next
    /// column.
    pub fn choose(&mut self, k: usize, row: usize) {
        let hidden = self.hidden;
        let (entries, list) = self.begin_column_selection(k);
        let Some(e) = entries.get(row).cloned() else { return };
        list.select(row);
        self.active = k;
        if e.is_dir {
            if self.panes.get(k).is_none_or(|p| p.path != e.path) {
                self.open_column(k, e.path, hidden);
            }
        } else {
            self.panes.truncate(k);
        }
    }

    /// The file whose preview follows the last column, if one is selected.
    fn previewed(&self) -> Option<Entry> {
        let (_, entries, list) = self.column(self.panes.len());
        if list.selected.len() != 1 {
            return None;
        }
        let i = *list.selected.iter().next()?;
        entries.get(i).filter(|e| !e.is_dir).cloned()
    }

    /// Column `k`'s scroll.
    fn col_scroll(&mut self, k: usize) -> ScrollHandle {
        let path = self.column(k).0.to_owned();
        self.cols.lists.entry(path).or_default().clone()
    }

    /// Scrolls column `k` to `row`, with `around` rows above and below it.
    fn reveal_row(&mut self, k: usize, row: usize, around: f32, cx: &mut WindowCx) {
        let h = self.col_scroll(k);
        let view = Some(h.bounds().size.height).filter(|h| *h > px(0.0)).unwrap_or(px(300.0));
        let top = m::TIGHT + row as f32 * m::LIST_ROW;
        let (lo, hi) = (top - m::TIGHT - around * m::LIST_ROW, top + m::LIST_ROW + m::TIGHT + around * m::LIST_ROW);
        let now = -f32::from(h.offset().y);
        let to = if lo < now {
            lo.max(0.0)
        } else if hi > now + f32::from(view) {
            hi - f32::from(view)
        } else {
            return;
        };
        h.set_offset(cx, point(px(0.0), px(-to)));
    }

    /// ↑/↓ move within the active column, → enters the selected folder, ←
    /// goes back to its parent's column, Return opens, typing selects.
    pub fn column_key(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) -> bool {
        let key = e.keystroke.key.as_str();
        let shift = e.keystroke.modifiers.shift;
        let k = self.active.min(self.panes.len());
        let (_, entries, list) = self.column(k);
        let n = entries.len();
        let cur = list.cursor().filter(|c| list.selected.contains(c)).or_else(|| list.selected.iter().next().copied());
        let to = match key {
            "down" => list.step(1, n),
            "up" => list.step(-1, n),
            "home" => (n > 0).then_some(0),
            "end" => n.checked_sub(1),
            _ => None,
        };
        match key {
            // ⇧ grows or shrinks the selection from the anchor (no column
            // follows a selection of several).
            "down" | "up" | "home" | "end" if shift => {
                if let Some(next) = to {
                    self.begin_column_selection(k).1.move_to(next, true);
                    self.follow(k);
                    self.reveal_row(k, next, 0.0, cx);
                }
            }
            "down" | "up" | "home" | "end" => {
                if let Some(next) = to {
                    self.choose(k, next);
                    self.reveal_row(k, next, 0.0, cx);
                }
            }
            "right" => {
                if cur.is_some_and(|c| entries[c].is_dir) && self.panes.len() > k {
                    self.cancel_rename_reply();
                    self.active = k + 1;
                    let p = &mut self.panes[k];
                    if p.list.selected.is_empty() {
                        if !p.entries.is_empty() {
                            self.choose(k + 1, 0);
                        } else if p.loading {
                            // Not listed yet: its first item once it is.
                            p.first = true;
                        }
                    }
                }
            }
            "left" if k > 0 => {
                self.begin_column_selection(k).1.selected.clear();
                self.panes.truncate(k);
                self.active = k - 1;
            }
            "enter" => self.run("open", cx),
            _ => {
                // Typing selects within the active column.
                let Some(typed) = e.keystroke.key_char.clone().filter(|c| !c.chars().any(char::is_control)) else { return false };
                // (The column's names as they are, not copied for each key.)
                let (entries, list) = if k == 0 { (&self.entries, &self.list) } else { (&self.panes[k - 1].entries, &self.panes[k - 1].list) };
                if let Some(row) = self.typing.typed(&typed, entries.len(), list.cursor(), |i| entries[i].label()) {
                    self.choose(k, row);
                    self.reveal_row(k, row, 0.0, cx);
                }
            }
        }
        let _ = plain_extra;
        self.record_location();
        cx.invalidate();
        true
    }

    // ---- the pointer -------------------------------------------------------

    /// Column `k` where it is in the window now: from where it and the
    /// columns are scrolled to, not where it was last drawn (its rows are
    /// drawn only when they change). None before it's laid out.
    fn col_geo(&self, k: usize) -> Option<ColGeo> {
        if k > self.panes.len() {
            return None;
        }
        let (path, entries, _) = self.column(k);
        let down = self.cols.lists.get(path)?;
        let b = down.bounds();
        if b.size.width <= px(0.0) {
            return None;
        }
        // (A column is laid out where it is with the columns scrolled to
        // their start.)
        let at = point(b.left() + self.cols.scroll.offset().x, b.top());
        let view = Bounds { origin: at, size: b.size }.intersect(&self.cols.scroll.bounds());
        let origin = point(at.x, at.y + down.offset().y);
        Some(ColGeo { origin, top: origin.y + px(m::TIGHT), view, rows: entries.len() })
    }

    /// What shows of column `k`'s content, in the content.
    fn column_shown(&self, k: usize) -> Option<Bounds<Pixels>> {
        if k > self.panes.len() {
            return None;
        }
        let down = self.cols.lists.get(self.column(k).0)?;
        Some(Bounds { origin: point(px(0.0), -down.offset().y), size: down.bounds().size })
    }

    /// The outline round what shows of column `k` while what's dragged
    /// over it would go into its folder, in its content.
    fn column_outline(&self, k: usize) -> Option<Bounds<Pixels>> {
        if self.dropping == Some((k, None)) { self.column_shown(k) } else { None }
    }

    /// The band being drawn in column `k`, in its content, as far as it
    /// shows.
    fn column_band_rect(&self, k: usize) -> Option<Bounds<Pixels>> {
        let (_, from, _, now) = self.cols.band.as_ref().filter(|(c, ..)| *c == k)?;
        let press = self.cols.press.as_ref()?;
        if press.stamp != self.stamp || k > self.panes.len() || self.column(k).0 != press.dir {
            return None;
        }
        let g = self.col_geo(k)?;
        let x = press.at.x;
        let (s, e) = (point(x - g.origin.x, *from + px(m::TIGHT)), point(now.x - g.origin.x, now.y - g.origin.y));
        let r = Bounds::from_corners(point(s.x.min(e.x), s.y.min(e.y)), point(s.x.max(e.x), s.y.max(e.y)));
        Some(r.intersect(&self.column_shown(k)?))
    }

    /// Row `i` of column `k`, in `r`.
    fn paint_column_row(&self, g: &mut Painter, r: Bounds<Pixels>, k: usize, i: usize) {
        if k > self.panes.len() {
            return;
        }
        let (_, entries, list) = self.column(k);
        let Some(e) = entries.get(i) else { return };
        let p = theme::palette();
        let active = self.active == k;
        let selected = list.selected.contains(&i);
        let text_color = if selected { style::c(p.list_selected_item_text) } else { style::c(p.list_item_text) };
        if selected {
            // Solid in the active column, a quieter tint along the path
            // in the others (as in Finder).
            let sel_bg = if active { style::c(p.list_selected_background) } else { style::c(mix(p.list_background, p.list_selected_background, 0.5)) };
            style::fill_rect(g, r, sel_bg);
        }
        olo_kit::agent::record(
            g,
            olo_kit::agent::Node { role: "ListItem", name: Some(e.shown().name.clone()), bounds: r, enabled: true, clickable: true, selected: Some(selected), ..Default::default() },
        );
        let icon = Bounds { origin: point(r.left() + px(m::CELL_INSET), r.center().y - px(items::MINI / 2.0)), size: size(px(items::MINI), px(items::MINI)) };
        let name = items::icon_of(e);
        olo_kit::dnd::prepare_picture(name, items::MINI, g.scale_factor());
        // (Faded and marked, as in the other views: a broken link, or a
        // launcher whose program is gone.)
        if e.faded() {
            icons::paint_faded(g, icon, name, 0.5);
            items::paint_broken(g, icon);
        } else {
            icons::paint(g, icon, name);
        }
        if crate::backups::backed_up(&e.path) {
            items::paint_mark(g, icon, &e.shown().name, &p);
        }
        let x = icon.right() + px(m::MARK_GAP);
        let right = r.right() - px(if e.is_dir { DISCLOSURE_ROOM } else { m::CELL_INSET });
        if !(active && self.editing.as_ref().is_some_and(|r| r.path == e.path)) {
            // Keep the number before the extension, as in List View.
            style::label_fit_name(g, x, r.center().y, Align::Left, e.shown().name.clone(), style::PLAIN_SIZE, items::name_font(e.is_link), text_color, (right - x).max(px(0.0)));
        }
        // Something dragged over it that would go into it.
        if self.dropping == Some((k, Some(i))) {
            style::frame_rect(g, r, style::c(p.keyboard_navigation));
        }
        if e.is_dir {
            let tip = point(r.right() - px(m::CELL_INSET), r.center().y);
            let color = if selected { text_color } else { style::disabled_text(&p) };
            let mut path = PathBuilder::fill();
            path.move_to(point(tip.x - px(DISCLOSURE.0), tip.y - px(DISCLOSURE.1 / 2.0)));
            path.line_to(tip);
            path.line_to(point(tip.x - px(DISCLOSURE.0), tip.y + px(DISCLOSURE.1 / 2.0)));
            path.close();
            if let Ok(path) = path.build() {
                g.paint_path(path, color);
            }
        }
    }

    /// What row `i` of column `k` shows, as a number that changes when
    /// it does: its item's look (`row_key`), whether it's selected (and
    /// in the active column), dropped on or being renamed.
    fn column_row_key(&self, k: usize, i: usize) -> u64 {
        if k > self.panes.len() {
            return 0;
        }
        let (_, entries, list) = self.column(k);
        let Some(e) = entries.get(i) else { return 0 };
        let (selected, active) = (list.selected.contains(&i), self.active == k);
        let editing = active && self.editing.as_ref().is_some_and(|r| r.path == e.path);
        // (And the width: a row is drawn across its column.)
        style::key((crate::folder::row_key(e), selected, selected && active, self.dropping == Some((k, Some(i))), editing, self.col_w(k).to_bits()))
    }

    fn column_press(&mut self, k: usize, e: &MouseDownEvent, cx: &mut Cx<Self>) {
        self.cols.end_press();
        if k > self.panes.len() {
            return;
        }
        if self.editing.is_some() {
            self.leave_rename(cx);
        }
        self.end_path_edit(cx);
        self.focus.focus(cx);
        self.col_scroll(k);
        let Some(g) = self.col_geo(k) else { return };
        let row = g.row_at(e.position);
        // (A double click opens at its release, where it wasn't dragged:
        // a press that moves is a drag, the second of two quick ones too.
        // It opened at the press, so a name clicked and then dragged at
        // once opened its file, or did nothing, and never dragged: Ben,
        // 2026-11-17, "it always works if i drag by icon but only
        // sometimes if i drag by the name".)
        let opens = e.button == MouseButton::Left && e.click_count >= 2 && row.is_some();
        if e.button == MouseButton::Left && row.is_none() {
            // A selection band, from below the items: ⇧ adds, ⌘ flips.
            let base = self.column(k).2.band(mods(&e.modifiers));
            self.cols.band = Some((k, e.position.y - g.top, base, e.position));
        }
        self.remember_column_press(k, row, e, opens);
        cx.invalidate();
    }

    fn remember_column_press(&mut self, k: usize, row: Option<usize>, e: &MouseDownEvent, opens: bool) {
        self.begin_column_selection(k);
        let (dir, entries, _) = self.column(k);
        let item = row.and_then(|i| entries.get(i)).map(|e| (e.path.clone(), EntryIdentity::from(e)));
        self.cols.press = Some(ColPress { col: k, dir: dir.to_owned(), item, stamp: self.stamp, row, at: e.position, button: e.button, mods: e.modifiers, dragging: false, opens });
    }

    fn take_column_press(&mut self) -> Option<ColPress> {
        let mut press = self.cols.press.take()?;
        if !press.refresh(self) {
            self.cols.band = None;
            return None;
        }
        Some(press)
    }

    fn column_move(&mut self, e: &MouseMoveEvent, cx: &mut Cx<Self>) {
        if e.pressed_button.is_none() || self.cols.press.as_ref().is_none_or(|p| p.dragging) {
            return;
        }
        let Some(mut press) = self.take_column_press() else { return };
        let (k, at, button, row) = (press.col, press.at, press.button, press.row);
        let drag = row.is_some() && (e.position - at).magnitude() >= DRAG_SLOP as f64 && self.drags_out();
        press.dragging = drag;
        self.cols.press = Some(press);
        match row {
            Some(row) if drag => {
                let ask = button == MouseButton::Right;
                if !self.column(k).2.selected.contains(&row) {
                    self.choose(k, row);
                }
                self.active = k;
                let (_, entries, list) = self.column(k);
                let paths = list.selected.iter().filter_map(|&i| entries.get(i)).map(|e| e.path.clone()).collect();
                let Some(entry) = entries.get(row) else { return };
                let g = self.col_geo(k);
                let top = g.map_or(at.y, |g| g.top);
                let icon_top = top + px(row as f32 * m::LIST_ROW + (m::LIST_ROW - items::MINI) / 2.0);
                let left = g.map_or(at.x, |g| g.origin.x) + px(m::CELL_INSET);
                let d = items::Drag {
                    paths,
                    icon: items::icon_of(entry).to_owned(),
                    size: items::MINI,
                    hotspot: point((at.x - left).clamp(px(0.0), px(items::MINI)), (at.y - icon_top).clamp(px(0.0), px(items::MINI))),
                    ask,
                    name: entry.shown().name.to_string(),
                };
                items::start(cx, self.id, d, || FolderMsg::DragOver);
                cx.invalidate();
            }
            None if button == MouseButton::Left => {
                self.column_band(e.position, cx);
                cx.invalidate();
            }
            _ => {}
        }
    }

    /// The band in column `k` reaches `now`: the rows it covers selected,
    /// and near the column's top or bottom it scrolls on.
    fn column_band(&mut self, now: Point<Pixels>, cx: &mut WindowCx) {
        let Some((k, from, base, _)) = self.cols.band.clone() else { return };
        if let Some(b) = &mut self.cols.band {
            b.3 = now;
        }
        let Some(g) = self.col_geo(k) else { return };
        let here = now.y - g.top;
        let (y0, y1) = (f32::from(from.min(here)), f32::from(from.max(here)));
        let rows = self.column(k).1.len();
        let first = (y0 / m::LIST_ROW).floor().max(0.0) as usize;
        let end = ((y1 / m::LIST_ROW).ceil().max(0.0) as usize).min(rows);
        let selected = base.over(first..end.max(first));
        let ends = (first < end).then(|| if here >= from { (first, end - 1) } else { (end - 1, first) });
        let changed = self.column(k).2.selected != selected;
        let (_, list) = self.begin_column_selection(k);
        if changed {
            if let Some((a, b)) = ends {
                list.anchor = Some(a);
                list.cursor = Some(b);
            }
            list.selected = selected;
            self.panes.truncate(k);
        }
        self.active = k;
        // Near or past the column's top or bottom: scroll on.
        let edge = px(m::LIST_ROW / 2.0);
        let step = if now.y > g.view.bottom() - edge {
            f32::from((now.y - g.view.bottom() + edge) / 2.0).clamp(2.0, 2.0 * m::LIST_ROW)
        } else if now.y < g.view.top() + edge {
            -f32::from((g.view.top() + edge - now.y) / 2.0).clamp(2.0, 2.0 * m::LIST_ROW)
        } else {
            0.0
        };
        if step != 0.0 {
            let h = self.col_scroll(k);
            let (o, max) = (h.offset(), f32::from(h.max_offset().height));
            let to = (f32::from(o.y) - step).clamp(-max, 0.0);
            h.set_offset(cx, point(o.x, px(to)));
        }
    }

    pub(super) fn select_for_column_menu(&mut self, col: usize, row: Option<usize>) {
        match row {
            Some(row) if !self.column(col).2.selected.contains(&row) => self.choose(col, row),
            Some(_) => {
                self.begin_column_selection(col);
                self.active = col;
            }
            None => {
                self.begin_column_selection(col).1.selected.clear();
                self.panes.truncate(col);
                self.active = col;
            }
        }
    }

    fn column_release(&mut self, e: &MouseUpEvent, cx: &mut Cx<Self>) {
        let Some(press) = self.take_column_press() else { return };
        self.cols.band = None;
        if press.dragging {
            cx.invalidate();
            return;
        }
        let (col, moved) = (press.col, (e.position - press.at).magnitude() >= DRAG_SLOP as f64);
        if press.opens {
            if !moved && let Some(entry) = press.row.and_then(|r| self.column(col).1.get(r)).filter(|e| !e.is_dir).cloned() {
                self.open(&entry, cx);
            }
            cx.invalidate();
            return;
        }
        match (press.button, press.row) {
            // Open a lone folder when the band ends, once the pointer has stopped moving.
            (MouseButton::Left, None) if moved => self.follow(col),
            (MouseButton::Left, Some(_)) if moved => {}
            (MouseButton::Left, Some(row)) if press.mods.control || press.mods.platform || press.mods.shift => {
                self.begin_column_selection(col).1.click(row, mods(&press.mods));
                self.active = col;
                self.follow(col);
            }
            (MouseButton::Left, Some(row)) => self.choose(col, row),
            (MouseButton::Left, None) => {
                self.begin_column_selection(col).1.selected.clear();
                self.panes.truncate(col);
                self.active = col;
            }
            (MouseButton::Right, row) => {
                self.select_for_column_menu(col, row);
                self.context_menu(row.is_some(), e.position, cx);
            }
            _ => {}
        }
        self.record_location();
        cx.invalidate();
    }

    // ---- what's dragged over it ----------------------------------------------

    /// What's dragged over the columns at `at`: onto a folder in a
    /// column, into a column's folder, or (past the last one) into the
    /// last one's.
    pub fn columns_drop_over(&mut self, o: &DropOffer, at: Point<Pixels>, cx: &mut Cx<Self>) -> Option<DropAccept> {
        let n = 1 + self.panes.len();
        let view = self.cols.scroll.bounds();
        if !view.contains(&at) {
            self.dropping = None;
            self.rest_on(None, cx);
            return None;
        }
        let col = (0..n).find_map(|k| self.col_geo(k).filter(|g| g.view.contains(&at)).map(|g| (k, g)));
        let (accept, on, k) = match col {
            Some((k, g)) => {
                let r = (f32::from(at.y - g.top) / m::LIST_ROW).floor();
                let (dir, entries, list) = self.column(k);
                let over = (r >= 0.0).then_some(r as usize).and_then(|r| entries.get(r).map(|e| (r, e, list.selected.contains(&r))));
                let (accept, on) = self.drop_into(o, over, dir);
                (accept, on, k)
            }
            // Past the last column (the preview, or nothing): into its
            // folder.
            None => {
                let last = self.column(n - 1).0.to_owned();
                (self.drop_into(o, None, &last).0, None, n)
            }
        };
        let spring_to = on.filter(|_| accept.is_some() && k < n).and_then(|i| self.column(k).1.get(i)).map(|e| e.path.clone());
        self.dropping = accept.is_some().then_some((k, on));
        self.rest_on(spring_to.as_deref(), cx);
        accept
    }

    // ---- drawing -----------------------------------------------------------

    pub fn columns_view(&mut self, cx: &mut Cx<Self>) -> Element {
        let n = 1 + self.panes.len();
        self.active = self.active.min(n - 1);
        let preview = self.previewed();
        self.fit_columns(cx);
        let total = self.col_left(n) + preview.as_ref().map_or(0.0, |_| PREVIEW_WIDTH);
        let width = f32::from(self.cols.scroll.bounds().size.width);
        // Selections made in code (Show in Tracker, a new item, columns
        // put back after a reload): into view, with some of what's
        // around them.
        for (k, row) in std::mem::take(&mut self.show) {
            if k < n {
                let h = f32::from(self.col_scroll(k).bounds().size.height);
                let around = if h > 0.0 { ((h / m::LIST_ROW / 2.0).floor() - 1.0).max(0.0) } else { 4.0 };
                self.reveal_row(k, row, around, cx);
            }
        }
        // When the active column or what it opened changes, it is brought
        // into view; otherwise the scroll stays where it was put.
        let focus = (self.active, n, preview.is_some());
        if self.col_focus != Some(focus) {
            if width > 0.0 {
                self.col_focus = Some(focus);
                let mut x = -f32::from(self.cols.scroll.offset().x);
                let right = self.col_left((self.active + 2).min(n)).max(if self.active + 1 >= n { total } else { 0.0 });
                // In a narrow host keep the opened folder in view. The
                // parent can slide partway off the left edge.
                let first = if crate::holder().hosted() { (self.active + 1).min(n - 1) } else { self.active };
                let left = self.col_left(first);
                if right - x > width {
                    x = right - width;
                }
                if left < x {
                    x = left;
                }
                let x = x.clamp(0.0, (total - width).max(0.0)).round();
                self.cols.scroll.set_offset_once_laid_out(cx, point(px(-x), px(0.0)));
            } else {
                // (Not laid out yet: once it has been.)
                cx.after_do(std::time::Duration::ZERO, |_, cx| cx.invalidate());
            }
        }
        let p = theme::palette();
        let mut row = div().relative().flex().flex_row().h_full().w(px(total));
        for k in 0..n {
            row = row.child(self.column_element(k, cx));
        }
        // The lines between the columns, to take hold of (over the
        // columns and what comes after them).
        let lines: Vec<Element> = (0..n).map(|k| self.column_line(k, self.col_w(k), cx)).collect();
        // Past the last column: outlined while what's dragged there would
        // go into its folder.
        let outlined = self.dropping == Some((n, None));
        let past = cx
            .canvas(move |f: &FolderWin, g, b| {
                if f.dropping == Some((1 + f.panes.len(), None)) {
                    let clip = g.visible_bounds().intersect(&b);
                    items::outline(g, clip, &theme::palette());
                }
            })
            .paint_key(outlined as u64)
            .absolute()
            .inset_0();
        let preview_el = preview.map(|e| {
            let entry = e.clone();
            // (Drawn again when the file changes, or a picture's thumbnail
            // is made.)
            let offset = px(self.col_left(n));
            let scroll = self.cols.scroll.clone();
            let key = style::key((crate::folder::dated_row_key(&e), e.shown.created, crate::thumbs::made(), f32::from(offset).to_bits()));
            let preview = olo_kit::canvas(move |g, b| {
                // The painter also draws ahead of the scroll. Fit the
                // preview to the part of the column on screen.
                let start = b.left() - offset - scroll.offset().x;
                let view = Bounds::new(point(start, b.top()), size(scroll.bounds().size.width, b.size.height));
                draw_preview(g, &e, b.intersect(&view));
            })
            .paint_key(key)
            .watch_scroll_x(&self.cols.scroll)
            .size_full();
            div()
                .w(px(PREVIEW_WIDTH))
                .h_full()
                .relative()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |f: &mut FolderWin, ev: &MouseDownEvent, cx| {
                        if ev.click_count >= 2 {
                            f.open(&entry, cx);
                        }
                    }),
                )
                .child(preview)
        });
        let rest = div().flex_1().h_full().relative().children(preview_el).child(past);
        let mut columns = div().flex_1().min_h_0().relative().bg(style::c(p.document_background)).overflow_x_scroll().track_scroll(&self.cols.scroll).child(row.child(rest).children(lines));
        if crate::holder().hosted() {
            columns = columns.on_bounds_changed(cx.listener(|w: &mut Self, b: &Bounds<Pixels>, cx| {
                if w.cols.visible_width != b.size.width {
                    w.cols.visible_width = b.size.width;
                    w.col_focus = None;
                    cx.invalidate();
                }
            }));
        }
        div().size_full().flex().flex_col().child(columns).child(div().w_full().h(px(SCROLL_BAR)).relative().child(ScrollBar::horizontal(&self.cols.scroll))).into_any_element()
    }

    fn column_element(&mut self, k: usize, cx: &mut Cx<Self>) -> Element {
        let (_, entries, _) = self.column(k);
        let rows = entries.len();
        let handle = self.col_scroll(k);
        let w = self.col_w(k);
        // (What a column shows ends where its line begins.)
        let shown = w - line_width(cx.scale_factor());
        let height = rows as f32 * m::LIST_ROW + 2.0 * m::TIGHT;
        let editing_here = self.editing.as_ref().filter(|_| k == self.active).and_then(|r| self.column(k).1.iter().position(|e| e.path == r.path));
        // Editing a name, over its row in the active column (in the
        // column's content: it scrolls with it).
        let field_el = match (editing_here, &self.editing) {
            (Some(row), Some(r)) => {
                let e = self.column(k).1[row].clone();
                let cell = Bounds { origin: point(px(m::CELL_INSET - m::TIGHT), px(m::TIGHT + row as f32 * m::LIST_ROW)), size: size(px(shown - m::CELL_INSET), px(m::LIST_ROW)) };
                let l = items::layout_item(cell, &e.shown().name, items::Look::Mini, e.is_link);
                let visible = handle.bounds().size.width;
                let width = if visible > px(0.0) { visible.min(px(shown)) } else { px(shown) };
                if self.name_changed {
                    let left = px(self.col_left(k));
                    self.cols.scroll.reveal_across(cx, left, left + width);
                    handle.reveal(cx, cell.top(), cell.bottom());
                }
                // Leave the column's resize grip outside the text field.
                Some(r.element_within(cx, &l, Point::default(), Some(width - px(m::TIGHT))))
            }
            _ => None,
        };
        // Its items a row each, each drawn again only when what it shows
        // changes, and made as it comes into view: a step of the selection
        // draws the row it left and the one it's on, not every column.
        let rows_el = olo_kit::uniform_rows(rows, px(m::LIST_ROW), move |near| {
            near.map(|i| olo_kit::view_canvas::<FolderWin>(move |f, g, r| f.paint_column_row(g, r, k, i)).key_by::<FolderWin>(move |f| f.column_row_key(k, i)).id(i).w_full()).collect()
        })
        .row_key_by::<FolderWin>(move |f, i| f.column_row_key(k, i))
        .absolute()
        .left(px(0.0))
        .top(px(m::TIGHT));
        // Over them: the outline while what's dragged over would go into
        // its folder, and a band (drawn from below the items).
        let bits = |r: Option<Bounds<Pixels>>| r.map(|r| [r.origin.x, r.origin.y, r.size.width, r.size.height].map(|v| f32::from(v).to_bits()));
        let over = olo_kit::view_canvas::<FolderWin>(move |f, g, b| {
            let p = theme::palette();
            let at = |r: Bounds<Pixels>| Bounds { origin: r.origin + b.origin, size: r.size };
            if let Some(r) = f.column_outline(k) {
                items::outline(g, at(r), &p);
            }
            if let Some(r) = f.column_band_rect(k) {
                style::selection_band(g, at(r), &p);
            }
        })
        .key_by::<FolderWin>(move |f| style::key((bits(f.column_outline(k)), bits(f.column_band_rect(k)))))
        .absolute()
        .inset_0();
        let sep = olo_kit::view_canvas::<FolderWin>(move |f, g, b| {
            let p = theme::palette();
            // One line, the last of the column, which the rows of this
            // column and of the next both meet. (It was an etched pair,
            // a dark line and a light one, begun two points in from the
            // edge. On a list's ground the pair's other half doesn't
            // show, the light one in the light look and the dark one
            // in the dark: so a row selected beside it stopped a line's
            // width short of the line one saw, on one side or the
            // other; and at 1.5× and 1.75×, where a line is one device
            // pixel, a pixel of ground was left before the next
            // column, the layout review's seam. Both found while the
            // columns were given a width set by hand, which makes the
            // line something to take hold of: it is a little darker
            // for that. An etched rule is for a panel's ground,
            // `style::Rule::Etched`.)
            // (A quarter of the way from the ground to the text's
            // colour: a grey that shows on a light ground and on a dark
            // one. Darkened, as the pair's dark half was, it sank into
            // a dark ground.)
            // (Under the pointer, and held: half way, so that what can
            // be taken hold of shows, and what is held.)
            let towards_text = if f.line_is_hot(k) { 0.5 } else { 0.25 };
            let x = style::snap_coord(g, b.right()) - style::hairline(g);
            style::vline(g, x, b.top(), b.bottom(), style::c(mix(p.document_background, p.document_text, towards_text)));
        })
        .key_by::<FolderWin>(move |f| f.line_is_hot(k) as u64)
        .absolute()
        .inset_0();
        let mut inner = div()
            .relative()
            .w_full()
            .h(px(height))
            .min_h_full()
            .on_mouse_down(MouseButton::Left, cx.listener(move |f: &mut FolderWin, e: &MouseDownEvent, cx| f.column_press(k, e, cx)))
            .on_mouse_down(MouseButton::Right, cx.listener(move |f: &mut FolderWin, e: &MouseDownEvent, cx| f.column_press(k, e, cx)));
        if k == 0 {
            // The pointer held down goes on being followed past a
            // column's edge.
            inner = inner
                .on_drag_move(cx.listener(|f: &mut FolderWin, e: &MouseMoveEvent, cx| f.column_move(e, cx)))
                .on_window_mouse_up(cx.listener(|f: &mut FolderWin, e: &MouseUpEvent, cx| f.column_release(e, cx)));
        }
        div()
            .w(px(w))
            .h_full()
            .relative()
            .child(sep)
            .child(div().absolute().top_0().bottom_0().left_0().w(px(shown)).child(ScrollView::new(&handle).border(false).auto_hide(true).child(inner.child(rows_el).child(over).children(field_el))))
            .into_any_element()
    }
}

/// Draw at the image's device size and return any project summary.
/// Ask the worker for a smaller image if a portrait is too tall.
fn preview_picture(g: &mut Painter, e: &Entry, center: Point<Pixels>, width: f32, height: f32) -> Option<std::sync::Arc<str>> {
    let p = theme::palette();
    let scale = g.scale_factor();
    let thumb = if (e.kind == Kind::Image || e.kind.is_project()) && !fs::is_remote(&e.path) && height >= crate::thumbs::TINY as f32 {
        let limit = (height * scale).round() as u32;
        items::small_of(e).and_then(|of| {
            let get = |side| crate::thumbs::of(e, of, side, 1.0);
            let thumb = get((width * scale).round() as u32)?;
            if thumb.size.1 > limit { get(limit) } else { Some(thumb) }
        })
    } else {
        None
    };
    if let Some(thumb) = thumb {
        let image = style::snap_centred(g, center, thumb.size.0 as f32 / scale, thumb.size.1 as f32 / scale);
        let _ = g.paint_image(image, Default::default(), thumb.image, 0, false);
        let edge = Bounds::from_corners(point(image.left() - px(1.0), image.top() - px(1.0)), point(image.right() + px(1.0), image.bottom() + px(1.0)));
        style::frame_rect(g, edge, style::shade(&p, p.document_background, 1.15));
        thumb.summary
    } else {
        let side = height.min(PREVIEW_ICON);
        let icon = style::snap_centred(g, center, side, side);
        icons::paint(g, icon, items::icon_of(e));
        if let Some(done) = e.progress() {
            items::paint_progress(g, icon, done, &p);
        }
        None
    }
}

/// The preview after the last column. Keep the name visible and show
/// only complete rows above the horizontal scroll bar.
fn draw_preview(g: &mut Painter, e: &Entry, shown: Bounds<Pixels>) {
    let left = shown.left() + px(m::WINDOW_INSET);
    let right = shown.right() - px(m::WINDOW_INSET);
    let width = right - left;
    let mut y = shown.top() + px(m::WINDOW_INSET);
    let bottom = shown.bottom() - px(m::TIGHT);
    let line = style::PLAIN_SIZE * style::LINE_HEIGHT;
    let rows = (f32::from(bottom - y) / line).floor().min(3.0) as usize;
    if rows == 0 || width < px(items::ICON) {
        return;
    }
    // The preview fits its own column. The file rows beside it scroll independently.
    olo_kit::review::container(g, shown);
    let p = theme::palette();
    let bold = style::ui_font(FontWeight::BOLD);
    let name = items::wrap_lines(&style::one_line(&e.shown().name), &bold, width, rows);
    // Fit the facts to the visible part of the preview, before choosing
    // the picture. A narrow pane can use a second line for the value.
    let plain = style::ui_font(FontWeight::NORMAL);
    let gap = px(m::TIGHT);
    let available = shown.size.width - gap * 2.;
    let mut keys = px(0.);
    let mut values = px(0.);
    let date = |key: &'static str, stamp: Option<_>| {
        let parts = stamp.and_then(olo_kit::files::format_time_parts);
        let value = parts.as_ref().map_or_else(|| crate::info::date_value(None), |(day, time)| olo_kit::clock::with_time(day, time));
        (key, value, parts)
    };
    let size = e.size_text_within(f32::from(available)).to_string();
    let measure = |s: &str| style::text_width(s.to_owned(), style::SMALL_SIZE, plain.clone()).ceil();
    let facts = [("Size:", size, None), date("Created:", e.shown.created), date("Modified:", e.modified)].map(|(k, v, parts)| {
        let k = olo_kit::words::label_name(olo_kit::words::tr(k));
        let key = style::text_width(k, style::SMALL_SIZE, plain.clone()).ceil();
        let value = measure(&v);
        if key > available {
            return None;
        }
        // Wrap the date before the clock reaches the edge of the
        // preview. Keep the period with the hour on the second line.
        let parts = if value > width
            && let Some((day, time)) = parts
        {
            if measure(&day).max(measure(&time)) > available {
                return None;
            }
            Some((day, time))
        } else if value > available {
            return None;
        } else {
            None
        };
        keys = keys.max(key);
        values = values.max(value);
        Some((k, v, parts))
    });
    let inset = ((shown.size.width - keys - values) / 2. - gap).floor().min(px(m::WINDOW_INSET));
    let stacked = inset < gap;
    let lines = facts.iter().flatten().map(|(_, _, parts)| 1 + usize::from(stacked) + usize::from(parts.is_some())).sum::<usize>();
    // A value on its own line belongs to the label above it.
    // Leave a gap before the next label, including when sizing the picture.
    let between = if stacked { m::TIGHT } else { 0. };
    let gaps = facts.iter().flatten().count().saturating_sub(1);
    let facts_height = lines as f32 * m::LABEL_ROW + gaps as f32 * between;
    let room = f32::from(bottom - y) - name.len() as f32 * line - m::SPACING;
    let mut height = room - m::LABEL_ROW - m::SPACING - facts_height;
    // Keep room for up to two project lines. A smaller thumbnail still
    // supplies the summary, but below TINY we can only draw the icon.
    let tiny = crate::thumbs::TINY as f32;
    if height >= tiny + m::SPACING + m::LABEL_ROW && matches!(items::small_of(e), Some(crate::thumbs::Of::Project(_))) && !fs::is_remote(&e.path) {
        height = (height - m::SPACING - 2.0 * m::LABEL_ROW).max(tiny);
    }
    let sizes = [PREVIEW_IMAGE * 0.75, 128.0, PREVIEW_ICON, 64.0, items::ICON, 32.0, items::MINI];
    let x = shown.center().x;
    let mut summary = None;
    if let Some(h) = sizes.into_iter().find(|&h| h <= height && px(h) <= width) {
        let w = if h == PREVIEW_IMAGE * 0.75 && width >= px(PREVIEW_IMAGE) { PREVIEW_IMAGE } else { h };
        summary = preview_picture(g, e, point(x, y + px(h / 2.0)), w, h);
        y += px(h + m::SPACING);
    }
    for line_text in name {
        let at = style::label(g, x, y + px(m::LABEL_ROW / 2.0), Align::Center, line_text.clone(), style::PLAIN_SIZE, bold.clone(), style::c(p.document_text));
        olo_kit::agent::record(g, olo_kit::agent::Node::label(line_text, at));
        y += px(line);
    }
    if y + px(line) > bottom {
        return;
    }
    style::label_fit(g, x, y + px(m::LABEL_ROW / 2.0), Align::Center, e.kind_text(), style::PLAIN_SIZE, plain.clone(), style::disabled_text(&p), width);
    y += px(m::LABEL_ROW + m::SPACING);
    if let Some(note) = summary {
        // A date can need three lines including its label.
        let room = bottom - y - px(facts_height + m::SPACING);
        let rows = (f32::from(room) / m::LABEL_ROW).floor().clamp(0.0, 2.0) as usize;
        let lines = items::project_lines(e.kind, &note, width, rows);
        if let Some(at) = items::paint_project(g, &lines, point(x, y + px(m::LABEL_ROW / 2.0)), Align::Center, width, m::LABEL_ROW, style::c(p.document_text)) {
            olo_kit::agent::record(g, olo_kit::agent::Node::label(note, at));
            y += px(lines.len() as f32 * m::LABEL_ROW + m::SPACING);
        }
    }
    let split = x.min(shown.right() - inset - values - gap).max(shown.left() + inset + keys + gap);
    let (kx, key_align, vx, value_align) = if stacked { (x, Align::Center, x, Align::Center) } else { (split - gap, Align::Right, split + gap, Align::Left) };
    let step = px(m::LABEL_ROW);
    for (k, v, parts) in facts.into_iter().flatten() {
        let extra = usize::from(stacked) + usize::from(parts.is_some());
        if y + step * (1 + extra) as f32 > bottom {
            break;
        }
        if stacked {
            // Each line is centered across the preview. Its left edge depends on the words.
            for row in 0..=extra {
                let top = y + step * row as f32;
                olo_kit::review::band(g, Bounds::from_corners(point(shown.left(), top), point(shown.right(), top + step)));
            }
        }
        let key = style::label(g, kx, y + step / 2., key_align, k, style::SMALL_SIZE, plain.clone(), style::disabled_text(&p));
        if stacked {
            y += step;
        }
        let at = |g: &mut Painter, y: Pixels, text: String| style::label(g, vx, y + step / 2., value_align, text, style::SMALL_SIZE, plain.clone(), style::c(p.document_text));
        let value = if let Some((day, time)) = parts {
            let first = at(g, y, day);
            y += step;
            first.union(&at(g, y, time))
        } else {
            at(g, y, v.clone())
        };
        olo_kit::agent::record(g, olo_kit::agent::Node::label(format!("{k} {v}"), key.union(&value)));
        y += step + px(between);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn right_enters_the_folder_left_selected_after_a_range_shrinks() {
        use olo_kit::lint;

        crate::test_language::in_language("en", || {
            let _lint = lint::Lint::new();
            let scratch = crate::test_dir::new("column-range-");
            let root = scratch.path().to_owned();
            let folder = root.join("Drafts");
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(folder.join("Page"), "Draft").unwrap();
            std::fs::write(root.join("Notes"), "Notes").unwrap();
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Files", 420., 360.), move |cx| FolderWin::new(1, root, crate::ViewMode::Columns, false, cx));
            lint::until_drawn(&window, "the folder and its sibling", |v, _| !v.loading && v.entries.len() == 2);
            let press = |key: &'static str| lint::drawn(&window, move |cx| cx.headless_key(key)).recv_timeout(lint::DRAWN_GUARD).unwrap();
            let current = || lint::drawn(&window, |cx| cx.update_main_view(|v: &mut FolderWin, _| v.current_dir()).unwrap());
            let location = || lint::drawn(&window, |cx| cx.update_main_view(|v: &mut FolderWin, _| v.location()).unwrap());
            press("home");
            press("shift-down");
            press("right");
            assert_eq!(current(), scratch.path());
            press("shift-up");
            press("right");
            assert_eq!(current(), folder);
            press("left");
            for (command, expected) in [("invert", scratch.path()), ("invert", folder.as_path()), ("select-all", scratch.path())] {
                window.update(move |view, cx| view.run(command, cx));
                assert_eq!(location(), expected, "{command}");
            }
            window.close();
        });
    }

    #[test]
    fn a_host_can_show_two_default_columns_without_clipping_their_labels() {
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            let column = paired_width(331., scale).unwrap();
            assert!(column * 2. <= 331. - m::WINDOW_INSET && column * 2. > 329. - m::WINDOW_INSET);
            assert_eq!((column * scale).round(), column * scale);
            assert_eq!(paired_width(279., scale), None);
        }
    }

    #[test]
    fn a_narrow_column_keeps_the_number_before_the_extension() {
        crate::test_language::in_language("en", || {
            use olo_kit::lint;
            let scratch = crate::test_dir::new("numbered-files-");
            let root = scratch.path().to_owned();
            for i in 1..=2 {
                std::fs::write(root.join(format!("Quarterly budget for the team {i}.backup")), "").unwrap();
            }
            let _lint = lint::Lint::new();
            crate::widths::set(&root, Some(TrackerSettings::COLUMN_WIDTH_LEAST), false);
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Files", 420., 360.), move |cx| FolderWin::new(1, root, crate::ViewMode::Columns, false, cx));
            lint::until_drawn(&window, "both files", |v, _| v.entries.len() == 2);
            for scale in [1., 1.25, 1.5, 1.75, 2.] {
                lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
                let words = lint::drawn(&window, olo_kit::review::drawn_text).into_iter().map(|text| text.label).collect::<Vec<_>>();
                for suffix in ["1.backup", "2.backup"] {
                    assert!(words.iter().any(|name| name.ends_with(suffix)), "{suffix} at {scale}×: {words:?}");
                }
            }
            window.close();
        });
    }

    #[test]
    fn dragging_inside_a_long_name_does_not_resize_the_column() {
        use olo_kit::lint;

        // A drag that reaches the splitter saves the column width.
        if !lint::own_program_in_own_state(std::thread::current().name().unwrap(), |_| {}) {
            return;
        }
        let _lint = lint::Lint::new();
        let scratch = crate::test_dir::new("column-rename-");
        let root = scratch.path().to_owned();
        let file = root.join("Sunrise over the mountains and the lake in winter.png");
        std::fs::write(&file, "").unwrap();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Files", 560., 380.), move |cx| FolderWin::new(1, root, crate::ViewMode::Columns, false, cx));
        lint::until_drawn(&window, "the file", |v, _| !v.loading && v.entries.len() == 1);
        window.update(move |v, cx| {
            v.edit_name(&file, cx);
            cx.invalidate();
        });
        lint::drawn(&window, |cx| cx.set_headless_scale(1.5));
        // The display reports the scale back to the window in a resize event.
        lint::until_drawn(&window, "the name editor at 1.5×", |_, cx| cx.scale_factor() == 1.5 && !cx.resize_pending() && !cx.commit_held());
        let (field, before) = lint::drawn(&window, |cx| {
            let nodes = cx.agent_nodes();
            let field = nodes.iter().find(|n| n.role == "TextInput" && n.focused).unwrap().bounds;
            let edge = nodes.iter().find(|n| n.role == "Splitter").unwrap().bounds.left();
            (field, edge)
        });
        let start = point(field.right() - px(0.5), field.center().y);
        let end = point(start.x - px(40.), start.y);
        let left = MouseButton::Left;
        lint::drawn(&window, move |cx| cx.headless_button(start, left, true)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        lint::drawn(&window, move |cx| cx.headless_move(end, Some(left), Default::default())).recv_timeout(lint::DRAWN_GUARD).unwrap();
        lint::drawn(&window, move |cx| cx.headless_button(end, left, false)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        let after = lint::drawn(&window, |cx| cx.agent_nodes().into_iter().find(|n| n.role == "Splitter").unwrap().bounds.left());
        assert_eq!(after, before, "dragging over text moved the column edge");
        window.close();
    }

    #[test]
    fn a_short_column_preview_keeps_the_name_and_whole_rows_above_the_scroll_bar() {
        crate::test_language::in_language("en", || {
            use olo_kit::lint;
            let _lint = lint::Lint::new();
            let scratch = crate::test_dir::new("preview-height-");
            let root = scratch.path().to_owned();
            std::fs::write(root.join("Notes.txt"), "Notes").unwrap();
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Files", 600., 380.), move |cx| FolderWin::new(1, root, crate::ViewMode::Columns, false, cx));
            lint::until_drawn(&window, "the file", |v, _| !v.loading && v.entries.len() == 1);
            // A date whose width almost fills the value column at full size.
            let stamp = Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_798_672_500));
            window.update(move |v, cx| {
                v.entries[0].shown.created = stamp;
                v.entries[0].modified = stamp;
                v.choose(0, 0);
                cx.invalidate();
            });
            for height in [350., 334., 322., 289., 273., 207., 160., 380.] {
                let size = size(px(600.), px(height));
                lint::drawn(&window, move |cx| cx.resize_window(size));
                lint::until_drawn(&window, "the resized preview", move |_, cx| !cx.resize_pending() && cx.viewport_size() == size);
                let labels = lint::drawn(&window, |cx| {
                    cx.agent_nodes()
                        .into_iter()
                        .filter(|n| n.role == "Label")
                        .filter_map(|n| {
                            let text = n.name?;
                            let whole = !n.bounds.is_empty() && n.clip.is_none_or(|clip| n.bounds.is_contained_within(&clip));
                            Some((text, whole))
                        })
                        .collect::<Vec<_>>()
                });
                let visible = |prefix: &str| labels.iter().any(|(s, whole)| *whole && s.starts_with(prefix));
                assert!(visible("Notes.txt"), "missing preview name at {height} pt in {labels:?}");
                for label in ["Size ", "Created ", "Modified "] {
                    if height >= 322. || labels.iter().any(|(s, _)| s.starts_with(label)) {
                        assert!(visible(label), "incomplete {label}row at {height} pt in {labels:?}");
                    }
                }
            }
            // Agent labels also include the full text of shortened dates.
            let date = fs::format_time(stamp);
            let drawn = lint::drawn(&window, olo_kit::review::drawn_text);
            assert_eq!(drawn.iter().filter(|t| t.label == date).count(), 2, "expected both dates in full: {drawn:?}");
            window.close();
        });
    }

    #[test]
    fn a_narrow_column_preview_keeps_the_date_and_its_german_label_together() {
        crate::test_language::in_language("de", || {
            use olo_kit::{clock, lint, review};
            let _lint = lint::Lint::new();
            let scratch = crate::test_dir::new("preview-dates-");
            let root = scratch.path().to_owned();
            std::fs::write(root.join("Probe.txt"), b"Notes").unwrap();
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Files", 420., 380.), move |cx| FolderWin::new(1, root, crate::ViewMode::Columns, false, cx));
            lint::until_drawn(&window, "the file", |v, _| !v.loading && v.entries.len() == 1);
            // The German label and this timestamp used to miss the period
            // marker on screen even though agents saw the full date.
            let stamp = Some(std::time::UNIX_EPOCH - std::time::Duration::from_nanos(1));
            window.update(move |v, cx| {
                v.entries[0].shown.created = None;
                v.entries[0].modified = stamp;
                v.choose(0, 0);
                cx.invalidate();
            });
            let known = Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_798_727_400));
            for (width, height, h24, birth) in [
                (420., 380., false, None),
                (640., 380., false, None),
                (360., 380., false, None),
                (320., 380., false, None),
                (320., 191., false, known),
                (320., 300., false, known),
                (320., 380., true, None),
            ] {
                let size = size(px(width), px(height));
                window.update(move |v, cx| {
                    v.entries[0].shown.created = birth;
                    clock::set_twenty_four_hour(h24);
                    cx.resize_window(size);
                    cx.invalidate();
                });
                lint::until_drawn(&window, "the resized preview", move |_, cx| !cx.resize_pending() && cx.viewport_size() == size);
                let date = fs::format_time(stamp);
                let (labels, drawn) = lint::drawn(&window, |cx| {
                    let labels = cx
                        .agent_nodes()
                        .into_iter()
                        .filter(|n| n.role == "Label" && !n.bounds.is_empty() && n.clip.is_none_or(|clip| n.bounds.is_contained_within(&clip)))
                        .filter_map(|n| n.name.map(|text| (text, n.bounds)))
                        .collect::<Vec<_>>();
                    (labels, review::drawn_text(cx))
                });
                let file_size = fs::format_size(5);
                let visible = |s: &str| drawn.iter().any(|t| t.label == s && t.rect.left() >= m::TIGHT && t.rect.right() <= width - m::TIGHT);
                let field = |s: &str| labels.iter().find(|(text, _)| text == s).unwrap_or_else(|| panic!("missing {s} at {width} × {height}: {labels:?}")).1;
                let bytes = field(&format!("Größe {file_size}"));
                assert!(visible("Größe") && visible(&file_size), "{drawn:?}");
                if height == 191. {
                    assert!(drawn.iter().all(|t| t.label != "Erstellt" && t.label != "Geändert"), "partial date below the size: {drawn:?}");
                    continue;
                }
                let created = field(if birth.is_some() { "Erstellt 31. Dez. 2026, 2:30 PM" } else { "Erstellt —" });
                let modified = field(&format!("Geändert {date}"));
                assert!(visible("Erstellt") && visible("Geändert"), "{drawn:?}");
                if birth.is_some() {
                    assert!(visible("31. Dez. 2026") && visible("2:30 PM"), "{drawn:?}");
                } else {
                    assert!(visible("—"), "{drawn:?}");
                }
                if width <= 360. {
                    assert!(bytes.bottom() + px(m::TIGHT) <= created.top() && created.bottom() + px(m::TIGHT) <= modified.top(), "stacked facts at {width} × {height}: {labels:?}");
                    assert!(visible("31. Dez. 1969") && visible(if h24 { "23:59" } else { "11:59 PM" }), "{drawn:?}");
                } else {
                    assert!(visible(&date), "short date at {width} pt: {drawn:?}");
                }
            }
            // At the right end the entire preview is available again.
            window.update(|v, cx| {
                v.cols.scroll.set_offset(cx, point(-v.cols.scroll.max_offset().width, px(0.)));
            });
            let drawn = lint::drawn(&window, review::drawn_text);
            let full = fs::format_time(stamp);
            assert!(drawn.iter().any(|t| t.label == full), "{drawn:?}");
            // A shorter 24-hour timestamp can fit into the last few
            // points at the edge. It needs the same inset as a longer one.
            window.update(|v, cx| {
                olo_kit::words::set("en");
                v.entries[0].modified = Some(std::time::UNIX_EPOCH - std::time::Duration::from_secs(315_619_200));
                v.cols.scroll.set_offset(cx, point(px(0.), px(0.)));
                cx.invalidate();
            });
            let drawn = lint::drawn(&window, review::drawn_text);
            for part in ["Jan 1, 1960", "00:00"] {
                assert!(drawn.iter().any(|t| t.label == part && t.rect.right() <= 320. - m::WINDOW_INSET), "{drawn:?}");
            }
            window.close();
        });
    }

    /// A line dragged sizes the column it comes after, alone: point for
    /// point, so the line stays under the pointer. Whole points, and never
    /// past the least and the most.
    #[test]
    fn a_dragged_line_sizes_its_column_alone() {
        assert_eq!(dragged_width(220.0, 30.0), 250);
        assert_eq!(dragged_width(220.0, -30.0), 190);
        assert_eq!(dragged_width(220.0, 30.4), 250);
        // Held within what a column may be.
        assert_eq!(dragged_width(220.0, -500.0), TrackerSettings::COLUMN_WIDTH_LEAST);
        assert_eq!(dragged_width(220.0, 5000.0), TrackerSettings::COLUMN_WIDTH_MOST);
        // From a width the window had narrowed (a tile narrower than the
        // kept width): the drag starts from what was on screen.
        assert_eq!(dragged_width(180.0, 10.0), 190);
    }

    /// The settings' width is every column's whose folder has none of its
    /// own.
    #[test]
    fn the_settings_set_the_width_of_folders_unsized() {
        let saved = |w| TrackerSettings { column_width: w, ..Default::default() };
        assert!(follow_settings(&saved(300)));
        assert_eq!(column_width(), 300.0);
        assert!(!follow_settings(&saved(300)), "the same again is nothing to draw");
        // Out of range, as a file might say: held to the range.
        assert!(follow_settings(&saved(9)));
        assert_eq!(column_width(), f32::from(TrackerSettings::COLUMN_WIDTH_LEAST));
        assert!(follow_settings(&saved(TrackerSettings::COLUMN_WIDTH)));
        assert_eq!(column_width(), 220.0);
    }

    #[test]
    fn a_menu_press_keeps_its_target_across_a_new_listing() {
        crate::test_language::in_language("en", || {
            let scratch = crate::test_dir::new("tracker-press-");
            let root = scratch.path().to_owned();
            let archive = root.join("Archive");
            let notes = root.join("Notes");
            let reports = root.join("Reports");
            std::fs::create_dir(&archive).unwrap();
            std::fs::write(&notes, "Draft").unwrap();
            let listing = vec![fs::entry(&archive).unwrap(), fs::entry(&notes).unwrap()];
            std::fs::create_dir_all(reports.join("January")).unwrap();
            let added = crate::watch::Change::Item { dir: root.clone(), path: reports.clone(), entry: fs::entry(&reports) };
            let built = root.clone();
            let (send, receive) = std::sync::mpsc::channel();
            let mut lint = olo_kit::lint::Lint::new();
            lint.tree_after(
                &olo_kit::WindowOptions::new("Files", 820.0, 380.0),
                move |cx| FolderWin::new(1, built.clone(), crate::ViewMode::Columns, false, cx),
                move |view, cx| {
                    view.history.push(reports.join("January"));
                    view.listed(&root, view.root_generation, Ok(listing), None, None, None);
                    view.request(None);
                    view.go(1, cx);
                    view.list.select_all(2);
                    let down = MouseDownEvent { button: MouseButton::Right, ..Default::default() };
                    view.remember_column_press(0, Some(1), &down, false);
                    view.apply(&[added], cx);
                    let press = view.take_column_press().unwrap();
                    view.select_for_column_menu(press.col, press.row);
                    send.send((press.row, view.selected_paths(), view.pending_select.is_empty())).unwrap();
                },
            );
            assert_eq!(receive.try_recv().unwrap(), (Some(2), vec![archive, notes], true));
        });
    }

    #[test]
    fn presses_and_bands_end_when_their_targets_go_away() {
        crate::test_language::in_language("en", || {
            let scratch = crate::test_dir::new("tracker-press-");
            let root = scratch.path().to_owned();
            let child = root.join("Archive");
            let note = child.join("Notes");
            std::fs::create_dir(&child).unwrap();
            std::fs::write(&note, "Draft").unwrap();
            let entry = fs::entry(&note).unwrap();
            std::fs::rename(&note, child.join("Original")).unwrap();
            std::fs::write(&note, "Draft").unwrap();
            let replacement = fs::entry(&note).unwrap();
            let (send, receive) = std::sync::mpsc::channel();
            let mut lint = olo_kit::lint::Lint::new();
            lint.tree_after(
                &olo_kit::WindowOptions::new("Files", 820.0, 380.0),
                move |cx| FolderWin::new(1, root.clone(), crate::ViewMode::Columns, false, cx),
                move |view, _| {
                    let down = MouseDownEvent { button: MouseButton::Left, ..Default::default() };
                    view.open_column(0, child.clone(), false);
                    let generation = view.panes[0].generation;
                    view.listed(&child, generation, Ok(vec![entry.clone()]), None, None, None);
                    view.remember_column_press(1, Some(0), &down, true);
                    view.listed(&child, generation, Ok(vec![replacement]), None, None, None);
                    let replaced = view.take_column_press().is_none();
                    view.remember_column_press(1, None, &down, false);
                    view.listed(&child, generation, Ok(vec![]), None, None, None);
                    let band = view.take_column_press().is_none();
                    view.listed(&child, generation, Ok(vec![entry]), None, None, None);
                    view.remember_column_press(1, Some(0), &down, false);
                    view.listed(&child, generation, Err("Moved".into()), None, None, None);
                    send.send((replaced, band, view.take_column_press().is_none())).unwrap();
                },
            );
            assert_eq!(receive.try_recv().unwrap(), (true, true, true));
        });
    }
}
