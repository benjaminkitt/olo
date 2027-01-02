//! Twitcher: the strip of app icons shown while ⌘Tab, ⌥Tab or ⌘\` is
//! held, as on BeOS: ⌥Tab's the apps on the workspaces showing, ⌘Tab's a
//! row for each workspace number with windows on it (numbered at the left
//! when there are more than one). With more than one display (each has
//! its own workspaces), each display's windows are a column of their own,
//! in an etched box named across its top edge as a BeOS BBox is ("D1
//! Studio Display", so a cell is that display's workspace of its row's
//! number), the displays in the order
//! they stand on the desk; the box of the display a copy of the panel is
//! on has its little screen lit. `desktop::twitch_step` decides what is
//! chosen; this draws it.
//!
//! App names and icons come from .desktop entries and icon themes, which
//! means file system work, so a worker thread looks them up the first
//! time an app id is seen (`prewarm`, called whenever the window list
//! changes). It looks again when an applications folder or the icon set
//! changes, and sleeps in between. An app opened before its entry is
//! written shows its own name and icon once the entry is there. Each icon
//! is kept at the sizes the displays draw it (`sync_app_icons`). Until an
//! app is looked up its cell is empty and its name comes from its id.

use olo_sync::Mutex;
use std::{
    cell::OnceCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
};

use crate::{
    render::Exact,
    state::{AnvilState, Backend},
};
use fast_image_resize::{
    FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
    images::{Image, ImageRef},
};
use olo_theme::Palette;
use olo_xdg::desktop_entry::{self, DesktopEntry};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            ImportMem, Renderer,
            element::{
                Kind,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
            },
        },
    },
    reexports::calloop::channel,
    utils::{Buffer, Physical, Point, Rectangle, Size, Transform},
};
use tiny_skia::{FillRule, FilterQuality, Paint, PathBuilder, Pixmap, PixmapPaint, Transform as SkTransform};

use crate::{shell::fill, text, theme};

/// Logical sizes.
const ICON: i32 = 48;
const CELL: i32 = 64;
const PAD: i32 = 12;
const LABEL: i32 = 22;
const MIN_WIDTH: i32 = 240;
const FONT: f32 = 12.0;
/// The workspace numbers' column, and the gap between rows.
const GUTTER: i32 = 24;
const ROW_GAP: i32 = 6;
/// Grouped by display: the line the boxes' names sit across, the padding
/// inside a box, the gap between boxes, and how far in a box's name
/// starts (after a little screen, `SCREEN`).
const CAPTION: i32 = 20;
const BOX_PAD: i32 = 10;
const BOX_GAP: i32 = 10;
const NAME_IN: i32 = 10;
const NAME_FONT: f32 = 11.0;
const SCREEN: (i32, i32) = (13, 10);
const SCREEN_GAP: i32 = 4;
/// The chosen app's plate: how far it reaches beyond the icon, and its
/// corners (the kit's `metrics::SELECTION_PAD` and `CARD_RADIUS`).
const PLATE_PAD: i32 = 4;
const PLATE_RADIUS: f64 = 5.0;

/// The icon of an app that has none of its own.
const GENERIC: &str = "application";

/// What an OTalk app is called while it has no entry. Its ID ends in a
/// hash, which says nothing to a person.
const OTALK: &str = "OTalk";

/// What an app is called, and its icon's name.
#[derive(Clone, PartialEq)]
struct App {
    name: String,
    icon: String,
}

/// The apps seen so far, as the worker last found them.
#[derive(Clone, Default)]
struct Known {
    /// By app id. None until the worker has looked it up.
    apps: HashMap<String, Option<App>>,
    /// The icons of `apps` by name, at each size in use (device pixels).
    /// One that can't be read isn't here, and `GENERIC` is drawn for it.
    pictures: HashMap<String, BTreeMap<u32, Arc<Pixmap>>>,
}

fn known() -> &'static Mutex<Known> {
    static KNOWN: OnceLock<Mutex<Known>> = OnceLock::new();
    KNOWN.get_or_init(Default::default)
}

/// Bumped whenever a name or an icon changes, so whatever shows one is
/// drawn again.
static LOOKED_UP: AtomicU64 = AtomicU64::new(0);

/// The side of an icon, in device pixels at `scale`.
fn icon_px(scale: f64) -> u32 {
    (ICON as f64 * scale).round() as u32
}

/// Icon `name` in a square of `px` device pixels, or the generic app's
/// if that one can't be read. It can be drawn pixel for pixel. A drawing
/// is rendered for the size, and a picture that comes only in other sizes
/// is scaled here, once. Call it on a worker, since it reads files.
pub(crate) fn icon(name: &str, px: u32) -> Option<Arc<Pixmap>> {
    own_icon(name, px).or_else(|| own_icon(GENERIC, px))
}

fn own_icon(name: &str, px: u32) -> Option<Arc<Pixmap>> {
    // (One thread looks up every app. An installed drawing that makes the
    // renderer panic must not end it.)
    let image = std::panic::catch_unwind(|| olo_xdg::load_icon(name, px)).ok()??;
    fitted(image, px).map(Arc::new)
}

/// `image` in the middle of a square of `px` device pixels, as large as
/// fits.
fn fitted(image: olo_xdg::Image, px: u32) -> Option<Pixmap> {
    let (w, h) = (image.width, image.height);
    if (w, h) == (px, px) {
        return to_pixmap(image);
    }
    let k = px as f64 / w.max(h) as f64;
    let side = |n: u32| ((n as f64 * k).round() as u32).clamp(1, px);
    let (width, height) = (side(w), side(h));
    let from = ImageRef::new(w, h, &image.rgba, PixelType::U8x4).ok()?;
    let mut to = Image::new(width, height, PixelType::U8x4);
    // (As the kit scales a picture: `olo_kit::pictures::resampled`.)
    let filter = if k > 1.0 { FilterType::CatmullRom } else { FilterType::Lanczos3 };
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(filter)).use_alpha(!image.premultiplied);
    Resizer::new().resize(&from, &mut to, &options).ok()?;
    let scaled = to_pixmap(olo_xdg::Image { width, height, rgba: to.into_vec(), premultiplied: image.premultiplied })?;
    if width == height {
        return Some(scaled);
    }
    let mut square = Pixmap::new(px, px)?;
    square.draw_pixmap(((px - width) / 2) as i32, ((px - height) / 2) as i32, scaled.as_ref(), &PixmapPaint::default(), SkTransform::identity(), None);
    Some(square)
}

fn to_pixmap(img: olo_xdg::Image) -> Option<Pixmap> {
    let img = img.into_premultiplied();
    let size = tiny_skia::IntSize::from_wh(img.width, img.height)?;
    Pixmap::from_vec(img.rgba, size)
}

/// What `app_id` is called and its icon's name, read from disk now. Call
/// it on a worker.
pub(crate) fn app_details(app_id: &str) -> (String, String) {
    let app = described(app_id, || desktop_entry::find(app_id));
    (app.name, app.icon)
}

/// Olo's own apps are known. Another is described by its `entry`.
fn described(app_id: &str, entry: impl FnOnce() -> Option<DesktopEntry>) -> App {
    if let Some((name, icon)) = olo_xdg::apps::our_app(app_id) {
        return App { name: name.to_owned(), icon: icon.to_owned() };
    }
    match entry() {
        Some(entry) => App { name: entry.name, icon: entry.icon.unwrap_or_else(|| GENERIC.into()) },
        None => App { name: fallback_name(app_id), icon: GENERIC.into() },
    }
}

pub(crate) fn app_label(app_id: &str) -> String {
    if let Some(Some(app)) = known().lock().unwrap().apps.get(app_id) {
        return app.name.clone();
    }
    olo_xdg::apps::our_app(app_id).map_or_else(|| fallback_name(app_id), |a| a.0.to_owned())
}

pub(crate) fn app_generation() -> u64 {
    LOOKED_UP.load(Ordering::Relaxed)
}

/// Whether the title of its window says more about the app than its ID
/// and its entry do.
pub(crate) fn named_by_window(app_id: &str) -> bool {
    olo_xdg::experimental::is_otalk_id(app_id) && app_label(app_id) == OTALK
}

fn fallback_name(app_id: &str) -> String {
    if olo_xdg::experimental::is_otalk_id(app_id) {
        return OTALK.into();
    }
    let last = app_id.rsplit('.').next().unwrap_or(app_id);
    let mut c = last.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

/// The icon of `app_id` at `px` device pixels. None until the app is
/// looked up. The nearest size stands in for the moment it takes the
/// worker to follow a new scale.
fn picture(app_id: &str, px: u32) -> Option<Arc<Pixmap>> {
    let known = known().lock().unwrap();
    let app = known.apps.get(app_id)?.as_ref()?;
    let sizes = known.pictures.get(&app.icon).or_else(|| known.pictures.get(GENERIC))?;
    sizes.range(px..).next().or_else(|| sizes.last_key_value()).map(|(_, picture)| picture.clone())
}

/// What the worker is told. Whatever comes while it is busy is done
/// together, in one reading of the folders.
enum Ask {
    /// An app id is in `Known::apps` that wasn't looked up.
    Seen,
    /// An applications folder changed.
    Entries,
    /// Another icon set was chosen, or OTalk was turned on or off.
    Theme,
    /// The sizes the displays draw icons at now.
    Sizes(BTreeSet<u32>),
    /// Where to say that a name or an icon changed.
    Tell(channel::Sender<()>),
}

/// Tells the worker, which the first call starts.
fn ask(what: Ask) {
    static WORKER: OnceLock<mpsc::Sender<Ask>> = OnceLock::new();
    let worker = WORKER.get_or_init(|| {
        let (asks, todo) = mpsc::channel();
        let again = asks.clone();
        let _ = std::thread::Builder::new().name("app names".into()).spawn(move || work(todo, again));
        asks
    });
    let _ = worker.send(what);
}

fn work(asks: mpsc::Receiver<Ask>, again: mpsc::Sender<Ask>) {
    // (Watched from before the first lookup, so an entry written after it
    // is heard of. Without a watch, an app keeps what was found first.)
    let _watch = olo_kit_base::watch::watch(desktop_entry::app_dirs(), move |_| {
        let _ = again.send(Ask::Entries);
    });
    let mut sizes = BTreeSet::new();
    let mut tell = None;
    while let Ok(first) = asks.recv() {
        let (mut entries, mut theme) = (false, false);
        for what in std::iter::once(first).chain(asks.try_iter()) {
            match what {
                Ask::Seen => {}
                Ask::Entries => entries = true,
                Ask::Theme => (entries, theme) = (true, true),
                Ask::Sizes(now) => sizes = now,
                Ask::Tell(to) => tell = Some(to),
            }
        }
        if refresh(&sizes, entries, theme) {
            LOOKED_UP.fetch_add(1, Ordering::Relaxed);
            if let Some(tell) = &tell {
                let _ = tell.send(());
            }
        }
    }
}

/// Looks up the apps not seen before (with `entries`, every app again)
/// and makes the pictures missing at `sizes` (with `theme`, all of them).
/// What was known is drawn until the new is ready, and pictures no longer
/// used are dropped. Whether there is anything new to draw.
fn refresh(sizes: &BTreeSet<u32>, entries: bool, theme: bool) -> bool {
    let Known { mut apps, mut pictures } = known().lock().unwrap().clone();
    let mut changed = theme;
    let all: OnceCell<Vec<DesktopEntry>> = OnceCell::new();
    for (id, app) in &mut apps {
        // (Olo's own have no entry to change.)
        let again = entries && olo_xdg::apps::our_app(id).is_none();
        if app.is_some() && !again {
            continue;
        }
        let now = described(id, || desktop_entry::find_among(all.get_or_init(desktop_entry::all), id).cloned());
        if app.as_ref() != Some(&now) {
            *app = Some(now);
            changed = true;
        }
    }
    let used: BTreeSet<&str> = apps.values().flatten().map(|app| app.icon.as_str()).chain([GENERIC]).collect();
    for &name in &used {
        let made = pictures.entry(name.to_owned()).or_default();
        for &px in sizes {
            if made.contains_key(&px) && !theme {
                continue;
            }
            // (One that can't be read is tried again the next time, since
            // an installer can write an app's entry before its icon.)
            match own_icon(name, px) {
                Some(picture) => {
                    made.insert(px, picture);
                    changed = true;
                }
                None => {
                    made.remove(&px);
                }
            }
        }
        made.retain(|px, _| sizes.contains(px));
    }
    pictures.retain(|name, made| used.contains(name.as_str()) && !made.is_empty());
    let mut known = known().lock().unwrap();
    // (An app seen in the meantime stays to be looked up.)
    known.apps.extend(apps);
    known.pictures = pictures;
    changed
}

/// Start looking up any app ids not seen before.
pub fn prewarm<'a>(app_ids: impl IntoIterator<Item = &'a str>) {
    let mut new = false;
    {
        let mut known = known().lock().unwrap();
        for id in app_ids {
            if !known.apps.contains_key(id) {
                known.apps.insert(id.to_owned(), None);
                new = true;
            }
        }
    }
    if new {
        ask(Ask::Seen);
    }
}

/// Look every app seen so far up again, since the icon set changed or
/// OTalk was turned on or off. Each app keeps its old icon until its new
/// one is ready.
pub fn theme_changed() {
    ask(Ask::Theme);
}

impl<B: Backend + 'static> AnvilState<B> {
    /// Asks for every app's icon at the sizes the displays draw it. Those
    /// change with a display's scale and as displays come and go.
    pub(crate) fn sync_app_icons(&mut self) {
        let sizes: BTreeSet<u32> = self.space.outputs().map(|o| icon_px(o.current_scale().fractional_scale())).collect();
        // (With no display for a moment, the pictures are kept.)
        if sizes.is_empty() || sizes == self.twitcher.sizes {
            return;
        }
        if self.twitcher.sizes.is_empty() {
            let (tell, told) = channel::channel();
            let heard = self.handle.insert_source(told, |event, _, state| {
                if let channel::Event::Msg(()) = event {
                    state.app_names_changed();
                }
            });
            if heard.is_ok() {
                ask(Ask::Tell(tell));
            }
        }
        ask(Ask::Sizes(sizes.clone()));
        self.twitcher.sizes = sizes;
    }

    /// The worker found a new name or icon. What is showing takes it now.
    /// (A group's tab takes it in this turn's `tick`.)
    fn app_names_changed(&mut self) {
        self.overview_names_changed();
        for output in self.space.outputs() {
            self.refresh_tab_tip(output);
        }
        self.backend_data.wake(None);
    }
}

/// One cell: an app (⌘Tab, ⌥Tab) or a window (⌘\`).
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub(crate) mark: crate::window_name::Mark,
    pub app_id: String,
    /// The window's title for ⌘\`. ⌘Tab and ⌥Tab use the app's name, and
    /// the title only for an OTalk app that has no entry.
    pub title: Option<String>,
    /// Its display's place in [`Shown::displays`] (0 when not grouped).
    pub display: usize,
}

/// A display whose windows are grouped together.
#[derive(Debug, Clone, PartialEq)]
pub struct Display {
    /// Its connector, to know which display a copy of the panel is on.
    pub output: String,
    /// What it is called (`OutputInfo::display_name`, numbered when two
    /// are called the same).
    pub name: String,
}

/// A workspace's cells.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub workspace: u32,
    pub entries: Vec<Entry>,
}

/// What Twitcher shows: its rows (in workspace order), the chosen cell,
/// and whether the cells are lettered (keyboard hints are on).
#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    /// Each row's cells, those of each display together, in display order.
    pub rows: Vec<Row>,
    /// With more than one display, those with windows, as they stand left
    /// to right: the cells are grouped by them. Empty otherwise.
    pub displays: Vec<Display>,
    pub row: usize,
    pub index: usize,
    pub letters: bool,
}

impl Shown {
    fn cells(&self) -> usize {
        self.rows.iter().map(|r| r.entries.len()).sum()
    }

    /// The letter of cell `index` of row `row`, if it has one: every cell
    /// in reading order, while letters last.
    pub fn letter(&self, row: usize, index: usize) -> Option<char> {
        if !self.letters {
            return None;
        }
        let n = self.rows[..row].iter().map(|r| r.entries.len()).sum::<usize>() + index;
        crate::hints::letters().get(n).copied()
    }

    /// The cell lettered `c`.
    pub fn find(&self, c: char) -> Option<(usize, usize)> {
        let n = crate::hints::letters().iter().position(|l| *l == c)?;
        let mut first = 0;
        for (r, row) in self.rows.iter().enumerate() {
            if n < first + row.entries.len() {
                return self.letters.then_some((r, n - first));
            }
            first += row.entries.len();
        }
        None
    }

    fn selected(&self) -> Option<&Entry> {
        self.rows.get(self.row)?.entries.get(self.index)
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Key {
    shown: Shown,
    /// The display this copy is on, among `shown.displays`.
    here: Option<usize>,
    /// Lookups so far (so a late one, or a new theme's, redraws).
    looked_up: u64,
    scale_milli: i64,
    generation: u64,
    /// The display's width (logical): how wide the panel and the label's
    /// tip may be.
    width: i32,
}

/// How many looks of the panel are kept drawn while it is up, for each
/// display it is drawn differently on.
const LOOKS: usize = 8;

/// A picture, ready for the GPU, and its size.
pub(crate) type Picture = (MemoryRenderBuffer, Size<i32, Physical>);

/// The panel as drawn for its last few looks (each selection), the
/// current one first, with the chosen label's tip if the panel cuts it:
/// cycling back to one shows the texture already on the GPU rather than
/// uploading another, which can hold up a frame by milliseconds while
/// the GPU is busy. Forgotten when the panel goes.
#[derive(Default)]
pub struct Overlay {
    cached: Vec<(Key, Picture, Option<Picture>)>,
    /// The sizes the worker was last asked to make icons at.
    sizes: BTreeSet<u32>,
}

impl std::fmt::Debug for Overlay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Overlay").field("cached", &self.cached.iter().map(|(k, (_, s), _)| (k, s)).collect::<Vec<_>>()).finish()
    }
}

impl Overlay {
    /// The panel is gone: let its pictures go too.
    pub fn forget(&mut self) {
        self.cached.clear();
    }

    /// The Twitcher panel centred in output `output` of `output_size`
    /// (logical) at `scale`, and under it the chosen label whole on a
    /// tooltip's plate if the panel cuts it short (at once: ⌘ is held, as
    /// it shows Olo's other tips at once); nothing if there is nothing to
    /// show.
    pub fn elements<R>(&mut self, renderer: &mut R, shown: &Shown, output: &str, output_size: Size<i32, smithay::utils::Logical>, scale: f64) -> Vec<Exact<MemoryRenderBufferRenderElement<R>>>
    where
        R: Renderer + ImportMem,
        R::TextureId: Send + Clone + 'static,
    {
        if shown.cells() < 2 {
            return Vec::new();
        }
        let here = shown.displays.iter().position(|d| d.output == output);
        let key = Key { shown: shown.clone(), here, looked_up: app_generation(), scale_milli: (scale * 1000.0).round() as i64, generation: theme::generation(), width: output_size.w };
        if let Some(i) = self.cached.iter().position(|(k, _, _)| *k == key) {
            let looked = self.cached.remove(i);
            self.cached.insert(0, looked);
        } else {
            let p = theme::palette();
            let lay = layout(shown, output_size.w);
            let panel = gpu(&draw(&p, shown, &lay, here, scale));
            let tip = cut_label(shown, &lay, scale)
                .and_then(|label| crate::tabtip::plate(&p, &label, &shown.selected()?.mark, ((output_size.w as f64 - 2.0 * crate::tabtip::MARGIN) * scale).floor() as i32, scale))
                .map(|pm| gpu(&pm));
            self.cached.insert(0, (key, panel, tip));
            self.cached.truncate(LOOKS * shown.displays.len().max(1));
        }
        let Some((_, (buffer, phys), tip)) = self.cached.first() else { return Vec::new() };
        let out = output_size.to_f64().to_physical(scale);
        let loc: Point<f64, Physical> = (((out.w - phys.w as f64) / 2.0).round(), ((out.h - phys.h as f64) / 2.0).round()).into();
        let mut shown: Vec<_> = crate::render::picture(renderer, loc, buffer, (phys.w, phys.h), None, Kind::Unspecified).into_iter().collect();
        if let Some((buffer, size)) = tip {
            let at: Point<f64, Physical> = (((out.w - size.w as f64) / 2.0).round(), loc.y + phys.h as f64 + (crate::tabtip::GAP * scale).round()).into();
            shown.extend(crate::render::picture(renderer, at, buffer, (size.w, size.h), None, Kind::Unspecified));
        }
        shown
    }
}

/// Where things go in the panel, in logical pixels.
#[derive(Debug, PartialEq)]
struct Layout {
    size: (i32, i32),
    /// Each column's left edge and width: one across the panel, or a box
    /// for each display.
    columns: Vec<(i32, i32)>,
    /// Each row's top and height.
    rows: Vec<(i32, i32)>,
    /// The most cells on a line. A row with more goes on in lines below.
    line: usize,
    /// Each display's name, cut to fit its box.
    names: Vec<String>,
}

/// The panel on a display `width` wide: each row on one line, or if that
/// is too wide, with as many cells on a line as fit.
fn layout(shown: &Shown, width: i32) -> Layout {
    let longest = shown.rows.iter().map(|r| r.entries.len()).max().unwrap_or(0);
    let room = width - 2 * crate::tabtip::MARGIN as i32;
    (2..=longest).rev().map(|line| layout_with(shown, line)).find(|lay| lay.size.0 <= room).unwrap_or_else(|| layout_with(shown, 1))
}

/// How many of a row's `cells` go on each of its lines, which are about as
/// long as each other.
fn per_line(cells: usize, line: usize) -> usize {
    cells.div_ceil(cells.div_ceil(line).max(1))
}

fn layout_with(shown: &Shown, line: usize) -> Layout {
    let grouped = !shown.displays.is_empty();
    let cells = |row: &Row, d: usize| row.entries.iter().filter(|e| e.display == d || !grouped).count();
    let widest = |d: usize| shown.rows.iter().map(|r| per_line(cells(r, d), line)).max().unwrap_or(0) as i32 * CELL;
    let (mut rows, mut bottom) = (Vec::new(), if grouped { PAD + CAPTION } else { PAD });
    for row in &shown.rows {
        let lines = (0..shown.displays.len().max(1)).map(|d| cells(row, d).div_ceil(line)).max().unwrap_or(1);
        let (top, height) = (if rows.is_empty() { bottom } else { bottom + ROW_GAP }, lines as i32 * CELL);
        rows.push((top, height));
        bottom = top + height;
    }
    let gutter = if shown.rows.len() > 1 { GUTTER } else { 0 };
    if !grouped {
        let w = (2 * PAD + gutter + widest(0)).max(MIN_WIDTH);
        let columns = vec![(PAD + gutter, w - 2 * PAD - gutter)];
        return Layout { size: (w, bottom + LABEL + PAD), columns, rows, line, names: Vec::new() };
    }
    let (mut columns, mut names, mut x) = (Vec::new(), Vec::new(), 0);
    let label = NAME_IN + SCREEN.0 + SCREEN_GAP;
    for (d, display) in shown.displays.iter().enumerate() {
        let cells = widest(d) + 2 * BOX_PAD;
        // A name may make a box wider, up to three cells' worth.
        let room = cells.max(3 * CELL + 2 * BOX_PAD) - label - NAME_IN;
        let name = text::ellipsize(&display.name, NAME_FONT, true, room as f32);
        let w = cells.max(label + text::measure(&name, NAME_FONT, true).ceil() as i32 + NAME_IN);
        columns.push((x, w));
        names.push(name);
        x += w + BOX_GAP;
    }
    let boxes = x - BOX_GAP;
    let w = (2 * PAD + gutter + boxes).max(MIN_WIDTH);
    let left = PAD + gutter + (w - 2 * PAD - gutter - boxes) / 2;
    for c in &mut columns {
        c.0 += left;
    }
    Layout { size: (w, bottom + BOX_PAD + LABEL + PAD), columns, rows, line, names }
}

/// Each cell (row, index) and its top left in the panel (logical): each
/// row's cells of each column centred in it, line under line.
fn cell_places(shown: &Shown, lay: &Layout) -> Vec<((usize, usize), (i32, i32))> {
    let grouped = !shown.displays.is_empty();
    let mut out = Vec::new();
    for (r, (row, &(top, _))) in shown.rows.iter().zip(&lay.rows).enumerate() {
        for (d, &(x, cw)) in lay.columns.iter().enumerate() {
            let cells: Vec<usize> = (0..row.entries.len()).filter(|&i| row.entries[i].display == d || !grouped).collect();
            let across = per_line(cells.len(), lay.line);
            let x0 = x + (cw - across as i32 * CELL) / 2;
            out.extend(cells.iter().enumerate().map(|(k, &i)| ((r, i), (x0 + (k % across) as i32 * CELL, top + (k / across) as i32 * CELL))));
        }
    }
    out
}

/// The cell (row, index) at `at` (logical, from the display's top left)
/// of the panel as `Overlay::element` centres it on a display of
/// `output_size`: the pointer choosing while ⌘ is held.
pub fn cell_at(shown: &Shown, output_size: (i32, i32), at: (f64, f64)) -> Option<(usize, usize)> {
    if shown.cells() < 2 {
        return None;
    }
    let lay = layout(shown, output_size.0);
    let (x, y) = (at.0 - (output_size.0 - lay.size.0) as f64 / 2.0, at.1 - (output_size.1 - lay.size.1) as f64 / 2.0);
    cell_places(shown, &lay).into_iter().find_map(|(cell, (cx, cy))| ((cx as f64..(cx + CELL) as f64).contains(&x) && (cy as f64..(cy + CELL) as f64).contains(&y)).then_some(cell))
}

/// `pm` ready for the GPU, opaque throughout.
pub(crate) fn gpu(pm: &Pixmap) -> Picture {
    let size: Size<i32, Buffer> = (pm.width() as i32, pm.height() as i32).into();
    let buffer = MemoryRenderBuffer::from_slice(pm.data(), Fourcc::Abgr8888, size, 1, Transform::Normal, Some(vec![Rectangle::from_size(size)]));
    (buffer, (size.w, size.h).into())
}

/// What the chosen cell is called: its window's title (⌘\`) or its app's
/// name.
fn label(shown: &Shown) -> Option<String> {
    let e = shown.selected()?;
    Some(e.title.clone().unwrap_or_else(|| app_label(&e.app_id)))
}

/// The chosen cell's label, whole, if the panel at `s` cuts it short.
fn cut_label(shown: &Shown, lay: &Layout, s: f64) -> Option<String> {
    let label = label(shown)?;
    let room = (lay.size.0 - 2 * PAD) as f64 * s - shown.selected()?.mark.advance(s) as f64;
    (text::measure(&label, FONT * s as f32, true) > room.round() as f32).then_some(label)
}

/// Twitcher at `s` device pixels per logical one, on display `here` of
/// `shown.displays`.
fn draw(p: &Palette, shown: &Shown, lay: &Layout, here: Option<usize>, s: f64) -> Pixmap {
    let (lw, lh) = lay.size;
    let px = |l: i32| (l as f64 * s).round() as i32;
    let u = px(1).max(1);
    let (w, h) = (px(lw), px(lh));
    let mut pm = Pixmap::new(w as u32, h as u32).expect("twitcher pixmap");
    // A raised BeOS panel with a dark outline.
    fill(&mut pm, 0, 0, w, h, p.frame_focused[0]);
    fill(&mut pm, u, u, w - 2 * u, h - 2 * u, p.panel_background);
    fill(&mut pm, u, u, w - 2 * u, u, p.shine);
    fill(&mut pm, u, u, u, h - 2 * u, p.shine);
    fill(&mut pm, u, h - 2 * u, w - 2 * u, u, p.shadow);
    fill(&mut pm, w - 2 * u, u, u, h - 2 * u, p.shadow);

    let grouped = !shown.displays.is_empty();
    if grouped {
        let bottom = lay.rows.last().map_or(0, |(top, height)| top + height);
        for (d, &(x, cw)) in lay.columns.iter().enumerate() {
            display_box(&mut pm, p, (x, cw), (PAD + CAPTION / 2, bottom + BOX_PAD), &lay.names[d], here == Some(d), s);
        }
    }

    let numbered = shown.rows.len() > 1;
    let icon_px = icon_px(s);
    let size = FONT * s as f32;
    for (r, (row, &(top, height))) in shown.rows.iter().zip(&lay.rows).enumerate() {
        if r > 0 {
            // An etched line between workspaces, across each box when
            // grouped.
            let y = px(top - ROW_GAP / 2);
            let etch = p.shade(p.panel_background, 1.22);
            let spans: Vec<(i32, i32)> = if grouped { lay.columns.iter().map(|&(x, cw)| (x + BOX_PAD, cw - 2 * BOX_PAD)).collect() } else { vec![(PAD, lw - 2 * PAD)] };
            for (x, sw) in spans {
                fill(&mut pm, px(x), y - u, px(x + sw) - px(x), u, etch);
                fill(&mut pm, px(x), y, px(x + sw) - px(x), u, p.shine);
            }
        }
        if numbered {
            let n = (row.workspace + 1).to_string();
            let tw = text::measure(&n, size, true);
            let color = if r == shown.row { p.panel_text } else { p.tab_text_unfocused };
            let y = text::top_for_centre(px(top) as f32 + px(height) as f32 / 2.0, size, true);
            text::draw(&mut pm, &n, (px(PAD) as f32 + (px(GUTTER) as f32 - tw) / 2.0).round(), y, (size, s), true, color);
        }
    }
    for (cell, at) in cell_places(shown, lay) {
        draw_cell(&mut pm, p, shown, cell, at, icon_px, s);
    }

    // The chosen app's name (or window's title) beneath.
    if let Some(label) = label(shown) {
        let mark = &shown.selected().unwrap().mark;
        let gap = mark.advance(s);
        let label = text::ellipsize(&label, size, true, (px(lw - 2 * PAD) - gap) as f32);
        let tw = text::measure(&label, size, true);
        let y = text::top_for_centre(px(lh - PAD - LABEL) as f32 + px(LABEL) as f32 / 2.0, size, true);
        let left = ((w as f32 - tw - gap as f32) / 2.).round() as i32;
        mark.draw(&mut pm, left, px(lh - PAD - LABEL) as f32 + px(LABEL) as f32 / 2., s, p.panel_text);
        text::draw(&mut pm, &label, (left + gap) as f32, y, (size, s), true, p.panel_text);
    }
    pm
}

/// Cell `(r, i)` of `shown` with its top left at `at` (logical): the
/// selection behind it, its icon and its letter.
fn draw_cell(pm: &mut Pixmap, p: &Palette, shown: &Shown, (r, i): (usize, usize), (cx, top): (i32, i32), icon_px: u32, s: f64) {
    let px = |l: i32| (l as f64 * s).round() as i32;
    let u = px(1).max(1);
    if r == shown.row && i == shown.index {
        // On a selection plate, as the kit sets a chosen picture
        // (`style::selection_plate`): a rounded ground in the list
        // selection's colour with a hairline edge.
        let inset = (CELL - ICON) / 2 - PLATE_PAD;
        let (x, y) = (px(cx + inset), px(top + inset));
        let side = px(cx + CELL - inset) - x;
        let radius = (PLATE_RADIUS * s) as f32;
        rounded(pm, (x, y, side, side), radius, p.selection_edge());
        rounded(pm, (x + u, y + u, side - 2 * u, side - 2 * u), radius - u as f32, p.list_selected_background);
    }
    if let Some(icon) = picture(&shown.rows[r].entries[i].app_id, icon_px) {
        // (Made for this size, so `k` is 1 and nothing is resampled. Only
        // a nearest size that stands in for a moment is.)
        let k = icon_px as f32 / icon.width() as f32;
        let off = (CELL - ICON) / 2;
        let paint = PixmapPaint { quality: FilterQuality::Bicubic, ..Default::default() };
        let t = SkTransform::from_row(k, 0.0, 0.0, k, px(cx + off) as f32, px(top + off) as f32);
        pm.draw_pixmap(0, 0, icon.as_ref().as_ref(), &paint, t, None);
    }
    if let Some(c) = shown.letter(r, i) {
        // Its hint, on the cell's lower right.
        let b = crate::hints::badge_pixmap(p, c, s);
        let bx = px(cx + CELL) - u - b.width() as i32;
        let by = px(top + CELL) - u - b.height() as i32;
        pm.draw_pixmap(bx, by, b.as_ref(), &PixmapPaint::default(), SkTransform::identity(), None);
    }
}

/// Fill `(x, y, w, h)` (device px) with corners of `radius`, antialiased.
fn rounded(pm: &mut Pixmap, (x, y, w, h): (i32, i32, i32, i32), radius: f32, rgba: [u8; 4]) {
    let (x, y, w, h) = (x as f32, y as f32, w as f32, h as f32);
    let r = radius.clamp(0.0, w.min(h) / 2.0);
    // How far a cubic's handles reach to bend a quarter circle.
    let k = r * 0.552_284_8;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    let Some(path) = pb.finish() else { return };
    let mut paint = Paint::default();
    paint.set_color_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]);
    paint.anti_alias = true;
    pm.fill_path(&path, &paint, FillRule::Winding, SkTransform::identity(), None);
}

/// A display's box, as a BeOS BBox: an etched frame over `(x, width)`
/// from `top` to `bottom` (logical), its name across the top edge after a
/// little screen, lit when the panel is on that display (`here`).
fn display_box(pm: &mut Pixmap, p: &Palette, (x, bw): (i32, i32), (top, bottom): (i32, i32), name: &str, here: bool, s: f64) {
    let px = |l: i32| (l as f64 * s).round() as i32;
    let u = px(1).max(1);
    let (x0, x1, y0, y1) = (px(x), px(x + bw), px(top), px(bottom));
    // The name's size and where it breaks the top edge.
    let size = NAME_FONT * s as f32;
    let tw = text::measure(name, size, true).ceil() as i32;
    let (gap0, gap1) = (px(x + NAME_IN - 4), px(x + NAME_IN + SCREEN.0 + SCREEN_GAP) + tw + px(4));
    // A groove, as the kit's BBox: a dark line, then a shine one, all
    // round (so shine ends the bottom and right edges, lit from the top
    // left).
    let dark = p.shade(p.panel_background, 1.22);
    let edge = |pm: &mut Pixmap, x: i32, y: i32, ew: i32, eh: i32, color| fill(pm, x, y, ew.max(0), eh.max(0), color);
    edge(pm, x0, y0, gap0 - x0, u, dark);
    edge(pm, gap1, y0, x1 - u - gap1, u, dark);
    edge(pm, x0, y0, u, y1 - y0 - u, dark);
    edge(pm, x0, y1 - 2 * u, x1 - x0 - u, u, dark);
    edge(pm, x1 - 2 * u, y0, u, y1 - y0 - u, dark);
    edge(pm, x0 + u, y0 + u, gap0 - x0 - u, u, p.shine);
    edge(pm, gap1, y0 + u, x1 - 2 * u - gap1, u, p.shine);
    edge(pm, x0 + u, y0 + u, u, y1 - y0 - 3 * u, p.shine);
    edge(pm, x0, y1 - u, x1 - x0, u, p.shine);
    edge(pm, x1 - u, y0, u, y1 - y0, p.shine);
    // A little screen on a stand, its glass lit on this display.
    let ink = if here { p.panel_text } else { p.tab_text_unfocused };
    let (sx, sw) = (px(x + NAME_IN), px(SCREEN.0));
    let sh = px(SCREEN.1 - 2);
    let sy = y0 - px(SCREEN.1) / 2;
    fill(pm, sx, sy, sw, sh, ink);
    fill(pm, sx + u, sy + u, sw - 2 * u, sh - 2 * u, if here { p.control_highlight } else { p.panel_background });
    if here {
        // A glint on the glass.
        fill(pm, sx + 2 * u, sy + 2 * u, px(3), u, p.shine);
    }
    let neck = px(3);
    fill(pm, sx + (sw - neck) / 2, sy + sh, neck, u, ink);
    let foot = px(7);
    fill(pm, sx + (sw - foot) / 2, sy + sh + u, foot, u, ink);
    let ty = text::top_for_centre(y0 as f32, size, true);
    let color = if here { p.panel_text } else { p.tab_text_unfocused };
    text::draw(pm, name, (sx + sw + px(SCREEN_GAP)) as f32, ty, (size, s), true, color);
}

/// Aim the pointer at the cells as drawn, in logical coordinates on the display.
#[cfg(test)]
pub(crate) fn cell_centres(shown: &Shown, output_size: (i32, i32)) -> impl ExactSizeIterator<Item = ((usize, usize), (f64, f64))> {
    let lay = layout(shown, output_size.0);
    let origin = ((output_size.0 - lay.size.0) as f64 / 2.0, (output_size.1 - lay.size.1) as f64 / 2.0);
    cell_places(shown, &lay).into_iter().map(move |(cell, (x, y))| (cell, (origin.0 + x as f64 + CELL as f64 / 2.0, origin.1 + y as f64 + CELL as f64 / 2.0)))
}

#[cfg(all(test, feature = "udev"))]
mod entry_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_sizes() {
        assert_eq!(fallback_name("olo.tracker"), "Tracker");
        assert_eq!(fallback_name("foot"), "Foot");
        let e = |a: &str, display| Entry { mark: Default::default(), app_id: a.into(), title: None, display };
        let row = |workspace, entries| Row { workspace, entries };
        let shown = |rows, displays| Shown { rows, displays, row: 0, index: 0, letters: false };
        assert_eq!(layout(&shown(vec![row(0, vec![e("a", 0); 2])], vec![]), 1280).size, (MIN_WIDTH, PAD + CELL + LABEL + PAD));
        assert_eq!(layout(&shown(vec![row(0, vec![e("a", 0); 10])], vec![]), 1280).size.0, 2 * PAD + 10 * CELL);
        // More than one workspace: numbered rows.
        let two = vec![row(0, vec![e("a", 0); 10]), row(1, vec![e("a", 0); 3])];
        assert_eq!(layout(&shown(two, vec![]), 1280).size, (2 * PAD + GUTTER + 10 * CELL, PAD + 2 * CELL + ROW_GAP + LABEL + PAD));
        // By display: a box each, as wide as its most cells in a row.
        let d = |n: &str| Display { output: n.into(), name: "D".into() };
        let rows = vec![row(0, vec![e("a", 0), e("b", 0), e("c", 0), e("d", 0), e("e", 1)]), row(1, vec![e("a", 1), e("b", 1), e("c", 1), e("f", 1)])];
        let lay = layout(&shown(rows, vec![d("A"), d("B")]), 1280);
        let boxed = 4 * CELL + 2 * BOX_PAD;
        assert_eq!(lay.columns, vec![(PAD + GUTTER, boxed), (PAD + GUTTER + boxed + BOX_GAP, boxed)]);
        assert_eq!(lay.size, (2 * PAD + GUTTER + 2 * boxed + BOX_GAP, PAD + CAPTION + 2 * CELL + ROW_GAP + BOX_PAD + LABEL + PAD));
    }

    #[test]
    fn cells_under_the_pointer() {
        let entry = |display| Entry { mark: Default::default(), app_id: "olo.terminal".into(), title: None, display };
        let shown =
            Shown { rows: vec![Row { workspace: 0, entries: vec![entry(0), entry(0)] }, Row { workspace: 2, entries: vec![entry(0)] }], displays: Vec::new(), row: 0, index: 0, letters: false };
        let out = (1600, 1000);
        let lay = layout(&shown, out.0);
        let origin = ((out.0 - lay.size.0) as f64 / 2.0, (out.1 - lay.size.1) as f64 / 2.0);
        let cells = cell_centres(&shown, out);
        assert_eq!(cells.len(), 3);
        for (cell, mid) in cells {
            assert_eq!(cell_at(&shown, out, mid), Some(cell));
        }
        assert_eq!(cell_at(&shown, out, (origin.0 + 1.0, origin.1 + 1.0)), None);
        assert_eq!(cell_at(&shown, out, (5.0, 5.0)), None);
    }

    // With 26 apps the strip was wider than the display. The first and the
    // last of them were off its edges, where nobody could see or click them.
    #[test]
    fn every_app_is_on_the_display_however_many_there_are() {
        let out = (1280, 800);
        let row = |workspace, apps: &[usize]| Row {
            workspace,
            entries: apps.iter().enumerate().flat_map(|(display, n)| vec![Entry { mark: Default::default(), app_id: "olo.terminal".into(), title: None, display }; *n]).collect(),
        };
        let screen = |name: &str| Display { output: name.into(), name: format!("D1 {name}") };
        let rows = [vec![row(0, &[26])], vec![row(0, &[26]), row(1, &[19]), row(4, &[2])], vec![row(0, &[14, 12]), row(1, &[1, 30])]];
        for (rows, displays) in rows.into_iter().zip([vec![], vec![], vec![screen("Studio Display"), screen("Built-in Display")]]) {
            let apps: usize = rows.iter().map(|r| r.entries.len()).sum();
            let shown = Shown { rows, displays, row: 0, index: 0, letters: false };
            let cells = cell_centres(&shown, out);
            assert_eq!(cells.len(), apps);
            for (cell, (x, y)) in cells {
                let half = CELL as f64 / 2.0;
                assert!(x >= half && x + half <= out.0 as f64 && y >= half && y + half <= out.1 as f64, "{cell:?} of {apps} is off the display, at {x}, {y}");
                assert_eq!(cell_at(&shown, out, (x, y)), Some(cell));
            }
        }
    }

    #[test]
    fn a_cut_label_shows_whole_under_the_panel() {
        let e = |title: &str| Entry { mark: Default::default(), app_id: "olo.terminal".into(), title: Some(title.into()), display: 0 };
        let shown = |title| Shown { rows: vec![Row { workspace: 0, entries: vec![e(title), e("b")] }], displays: Vec::new(), row: 0, index: 0, letters: false };
        let long = "cargo build --release --workspace — ~/src/olo/crates/app_server";
        let cut = |title, s| cut_label(&shown(title), &layout(&shown(title), 1280), s);
        for s in [1.0, 1.25, 1.5, 1.75, 2.0] {
            assert_eq!(cut("Terminal", s), None);
            assert_eq!(cut(long, s).as_deref(), Some(long));
        }
    }

    #[test]
    fn letters_run_across_rows() {
        let e = |a: &str| Entry { mark: Default::default(), app_id: a.into(), title: None, display: 0 };
        let rows = vec![Row { workspace: 0, entries: vec![e("a"), e("b")] }, Row { workspace: 2, entries: vec![e("c")] }];
        let mut shown = Shown { rows, displays: Vec::new(), row: 0, index: 0, letters: true };
        assert_eq!(shown.letter(1, 0), Some('d'));
        assert_eq!(shown.find('d'), Some((1, 0)));
        assert_eq!(shown.find('f'), None);
        shown.letters = false;
        assert_eq!((shown.letter(0, 0), shown.find('a')), (None, None));
    }
}
