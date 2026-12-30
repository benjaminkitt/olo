//! DiskUsage: where the space on a disk has gone, and getting it back.
//! Haiku's DiskUsage (a ring chart of the folder, rings outwards for
//! what's inside; click into a folder, click the middle to go back up)
//! beside a list of the folder's contents by size, with a Collector
//! along the bottom, as DaisyDisk has: drag what you don't need into it
//! (or ⌘D), see how much it adds up to, then move it all to the Trash or
//! delete it. Scanning runs on a thread (scan.rs) and the chart grows as
//! it goes. On Olo's own kit (olo-kit): one view on its window's looper,
//! told how the scan is going and what was removed by the threads that
//! do them.

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

mod chart;
mod collector;
mod embedded;
mod saved_paths;
mod scan;
mod trash_undo;
mod volumes;

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use olo_kit::{
    BorderStyle, Bounds, ClickEvent, ClipboardItem, Cx, Element, FontWeight, Hsla, InteractiveElement as _, KeyDownEvent, Menu, MenuBar, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Painter, ParentElement as _, Pixels, Point, ScrollHandle, SharedString, Size, Styled as _, View, WindowOptions, clipboard, div,
    file_panel::{self, FilePanel, PanelResult},
    files::{format_size, kind_for},
    icons,
    instance::{self, Launch},
    menu, metrics as m, point, px, size, style, theme, tracker,
    undo::{History, Purpose},
    widgets::{Button, Column, ColumnListView, HEADER_HEIGHT, ListModel, SCROLL_BAR, ScrollView, StringView, dashboard, level_bar, open_alert, paragraph_height},
};
use olo_kit_base::{numbers::integer as count, words::grouped_count as plural};
use olo_theme::mix;
use scan::{NodeId, ROOT, Scan};
use serde::{Deserialize, Serialize};
use volumes::Volume;

const APP_ID: &str = "olo.disk-usage";
/// Fits a vertical third of the smallest screen beside Deskbar (349
/// points of content), including the window frame.
const MIN_WIDTH: f32 = 346.0;
/// Fits a horizontal third of the smallest screen, including the window tab.
const MIN_HEIGHT: f32 = 220.0;
/// Below this side the rings give way (CLAUDE.md, "Every tiling layout").
const CHART_LEAST: f32 = 200.0;
/// Below this viewport height the hint and the Collector's chips give way.
const SHORT: f32 = 360.0;
const CHIP_HEIGHT: f32 = 20.0;
// Each line of the expanded well shares its center with a button.
const COLLECTOR_ROW: f32 = CHIP_HEIGHT + 2.0 * m::TIGHT;
const COLLECTOR_HEIGHT: f32 = 2.0 * COLLECTOR_ROW + m::TIGHT;

fn collector_row(folded: bool) -> f32 {
    if folded { m::CONTROL_HEIGHT } else { COLLECTOR_ROW }
}
/// The list's name column at its least, and the room of the columns
/// after it (size, its bar and files, with their gaps).
const NAME_LEAST: f32 = 120.0;
const OTHER_COLUMNS: f32 = 208.0;
/// The files' column: it gives way first where the name would be left
/// less than its least (a third of the smallest screen beside Deskbar:
/// "Files" was cut to "Fi" over a sideways scroll bar).
const FILES_COLUMN: f32 = 76.0;
/// The middle's two lines of words, their middles this far apart.
const HUB_LINES: f32 = 16.0;
/// The box the middle's words go in, across and down, in its radius:
/// its corners on the circle (0.8² + 0.6² = 1).
const HUB_BOX: (f32, f32) = (1.6, 1.2);

#[derive(Debug, PartialEq)]
enum Layout {
    Beside(f32),
    Stacked(f32),
    ListOnly,
}

/// The rings and list in the space between the toolbar and status.
/// Keep their shared edge on a device pixel at fractional scales.
fn layout(width: f32, height: f32, scale: f32) -> Layout {
    let snap = |side: f32| (side * scale).floor() / scale;
    let list_least = NAME_LEAST + OTHER_COLUMNS + 2.0 + SCROLL_BAR;
    let side = height.min(width * 0.56).min(width - m::SPACING - list_least);
    if side >= CHART_LEAST {
        Layout::Beside(snap(side))
    } else if height >= CHART_LEAST + m::SPACING + HEADER_HEIGHT + 5.0 * m::LIST_ROW + 4.0 {
        Layout::Stacked(snap(width.min(0.4 * height)))
    } else {
        Layout::ListOnly
    }
}

fn body_height(viewport: f32, status: f32, collector: Option<f32>) -> f32 {
    viewport - menu::BAR_HEIGHT - 2.0 * m::WINDOW_INSET - m::CONTROL_HEIGHT - 2.0 * m::SPACING - status - collector.map_or(0.0, |h| m::SPACING + h)
}

/// What the window is told: by the scan, its workers, a launch, and
/// what's in it.
#[doc(hidden)]
pub enum Msg {
    Tick,
    Volumes(Vec<Volume>),
    /// Moved to the Trash or deleted: what went (and, moved to the Trash,
    /// where it is there), and what couldn't (name, why).
    Removed {
        gone: Vec<NodeId>,
        trashed: Vec<trash_undo::Entry>,
        retry: Vec<NodeId>,
        failed: Vec<(String, String)>,
    },
    /// Put back from the Trash (Undo): each item and where it went, and
    /// what couldn't be.
    PutBack {
        purpose: Purpose,
        restored: trash_undo::Restored,
    },
    /// Scan this folder (a launch's, a button's, the panel's).
    Scan(PathBuf),
    /// Deleting these for good was confirmed.
    Delete(u64, Vec<NodeId>),
    Picked(Option<PathBuf>),
    Command(String),
    ItemCommand(u64, NodeId, String),
    /// The list's selection changed.
    Selected,
    Open(usize),
    Context(usize, Point<Pixels>),
    /// A row dragged off.
    Drag(usize),
}

/// What Edit ▸ Undo takes back: items moved to the Trash (each and where
/// it is there), or put back from it (Redo moves them again). Deleting
/// for good says it can't be undone, and isn't.
#[derive(Debug, Clone)]
enum Step {
    Trashed(Vec<trash_undo::Entry>),
    PutBack(Vec<NodeId>),
}

impl Step {
    // Receipts name the old parent. Restoring into a new folder there
    // would put a child outside its scanned folder.
    fn forget(history: &mut History<Self>, tree: &scan::Tree, roots: HashSet<NodeId>, descendants_only: bool) {
        let keep = |mut id: NodeId| {
            if descendants_only {
                id = tree.nodes[id as usize].parent;
            }
            while id != ROOT {
                if roots.contains(&id) {
                    return false;
                }
                id = tree.nodes[id as usize].parent;
            }
            true
        };
        history.retain_mut(|step| match step {
            Step::Trashed(entries) => {
                entries.retain(|entry| keep(entry.id));
                !entries.is_empty()
            }
            Step::PutBack(ids) => {
                ids.retain(|&id| keep(id));
                !ids.is_empty()
            }
        });
    }
}

/// What comes back after an upgrade or reload.
#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(from = "saved_paths::Stored", into = "saved_paths::Stored")]
struct Saved {
    root: Option<PathBuf>,
    folder: Option<PathBuf>,
    // Older readers expect paths here. Keep items for review out of this list.
    collected: Vec<PathBuf>,
    identities: Vec<scan::Identity>,
    review: Vec<ReviewItem>,
}

#[derive(Clone, Serialize, Deserialize)]
struct ReviewItem {
    path: PathBuf,
    changed: bool,
    #[serde(skip)]
    directory: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReviewChoice {
    Show(usize),
    Remove(usize),
    View(NodeId),
    Drop(NodeId),
}

impl ReviewItem {
    fn name(&self) -> String {
        style::one_line(&self.path.file_name().unwrap_or_default().to_string_lossy()).into_owned()
    }

    fn status(&self) -> &'static str {
        if self.changed { olo_kit::words::tr("changed") } else { olo_kit::words::tr("unverified") }
    }

    fn location(&self, tree: &scan::Tree) -> (NodeId, Option<NodeId>) {
        if let Some(id) = tree.find(&self.path) {
            return (tree.nodes[id as usize].parent, Some(id));
        }
        // The entry or one of its enclosing folders may have disappeared.
        let folder = self.path.ancestors().skip(1).find_map(|p| tree.find(p).filter(|&id| tree.nodes[id as usize].dir));
        (folder.unwrap_or(ROOT), None)
    }
}

impl Saved {
    fn separate_unverified(&mut self) {
        if self.identities.len() != self.collected.len() {
            self.review.extend(self.collected.drain(..).map(|path| ReviewItem { path, changed: false, directory: false }));
            self.identities.clear();
        }
    }

    // A new choice during a rescan supersedes that path in the pending save.
    fn forget(&mut self, path: &Path) {
        self.separate_unverified();
        self.review.retain(|item| item.path != path);
        if let Some(index) = self.collected.iter().position(|p| p == path) {
            self.collected.remove(index);
            self.identities.remove(index);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChartTarget {
    Hub,
    Item(NodeId),
}

/// A press on a slice may turn into a drag.
#[derive(Default, Clone, Copy)]
struct Pointer {
    at: Option<Point<Pixels>>,
    pressed: Option<(Point<Pixels>, ChartTarget)>,
}

/// A row as the list draws it: its name, size, whether a folder, its
/// files, its icon and its bar's colour.
struct Shown {
    name: String,
    size: u64,
    dir: bool,
    files: u64,
    icon: &'static str,
    bar: Hsla,
}

/// A disk scan with a volume picker, rings, file list and Collector.
pub struct UsagePane {
    host: Option<embedded::Host>,
    epoch: u64,
    geometry: std::cell::Cell<Option<chart::Geometry>>,
    volumes: Option<Vec<Volume>>,
    volumes_scroll: ScrollHandle,
    scan: Option<Scan>,
    /// The folder shown.
    folder: NodeId,
    selected: Option<NodeId>,
    // Show highlights a replacement. Only a new choice can target it for removal.
    reviewing: Option<NodeId>,
    list: ListModel,
    /// The list's rows: (folder, tree generation, sort) they were made for.
    rows: (NodeId, u64, Option<(usize, bool)>, Vec<NodeId>),
    /// What `body` last laid out, for the drawing and the pointer: the
    /// chart's slices, the list's rows as drawn, the folder's size.
    slices: Arc<Vec<chart::Slice>>,
    shown: Vec<Shown>,
    total: u64,
    collected: Vec<NodeId>,
    review: Vec<ReviewItem>,
    /// Being dragged towards the Collector, and where the pointer is.
    drag: Option<NodeId>,
    drag_at: Point<Pixels>,
    /// Where the Collector's well was drawn last (a drop's target), and
    /// where the pointer is in it.
    collector: Option<Bounds<Pixels>>,
    collector_focus: olo_kit::FocusHandle,
    well_at: Option<Point<Pixels>>,
    pointer: Pointer,
    /// Moving to the Trash or deleting: what's said meanwhile, and the
    /// flag that stops it.
    busy: Option<(String, Arc<AtomicBool>)>,
    /// To go back to once the scan has found them (after a reload).
    restore: Option<Saved>,
    /// Edit ▸ Undo and Redo (this scan's: a new one forgets them).
    history: History<Step>,
    /// Why the move to the Trash under way was made (Redo's, or done).
    removing_as: Option<Purpose>,
}

type DiskUsage = UsagePane;

fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

/// The list's columns in `room` (inside its border and scroll bar): the
/// name takes what the others leave, at least `NAME_LEAST`, the files'
/// column giving way where that's too little.
fn list_columns(room: f32) -> Vec<Column> {
    let files = room - OTHER_COLUMNS >= NAME_LEAST;
    let others = if files { OTHER_COLUMNS } else { OTHER_COLUMNS - FILES_COLUMN };
    let mut columns = vec![Column::new("Name", (room - others).max(NAME_LEAST)), Column::new("Size", 76.0).right(), Column::new("", 50.0)];
    if files {
        columns.push(Column::new("Files", FILES_COLUMN).right());
    }
    columns
}

/// The folder's path as it fits `room`, `width` measuring: whole; else
/// "…/" and as many of its last folders as fit, the one shown last
/// ("…/qa/fixtures": cut at its end, "/var…" said nothing of where it
/// is); else that folder's name alone ("/" the root's, a trailing "/"
/// no folder of its own). Each folder's name measured once, from the
/// one shown up, the tail kept whole only once it's found: joined again
/// and measured whole at every step, a deep path cost its depth squared
/// (Astra's and Neon's reviews, 2026-11-28).
fn path_fit(path: &str, room: f32, width: impl Fn(&str) -> f32) -> String {
    let room = room.max(0.0);
    if width(path) <= room {
        return path.to_owned();
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_owned();
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    let (lead, slash) = (width("…/"), width("/"));
    let mut used = lead;
    let mut from = parts.len();
    for i in (1..parts.len()).rev() {
        let more = width(parts[i]) + if i + 1 < parts.len() { slash } else { 0.0 };
        if used + more > room {
            break;
        }
        used += more;
        from = i;
    }
    // (The sum a point off the whole as it's shaped, kerning and all: a
    // folder fewer where so.)
    while from < parts.len() {
        let tail = format!("…/{}", parts[from..].join("/"));
        if width(&tail) <= room {
            return tail;
        }
        from += 1;
    }
    parts.last().copied().unwrap_or(trimmed).to_owned()
}

/// `text`'s lines wrapped to `width`, in `font` at `size`.
fn wrapped(text: &str, width: f32, size: f32, font: &olo_kit::Font) -> Vec<String> {
    let mut wrapper = olo_kit::text_system().line_wrapper(font.clone(), px(size));
    let ends: Vec<usize> = wrapper.wrap_line(&[olo_kit::LineFragment::text(text)], px(width)).map(|b| b.ix).chain([text.len()]).collect();
    let mut from = 0;
    let mut lines = Vec::new();
    for to in ends {
        let line = text[from..to].trim();
        if !line.is_empty() {
            lines.push(line.to_owned());
        }
        from = to;
    }
    lines
}

/// A folder's name for the window's title: Home for the home folder, else
/// its own name ("/" for the top).
fn folder_title(p: &Path) -> String {
    if p == home() {
        return olo_kit::words::tr("Home").to_owned();
    }
    p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// `~` for the home folder.
fn display_path(p: &Path) -> String {
    match p.strip_prefix(home()) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => p.display().to_string(),
    }
}

fn path_for_clipboard(path: &Path) -> String {
    path.to_str().map_or_else(|| olo_kit_base::files::file_uri(path), str::to_owned)
}

// The summary and its menu arrow share the row with both buttons in a short tile.
const REVIEW_ARROW: f32 = 14.0;

fn folded_space(room: f32, trash: f32, delete: f32) -> f32 {
    room - trash - delete - m::TIGHT - m::SPACING - 2.0 * m::TEXT_INSET - REVIEW_ARROW
}

struct CollectorCaption {
    heading: String,
    brief: String,
    short: String,
}

fn review_caption<'a>(heading: &'a str, summary: &'a str, count: &'a str, folded: bool, space: f32, width: impl Fn(&str, f32) -> f32) -> (&'a str, f32) {
    if !folded && width(heading, style::PLAIN_SIZE) <= space {
        (heading, style::PLAIN_SIZE)
    } else if width(summary, style::PLAIN_SIZE) <= space {
        (summary, style::PLAIN_SIZE)
    } else if width(summary, style::DETAIL_SIZE) <= space {
        (summary, style::DETAIL_SIZE)
    } else {
        (count, style::DETAIL_SIZE)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChipId {
    Active(NodeId),
    Review(usize),
}

/// A chip in the Collector's well: what it is (None: "+N more"), where,
/// its words, whether a folder, and its "×".
type Chip = (Option<ChipId>, Bounds<Pixels>, String, bool, Option<Bounds<Pixels>>);

impl DiskUsage {
    fn empty() -> Self {
        Self {
            host: None,
            epoch: 0,
            geometry: Default::default(),
            volumes: None,
            volumes_scroll: ScrollHandle::new(),
            scan: None,
            folder: ROOT,
            selected: None,
            reviewing: None,
            list: ListModel::new(false),
            rows: (ROOT, u64::MAX, None, Vec::new()),
            slices: Arc::default(),
            shown: Vec::new(),
            total: 1,
            collected: Vec::new(),
            review: Vec::new(),
            drag: None,
            drag_at: Point::default(),
            collector: None,
            collector_focus: Default::default(),
            well_at: None,
            pointer: Pointer::default(),
            busy: None,
            restore: None,
            history: History::default(),
            removing_as: None,
        }
    }

    fn new(start: Option<(PathBuf, Option<Saved>)>, cx: &mut Cx<Self>) -> DiskUsage {
        let mut d = Self::empty();
        d.read_volumes(cx);
        if let Some((root, saved)) = start {
            d.start_scan(root, cx);
            d.restore = saved;
        }
        d
    }

    fn read_volumes(&self, cx: &mut Cx<Self>) {
        #[cfg(test)]
        if cx.window_state::<tests::NoMounts>().0 {
            cx.send(Msg::Volumes(Vec::new()));
            return;
        }
        cx.work(volumes::volumes, Msg::Volumes);
    }

    fn start_scan(&mut self, root: PathBuf, cx: &mut Cx<Self>) {
        // The worker will return node IDs from the current tree.
        if self.busy.is_some() {
            return;
        }
        if let Some(old) = self.scan.take() {
            old.cancel();
        }
        self.reset_scan();
        let to = cx.messenger();
        self.scan = Some(scan::start(root.clone(), move || {
            to.send(Msg::Tick);
        }));
        // (By the folder's name, as the pop-up and the rings' middle say
        // it: "~" for the home folder, and a whole build path cut off at
        // the folder's name in a narrow window: both looks, Round 1.)
        let app = if self.host.is_some() { "DiskUsage (otalk)" } else { "DiskUsage" };
        cx.set_window_title(format!("{app}: {}", folder_title(&root)));
        self.tell_host(cx);
        cx.invalidate();
    }

    fn reset_scan(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.restore = None;
        self.folder = ROOT;
        self.select_item(None);
        self.drag = None;
        self.pointer = Pointer::default();
        self.geometry.set(None);
        self.clear_collector();
        self.slices = Arc::default();
        self.shown.clear();
        // Undo steps refer to the previous scan's nodes.
        self.history.clear();
        *self.list.state_mut() = Default::default();
        self.rows = (ROOT, u64::MAX, None, Vec::new());
    }

    fn show_volumes(&mut self, cx: &mut Cx<Self>) {
        if self.busy.is_some() {
            return;
        }
        if let Some(old) = self.scan.take() {
            old.cancel();
        }
        self.reset_scan();
        cx.set_window_title(if self.host.is_some() { "DiskUsage (otalk)" } else { "DiskUsage" });
        self.read_volumes(cx);
        self.tell_host(cx);
        cx.invalidate();
    }

    /// What `id` is: its path, whether a folder, its name and size.
    fn item(&self, id: NodeId) -> Option<(PathBuf, bool, String, u64)> {
        let t = self.scan.as_ref()?.tree.read().ok()?;
        let n = t.nodes.get(id as usize)?;
        Some((t.path(id), n.dir, n.name.to_string(), n.size))
    }

    fn enter(&mut self, id: NodeId, _: &mut Cx<Self>) {
        let Some(scan) = &self.scan else { return };
        let t = scan.tree.read().unwrap();
        if t.nodes[id as usize].dir && !t.nodes[id as usize].gone {
            drop(t);
            self.folder = id;
            self.keep_current_folder();
            self.select_item(None);
            self.clear_row();
        }
    }

    fn up(&mut self, _: &mut Cx<Self>) {
        let Some(scan) = &self.scan else { return };
        if self.folder == ROOT {
            return;
        }
        let from = self.folder;
        self.folder = scan.tree.read().unwrap().nodes[from as usize].parent;
        self.select_item(Some(from));
        self.clear_row();
    }

    /// Opens a file with its application, or goes into a folder.
    fn open_item(&mut self, id: NodeId, cx: &mut Cx<Self>) {
        let Some((path, dir, _, _)) = self.item(id) else { return };
        if dir {
            return self.enter(id, cx);
        }
        if let Err(e) = olo_xdg::open::open(&olo_xdg::open::Target::Path(path)) {
            tracing::warn!("couldn't open: {e}");
        }
    }

    /// A folder in its window, a file selected in its folder's.
    fn show_in_tracker(&self, id: NodeId) {
        let Some((path, _, _, _)) = self.item(id) else { return };
        if let Err(e) = tracker::open(&path) {
            tracing::warn!("couldn't open Tracker: {e}");
        }
    }

    /// Puts `id` in the Collector (not the scan's own folder, and not
    /// something already in it, or holding something in it).
    fn collect(&mut self, id: NodeId) {
        let Some(scan) = &self.scan else { return };
        let t = scan.tree.read().unwrap();
        if id == ROOT || !t.present(id) {
            return;
        }
        if self.reviewing == Some(id) {
            self.reviewing = None;
        }
        if self.restore.is_some() || !self.review.is_empty() {
            let path = t.path(id);
            if let Some(pending) = &mut self.restore {
                pending.forget(&path);
            }
            self.review.retain(|item| item.path != path);
        }
        if self.collected.iter().any(|&c| t.is_inside(id, c)) {
            return;
        }
        // Collecting a folder takes in what was collected from inside it.
        self.collected.retain(|&c| !t.is_inside(c, id));
        self.collected.push(id);
    }

    fn has_collection(&self) -> bool {
        !self.collected.is_empty() || !self.review.is_empty()
    }

    fn collector_ready(&self) -> bool {
        !self.collected.is_empty() && self.review.is_empty() && self.restore.is_none() && self.busy.is_none()
    }

    fn clear_collector(&mut self) {
        self.collected.clear();
        self.review.clear();
        if let Some(saved) = &mut self.restore {
            saved.collected.clear();
            saved.identities.clear();
            saved.review.clear();
        }
    }

    fn collected_size(&self) -> u64 {
        let Some(scan) = &self.scan else { return 0 };
        let t = scan.tree.read().unwrap();
        self.collected.iter().map(|&c| t.nodes[c as usize].size).sum()
    }

    /// Moves `items` to the Trash (or deletes them) on a thread.
    fn remove(&mut self, items: Vec<NodeId>, trash: bool, cx: &mut Cx<Self>) {
        let Some(scan) = &self.scan else { return };
        if items.is_empty() || self.busy.is_some() {
            return;
        }
        let paths: Vec<(NodeId, PathBuf, String, scan::Identity)> = {
            let t = scan.tree.read().unwrap();
            items
                .iter()
                .filter(|&&i| i != ROOT && t.present(i))
                .map(|&i| {
                    let node = &t.nodes[i as usize];
                    (i, t.path(i), node.name.to_string(), node.identity())
                })
                .collect()
        };
        if paths.is_empty() {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let what = if paths.len() == 1 { olo_kit::tr!("“{}”", paths[0].2) } else { plural(paths.len() as u64, "1 item", "{n} items") };
        let doing = if trash { olo_kit::tr!("Moving {} to the Trash…", what) } else { olo_kit::tr!("Deleting {}", what) };
        self.busy = Some((doing, stop.clone()));
        let to = cx.messenger();
        let replay = self.removing_as.is_some();
        std::thread::spawn(move || {
            let (mut gone, mut trashed, mut failed, mut retry) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
            for (id, path, name, identity) in paths {
                if stop.load(Ordering::Relaxed) {
                    if replay {
                        retry.push(id);
                        continue;
                    }
                    break;
                }
                // The entry may have changed while a confirmation was open.
                let result = if let Err(e) = identity.verify(&path) {
                    Err(e)
                } else if trash {
                    trash_undo::Entry::record(id, &path, identity, &stop).map(|item| trashed.push(item))
                } else if identity.directory {
                    std::fs::remove_dir_all(&path)
                } else {
                    std::fs::remove_file(&path)
                };
                if let Err(e) = &result {
                    if replay && e.raw_os_error() != Some(libc::ESTALE) && e.kind() != std::io::ErrorKind::NotFound {
                        retry.push(id);
                    }
                    if e.kind() == std::io::ErrorKind::Interrupted && stop.load(Ordering::Relaxed) {
                        continue;
                    }
                }
                match result {
                    Ok(()) => gone.push(id),
                    Err(e) if e.raw_os_error() == Some(libc::ESTALE) => failed.push((name, olo_kit::words::tr("it changed since the scan").into())),
                    Err(e) if e.raw_os_error() == Some(libc::EXDEV) => failed.push((name, olo_kit::words::tr("it is on a different volume from the Trash, so it can only be deleted").into())),
                    Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => failed.push((name, olo_kit::words::tr("you don’t have permission").into())),
                    Err(e) => failed.push((name, e.to_string())),
                }
            }
            to.send(Msg::Removed { gone, trashed, failed, retry });
        });
        cx.invalidate();
    }

    /// Edit ▸ Undo (`redo` false) or Redo: items moved to the Trash put
    /// back (on a thread), or moved there again.
    fn undo_redo(&mut self, redo: bool, cx: &mut Cx<Self>) {
        if self.busy.is_some() || self.scan.is_none() {
            return;
        }
        let Some(step) = (if redo { self.history.take_redo() } else { self.history.take_undo() }) else { return };
        let purpose = if redo { Purpose::Redo } else { Purpose::Undo };
        match step.change {
            Step::Trashed(items) => {
                let stop = Arc::new(AtomicBool::new(false));
                let what = if items.len() == 1 { olo_kit::tr!("“{}”", items[0].name()) } else { plural(items.len() as u64, "1 item", "{n} items") };
                self.busy = Some((olo_kit::tr!("Putting {} back…", what), stop.clone()));
                let to = cx.messenger();
                std::thread::spawn(move || {
                    let restored = trash_undo::run(items, &stop, trash_undo::Entry::restore);
                    to.send(Msg::PutBack { purpose, restored });
                });
            }
            Step::PutBack(ids) => {
                self.removing_as = Some(purpose);
                self.remove(ids, true, cx);
                if self.busy.is_none() {
                    self.removing_as = None;
                }
            }
        }
        cx.invalidate();
    }

    fn removed(&mut self, gone: &[NodeId], permanent: bool) {
        let Some(scan) = &self.scan else { return };
        if gone.is_empty() {
            return;
        }
        let mut tree = scan.tree.write().unwrap();
        tree.remove(gone);
        if permanent && (self.history.can_undo() || self.history.can_redo()) {
            Step::forget(&mut self.history, &tree, gone.iter().copied().collect(), false);
        }
        // Removing a folder hides every descendant, including a row the
        // user selected or dragged while the worker was still running.
        let folder_gone = !tree.present(self.folder) || !tree.nodes[self.folder as usize].dir;
        let selection_gone = folder_gone || self.selected.is_some_and(|id| !tree.present(id));
        self.collected.retain(|&id| tree.present(id));
        self.drag = self.drag.filter(|&id| tree.present(id));
        drop(tree);
        if folder_gone {
            self.folder = ROOT;
        }
        if selection_gone {
            self.select_item(None);
            self.clear_row();
        }
        self.pointer = Pointer::default();
    }

    fn restored(&mut self, purpose: Purpose, back: Vec<(NodeId, PathBuf)>) {
        let mut ids = Vec::new();
        if let Some(scan) = &self.scan {
            let mut t = scan.tree.write().unwrap();
            let mut renamed = HashSet::new();
            for (id, to) in &back {
                // Back in its folder (under a new number if
                // something new had its name): shown there again.
                let previous = t.path(*id);
                if to.parent() == previous.parent() {
                    if t.nodes[*id as usize].dir && *to != previous {
                        renamed.insert(*id);
                    }
                    if let Some(name) = to.file_name() {
                        t.set_name(*id, name);
                    }
                    ids.push(*id);
                }
            }
            t.put_back(&ids);
            if !renamed.is_empty() {
                Step::forget(&mut self.history, &t, renamed, true);
            }
        }
        if !ids.is_empty() {
            self.record(purpose, Step::PutBack(ids));
        }
    }

    fn record(&mut self, purpose: Purpose, step: Step) {
        match purpose {
            Purpose::Do => self.history.done("Move to Trash", step),
            p => self.history.record(p, "Move to Trash", step),
        }
    }

    fn confirm_delete(&mut self, items: Vec<NodeId>, cx: &mut Cx<Self>) {
        if items.is_empty() {
            return;
        }
        let size = {
            let Some(scan) = &self.scan else { return };
            let t = scan.tree.read().unwrap();
            items.iter().map(|&i| t.nodes[i as usize].size).sum::<u64>()
        };
        let message = match items.as_slice() {
            [one] => {
                let name = self.item(*one).map(|(_, _, name, _)| name).unwrap_or_default();
                olo_kit::tr!("Delete “{}” ({}) for good? It won’t go to the Trash, and this can’t be undone.", name, format_size(size))
            }
            _ => olo_kit::tr!("Delete {} ({}) for good? They won’t go to the Trash, and this can’t be undone.", olo_kit::words::count(items.len() as u64, "1 item", "{n} items"), format_size(size)),
        };
        let to = cx.messenger();
        let epoch = self.epoch;
        open_alert(cx, "DiskUsage", "warning", &message, &["Cancel", "Delete"], move |choice, _| {
            if *choice == Some(1) {
                to.send(Msg::Delete(epoch, items.clone()));
            }
        });
    }

    fn select_item(&mut self, item: Option<NodeId>) {
        if item.is_some() {
            self.keep_current_folder();
        }
        self.selected = item;
        self.reviewing = None;
    }

    // A choice made while the scan runs takes precedence over its saved
    // folder. The Collector still needs the rest of that save.
    fn keep_current_folder(&mut self) {
        if let Some(saved) = &mut self.restore {
            saved.folder = None;
        }
    }

    fn item_ready(&self, id: NodeId) -> bool {
        id != ROOT && self.reviewing != Some(id) && self.busy.is_none()
    }

    fn show_review(&mut self, index: usize) {
        let Some(scan) = &self.scan else { return };
        (self.folder, self.selected) = self.review[index].location(&scan.tree.read().unwrap());
        self.reviewing = self.selected;
    }

    fn review_summary(&self, total: &str) -> String {
        let changed = self.review.iter().filter(|item| item.changed).count();
        if changed == 0 {
            olo_kit::tr!("{} unverified", total)
        } else if changed == self.review.len() {
            olo_kit::tr!("{} changed", total)
        } else {
            olo_kit::tr!("{} to review", total)
        }
    }

    fn review_tip(&self, short: bool) -> Option<&'static str> {
        if self.review.is_empty() || self.busy.is_some() {
            None
        } else if short {
            Some(olo_kit::words::tr("Add again or remove from Collector."))
        } else if self.review.iter().any(|item| item.changed) {
            Some(olo_kit::words::tr("Some items changed. Add them again or remove them (×)."))
        } else {
            Some(olo_kit::words::tr("From an older save. Add them again or remove them (×)."))
        }
    }

    fn review_item(&mut self, action: ReviewChoice, cx: &mut Cx<Self>) {
        match action {
            ReviewChoice::Show(_) | ReviewChoice::View(_) => {
                if let ReviewChoice::View(id) = action {
                    let Some(scan) = &self.scan else { return };
                    self.folder = scan.tree.read().unwrap().nodes[id as usize].parent;
                    self.select_item(Some(id));
                } else if let ReviewChoice::Show(index) = action {
                    self.show_review(index);
                }
                self.pointer = Pointer::default();
                self.clear_row();
                let rows = self.rows();
                if let Some(row) = self.selected.and_then(|id| rows.iter().position(|&i| i == id)) {
                    self.list.select_row(row);
                    self.list.reveal(cx, row);
                } else if !rows.is_empty() {
                    self.list.reveal(cx, 0);
                }
                self.list.focus(cx);
                self.tell_host(cx);
            }
            ReviewChoice::Remove(index) => {
                self.review.remove(index);
                self.after_drop(cx);
            }
            ReviewChoice::Drop(id) => {
                self.collected.retain(|&c| c != id);
                self.after_drop(cx);
            }
        }
        cx.invalidate();
    }

    fn do_command(&mut self, command: &str, cx: &mut Cx<Self>) {
        if let Some(action) = self.review_choice(command) {
            return self.review_item(action, cx);
        }
        if let Some(path) = command.strip_prefix("scan:") {
            return self.start_scan(PathBuf::from(path), cx);
        }
        let target = self.selected;
        match command {
            "scan-home" => self.start_scan(home(), cx),
            "undo" => self.undo_redo(false, cx),
            "redo" => self.undo_redo(true, cx),
            "scan-folder" => {
                if self.busy.is_some() || self.host.as_ref().is_some_and(|h| h.panel.is_some()) {
                    return;
                }
                // (The panel answers on its own looper: it tells this
                // window.)
                let to = cx.messenger();
                let panel = file_panel::show("Scan a Folder", FilePanel::folder(home()), move |a| {
                    to.send(Msg::Picked(if let PanelResult::Chosen(path) = a.result { Some(path) } else { None }));
                });
                if let Some(host) = &mut self.host {
                    host.panel = Some(panel);
                }
            }
            "rescan" if self.busy.is_none() => {
                let saved = self.saved();
                if let Some(root) = saved.root.clone() {
                    self.start_scan(root, cx);
                    self.restore = Some(saved);
                }
            }
            "stop" => {
                if let Some(s) = &self.scan {
                    s.cancel();
                }
            }
            "volumes" => self.show_volumes(cx),
            "up" => self.up(cx),
            "open-item" => {
                if let Some(id) = target {
                    self.open_item(id, cx);
                }
            }
            tracker::COMMAND => {
                if let Some(id) = target {
                    self.show_in_tracker(id);
                }
            }
            "collect" => {
                if let Some(id) = target {
                    self.collect(id);
                    if self.host.as_ref().is_some_and(|h| !h.collector) {
                        cx.emit("show-collector".to_owned());
                    }
                }
            }
            "trash" => {
                if let Some(id) = target.filter(|&i| self.item_ready(i)) {
                    self.remove(vec![id], true, cx);
                }
            }
            "delete" => {
                if let Some(id) = target.filter(|&i| self.item_ready(i)) {
                    self.confirm_delete(vec![id], cx);
                }
            }
            "copy-path" => {
                if let Some((path, ..)) = target.and_then(|id| self.item(id)) {
                    clipboard::write(ClipboardItem::new_string(path_for_clipboard(&path)));
                }
            }
            "collector-trash" if self.collector_ready() => self.remove(self.collected.clone(), true, cx),
            "collector-delete" if self.collector_ready() => self.confirm_delete(self.collected.clone(), cx),
            "collector-clear" => self.clear_collector(),
            "stop-removing" => {
                if let Some((_, stop)) = &self.busy {
                    stop.store(true, Ordering::Relaxed);
                }
            }
            "close" | "quit" if self.host.is_none() => olo_kit::quit(),
            _ => {}
        }
        self.tell_host(cx);
        cx.invalidate();
    }

    fn open_item_menu(&mut self, id: NodeId, at: Point<Pixels>, cx: &mut Cx<Self>) {
        self.select_item(Some(id));
        let epoch = self.epoch;
        let chose = cx.msg_with(move |command: &str| Msg::ItemCommand(epoch, id, command.to_owned()));
        menu::context_menu(cx, self.item_menu(id), at, chose);
    }

    fn item_menu(&self, id: NodeId) -> Menu {
        let (dir, collected) = match self.item(id) {
            Some((_, dir, ..)) => (dir, self.collected.contains(&id)),
            None => (false, false),
        };
        Menu::new("")
            .item(if dir { "Open Folder" } else { "Open" }, "open-item")
            .item(tracker::LABEL, tracker::COMMAND)
            .item("Copy Path", "copy-path")
            .separator()
            .item("Add to Collector", "collect")
            .enabled(!collected && id != ROOT)
            .item("Move to Trash", "trash")
            .enabled(self.item_ready(id))
            .item("Delete…", "delete")
            .enabled(self.item_ready(id))
    }

    fn menus(&self) -> Vec<Menu> {
        let scanning = self.scan.as_ref().is_some_and(Scan::running);
        let scanned = self.scan.is_some();
        let available = self.busy.is_none() && self.host.as_ref().is_none_or(|h| h.panel.is_none());
        let mut volumes = Menu::new("Scan Volume");
        for v in self.volumes.iter().flatten() {
            volumes = volumes.item(v.name.clone(), format!("scan:{}", v.mount.display())).enabled(available);
        }
        let item = self.selected.is_some_and(|s| s != ROOT);
        let ready = self.collector_ready();
        let mut collector = Menu::new("Collector");
        if self.has_collection() {
            collector = self.collector_menu(collector).separator();
        }
        let file = Menu::new("File")
            .app_items(None)
            .item("Scan Home", "scan-home")
            .key("h")
            .enabled(available)
            .item("Scan a Folder…", "scan-folder")
            .key("o")
            .enabled(available)
            .submenu(volumes)
            .separator()
            .item("Rescan", "rescan")
            .key("r")
            .enabled(available && scanned && !scanning)
            .item("Stop Scanning", "stop")
            .key(".")
            .enabled(scanning);
        vec![
            file.close_quit(),
            self.history.edit_items(Menu::new("Edit")),
            Menu::new("Go").item("Enclosing Folder", "up").enabled(scanned && self.folder != ROOT).item("Volumes", "volumes").enabled(available && scanned),
            Menu::new("Item")
                .item("Open", "open-item")
                .enabled(item)
                .item(tracker::LABEL, tracker::COMMAND)
                .enabled(item)
                .item("Copy Path", "copy-path")
                .enabled(item)
                .separator()
                .item("Add to Collector", "collect")
                .key("d")
                .enabled(item)
                .item("Move to Trash", "trash")
                .key("backspace")
                .enabled(self.selected.is_some_and(|id| self.item_ready(id)))
                .item("Delete…", "delete")
                .enabled(self.selected.is_some_and(|id| self.item_ready(id))),
            collector
                .item("Move All to Trash", "collector-trash")
                .enabled(ready)
                .item("Delete All…", "collector-delete")
                .enabled(ready)
                .separator()
                .item("Empty the Collector", "collector-clear")
                .enabled(self.has_collection()),
        ]
    }

    /// The folder's contents for the list, sorted as asked.
    fn rows(&mut self) -> Vec<NodeId> {
        let Some(scan) = &self.scan else { return Vec::new() };
        let t = scan.tree.read().unwrap();
        let sort = self.list.state().sort;
        let key = (self.folder, t.generation, sort);
        if (self.rows.0, self.rows.1, self.rows.2) == key {
            return self.rows.3.clone();
        }
        let mut rows = t.children(self.folder, 0);
        if let Some((col, asc)) = sort {
            let n = |i: &NodeId| &t.nodes[*i as usize];
            match col {
                0 => rows.sort_by(|a, b| n(a).name.to_lowercase().cmp(&n(b).name.to_lowercase())),
                3 => rows.sort_by(|a, b| n(b).files.cmp(&n(a).files)),
                _ => {}
            }
            if asc != (col == 0) {
                rows.reverse();
            }
        }
        if rows != self.rows.3 {
            // A held click or drag still names a row in the old order.
            self.list.cancel_row_press();
        }
        self.rows = (key.0, key.1, key.2, rows.clone());
        rows
    }

    fn clear_row(&self) {
        let mut state = self.list.state_mut();
        state.selected.clear();
        state.anchor = None;
        state.cursor = None;
        state.roving = false;
    }

    fn sync_row(&self, rows: &[NodeId]) {
        let Some(row) = self.selected.and_then(|id| rows.iter().position(|&r| r == id)) else {
            self.clear_row();
            return;
        };
        let mut state = self.list.state_mut();
        if state.single() != Some(row) || state.cursor() != Some(row) {
            state.select(row);
        }
    }

    /// Back to where things were before a reload, once the scan has got
    /// that far.
    fn restore(&mut self) {
        let Some(scan) = &self.scan else { return };
        if scan.running() {
            return;
        }
        let Some(mut saved) = self.restore.take() else { return };
        saved.separate_unverified();
        let t = scan.tree.read().unwrap();
        // A file may have replaced this folder since the last scan.
        let folder = saved.folder.as_deref().and_then(|f| t.find(f)).filter(|&id| t.nodes[id as usize].dir);
        let mut collected = Vec::new();
        for (path, identity) in saved.collected.into_iter().zip(saved.identities) {
            if let Some(id) = t.find(&path).filter(|&i| t.nodes[i as usize].identity() == identity) {
                collected.push(id);
            } else {
                saved.review.push(ReviewItem { path, changed: true, directory: false });
            }
        }
        saved.review.retain(|item| item.path != t.root && item.path.starts_with(&t.root));
        for item in &mut saved.review {
            item.directory = t.find(&item.path).is_some_and(|id| t.nodes[id as usize].dir);
        }
        drop(t);
        if let Some(f) = folder {
            self.folder = f;
        }
        for c in collected {
            self.collect(c);
        }
        self.review = saved.review;
    }

    /// What couldn't be removed or put back, said in an alert.
    fn say_failed(&self, what: &str, failed: &[(String, String)], cx: &mut Cx<Self>) {
        if failed.is_empty() {
            return;
        }
        let lines: Vec<String> = failed.iter().take(5).map(|(name, why)| format!("“{name}”: {why}.")).collect();
        let more = if failed.len() > 5 { format!("\n…and {} more.", failed.len() - 5) } else { String::new() };
        let message = format!("Some items couldn’t be {what}.\n{}{more}", lines.join("\n"));
        open_alert(cx, "DiskUsage", "stop", &message, &["OK"], |_, _| {});
    }

    // ---- drawing ----------------------------------------------------------

    fn volumes_view(&self, cx: &mut Cx<Self>) -> Element {
        let mut rows = vec![(olo_kit::words::tr("Home").to_owned(), "home", display_path(&home()), None, home())];
        for v in self.volumes.iter().flatten() {
            rows.push((v.name.clone(), "disk", v.mount.display().to_string(), Some((v.total, v.free, v.read_only)), v.mount.clone()));
        }
        let (width, height) = self.room(cx);
        let short = height < SHORT;
        let hosted = self.host.is_some();
        let across = if short { dashboard::across(width, MIN_WIDTH, rows.len()) } else { 1 };
        let mut cards = div().w_full().grid().grid_cols(across as u16).gap(px(m::SPACING));
        let button_w = olo_kit::widgets::button_width("Scan", false);
        let icon_side = if hosted && short { 16. } else { 32. };
        let inline = hosted && short && {
            let width = (width - SCROLL_BAR - (across - 1) as f32 * m::SPACING) / across as f32;
            let room = width - 3. * m::LABEL_GAP - icon_side - button_w - m::WINDOW_INSET;
            let warning = format!("{} · {}", olo_kit::tr!("Warning"), olo_kit::tr!("{} free", "15%"));
            let text = style::text_width(warning, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL));
            rows.len() == 1 || room >= m::BUTTON_MIN_WIDTH + m::SPACING + m::CONTROL_HEIGHT + m::TIGHT + f32::from(text)
        };
        let card_h = if inline {
            m::CONTROL_HEIGHT + 2. * m::TIGHT
        } else if short && !hosted {
            42.
        } else {
            56.
        };
        for (i, (name, icon, place, space, path)) in rows.into_iter().enumerate() {
            let scan_it = Button::new("Scan").id(format!("scan-{i}")).on_click(cx.msg_with(move |_: &ClickEvent| Msg::Scan(path.clone())));
            let look = style::key((&name, icon, &place, space, hosted, short, inline));
            let face = olo_kit::canvas(move |g, r| {
                let p = theme::palette();
                style::bevel(g, r, style::c(p.shine), style::c(mix(p.panel_background, p.panel_text, 0.25)));
                let icon_r = Bounds { origin: point(r.left() + px(m::LABEL_GAP), r.center().y - px(icon_side / 2.)), size: size(px(icon_side), px(icon_side)) };
                icons::paint(g, icon_r, icon);
                let x = icon_r.right() + px(m::LABEL_GAP);
                let end = r.right() - px(m::LABEL_GAP);
                let room = end - px(button_w + m::WINDOW_INSET);
                let right = if inline && space.is_some() { x + px(m::BUTTON_MIN_WIDTH) } else { room };
                let dy = px(if short && !hosted { m::LABEL_ROW / 2.0 } else { m::SPACING });
                let top = if hosted { r.top() + px(m::TIGHT + m::CONTROL_HEIGHT / 2.) } else { r.center().y - dy };
                let bottom = if hosted { top + px(m::CONTROL_HEIGHT) } else { r.center().y + dy };
                let named = style::label_fit(g, x, top, style::Align::Left, name.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD), style::c(p.panel_text), right - x);
                let dim = style::c(mix(p.panel_text, p.panel_background, 0.45));
                let plain = style::ui_font(FontWeight::NORMAL);
                let path_x = named.right() + px(m::SPACING);
                let mut used = named.right();
                if right - path_x >= px(m::LABEL_ROW) {
                    used = style::label_fit(g, path_x, top, style::Align::Left, place.clone(), style::PLAIN_SIZE, plain.clone(), dim, right - path_x).right();
                }
                if hosted {
                    if let Some(space) = space {
                        let (left, y, right) = if inline { (right + px(m::SPACING), top, room) } else { (x, bottom, end) };
                        let band = Bounds::from_corners(point(left, y - px(m::TIGHT)), point(right, y + px(m::TIGHT)));
                        embedded::meter(g, band, &name, space);
                    } else if !inline {
                        style::label_fit(g, x, bottom, style::Align::Left, olo_kit::words::tr("Your own files and folders"), style::PLAIN_SIZE, plain, dim, end - x);
                    }
                    return;
                }
                match (icon, space) {
                    ("home", _) => {
                        style::label_fit(g, x, bottom, style::Align::Left, olo_kit::words::tr("Your own files and folders"), style::PLAIN_SIZE, plain, dim, right - x);
                    }
                    (_, Some((total, free, _))) => {
                        let free_text = olo_kit::tr!("{} free of {}", format_size(free), format_size(total));
                        // Where the free space won't fit after the path, it
                        // shares the second line with as much bar as fits.
                        let fits = style::text_width(free_text.clone(), style::PLAIN_SIZE, plain.clone()) <= right - used - px(m::SPACING);
                        let at = style::label_fit(g, right, if fits { top } else { bottom }, style::Align::Right, free_text, style::PLAIN_SIZE, plain, dim, right - x);
                        let bar_end = if fits { right } else { at.left() - px(m::SPACING) };
                        if bar_end - x >= px(m::CONTROL_HEIGHT) {
                            let bar = Bounds::from_corners(point(x, bottom - px(m::TIGHT)), point(bar_end, bottom + px(m::TIGHT)));
                            level_bar(g, bar, 1.0 - free as f32 / total.max(1) as f32, None, &p);
                        }
                    }
                    _ => {}
                }
            })
            .paint_key(look)
            .absolute()
            .left(px(0.0))
            .top(px(0.0))
            .size_full();
            let card = div().relative().min_w_0().h(px(card_h)).flex().justify_end().pr(px(m::LABEL_GAP));
            let card = if hosted && !inline { card.items_start().pt(px(m::TIGHT)) } else { card.items_center() };
            cards = cards.child(card.child(face).child(scan_it));
        }
        if self.volumes.is_none() {
            cards = cards.child(StringView::new("Looking for volumes…"));
        }
        let list = div().flex_1().min_h_0().child(ScrollView::new(&self.volumes_scroll).border(false).auto_hide(true).child(cards));
        if self.host.is_some() {
            return div().size_full().flex().flex_col().child(list);
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .child(StringView::new("Choose what to scan:").bold(true).height(m::LABEL_ROW))
            .child(list)
            .child(Button::new("Scan a Folder…").min_width(140.0).on_click(cx.msg_with(|_: &ClickEvent| Msg::Command("scan-folder".into()))))
    }

    /// The chart's place in its box.
    fn geometry(&self, b: Bounds<Pixels>) -> chart::Geometry {
        let side = f32::from(b.size.width.min(b.size.height));
        let radius = side / 2.0 - 2.0;
        if let Some(depth) = self.visible_rings() { chart::Geometry::fit_rings(b.center(), radius, Self::hub_least(), depth) } else { chart::Geometry::fit(b.center(), radius, Self::hub_least()) }
    }

    /// The box the middle's words go in, inscribed in it (its corners on
    /// the circle, a hairline in): the folder's name on the upper of two
    /// lines, its size on the lower. Agents find the middle by it.
    fn hub_box(g: &chart::Geometry, gx: &Painter) -> Bounds<Pixels> {
        let r = (px(g.hub) - style::hairline(gx)).max(px(0.0));
        Bounds::centered_at(g.center, size(r * HUB_BOX.0, r * HUB_BOX.1))
    }

    /// The least radius of the middle (`chart::Geometry::fit`): its box
    /// (`hub_box`) tall enough for its two lines, and as wide as the
    /// widest size it can say (each unit's longest: "1023 bytes"), so a
    /// size is never cut short. Kept for the font it was measured in.
    fn hub_least() -> f32 {
        thread_local!(static KEPT: std::cell::RefCell<Option<(olo_kit::Font, f32)>> = const { std::cell::RefCell::new(None) });
        let font = style::ui_font(FontWeight::NORMAL);
        KEPT.with(|kept| {
            if let Some((f, least)) = &*kept.borrow()
                && *f == font
            {
                return *least;
            }
            let widest = (0..5).map(|unit| f32::from(style::text_width(format_size(1023u64 << (10 * unit)), style::PLAIN_SIZE, font.clone()))).fold(0.0, f32::max);
            let tall = style::line_row(style::PLAIN_SIZE) + HUB_LINES;
            // (And the hairline inside the rim.)
            let least = (widest / HUB_BOX.0).max(tall / HUB_BOX.1) + 1.0;
            *kept.borrow_mut() = Some((font, least));
            least
        })
    }

    fn chart_view(&self, cx: &Cx<Self>) -> Element {
        cx.canvas(|d: &DiskUsage, g, b| d.paint_chart(g, b))
            .id("disk-usage-chart")
            .size_full()
            .on_mouse_move(cx.listener(|d: &mut Self, e: &MouseMoveEvent, cx| d.chart_moved(Some(e), cx)))
            .on_hover(cx.listener(|d: &mut Self, over: &bool, cx| {
                if !over {
                    d.chart_moved(None, cx);
                }
            }))
            .on_mouse_down(MouseButton::Left, cx.listener(|d: &mut Self, e: &MouseDownEvent, cx| d.chart_pressed(e, cx)))
            .on_mouse_down(MouseButton::Right, cx.listener(|d: &mut Self, e: &MouseDownEvent, cx| d.chart_pressed(e, cx)))
            .on_mouse_up(MouseButton::Left, cx.listener(|d: &mut Self, e: &MouseUpEvent, cx| d.chart_released(e, cx)))
    }

    fn scan_view(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let Some(scan) = &self.scan else { return div() };
        let running = scan.running();
        let (tree, progress) = (scan.tree.clone(), scan.progress.clone());

        // The bar along the top: back to the volumes, up, where, and
        // Rescan or Stop.
        let folder_path = tree.read().unwrap().path(self.folder);
        let where_text = display_path(&folder_path);
        let (width, height) = self.room(cx);
        let short = height < SHORT;
        let inset = if self.host.is_some() { 0. } else { 4. };
        let path_height = if self.host.is_some() && short { m::LIST_ROW } else { m::CONTROL_HEIGHT };
        let look = style::key((&where_text, self.host.is_some()));
        let path = olo_kit::canvas(move |g, b| {
            let p = theme::palette();
            let (font, room) = (style::ui_font(FontWeight::BOLD), b.size.width - px(inset));
            let shown = path_fit(&where_text, f32::from(room), |t| f32::from(style::text_width(t.to_owned(), style::PLAIN_SIZE, font.clone())));
            // (Its folder's name cut too where even that's too
            // wide; then drawn, and its whole noted once: cut by
            // `label_fit` as well, it was two labels to agents;
            // Neon's review, 2026-11-28.)
            let shown = style::fit(g, shown.into(), style::PLAIN_SIZE, &font, room);
            let at = style::label(g, b.left() + px(inset), b.center().y, style::Align::Left, shown.clone(), style::PLAIN_SIZE, font, style::c(p.panel_text));
            // (Whole in a tip where it's cut, and to agents.)
            if shown.as_ref() != where_text {
                g.note_cut(where_text.clone().into(), at);
            } else {
                g.agent(olo_kit::agent::Node::label(where_text.clone(), at));
            }
        })
        .paint_key(look)
        .flex_1()
        .h_full();
        let top = div().flex().items_center().h(px(path_height)).flex_shrink_0();
        let top = if self.host.is_some() {
            top.child(path)
        } else {
            let mut buttons = [Button::new("Volumes"), Button::new("Up"), Button::new(if running { "Stop" } else { "Rescan" })];
            let button_width = |buttons: &[Button]| buttons.iter().map(Button::natural_width).sum::<f32>();
            let path_room = m::BUTTON_MIN_WIDTH;
            let tight = button_width(&buttons) + path_room + 3. * m::SPACING > width;
            let space = if tight { m::TIGHT } else { m::SPACING };
            if tight {
                buttons = buttons.map(|button| button.min_width(2. * m::CONTROL_HEIGHT));
                if button_width(&buttons) + path_room + 3. * space > width {
                    buttons = buttons.map(|button| button.small().height(m::CONTROL_HEIGHT).beside(style::PLAIN_SIZE));
                }
            }
            let [volumes, up, scan] = buttons;
            top.gap(px(space))
                .child(volumes.enabled(self.busy.is_none()).on_click(cx.msg_with(|_: &ClickEvent| Msg::Command("volumes".into()))))
                .child(up.enabled(self.folder != ROOT).on_click(cx.msg_with(|_: &ClickEvent| Msg::Command("up".into()))))
                .child(path)
                .child(scan.enabled(running || self.busy.is_none()).on_click(cx.msg_with(move |_: &ClickEvent| Msg::Command(if running { "stop" } else { "rescan" }.into()))))
        };

        let collector_h = if self.host.as_ref().is_some_and(|h| !h.collector) {
            None
        } else if short {
            (self.has_collection() || (self.host.is_some() && self.drag.is_some())).then_some(m::CONTROL_HEIGHT)
        } else {
            Some(COLLECTOR_HEIGHT)
        };
        let explanation = collector_h.and_then(|_| self.review_tip(short));
        let hint = explanation.unwrap_or_else(|| olo_kit::words::tr("Click a ring to go into a folder, the middle to go back up; drag anything you don’t need into the Collector."));
        let stop_in_status = self.host.is_none() && self.busy.is_some() && collector_h.is_none();
        // Keep the status still as the pointer moves from a ring to its neighbour.
        let status_h = if stop_in_status {
            m::CONTROL_HEIGHT
        } else if short || collector_h.is_none() {
            m::LABEL_ROW
        } else {
            m::LABEL_ROW + paragraph_height(hint, width.max(1.0))
        };
        // Leave the first row fully visible under its headings even
        // when the hosted toolbar and a full Collector share a short tile.
        let gap = if self.host.is_some() && short { m::TIGHT } else { m::SPACING };
        let room = if self.host.is_some() { height - path_height - 2.0 * gap - status_h - collector_h.map_or(0.0, |h| gap + h) } else { body_height(height, status_h, collector_h) };
        let layout = layout(width, room, cx.scale_factor());
        let rings = if layout == Layout::ListOnly {
            self.pointer = Pointer::default();
            self.geometry.set(None);
            1 // Only the list's colour bars need the first ring.
        } else {
            chart::RINGS
        };
        self.refresh_chart(&tree.read().unwrap(), &p, rings);

        let rows = self.rows();
        let list_w = match layout {
            Layout::Beside(side) => width - side - m::SPACING,
            _ => width,
        };
        // The name takes what the others leave (inside the list's border and
        // scroll bar), the last filling to the edge.
        let columns = list_columns(list_w - 2.0 - SCROLL_BAR);
        self.sync_row(&rows);
        // Each row's bar in its slice's colour, tying the list to the
        // rings.
        let hues: HashMap<NodeId, Hsla> = self.slices.iter().filter(|s| s.ring == 1).map(|s| (s.node, s.color)).collect();
        let bar_other = style::c(mix(p.document_text, p.document_background, 0.5));
        {
            let t = tree.read().unwrap();
            self.shown = rows
                .iter()
                .map(|&r| {
                    let n = &t.nodes[r as usize];
                    Shown { name: n.name.to_string(), size: n.size, dir: n.dir, files: n.files, icon: icon_for(&n.name, n.dir), bar: hues.get(&r).copied().unwrap_or(bar_other) }
                })
                .collect();
            self.total = t.nodes[self.folder as usize].size.max(1);
        }
        let total = self.total;
        let list = ColumnListView::new(cx, "disk-usage-list", &self.list, columns, rows.len(), |d: &DiskUsage, cell, g| {
            let Some(row) = d.shown.get(cell.row) else { return };
            match cell.column {
                0 => {
                    let icon_r = Bounds { origin: point(cell.bounds.left() + px(m::CELL_INSET), cell.bounds.center().y - px(8.0)), size: size(px(16.0), px(16.0)) };
                    icons::paint(g, style::snap(g, icon_r), row.icon);
                    cell.bounds = Bounds::from_corners(point(icon_r.right() + px(2.0), cell.bounds.top()), cell.bounds.bottom_right());
                    cell.text(g, row.name.clone());
                }
                1 => cell.text(g, format_size(row.size)),
                2 => {
                    // The share of the folder, as a bar.
                    let p = theme::palette();
                    let b = cell.bounds;
                    let r = style::snap(g, Bounds { origin: point(b.left() + px(4.0), b.center().y - px(4.0)), size: size(b.size.width - px(8.0), px(8.0)) });
                    style::fill_rect(g, r, style::c(mix(p.document_background, p.document_text, 0.12)));
                    // Whole device pixels long, at least one for anything
                    // at all.
                    let s = g.scale_factor();
                    let w = ((f32::from(r.size.width) * (row.size as f32 / d.total as f32) * s).round().max(if row.size > 0 { 1.0 } else { 0.0 })) / s;
                    style::fill_rect(g, Bounds { origin: r.origin, size: size(px(w), r.size.height) }, row.bar);
                }
                _ => cell.text(g, if row.dir { count(row.files) } else { String::new() }),
            }
        })
        .row_key(|d: &DiskUsage, row| d.shown.get(row).map_or(0, |r| style::key((&r.name, r.size, r.dir, r.files, d.total, [r.bar.h, r.bar.s, r.bar.l].map(f32::to_bits)))))
        .empty_text(if running { "Scanning…" } else { "Empty" })
        .on_select(cx.msg_with(|_: &()| Msg::Selected))
        .on_open(cx.msg_with(|r: &usize| Msg::Open(*r)))
        .on_context(cx.msg_with(|(r, at): &(usize, Point<Pixels>)| Msg::Context(*r, *at)))
        .on_drag(cx.msg_with(|r: &usize| Msg::Drag(*r)))
        // (Sorted as it is drawn, from the list's sort: nothing to be told.)
        .on_sort(|_, _| {});

        // Pressing a row that Show already highlighted does not emit a
        // selection change. That press is a fresh choice of the current item.
        let list = if self.reviewing.is_some() {
            list.on_press(cx.asks(|d: &mut Self, &(row, _): &(usize, Point<Pixels>), cx| {
                if let Some(id) = d.reviewing
                    && d.rows.3.get(row) == Some(&id)
                {
                    d.select_item(Some(id));
                    cx.invalidate();
                }
                false
            }))
        } else {
            list
        };

        // What the pointer is over, or how the scan is going.
        let hovered = self.pointer.at.and_then(|pos| self.hit(pos)).map(|i| self.slices[i].node);
        let (line1, line2) = if let Some((what, _)) = &self.busy {
            (what.clone(), String::new())
        } else if let Some(id) = hovered.or(self.selected) {
            let t = tree.read().unwrap();
            let n = &t.nodes[id as usize];
            let share = n.size as f64 / total as f64 * 100.0;
            let kind = if n.dir { format!(" — {}", plural(n.files, "1 file", "{n} files")) } else { String::new() };
            let floor = if n.unreadable { format!(" ({})", olo_kit::words::tr("some of it couldn’t be read")) } else { String::new() };
            let size = format_size(n.size);
            let mut details = olo_kit::tr!("{} — {} ({}% of this folder){}{}", n.name, size, olo_kit_base::numbers::fixed(share, 1), kind, floor);
            if short && style::text_width(details.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)) > px(width) {
                details = format!("{} · {size} · {}{floor}", n.name, olo_kit_base::numbers::percent(share, 1));
            }
            (details, display_path(&t.path(id)))
        } else if running {
            let files = progress.files.load(Ordering::Relaxed);
            let bytes = progress.bytes.load(Ordering::Relaxed);
            let current = display_path(&progress.current.lock().unwrap());
            (olo_kit::tr!("Scanning… {}, {}", plural(files, "1 file", "{n} files"), format_size(bytes)), current)
        } else {
            let t = tree.read().unwrap();
            let unreadable = progress.unreadable.load(Ordering::Relaxed);
            let n = &t.nodes[self.folder as usize];
            let note = if unreadable > 0 { format!(" — {}", olo_kit::words::count(unreadable, "1 folder couldn’t be read", "{n} folders couldn’t be read")) } else { String::new() };
            (format!("{}{note}", olo_kit::tr!("{} in {}", format_size(n.size), plural(n.files, "1 file", "{n} files"))), String::new())
        };
        // Keep the scan result in place when the last review ends.
        // Split the space above the Collector around its explanation.
        let note_gap = if !short && explanation.is_some() { gap / 2. } else { 0. };
        let mut status = div().flex().h(px(status_h + note_gap)).flex_shrink_0();
        if short || collector_h.is_none() {
            let text = if let Some(message) = explanation {
                message.to_owned()
            } else if line2.is_empty() {
                line1
            } else {
                let joined = format!("{line1} · {line2}");
                if style::text_width(joined.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)) <= px(width) { joined } else { line1 }
            };
            status = status.items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(StringView::new(text).cut(true).height(m::LABEL_ROW)));
            if stop_in_status {
                status = status.child(Button::new("Stop").on_click(cx.msg_with(|_: &ClickEvent| Msg::Command("stop-removing".into()))));
            }
        } else {
            status = status.flex_col().child(StringView::new(line1).cut(true).height(m::LABEL_ROW));
            if let Some(message) = explanation {
                status = status.gap(px(note_gap)).child(StringView::new(message).wrap(true));
            } else if !line2.is_empty() {
                status = status.child(StringView::new(line2).dim(true).cut(true).height(m::LABEL_ROW));
            } else if !running && self.busy.is_none() && layout != Layout::ListOnly {
                status = status.child(StringView::new(hint).dim(true).wrap(true));
            }
        }
        let body = div().flex_1().min_h_0().flex().gap(px(m::SPACING));
        let body = match layout {
            Layout::Beside(side) => body.child(div().w(px(side)).h_full().child(self.chart_view(cx))).child(div().flex_1().min_w_0().child(list)),
            Layout::Stacked(side) => body.flex_col().child(div().w_full().h(px(side)).flex_shrink_0().child(self.chart_view(cx))).child(div().flex_1().min_h_0().child(list)),
            Layout::ListOnly => body.child(div().size_full().child(list)),
        };
        let mut out = div().size_full().flex().flex_col().child(top.mb(px(gap))).child(body.mb(px(gap))).child(status);
        if let Some(h) = collector_h {
            out = out.child(self.collector_view(short, h, cx).mt(px(gap - note_gap)));
        } else {
            self.collector = None;
            self.well_at = None;
        }
        out
    }

    /// The slice at `pos`, where the chart was last drawn.
    fn hit(&self, pos: Point<Pixels>) -> Option<usize> {
        chart::hit(&self.slices, &self.geometry.get()?, pos)
    }

    fn paint_chart(&self, gx: &mut Painter, b: Bounds<Pixels>) {
        let Some(scan) = &self.scan else { return };
        let g = self.geometry(b);
        self.geometry.set(Some(g));
        // (The middle's words set by the rings, not level with the list's
        // rows beside them: "2.5 MB" a few points off a row was chance.)
        olo_kit::review::own_grid(gx, b);
        let (slices, folder, selected) = (&self.slices, self.folder, self.selected);
        let p = theme::palette();
        let hover = self.pointer.at.and_then(|pos| chart::hit(slices, &g, pos));
        let on_hub = self.pointer.at.is_some_and(|pos| g.at(pos).is_some_and(|(ring, _)| ring == 0));
        gx.with_content_mask(Some(olo_kit::ContentMask { bounds: b }), |gx| {
            let outlined = self.host.as_ref().and(selected).and_then(|id| slices.iter().position(|s| s.node == id));
            chart::paint(gx, &g, slices, hover.filter(|&i| Some(i) != outlined), selected.filter(|_| self.host.is_none()), style::c(p.panel_background));
            if let Some(i) = outlined {
                chart::outline(gx, &g, &slices[i]);
            }
            let hub_fill = if on_hub && folder != ROOT { mix(p.document_background, p.list_selected_background, 0.3) } else { p.document_background };
            chart::paint_hub(gx, &g, style::c(hub_fill), style::c(mix(p.panel_text, p.panel_background, 0.5)));
            let t = scan.tree.read().unwrap();
            let n = &t.nodes[folder as usize];
            let is_home = folder == ROOT && t.root == home();
            let title = if is_home { olo_kit::words::tr("Home").to_owned() } else { n.name.to_string() };
            let amount = format_size(n.size);
            // In the box inscribed in the middle, cut short to it (a long
            // name): two lines where it's tall enough, as it is for any
            // chart a window makes (`hub_least`), else the size alone.
            // (The box was a square the radius across, half the middle,
            // and the size wasn't cut: its words ran over the box, and a
            // small middle's size over its rim.)
            let hub = Self::hub_box(&g, gx);
            let row = px(style::line_row(style::PLAIN_SIZE));
            let ink = style::c(p.document_text);
            let two = hub.size.height >= row + px(HUB_LINES);
            if two {
                let bold = style::ui_font(FontWeight::BOLD);
                // Keep the full folder name in the agent tree even when only a short label fits.
                let label = if is_home && style::text_width(title.clone(), style::PLAIN_SIZE, bold.clone()) > hub.size.width {
                    olo_kit::words::tr_keyed("Home in the Disk Usage chart", "Home").to_owned()
                } else {
                    title.clone()
                };
                style::label_fit(gx, g.center.x, g.center.y - px(HUB_LINES / 2.0), style::Align::Center, label, style::PLAIN_SIZE, bold, ink, hub.size.width);
            }
            if hub.size.height >= row {
                let y = if two { g.center.y + px(HUB_LINES / 2.0) } else { g.center.y };
                style::label_fit(gx, g.center.x, y, style::Align::Center, amount.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink, hub.size.width);
            }
            olo_kit::agent::record(gx, olo_kit::agent::Node { role: "Button", name: Some(format!("{title} {amount}").into()), bounds: hub, enabled: true, clickable: true, ..Default::default() });
            // Agents (and hints) can pick the first ring's slices by
            // name.
            for s in slices.iter().filter(|s| s.ring == 1 && s.end - s.start > 0.15) {
                let mid = chart::to_pos(&g, 1, (s.start + s.end) / 2.0);
                let at = Bounds { origin: point(mid.x - px(4.0), mid.y - px(4.0)), size: size(px(8.0), px(8.0)) };
                olo_kit::agent::record(
                    gx,
                    olo_kit::agent::Node {
                        role: "Button",
                        name: Some(SharedString::from(t.nodes[s.node as usize].name.to_string())),
                        bounds: at,
                        enabled: true,
                        clickable: true,
                        selected: Some(selected == Some(s.node)),
                        ..Default::default()
                    },
                );
            }
        });
    }

    /// The pointer moved over the chart (None: off it): what's under it
    /// is lit, and a press on a slice that moves becomes a drag.
    fn chart_moved(&mut self, e: Option<&MouseMoveEvent>, cx: &mut Cx<Self>) {
        let g = self.geometry.get();
        let state = |at: Option<Point<Pixels>>, d: &Self| {
            let hub = at.is_some_and(|pos| g.is_some_and(|g| g.at(pos).is_some_and(|(r, _)| r == 0)));
            (at.and_then(|pos| d.hit(pos)), hub)
        };
        let before = state(self.pointer.at, self);
        self.pointer.at = e.map(|e| e.position);
        if let Some(e) = e
            && let Some((from, ChartTarget::Item(node))) = self.pointer.pressed
            && e.pressed_button == Some(MouseButton::Left)
            && f32::from(e.position.x - from.x).hypot(f32::from(e.position.y - from.y)) > 3.0
        {
            self.pointer.pressed = None;
            self.drag = Some(node);
            self.drag_at = e.position;
            cx.invalidate();
        }
        if state(self.pointer.at, self) != before {
            cx.invalidate();
        }
    }

    fn chart_target(&self, at: Point<Pixels>) -> Option<ChartTarget> {
        let geometry = self.geometry.get()?;
        if matches!(geometry.at(at), Some((0, _))) {
            return Some(ChartTarget::Hub);
        }
        self.hit(at).map(|i| ChartTarget::Item(self.slices[i].node))
    }

    fn chart_pressed(&mut self, e: &MouseDownEvent, cx: &mut Cx<Self>) {
        let hit = self.chart_target(e.position);
        match e.button {
            MouseButton::Left => self.pointer.pressed = hit.map(|target| (e.position, target)),
            MouseButton::Right => {
                let Some(ChartTarget::Item(id)) = hit else { return };
                self.open_item_menu(id, e.position, cx);
                cx.invalidate();
            }
            _ => {}
        }
    }

    fn chart_click(&mut self, at: Point<Pixels>) -> Option<ChartTarget> {
        let (_, pressed) = self.pointer.pressed.take()?;
        // A scan can change the number of rings while the button is down.
        self.chart_target(at).filter(|target| *target == pressed)
    }

    fn chart_released(&mut self, e: &MouseUpEvent, cx: &mut Cx<Self>) {
        match self.chart_click(e.position) {
            Some(ChartTarget::Item(id)) => {
                self.select_item(Some(id));
                self.enter(id, cx);
            }
            Some(ChartTarget::Hub) => self.up(cx),
            None => return,
        }
        self.tell_host(cx);
        cx.invalidate();
    }

    /// The Collector's chips in its well at `b`.
    fn chips(&self, b: Bounds<Pixels>) -> Vec<Chip> {
        let mut items = Vec::new();
        let total = self.review.len() + self.collected.len();
        // Each chip has at least 44 points of fixed space beside its text.
        let limit = (f32::from(b.size.width) / 44.0).ceil() as usize + 1;
        for (index, item) in self.review.iter().take(limit).enumerate() {
            items.push((ChipId::Review(index), item.name(), item.status().to_owned(), item.directory));
        }
        if let Some(scan) = &self.scan {
            let t = scan.tree.read().unwrap();
            for &id in self.collected.iter().take(limit - items.len()) {
                let node = &t.nodes[id as usize];
                items.push((ChipId::Active(id), node.name.to_string(), format_size(node.size), node.dir));
            }
        }
        let font = style::ui_font(FontWeight::NORMAL);
        let inner = Bounds::from_corners(point(b.left() + px(6.0), b.top() + px(6.0)), point(b.right() - px(6.0), b.bottom() - px(6.0)));
        let mut x = inner.left();
        let y = inner.bottom() - px(CHIP_HEIGHT);
        let mut chips = Vec::new();
        for (k, (id, name, detail, dir)) in items.iter().enumerate() {
            let text = format!("{name}  {detail}");
            let natural = (f32::from(style::text_width(text.clone(), style::DETAIL_SIZE, font.clone())) + 44.0).min(220.0);
            let left = total - k;
            let available = f32::from(inner.right() - x);
            // Leave room for a menu button even when only one chip fits.
            let more = |n: usize| format!("+{}", count(n as u64));
            let label_width = |label| f32::from(style::text_width(label, style::DETAIL_SIZE, font.clone())).ceil() + m::TIGHT;
            let reserve = if left > 1 { m::TIGHT + label_width(more(left - 1)) } else { 0. };
            let room = available - reserve;
            let w = if k == 0 && room >= 44.0 { natural.min(room) } else { natural };
            if w > room {
                let label = more(left);
                chips.push((None, Bounds { origin: point(x, y), size: size_of(label_width(label.clone()), CHIP_HEIGHT) }, label, false, None));
                break;
            }
            let chip = Bounds { origin: point(x, y), size: size_of(w, CHIP_HEIGHT) };
            let close = Bounds { origin: point(chip.right() - px(15.0), chip.center().y - px(6.0)), size: size_of(12.0, 12.0) };
            chips.push((Some(*id), chip, text, *dir, Some(close)));
            x += px(w + m::TIGHT);
        }
        chips
    }

    fn paint_well(&self, g: &mut Painter, b: Bounds<Pixels>, folded: bool, caption: Option<&CollectorCaption>, focused: bool, small: bool) {
        let b = style::snap(g, b);
        let heading = caption.map_or_else(|| olo_kit::words::tr("Collector: drag files and folders here").to_owned(), |c| c.heading.clone());
        let p = theme::palette();
        let target = self.drag.is_some() && b.contains(&self.drag_at);
        let fill = if target { mix(p.document_background, p.list_selected_background, 0.25) } else { p.document_background };
        style::fill_rect(g, style::inset(g, b, 2.0), style::c(fill));
        style::sunken(g, b, &p, target || focused);
        // Level with Move to Trash beside it; centred vertically when
        // folded.
        let y = b.top() + px(collector_row(folded) / 2.0);
        let inset = px(if folded { m::TEXT_INSET } else { 9.0 });
        let width = b.size.width - inset * 2.0;
        if !self.has_collection() && !folded {
            // Nothing in it: what it's for, as a hint is, wrapped to the
            // well (bold and cut, "…drag files and fol…", it read as
            // something collected: Opus's and Neon's reviews, 2026-11-28).
            let font = style::ui_font(FontWeight::NORMAL);
            let ink = style::secondary_text(&p);
            let lines = wrapped(&heading, f32::from(width), style::PLAIN_SIZE, &font);
            let pitch = style::line_row(style::PLAIN_SIZE);
            let mut at: Option<Bounds<Pixels>> = None;
            for (i, line) in lines.iter().take(2).enumerate() {
                // (A third line's words on the second, cut there.)
                let text = if i == 1 { lines[1..].join(" ") } else { line.clone() };
                let r = style::label_fit(g, b.left() + inset, y + px(i as f32 * pitch), style::Align::Left, text, style::PLAIN_SIZE, font.clone(), ink, width);
                at = Some(at.map_or(r, |u| u.union(&r)));
            }
            if let Some(at) = at {
                olo_kit::agent::record(g, olo_kit::agent::Node::label(heading, at));
            }
            return;
        }
        if let Some(caption) = caption {
            let bold = style::ui_font(FontWeight::BOLD);
            let space = width - px(REVIEW_ARROW);
            let (shown, size) = review_caption(&heading, &caption.brief, &caption.short, folded, f32::from(space), |text, size| f32::from(style::text_width(text.to_owned(), size, bold.clone())));
            let ink = style::c(p.document_text);
            let baseline = olo_kit::widgets::buttons::button_baseline(g, y, small);
            style::label_on_baseline_fit(g, b.left() + inset, baseline, style::Align::Left, shown.to_owned(), size, bold, ink, space);
            let right = b.right() - inset;
            let center = point(right - px(4.0), y + px(2.0));
            g.paint_segment(point(right - px(8.0), y - px(2.0)), center, px(1.5), true, ink);
            g.paint_segment(center, point(right, y - px(2.0)), px(1.5), true, ink);
            let bounds = Bounds { origin: b.origin, size: size_of(f32::from(b.size.width), collector_row(folded)) };
            let mut menu = olo_kit::agent::Node::button(caption.heading.clone(), bounds);
            menu.value = Some(shown.to_owned().into());
            menu.focused = focused;
            menu.enabled = self.busy.is_none();
            menu.clickable = menu.enabled;
            olo_kit::agent::record(g, menu);
        } else {
            let at = style::label_fit(g, b.left() + inset, y, style::Align::Left, heading.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD), style::c(p.document_text), width);
            olo_kit::agent::record(g, olo_kit::agent::Node::label(heading, at));
        }
        if folded {
            return;
        }
        let font = style::ui_font(FontWeight::NORMAL);
        for (id, chip, text, dir, close) in &self.chips(b) {
            if id.is_none() {
                style::label(g, chip.center().x, chip.center().y, style::Align::Center, text.clone(), style::DETAIL_SIZE, font.clone(), style::c(p.document_text));
                let mut more = olo_kit::agent::Node::button(text.clone(), *chip);
                more.value = Some(text.clone().into());
                more.enabled = self.busy.is_none();
                more.clickable = more.enabled;
                olo_kit::agent::record(g, more);
                continue;
            }
            let chip_r = style::snap(g, *chip);
            g.paint_quad(olo_kit::fill(chip_r, style::c(mix(p.panel_background, p.document_background, 0.4))).corner_radii(px(3.0)));
            let review = matches!(id, Some(ChipId::Review(_)));
            let border = if review { BorderStyle::Dashed } else { BorderStyle::Solid };
            g.paint_quad(olo_kit::outline(chip_r, style::c(mix(p.panel_text, p.panel_background, 0.6)), border).corner_radii(px(3.0)));
            let name = text.rsplit_once("  ").map_or(text.as_str(), |(name, _)| name);
            let icon_r = style::snap(g, Bounds { origin: point(chip.left() + px(3.0), chip.center().y - px(8.0)), size: size_of(16.0, 16.0) });
            icons::paint(g, icon_r, icon_for(name, *dir));
            if let Some(close) = close {
                // (Lit as the pointer comes over it: the well hears only
                // the moves across its chips' ×s.)
                if id.is_some() {
                    g.note_pointer_edge(*close);
                }
                let x = chip.left() + px(22.0);
                let space = close.left() - x - px(2.0);
                let ink = style::c(p.document_text);
                if review {
                    style::label_fit_last_word(g, x, chip.center().y, style::Align::Left, text.clone(), style::DETAIL_SIZE, font.clone(), ink, space);
                } else {
                    style::label_fit(g, x, chip.center().y, style::Align::Left, text.clone(), style::DETAIL_SIZE, font.clone(), ink, space);
                }
                if review {
                    let bounds = Bounds::from_corners(chip.origin, point(close.left(), chip.bottom()));
                    let mut show = olo_kit::agent::Node::button(olo_kit::tr!("Show {}", name), bounds);
                    show.enabled = self.busy.is_none();
                    show.clickable = show.enabled;
                    olo_kit::agent::record(g, show);
                }
                let over = self.well_at.is_some_and(|at| close.contains(&at));
                let xc = if over { p.panel_text } else { mix(p.panel_text, p.panel_background, 0.4) };
                let (a, z) = (point(close.left() + px(3.0), close.top() + px(3.0)), point(close.right() - px(3.0), close.bottom() - px(3.0)));
                g.paint_segment(a, z, px(1.5), true, style::c(xc));
                g.paint_segment(point(z.x, a.y), point(a.x, z.y), px(1.5), true, style::c(xc));
                olo_kit::agent::record(
                    g,
                    olo_kit::agent::Node {
                        role: "Button",
                        name: Some(olo_kit::tr!("Remove {} from the Collector", name).into()),
                        bounds: *close,
                        enabled: self.busy.is_none(),
                        clickable: self.busy.is_none(),
                        ..Default::default()
                    },
                );
            }
        }
    }

    /// The chip's "×" at `at` in the well, if one is there.
    fn close_at(&self, at: Point<Pixels>) -> Option<ChipId> {
        self.chips(self.collector?).into_iter().find_map(|(id, _, _, _, close)| id.filter(|_| close.is_some_and(|c| c.contains(&at))))
    }

    fn collector_view(&self, folded: bool, height: f32, cx: &mut Cx<Self>) -> Element {
        let caption = self.collector_caption();
        let minimum = if folded { caption.as_ref().map_or(0., |c| f32::from(style::text_width(c.brief.clone(), style::DETAIL_SIZE, style::ui_font(FontWeight::BOLD))).ceil()) } else { 0. };
        let busy = self.busy.is_some();
        let ready = self.collector_ready();
        // Side by side, each button takes its label and padding.
        // One over the other, both as wide as the wider translated label.
        let mut buttons = div().flex_shrink_0().flex().gap(px(m::TIGHT));
        let mut compact_trash = false;
        let mut small = false;
        let bw = if folded {
            0.0
        } else {
            let width = |label| olo_kit::widgets::button_width(label, false);
            let mut w = width("Move to Trash").max(width("Delete…")).max(width("Stop")).max(112.);
            if self.review.len() + self.collected.len() > 1 && self.room(cx).0 - w - m::SPACING < 220. {
                let short = width("Trash").max(width("Delete…")).max(width("Stop")).max(112.);
                compact_trash = short < w;
                w = short;
            }
            buttons = buttons.w(px(w)).flex_col();
            w
        };
        let action = |label: &'static str| Button::new(label).min_width(bw).height(collector_row(folded));
        if busy {
            buttons = buttons.child(action("Stop").on_click(cx.msg_with(|_: &ClickEvent| Msg::Command("stop-removing".into()))));
        } else {
            let mut trash = action("Move to Trash");
            let mut delete = action("Delete…");
            let room = self.room(cx).0;
            let space = |trash: &Button, delete: &Button| folded_space(room, trash.natural_width(), delete.natural_width());
            if compact_trash || folded && space(&trash, &delete) < minimum {
                trash = action("Trash").tip("Move to Trash").agent_value(olo_kit::words::tr("Move to Trash"));
                if folded && space(&trash, &delete) < minimum {
                    small = true;
                    trash = trash.small();
                    delete = delete.small();
                }
            }
            buttons = buttons
                .child(trash.enabled(ready).on_click(cx.msg_with(|_: &ClickEvent| Msg::Command("collector-trash".into()))))
                .child(delete.enabled(ready).on_click(cx.msg_with(|_: &ClickEvent| Msg::Command("collector-delete".into()))));
        }
        let interactive = caption.is_some() && self.busy.is_none();
        let focused = interactive && self.collector_focus.is_focused(cx);
        let mut well = cx
            .canvas(move |d: &DiskUsage, g, b| d.paint_well(g, b, folded, caption.as_ref(), focused, small))
            .id("disk-usage-collector")
            .flex_1()
            .h_full()
            .on_bounds_changed(cx.listener(|d: &mut Self, b: &Bounds<Pixels>, _| d.collector = Some(*b)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |d: &mut Self, e: &MouseDownEvent, cx| {
                    let Some(bounds) = d.collector else { return };
                    if !d.has_collection() || d.busy.is_some() {
                        return;
                    }
                    if folded || e.position.y < bounds.top() + px(collector_row(folded)) {
                        d.open_collector(bounds, folded, cx);
                        return;
                    }
                    for (id, chip, _, _, close) in d.chips(bounds) {
                        let remove = close.is_some_and(|c| c.contains(&e.position));
                        match id {
                            Some(ChipId::Active(node)) if remove => {
                                d.review_item(ReviewChoice::Drop(node), cx);
                                return;
                            }
                            None if chip.contains(&e.position) => {
                                d.open_collector(bounds, folded, cx);
                                return;
                            }
                            Some(ChipId::Review(index)) if chip.contains(&e.position) => {
                                d.review_item(if remove { ReviewChoice::Remove(index) } else { ReviewChoice::Show(index) }, cx);
                                return;
                            }
                            _ => {}
                        }
                    }
                }),
            );
        if interactive {
            well = well.tab_stop().track_focus(&self.collector_focus).on_focus_changed(|_, cx| cx.invalidate_owner()).on_key_down(cx.listener(move |d: &mut Self, e: &KeyDownEvent, cx| {
                let k = &e.keystroke;
                if !k.composing
                    && !k.modifiers.modified()
                    && matches!(k.key.as_str(), "enter" | "space" | "down")
                    && let Some(bounds) = d.collector
                {
                    cx.stop_propagation();
                    if !e.is_held {
                        d.open_collector(bounds, folded, cx);
                    }
                }
            }));
        }
        if !folded {
            well = well
                .moves_matter_at_edges()
                .on_mouse_move(cx.listener(|d: &mut Self, e: &MouseMoveEvent, cx| {
                    let before = d.well_at.and_then(|at| d.close_at(at));
                    d.well_at = Some(e.position);
                    if d.close_at(e.position) != before {
                        cx.invalidate();
                    }
                }))
                .on_hover(cx.listener(|d: &mut Self, over: &bool, cx| {
                    if !over && d.well_at.take().is_some() {
                        cx.invalidate();
                    }
                }));
        }
        div().flex().gap(px(m::SPACING)).h(px(height)).flex_shrink_0().child(well).child(buttons)
    }

    /// What's dragged, by the pointer.
    fn paint_drag(&self, g: &mut Painter) {
        let Some((_, dir, name, size)) = self.drag.and_then(|id| self.item(id)) else { return };
        let p = theme::palette();
        let pos = self.drag_at;
        let text = format!("{name}  {}", format_size(size));
        let font = style::ui_font(FontWeight::NORMAL);
        let w = f32::from(style::text_width(text.clone(), style::PLAIN_SIZE, font.clone())) + 30.0;
        let r = style::snap(g, Bounds { origin: point(pos.x + px(12.0), pos.y + px(6.0)), size: size_of(w, CHIP_HEIGHT + 2.0) });
        g.paint_quad(olo_kit::fill(r, style::c(p.list_selected_background).opacity(0.92)).corner_radii(px(3.0)));
        let icon_r = style::snap(g, Bounds { origin: point(r.left() + px(4.0), r.center().y - px(8.0)), size: size_of(16.0, 16.0) });
        icons::paint(g, icon_r, icon_for(&name, dir));
        style::label(g, r.left() + px(24.0), r.center().y, style::Align::Left, text, style::PLAIN_SIZE, font, style::c(p.list_selected_item_text));
    }
}

/// A file's icon by its kind, as Tracker shows it.
fn icon_for(name: &str, dir: bool) -> &'static str {
    if dir { "folder" } else { kind_for(Path::new(name), false, 0).icon() }
}

fn size_of(w: f32, h: f32) -> Size<Pixels> {
    size(px(w), px(h))
}

impl View for DiskUsage {
    type Message = Msg;

    fn message(&mut self, message: Msg, cx: &mut Cx<Self>) {
        match message {
            Msg::Tick => self.restore(),
            Msg::Volumes(v) => self.volumes = Some(v),
            Msg::Removed { gone, trashed, failed, retry } => {
                self.busy = None;
                let purpose = self.removing_as.take().unwrap_or(Purpose::Do);
                if !retry.is_empty() {
                    self.history.put_back(purpose, "Move to Trash", Step::PutBack(retry));
                }
                let permanent = trashed.is_empty();
                if !trashed.is_empty() {
                    self.record(purpose, Step::Trashed(trashed));
                }
                self.removed(&gone, permanent);
                self.say_failed("removed", &failed, cx);
                self.read_volumes(cx);
            }
            Msg::PutBack { purpose, restored: trash_undo::Restored { back, failed, retry } } => {
                self.busy = None;
                if !retry.is_empty() {
                    self.history.put_back(purpose, "Move to Trash", Step::Trashed(retry));
                }
                self.restored(purpose, back);
                self.say_failed("put back", &failed, cx);
                self.read_volumes(cx);
            }
            Msg::Scan(path) => return self.start_scan(path, cx),
            Msg::Picked(path) => {
                if let Some(host) = &mut self.host {
                    host.panel = None;
                }
                if let Some(path) = path {
                    return self.start_scan(path, cx);
                }
            }
            Msg::Delete(epoch, items) => {
                if self.epoch == epoch {
                    self.remove(items, false, cx);
                }
            }
            Msg::Command(command) => return self.do_command(&command, cx),
            Msg::ItemCommand(epoch, id, command) => {
                if self.epoch == epoch && self.selected == Some(id) && self.item_menu(id).find_action(&command).is_some_and(|item| item.enabled) {
                    return self.do_command(&command, cx);
                }
            }
            Msg::Selected => {
                let row = self.list.state().single();
                self.select_item(row.and_then(|r| self.rows.3.get(r).copied()));
            }
            Msg::Open(row) => {
                if let Some(&id) = self.rows.3.get(row) {
                    self.open_item(id, cx);
                }
            }
            Msg::Context(row, at) => {
                let Some(&id) = self.rows.3.get(row) else { return };
                self.open_item_menu(id, at, cx);
            }
            Msg::Drag(row) => {
                if let Some(&id) = self.rows.3.get(row) {
                    self.drag = Some(id);
                    self.drag_at = cx.mouse_position();
                }
            }
        }
        self.tell_host(cx);
        cx.invalidate();
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if self.host.is_some() {
            return self.otalk_command(command, cx);
        }
        self.do_command(command, cx);
        true
    }

    fn save_state(&mut self, _: &mut Cx<Self>) -> Option<String> {
        serde_json::to_string(&self.saved()).ok()
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let content = if self.scan.is_some() { self.scan_view(cx) } else { self.volumes_view(cx) };
        let mut root = if self.host.is_some() {
            div().size_full().overflow_hidden().on_bounds_changed(cx.listener(Self::resized)).child(content)
        } else {
            let bar = MenuBar::of(self, cx, |v, _| v.menus());
            div().size_full().flex().flex_col().child(bar).child(div().flex_1().min_h_0().p(px(m::WINDOW_INSET)).child(content))
        };
        // While something is dragged: its name follows the pointer, and
        // letting go over the Collector collects it.
        if self.drag.is_some() {
            let chip = cx.canvas(|d: &DiskUsage, g, _| d.paint_drag(g)).absolute().left(px(0.0)).top(px(0.0)).size_full();
            root = root
                .relative()
                .child(chip)
                .on_drag_move(cx.listener(|d: &mut Self, e: &MouseMoveEvent, cx| {
                    d.drag_at = e.position;
                    cx.invalidate();
                }))
                .on_window_mouse_up(cx.listener(|d: &mut Self, e: &MouseUpEvent, cx| {
                    if let Some(id) = d.drag.take()
                        && d.collector.is_some_and(|b| b.contains(&e.position))
                    {
                        d.collect(id);
                    }
                    cx.invalidate();
                }));
        }
        // Keys the list doesn't take: up a folder, collect.
        root.on_key_down(cx.listener(|d: &mut Self, e: &KeyDownEvent, cx| {
            let k = &e.keystroke;
            let up = k.key == "backspace" && !k.modifiers.modified() || olo_kit_base::keys::shortcut("up").is_some_and(|s| olo_kit::keys::pressed(&s, k));
            if up {
                d.do_command("up", cx);
                cx.stop_propagation();
            }
        }))
    }
}

/// Run the standalone DiskUsage application.
pub fn run() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if instance::forward(APP_ID, &args) {
        return;
    }
    olo_kit::run(APP_ID, move |app| {
        instance::listen(APP_ID, olo_kit::proxy());
        let saved: Option<Saved> = olo_kit::restored_state().and_then(|s| serde_json::from_str(&s).ok());
        // What to scan to begin with: where it was (after a reload), or
        // the folder named.
        let start = match saved {
            Some(saved) if saved.root.is_some() => saved.root.clone().map(|root| (root, Some(saved))),
            _ => args.iter().find(|a| !a.starts_with('-')).map(|path| (std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path)), None)),
        };
        let window = olo_kit::open_window(WindowOptions::new("DiskUsage", 780.0, 560.0).min_size(MIN_WIDTH, MIN_HEIGHT).keep_size("main"), move |cx| DiskUsage::new(start, cx));
        // Launched again: the one there comes forward, and scans the
        // folder named.
        olo_kit::message_handler(app, move |message, _| {
            if let Ok(launch) = message.downcast::<Launch>() {
                olo_kit::raise(Some(&window));
                if let Some(path) = launch.args.iter().find(|a| !a.starts_with('-')) {
                    window.messenger().send(Msg::Scan(launch.cwd.clone().unwrap_or_default().join(path)));
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    pub(super) struct NoMounts(pub bool);

    #[test]
    fn deleting_two_files_shows_the_count_in_the_windows_language() {
        use olo_kit::lint;

        let home = crate::test_dir::new("usage-progress-");
        if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env_clear().env("HOME", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("TMPDIR", home.path()).env("OLO_LANGUAGE", "de");
            child.env("OLO_DATA", olo_xdg::data_dirs().iter().find(|d| d.join("words/de.txt").is_file()).expect("the German catalog"));
        })
        .is_some()
        {
            return;
        }
        let _lint = lint::Lint::new();
        let files = ["one", "two"].map(|name| home.path().join(name));
        for path in &files {
            std::fs::write(path, b"draft").unwrap();
        }
        let root = home.path().to_owned();
        let window = olo_kit::open_window(WindowOptions::new("DiskUsage", 800., 600.), move |cx| {
            cx.window_state::<NoMounts>().0 = true;
            DiskUsage::new(Some((root, None)), cx)
        });
        lint::until_drawn(&window, "the disposable files", |v, _| v.scan.as_ref().is_some_and(|scan| !scan.running()));
        let (send, receive) = std::sync::mpsc::channel();
        let entries = files.clone();
        window.update(move |v, cx| {
            let ids = {
                let tree = v.scan.as_ref().unwrap().tree.read().unwrap();
                entries.iter().map(|path| tree.find(path).unwrap()).collect()
            };
            v.message(Msg::Delete(v.epoch, ids), cx);
            send.send(v.busy.as_ref().map(|(status, _)| status.clone())).unwrap();
        });
        let status = receive.recv_timeout(lint::DRAWN_GUARD).unwrap();
        lint::until_drawn(&window, "deletion to finish", |v, _| v.busy.is_none());
        window.close();
        assert!(files.iter().all(|path| !path.exists()));
        assert_eq!(status.as_deref(), Some("2 Objekte löschen"));
    }

    #[test]
    fn the_short_collector_keeps_a_two_digit_count_and_its_menu_arrow() {
        // At 12 points the widest pair is Dutch. The full Trash button
        // needs 184 points, the shorter button 86 and Delete 102.
        let row = MIN_WIDTH - 2.0 * m::WINDOW_INSET;
        let full = folded_space(row, 184.0, 102.0);
        let short = folded_space(row, 86.0, 102.0);
        let summary = "12 te checken";
        let width = |text: &str, font: f32| match text {
            "12" => 14.,
            "12 te checken" if font == style::PLAIN_SIZE => 83.,
            "12 te checken" => 76.,
            _ => 202.,
        };
        assert!(full < width(summary, style::DETAIL_SIZE));
        assert!(short >= width(summary, style::DETAIL_SIZE));
        assert_eq!(review_caption("Collector", summary, "12", true, short, width), (summary, style::DETAIL_SIZE));
        assert_eq!(review_caption("Collector", "12 ongeverifieerd", "12", true, short, width), ("12", style::DETAIL_SIZE));
        assert!(folded_space(600., 184., 102.) >= width(summary, style::PLAIN_SIZE));
        assert_eq!(review_caption("Collector", summary, "12", false, 240., width), ("Collector", style::PLAIN_SIZE));
    }

    #[test]
    fn a_scan_that_grows_the_hub_cannot_turn_a_slice_click_into_up() {
        let mut view = DiskUsage::empty();
        let center = point(px(150.), px(150.));
        let at = point(px(225.), center.y);
        view.slices = Arc::new(vec![chart::Slice { node: 1, ring: 1, start: 0., end: std::f32::consts::TAU, color: style::c(olo_theme::Palette::light().panel_text) }]);
        view.geometry.set(Some(chart::Geometry::fit_rings(center, 150., 40., 2)));
        let item = view.chart_target(at).unwrap();
        assert_eq!(item, ChartTarget::Item(1));
        view.pointer.pressed = Some((at, item));
        assert_eq!(view.chart_click(at), Some(item));
        view.pointer.pressed = Some((at, item));
        view.geometry.set(Some(chart::Geometry::fit_rings(center, 150., 40., 1)));
        assert_eq!(view.chart_target(at), Some(ChartTarget::Hub));
        assert_eq!(view.chart_click(at), None);
        view.pointer.pressed = Some((center, ChartTarget::Hub));
        assert_eq!(view.chart_click(at), Some(ChartTarget::Hub));
    }

    #[test]
    fn rings_and_list_in_the_six_tiles_and_least_window() {
        // Outer tile sizes on a 1280 × 800 point screen. The tab and frame
        // take 31 points vertically, the two sides 10 horizontally.
        let in_tile = |w: f32, h: f32, status_h: f32, collector_h| layout(w - 10.0 - 2.0 * m::WINDOW_INSET, body_height(h - 31.0, status_h, collector_h), 2.0);
        let full = Some(COLLECTOR_HEIGHT);
        assert!(matches!(in_tile(1264.0, 784.0, 32.0, full), Layout::Beside(_))); // zoomed
        assert!(matches!(in_tile(628.0, 784.0, 32.0, full), Layout::Beside(_))); // vertical half
        assert!(matches!(in_tile(1264.0, 388.0, m::LABEL_ROW, None), Layout::Beside(_))); // horizontal half
        assert!(matches!(in_tile(628.0, 388.0, m::LABEL_ROW, None), Layout::Beside(_))); // quarter
        assert!(matches!(in_tile(417.0, 784.0, 48.0, full), Layout::Stacked(side) if side >= CHART_LEAST)); // vertical third
        assert_eq!(in_tile(1264.0, 257.0, m::LABEL_ROW, None), Layout::ListOnly); // horizontal third
        for collector_h in [None, Some(m::CONTROL_HEIGHT)] {
            assert_eq!(layout(MIN_WIDTH - 2.0 * m::WINDOW_INSET, body_height(MIN_HEIGHT, m::LABEL_ROW, collector_h), 2.0), Layout::ListOnly);
        }
    }

    #[test]
    fn stack_keeps_five_whole_rows_and_snaps_the_chart_to_pixels() {
        let height = CHART_LEAST + m::SPACING + 5.0 * m::LIST_ROW + HEADER_HEIGHT + 4.0;
        assert_eq!(layout(375.0, height - 1.0, 1.5), Layout::ListOnly);
        assert!(matches!(layout(375.0, height, 1.5), Layout::Stacked(side) if (side * 1.5).fract() == 0.0 && side <= 0.4 * height));
        assert_eq!(layout(375.0, 1200.0, 2.0), Layout::Stacked(375.0));
    }

    #[test]
    fn paths_show_home_as_tilde() {
        let h = home();
        assert_eq!(display_path(&h), "~");
        assert_eq!(display_path(&h.join("Music")), "~/Music");
        assert_eq!(display_path(Path::new("/usr")), "/usr");
        assert_eq!(plural(1, "1 file", "{n} files"), "1 file");
        assert_eq!(plural(12_345, "1 file", "{n} files"), "12,345 files");
        assert_eq!(count(199_111_u64), "199,111");
        assert_eq!(count(1_000_000_u64), "1,000,000");
        assert_eq!(count(999_u64), "999");
    }

    /// The files' column gives way where the name would have less than
    /// its least (a third of the smallest screen beside Deskbar), the
    /// columns then fitting the list without a sideways scroll bar.
    #[test]
    fn the_files_column_gives_way() {
        let wide = list_columns(500.0);
        assert_eq!(wide.len(), 4);
        // (349 points of content: 317 inside the window's insets, less
        // the list's border and scroll bar.)
        let third = list_columns(317.0 - 2.0 - SCROLL_BAR);
        assert_eq!(third.len(), 3);
        assert!(third.iter().map(|c| c.width).sum::<f32>() <= 317.0 - 2.0 - SCROLL_BAR + 0.01);
        assert!(third[0].width >= NAME_LEAST);
    }

    /// A path too long for its room keeps its end: the folder shown.
    #[test]
    fn a_long_path_keeps_its_end() {
        let width = |t: &str| t.chars().count() as f32;
        assert_eq!(path_fit("/var/tmp/qa/fixtures", 40.0, width), "/var/tmp/qa/fixtures");
        assert_eq!(path_fit("/var/tmp/qa/fixtures", 14.0, width), "…/qa/fixtures");
        assert_eq!(path_fit("~/Music/Albums", 10.0, width), "…/Albums");
        assert_eq!(path_fit("/var/tmp/qa/fixtures", 4.0, width), "fixtures");
        // The root, a trailing "/", no room at all.
        assert_eq!(path_fit("/", 0.0, width), "/");
        assert_eq!(path_fit("/var/tmp/", 7.0, width), "…/tmp");
        assert_eq!(path_fit("/var/tmp/", 2.0, width), "tmp");
        assert_eq!(path_fit("/var/tmp/qa/fixtures", -5.0, width), "fixtures");
        // Each folder's name measured once, not the whole tail again at
        // every folder: a path 400 folders deep, measured about as many
        // times as it has folders.
        let deep = "/a".repeat(400);
        let measured = std::cell::Cell::new(0usize);
        let counting = |t: &str| {
            measured.set(measured.get() + t.chars().count());
            t.chars().count() as f32
        };
        assert_eq!(path_fit(&deep, 21.0, counting), format!("…{}", "/a".repeat(10)));
        assert!(measured.get() < 4 * deep.len(), "{} characters measured for a path of {}", measured.get(), deep.len());
    }
}
