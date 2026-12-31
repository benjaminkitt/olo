//! A PDF in a Viewer window: pages stacked in a scroll view at any zoom,
//! rendered by the worker for the device scale on demand (a texture
//! pixel to a device pixel, in tiles a few of which go to the GPU a
//! frame), with the form fields and marks drawn (and edited) on top. Its
//! text (`pdftext`, read by the worker) is selected by dragging over it
//! (a word with a double-click, a line with a triple, ⇧ to extend),
//! copied, found (⌘F, every match marked), and read by agents line by
//! line.

use std::{
    cell::Cell,
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, mpsc::Sender},
};

use olo_kit::{
    Bounds, Child, CursorStyle, Cx, Element, Font, FontWeight, Hsla, InteractiveElement as _, IntoElement as _, KeyDownEvent, Menu, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Painter,
    ParentElement as _, PathBuilder, Pixels, Point, ScrollDelta, ScrollHandle, ScrollWheelEvent, SharedString, Size, Styled as _, View, WindowCx, agent, canvas, div, point, px, size,
    style::{self, Align},
    theme,
    widgets::{SCROLL_BAR, ScrollView, TextField, TextFieldEvent, text_field},
};
use olo_preview::edit::{Put, Stop};

use crate::{
    pdfdoc::{self, Field, FieldKind, Mark, MarkKind, Model, PageGeom, PdfRect, Value},
    pdftext::PageText,
    pdfwork::{Event, Request, Tile},
};

/// A place in the text: a page and a caret on it (between characters).
type Caret = (usize, usize);

/// Find: what's looked for, where it is (page, carets), which is shown.
struct Find {
    field: Child<TextField>,
    query: String,
    matches: Vec<(usize, usize, usize)>,
    current: Option<usize>,
}

/// Space around and between pages, in points.
const GAP: f32 = 12.0;
/// Grab handles on a selected mark.
const HANDLE: f32 = 7.0;
pub const MIN_ZOOM: f32 = 0.1;
/// Fits a third of the smallest screen (CLAUDE.md, “Every tiling layout”).
pub const MIN_WIDTH: f32 = 400.0;
/// A newly opened PDF still has room for the full toolbar.
const MIN_OPEN_WIDTH: f32 = 560.0;
pub const MAX_ZOOM: f32 = 8.0;
/// New tiles sent to the GPU a frame at most (bytes): the rest the next.
const UPLOAD_BUDGET: usize = 12 << 20;
/// Faces with Helvetica's metrics, for field values and text boxes (what
/// is typed wraps as it will in the saved file).
const PDF_FACES: [&str; 4] = ["Liberation Sans", "Arimo", "Nimbus Sans", "Helvetica"];

/// Told to whoever shows it: something its window says of it changed
/// (the page and zoom in the tool bar, the tool, whether it's edited,
/// what its menus offer).
pub struct Changed;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tool {
    Select,
    Text,
    Draw,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Fit {
    Width,
    Page,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Sel {
    Mark(usize),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Editing {
    /// Field index, widget index.
    Field(usize, usize),
    Mark(usize),
}

/// The edits a question about them was asked at: the fields, the marks
/// and what is being typed.
#[derive(Clone)]
pub(super) struct QuestionEdits {
    model: Model,
    typing: Option<(Editing, String)>,
}

impl PartialEq for QuestionEdits {
    fn eq(&self, other: &QuestionEdits) -> bool {
        self.model.fields == other.model.fields && self.model.marks == other.model.marks && self.typing == other.typing
    }
}

#[derive(Clone, Copy, Debug)]
enum Drag {
    /// Moving a mark: where it was, where the pointer grabbed (user space).
    Move {
        mark: usize,
        start: PdfRect,
        grab: [f32; 2],
        moved: bool,
    },
    /// Resizing from corner `corner` (0 = bottom-left, then counter-clockwise).
    Resize {
        mark: usize,
        corner: usize,
        start: PdfRect,
    },
    Draw {
        page: usize,
    },
    /// Selecting text: the selection's focus follows the pointer.
    Text,
}

/// A page as rendered: at what scale, its size in pixels, its tiles and
/// which of them have gone to the GPU.
struct PageImg {
    scale: f32,
    size: (u32, u32),
    tiles: Vec<Tile>,
    /// (Marked as each is first drawn: a drawing can only look.)
    uploaded: Vec<Cell<bool>>,
}

pub struct PdfView {
    tx: Sender<Request>,
    pub geoms: Vec<PageGeom>,
    pub model: Model,
    /// The model as last saved (or opened).
    saved: Model,
    next_mark: u64,
    next_save: u64,
    /// Whether it can be written (Save, Save As, Export).
    pub editable: bool,
    /// Shown alone (a look that only shows): its fields, marks and tools
    /// are left as they are ([`PdfView::edits`]).
    view_only: bool,
    pages: HashMap<usize, PageImg>,
    /// Scale last asked of the worker, per page.
    asked: HashMap<usize, f32>,
    /// The page to open on (the one it was showing before an upgrade in
    /// place), until the document has been read.
    start: Option<usize>,
    /// Shown a page at a time, each fitted to the whole view on black,
    /// with nothing else in it (Full Screen and Presentation: `set_show`),
    /// and the fit and zoom to go back to after.
    pub show: bool,
    before_show: Option<(Option<Fit>, f32)>,
    /// The view's size while shown so (there is no scroller to say it),
    /// how far the wheel has turned towards the next page, and when it
    /// last turned one.
    shown: Size<f32>,
    turned: f32,
    turned_at: Option<std::time::Instant>,
    /// Distance in the current finger sweep, until it turns a page.
    swipe: Option<f32>,
    /// The scale the pages near the view are due an exact render for,
    /// once the zoom has stood still, and the timer that's out for it
    /// (`sharpen_soon`).
    sharpen: Option<(f32, olo_kit::TimerId)>,
    pub zoom: f32,
    pub fit: Option<Fit>,
    pub tool: Tool,
    pub ink: [f32; 3],
    sel: Option<Sel>,
    editing: Option<Editing>,
    /// Text being typed into the field or mark being edited.
    buffer: String,
    editor: Option<Child<TextField>>,
    /// Counts the editors opened: what an earlier one's element hears
    /// (the keyboard leaving it as the next takes over) isn't this one's.
    editors: u64,
    drag: Option<Drag>,
    stroke: Vec<[f32; 2]>,
    undo: Vec<(String, Model)>,
    redo: Vec<(String, Model)>,
    /// An edit session pushed its undo snapshot already.
    snapshot_taken: bool,
    pub current_page: usize,
    scroll: ScrollHandle,
    /// The view's size and how far it is scrolled (points), last frame.
    view: Size<f32>,
    offset: Point<f32>,
    /// Keep this content point (relative to the view) still across a zoom.
    anchor: Option<(Point<f32>, Point<f32>, f32)>,
    /// Scroll to the top of this page next frame.
    goto: Option<usize>,
    /// Restore a page by number when the ordinary PDF window returns.
    /// Its offset in the narrow Presentation window can be quite different.
    returning_page: Option<(usize, Size<Pixels>)>,
    /// Bring this content range into view next frame.
    reveal: Option<(f32, f32)>,
    pub saving: bool,
    /// Where the content's top left is in the window now (as the
    /// pointer's handlers last found it).
    origin: Point<Pixels>,
    /// The window has the keyboard (as `body` last found it).
    active: bool,
    /// What was last told (`Changed`: `telling`).
    told: u64,
    font: Font,
    /// Each page's text as the worker read it.
    texts: HashMap<usize, Arc<PageText>>,
    /// The text selected: where it began, where it goes to.
    text_sel: Option<(Caret, Caret)>,
    /// Every page's text has been asked for (Select All, Find).
    asked_all: bool,
    /// Copy waits for pages whose text isn't read yet.
    copy_pending: bool,
    find: Option<Find>,
}

/// Affine maps as [a b c d e f].
fn apply(t: &[f64; 6], x: f32, y: f32) -> [f32; 2] {
    let (x, y) = (x as f64, y as f64);
    [(t[0] * x + t[2] * y + t[4]) as f32, (t[1] * x + t[3] * y + t[5]) as f32]
}

fn invert(t: &[f64; 6]) -> [f64; 6] {
    let det = t[0] * t[3] - t[1] * t[2];
    if det.abs() < 1e-12 {
        return [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    }
    let (a, b, cc, d) = (t[3] / det, -t[1] / det, -t[2] / det, t[0] / det);
    [a, b, cc, d, -(a * t[4] + cc * t[5]), -(b * t[4] + d * t[5])]
}

fn rgb(c3: [f32; 3]) -> Hsla {
    olo_kit::Rgba { r: c3[0], g: c3[1], b: c3[2], a: 1.0 }.into()
}

/// A rectangle in content points.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Rect {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

impl Rect {
    fn w(&self) -> f32 {
        self.x1 - self.x0
    }
    fn h(&self) -> f32 {
        self.y1 - self.y0
    }
    fn contains(&self, p: [f32; 2]) -> bool {
        p[0] >= self.x0 && p[0] < self.x1 && p[1] >= self.y0 && p[1] < self.y1
    }
    fn expand(&self, d: f32) -> Rect {
        Rect { x0: self.x0 - d, y0: self.y0 - d, x1: self.x1 + d, y1: self.y1 + d }
    }
    fn intersects(&self, o: &Rect) -> bool {
        self.x0 < o.x1 && o.x0 < self.x1 && self.y0 < o.y1 && o.y0 < self.y1
    }
    fn on(&self, o: Point<Pixels>) -> Bounds<Pixels> {
        Bounds::from_corners(point(o.x + px(self.x0), o.y + px(self.y0)), point(o.x + px(self.x1), o.y + px(self.y1)))
    }
}

/// Ink colours offered in the Tools menu.
pub const INKS: [(&str, [f32; 3]); 3] = [("Black", [0.0, 0.0, 0.0]), ("Blue", [0.05, 0.2, 0.6]), ("Red", [0.75, 0.08, 0.08])];

impl PdfView {
    pub fn new(tx: Sender<Request>) -> Self {
        let names = olo_kit::thread_text_system().all_font_names();
        let family = PDF_FACES.iter().find(|f| names.iter().any(|n| n == *f)).map_or_else(|| style::UI_FONT.to_owned(), |f| (*f).to_owned());
        PdfView {
            tx,
            geoms: Vec::new(),
            model: Model::default(),
            saved: Model::default(),
            next_mark: 0,
            next_save: 0,
            editable: false,
            view_only: false,
            pages: HashMap::new(),
            asked: HashMap::new(),
            start: None,
            show: false,
            before_show: None,
            shown: size(0.0, 0.0),
            turned: 0.0,
            turned_at: None,
            swipe: None,
            sharpen: None,
            zoom: 1.0,
            fit: Some(Fit::Width),
            tool: Tool::Select,
            ink: INKS[0].1,
            sel: None,
            editing: None,
            buffer: String::new(),
            editor: None,
            editors: 0,
            drag: None,
            stroke: Vec::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            snapshot_taken: false,
            current_page: 0,
            scroll: ScrollHandle::new(),
            view: size(0.0, 0.0),
            offset: point(0.0, 0.0),
            anchor: None,
            goto: None,
            returning_page: None,
            reveal: None,
            saving: false,
            origin: point(px(0.0), px(0.0)),
            active: true,
            told: 0,
            font: Font { family: family.into(), ..style::ui_font(FontWeight::NORMAL) },
            texts: HashMap::new(),
            text_sel: None,
            asked_all: false,
            copy_pending: false,
            find: None,
        }
    }

    pub fn view_only(mut self, on: bool) -> Self {
        self.view_only = on;
        self
    }

    /// Whether it can be changed here: its fields filled in, marks made.
    pub fn edits(&self) -> bool {
        self.editable && !self.view_only
    }

    // ---- text --------------------------------------------------------------

    /// The selection in reading order.
    fn ordered(sel: (Caret, Caret)) -> (Caret, Caret) {
        if sel.0 <= sel.1 { sel } else { (sel.1, sel.0) }
    }

    /// Text is selected (not an empty caret).
    pub fn has_text_selection(&self) -> bool {
        self.text_sel.is_some_and(|s| {
            let (a, b) = Self::ordered(s);
            a.0 != b.0 || self.texts.get(&a.0).is_some_and(|t| a.1.min(t.chars.len()) < b.1.min(t.chars.len()))
        })
    }

    /// The selected text, once every page it covers has been read.
    fn selected_text(&self) -> Option<String> {
        let (a, b) = Self::ordered(self.text_sel?);
        let mut parts = Vec::new();
        for page in a.0..=b.0 {
            let t = self.texts.get(&page)?;
            let from = if page == a.0 { a.1 } else { 0 };
            let to = if page == b.0 { b.1.min(t.chars.len()) } else { t.chars.len() };
            let part = t.between(from, to);
            if !part.is_empty() {
                parts.push(part);
            }
        }
        Some(parts.join("\n\n"))
    }

    fn ask_all_text(&mut self) {
        if !self.asked_all {
            self.asked_all = true;
            let _ = self.tx.send(Request::AllText);
        }
    }

    /// Copy the selected text (when the pages it covers are read: at once
    /// for what was dragged over, when the rest come for Select All).
    pub fn copy(&mut self, _: &mut Cx<Self>) {
        if !self.has_text_selection() {
            return;
        }
        match self.selected_text() {
            Some(text) => {
                self.copy_pending = false;
                olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(text));
            }
            None => {
                self.copy_pending = true;
                self.ask_all_text();
            }
        }
    }

    pub fn select_all(&mut self, cx: &mut Cx<Self>) {
        if self.geoms.is_empty() {
            return;
        }
        self.text_sel = Some(((0, 0), (self.geoms.len() - 1, usize::MAX)));
        self.ask_all_text();
        cx.invalidate();
    }

    /// A page's point in its rendered points.
    fn page_point(&self, pr: Rect, at: [f32; 2]) -> [f32; 2] {
        [(at[0] - pr.x0) / self.zoom, (at[1] - pr.y0) / self.zoom]
    }

    /// A press on a page that isn't on a field or mark: a selection
    /// begins (a word, a line, or from the last with ⇧).
    fn start_text(&mut self, page: usize, pr: Rect, at: [f32; 2], e: &MouseDownEvent) {
        let Some(t) = self.texts.get(&page).cloned() else {
            self.text_sel = None;
            return;
        };
        let p = self.page_point(pr, at);
        let caret = t.caret_at(p);
        let on = t.char_at(p).unwrap_or(caret.min(t.chars.len().saturating_sub(1)));
        match e.click_count {
            2 if !t.chars.is_empty() => {
                let (a, b) = t.word_at(on);
                self.text_sel = Some(((page, a), (page, b)));
            }
            n if n >= 3 && !t.chars.is_empty() => {
                let (a, b) = t.line_at(on);
                self.text_sel = Some(((page, a), (page, b)));
            }
            _ => {
                self.text_sel = match self.text_sel {
                    Some((anchor, _)) if e.modifiers.shift => Some((anchor, (page, caret))),
                    _ => Some(((page, caret), (page, caret))),
                };
                self.drag = Some(Drag::Text);
            }
        }
    }

    /// The caret under content point `at`: on the page there (or the
    /// nearest, above or below).
    fn caret_near(&self, at: [f32; 2]) -> Option<Caret> {
        let layout = self.layout();
        let page = layout.iter().position(|r| at[1] < r.y1 + GAP / 2.0).unwrap_or(layout.len().checked_sub(1)?);
        let pr = layout[page];
        let t = self.texts.get(&page)?;
        let caret = if at[1] < pr.y0 {
            0
        } else if at[1] > pr.y1 {
            t.chars.len()
        } else {
            t.caret_at(self.page_point(pr, at))
        };
        Some((page, caret))
    }

    // ---- find --------------------------------------------------------------

    pub fn open_find(&mut self, cx: &mut Cx<Self>) {
        if let Some(f) = &self.find {
            f.field.update(cx, |f, cx| f.select_all_text(cx));
            f.field.focus(cx);
            return;
        }
        let field = text_field(cx, |f| f.name("Find in document"));
        cx.subscribe(&field, |v: &mut PdfView, e: &TextFieldEvent, cx| match e {
            TextFieldEvent::Changed => {
                let Some(q) = v.find.as_ref().map(|f| f.field.read(cx).text().to_lowercase()) else { return };
                v.set_query(q, cx);
            }
            TextFieldEvent::Entered => {
                let back = cx.modifiers().shift;
                v.find_step(back, cx);
            }
            _ => {}
        });
        field.focus(cx);
        self.find = Some(Find { field, query: String::new(), matches: Vec::new(), current: None });
        self.ask_all_text();
        cx.invalidate();
    }

    pub fn close_find(&mut self, cx: &mut Cx<Self>) {
        self.find = None;
        cx.invalidate();
    }

    pub fn finding(&self) -> bool {
        self.find.as_ref().is_some_and(|f| !f.matches.is_empty())
    }

    // ---- the window's keys -------------------------------------------------

    /// Whether the pages are wider than the window, and taller (in a
    /// window: there Viewer's arrows scroll them, else step to the next
    /// file).
    pub fn overflow(&self) -> (bool, bool) {
        let max = self.scroll.max_offset();
        (max.width > px(0.5), max.height > px(0.5))
    }

    /// An arrow's step, a wheel's notch: sideways (`across`) or down,
    /// back or `forward`. It stops at the ends. (What it moves is drawn by
    /// the scroll itself, and what hears of it, `on_scroll`: at an end,
    /// nothing is drawn.)
    pub fn scroll_step(&mut self, across: bool, forward: bool, cx: &mut Cx<Self>) {
        self.returning_page = None;
        let by = px(if forward { -40.0 } else { 40.0 });
        self.scroll.scroll_by(cx, if across { point(by, px(0.0)) } else { point(px(0.0), by) });
    }

    /// A field has the keyboard (Find's, or a form's being filled in): ←
    /// → Home and End are its own. ↑ and ↓ move the caret in a field of
    /// several lines, which takes them first, and do nothing in a field of
    /// one line.
    pub fn field_focused(&self, cx: &WindowCx) -> bool {
        self.find.as_ref().is_some_and(|f| f.field.is_focused(cx)) || self.editor.as_ref().is_some_and(|e| e.is_focused(cx))
    }

    fn set_query(&mut self, q: String, cx: &mut Cx<Self>) {
        let Some(f) = &mut self.find else { return };
        f.query = q;
        f.matches.clear();
        f.current = None;
        let mut pages: Vec<usize> = self.texts.keys().copied().collect();
        pages.sort();
        for page in pages {
            let found = self.texts[&page].find(&f.query);
            f.matches.extend(found.into_iter().map(|(a, b)| (page, a, b)));
        }
        // The first from the page in view.
        let here = self.current_page;
        f.current = f.matches.iter().position(|m| m.0 >= here).or((!f.matches.is_empty()).then_some(0));
        self.show_match();
        cx.invalidate();
    }

    /// A page's text came: its matches, in page order.
    fn find_in(&mut self, page: usize) {
        let Some(f) = &mut self.find else { return };
        let Some(t) = self.texts.get(&page) else { return };
        let at = f.matches.partition_point(|m| m.0 < page);
        let found: Vec<(usize, usize, usize)> = t.find(&f.query).into_iter().map(|(a, b)| (page, a, b)).collect();
        let n = found.len();
        f.matches.splice(at..at, found);
        match f.current {
            Some(c) if c >= at => f.current = Some(c + n),
            None if n > 0 => {
                f.current = Some(at);
                self.show_match();
            }
            _ => {}
        }
    }

    pub fn find_step(&mut self, back: bool, cx: &mut Cx<Self>) {
        let Some(f) = &mut self.find else { return };
        let n = f.matches.len();
        if n == 0 {
            return;
        }
        f.current = Some(match f.current {
            Some(c) if back => (c + n - 1) % n,
            Some(c) => (c + 1) % n,
            None => 0,
        });
        self.show_match();
        cx.invalidate();
    }

    /// The match shown: selected, and scrolled into view.
    fn show_match(&mut self) {
        let Some((page, a, b)) = self.find.as_ref().and_then(|f| f.matches.get(f.current?)).copied() else { return };
        self.text_sel = Some(((page, a), (page, b)));
        let Some(t) = self.texts.get(&page) else { return };
        let Some(r) = t.boxes(a, b).first().copied() else { return };
        let layout = self.layout();
        if let Some(pr) = layout.get(page) {
            // Scrolled to the middle of the view (as far as it goes).
            let mid = pr.y0 + (r[1] + r[3]) / 2.0 * self.zoom;
            let half = (self.view.height / 2.0 - GAP).max(3.0 * GAP);
            self.reveal = Some((mid - half, mid + half));
        }
    }

    pub fn loaded(&self) -> bool {
        !self.geoms.is_empty()
    }

    /// Apply a worker event; true when the window should resize (opened).
    pub fn event(&mut self, ev: Event, cx: &mut Cx<Self>) -> bool {
        let opened = match ev {
            Event::Opened { geoms, model, editable, .. } => {
                self.geoms = geoms;
                // (The page it was on before an upgrade in place.)
                if let Some(page) = self.start.take().filter(|p| *p > 0 && !self.geoms.is_empty()) {
                    let page = page.min(self.geoms.len() - 1);
                    (self.current_page, self.goto) = (page, Some(page));
                }
                self.saved = model.clone();
                self.model = model;
                self.editable = editable;
                true
            }
            Event::Text { page, text } => {
                self.texts.insert(page, text);
                self.find_in(page);
                if self.copy_pending {
                    self.copy(cx);
                }
                // (Drawn only where it's selected or found.)
                if self.text_sel.is_some() || self.find.is_some() {
                    cx.invalidate();
                }
                false
            }
            Event::Page { page, scale, size, tiles } => {
                // (The pictures it replaces leave the GPU's atlas as
                // they're let go.)
                let uploaded = tiles.iter().map(|_| Cell::new(false)).collect();
                self.pages.insert(page, PageImg { scale, size, tiles, uploaded });
                false
            }
            Event::Saved { id, adopted, .. } => {
                self.saving = id + 1 != self.next_save;
                if let Some(model) = adopted {
                    self.saved = model;
                }
                false
            }
            Event::SaveFailed { id, .. } => {
                self.saving = id + 1 != self.next_save;
                false
            }
            Event::Found(_) | Event::Failed(_) => false,
        };
        cx.invalidate();
        opened
    }

    pub fn dirty(&self) -> bool {
        self.model.fields != self.saved.fields || self.model.marks != self.saved.marks || self.editing_changed()
    }

    fn editing_changed(&self) -> bool {
        match self.editing {
            Some(Editing::Field(f, _)) => self.model.fields.get(f).is_some_and(|f| !matches!(&f.value, Value::Text(text) if text == &self.buffer)),
            Some(Editing::Mark(i)) => self.model.marks.get(i).is_some_and(|m| !matches!(&m.kind, MarkKind::Text { text, .. } if *text == self.buffer)),
            None => false,
        }
    }

    fn question_typing(&self) -> Option<(Editing, &str)> {
        self.editing.filter(|_| self.editing_changed()).map(|at| (at, self.buffer.as_str()))
    }

    pub(super) fn question_edits(&self) -> QuestionEdits {
        QuestionEdits { model: self.model.clone(), typing: self.question_typing().map(|(at, text)| (at, text.to_owned())) }
    }

    pub(super) fn matches_question_edits(&self, asked: &QuestionEdits) -> bool {
        self.model.fields == asked.model.fields && self.model.marks == asked.model.marks && self.question_typing() == asked.typing.as_ref().map(|(at, text)| (*at, text.as_str()))
    }

    /// Capture the PDF as it stands when Save is requested, including typing.
    pub fn edits_to_save(&mut self, cx: &mut Cx<Self>) -> Model {
        self.end_editing(cx);
        self.model.clone()
    }

    /// Ask the worker to write a captured PDF model.
    pub fn save_snapshot(&mut self, to: PathBuf, model: Model, flatten: bool) -> Result<u64, String> {
        self.save_put(to, model, flatten, Put::Over, None)
    }

    /// [`PdfView::save_snapshot`], put under its name as `put` says, and
    /// stopped before that if `stop` says so.
    pub fn save_put(&mut self, to: PathBuf, model: Model, flatten: bool, put: Put, stop: Option<Stop>) -> Result<u64, String> {
        let id = self.next_save;
        self.tx.send(Request::Save { id, model, to, flatten, adopt: !flatten, put, stop }).map_err(|e| e.to_string())?;
        self.next_save += 1;
        self.saving = true;
        Ok(id)
    }

    fn add_mark(&mut self, page: usize, rect: pdfdoc::PdfRect, kind: MarkKind) {
        self.model.marks.push(Mark { id: None, edit_id: Some(self.next_mark), page, rect, color: self.ink, kind });
        self.next_mark += 1;
    }

    /// The window size that shows the first page whole, within the screen
    /// and no taller than `tallest` (a look, which fits what it shows:
    /// `olo_kit::screen_room`).
    pub fn ideal_size(&mut self, screen: Option<(f32, f32)>, chrome: f32, tallest: Option<f32>) -> (f32, f32) {
        let (sw, sh) = screen.unwrap_or((1440.0, 900.0));
        let (pw, ph) = self.geoms.first().map_or((612.0, 792.0), |g| g.size);
        let zoom = (((sh * 0.86).min(tallest.unwrap_or(f32::INFINITY)) - chrome - 2.0 * GAP) / ph).min((sw * 0.8 - 2.0 * GAP - SCROLL_BAR) / pw).clamp(0.3, 1.5);
        self.zoom = zoom;
        let w = pw * zoom + 2.0 * GAP + SCROLL_BAR + 4.0;
        let h = ph * zoom + 2.0 * GAP + chrome + 4.0;
        (w.round().max(MIN_OPEN_WIDTH), h.round().max(240.0))
    }

    // ---- editing ---------------------------------------------------------

    /// The document as it is now kept for Undo, the step named `name`.
    fn push_undo(&mut self, name: &str) {
        self.undo.push((name.to_owned(), self.model.clone()));
        if self.undo.len() > 200 {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    /// What Undo and Redo would take back, by name (text being typed and
    /// not yet a step: Typing).
    pub fn undo_name(&self) -> Option<&str> {
        self.undo.last().map(|(n, _)| n.as_str()).or_else(|| self.editing_changed().then_some("Typing"))
    }

    pub fn redo_name(&self) -> Option<&str> {
        self.redo.last().map(|(n, _)| n.as_str())
    }

    pub fn undo(&mut self, cx: &mut Cx<Self>) {
        self.end_editing(cx);
        if let Some((name, m)) = self.undo.pop() {
            self.redo.push((name, std::mem::replace(&mut self.model, m)));
            self.sel = None;
        }
        cx.invalidate();
    }

    pub fn redo(&mut self, cx: &mut Cx<Self>) {
        self.end_editing(cx);
        if let Some((name, m)) = self.redo.pop() {
            self.undo.push((name, std::mem::replace(&mut self.model, m)));
            self.sel = None;
        }
        cx.invalidate();
    }

    pub fn has_selection(&self) -> bool {
        self.sel.is_some() && self.editing.is_none()
    }

    pub fn delete_selection(&mut self, cx: &mut Cx<Self>) {
        if let (Some(Sel::Mark(i)), None) = (self.sel, self.editing)
            && i < self.model.marks.len()
        {
            self.push_undo("Delete");
            self.model.marks.remove(i);
            self.sel = None;
            cx.invalidate();
        }
    }

    /// Commit what is being typed.
    fn end_editing(&mut self, cx: &mut Cx<Self>) {
        let Some(e) = self.editing.take() else { return };
        self.editor = None;
        let text = std::mem::take(&mut self.buffer);
        cx.invalidate();
        match e {
            Editing::Field(f, _) => {
                if let Some(field) = self.model.fields.get(f)
                    && field.value != Value::Text(text.clone())
                {
                    if !self.snapshot_taken {
                        self.push_undo("Typing");
                    }
                    self.model.fields[f].value = Value::Text(text);
                }
            }
            Editing::Mark(i) => {
                let Some(mark) = self.model.marks.get(i) else { return };
                let MarkKind::Text { text: old, size } = &mark.kind else { return };
                let size = *size;
                if text.trim().is_empty() {
                    // An empty text box goes away (undoably, if it had text).
                    if !old.is_empty() && !self.snapshot_taken {
                        self.push_undo("Delete");
                    }
                    self.model.marks.remove(i);
                    self.sel = None;
                    return;
                }
                if *old != text {
                    if !self.snapshot_taken {
                        self.push_undo("Typing");
                    }
                    let mark = &mut self.model.marks[i];
                    let h = pdfdoc::text_mark_height(&text, size, mark.rect[2] - mark.rect[0]);
                    mark.rect[1] = mark.rect[3] - h;
                    mark.kind = MarkKind::Text { text, size };
                }
            }
        }
        self.snapshot_taken = false;
    }

    /// The field's text editor, for what's typed in `editing`.
    fn open_editor(&mut self, cx: &mut Cx<Self>) {
        let (size, color, multiline, password, max_len, align, name) = match self.editing {
            Some(Editing::Field(fi, wi)) => {
                let field = &self.model.fields[fi];
                let w = &field.widgets[wi];
                let (multiline, password, max_len) = match field.kind {
                    FieldKind::Text { multiline, password, max_len, .. } => (multiline, password, max_len),
                    _ => (false, false, None),
                };
                let align = if field.align == 2 { olo_kit::widgets::text_field::Align::Right } else { olo_kit::widgets::text_field::Align::Left };
                (pdfdoc::field_font_size(field, w.rect, &self.buffer) * self.zoom, rgb(field.color), multiline, password, max_len, align, field.name.clone())
            }
            Some(Editing::Mark(i)) => {
                let MarkKind::Text { size, .. } = self.model.marks[i].kind else { return };
                (size * self.zoom, rgb(self.model.marks[i].color), true, false, None, olo_kit::widgets::text_field::Align::Left, olo_kit::words::tr("Text Box").to_owned())
            }
            None => return,
        };
        let font = self.font.clone();
        let text = self.buffer.clone();
        let editor = text_field(cx, move |f| {
            let mut f = f.font(font).font_size(size.max(4.0)).color(color).align(align).password(password).name(name);
            if multiline {
                f = f.multiline(false);
            }
            if let Some(n) = max_len {
                f = f.max_len(n);
            }
            f
        });
        editor.update(cx, |f, cx| f.set_text(text, cx));
        cx.subscribe(&editor, |v: &mut PdfView, ev: &TextFieldEvent, cx| match ev {
            TextFieldEvent::Changed => {
                let Some(now) = v.editor.as_ref().map(|e| e.read(cx).text().to_owned()) else { return };
                if now != v.buffer && !v.snapshot_taken {
                    v.undo.push(("Typing".into(), v.model.clone()));
                    v.redo.clear();
                    v.snapshot_taken = true;
                }
                v.buffer = now;
                cx.invalidate();
            }
            TextFieldEvent::Entered => v.end_editing(cx),
            TextFieldEvent::Typed(_) => {}
        });
        // (The keyboard gone from it ends the typing: its holder hears,
        // `body`.)
        editor.focus(cx);
        self.editor = Some(editor);
        self.editors += 1;
    }

    fn start_field(&mut self, f: usize, w: usize, cx: &mut Cx<Self>) {
        self.end_editing(cx);
        let field = &self.model.fields[f];
        if field.read_only || !self.edits() {
            return;
        }
        match (&field.kind, &field.value) {
            (FieldKind::Check, Value::State(s)) => {
                let on = field.widgets[w].on.clone();
                let new = if s.is_some() { None } else { on };
                self.push_undo("Check");
                self.model.fields[f].value = Value::State(new);
            }
            (FieldKind::Radio, _) => {
                let on = field.widgets[w].on.clone();
                if field.value != Value::State(on.clone()) {
                    self.push_undo("Choice");
                    self.model.fields[f].value = Value::State(on);
                }
            }
            (FieldKind::Choice { combo: true, editable: false, .. } | FieldKind::Choice { combo: false, .. }, _) => {}
            (_, Value::Text(t)) => {
                self.buffer = t.clone();
                self.editing = Some(Editing::Field(f, w));
                self.snapshot_taken = false;
                self.open_editor(cx);
            }
            _ => {}
        }
        self.sel = None;
        cx.invalidate();
    }

    fn start_mark_text(&mut self, i: usize, cx: &mut Cx<Self>) {
        self.end_editing(cx);
        if let Some(Mark { kind: MarkKind::Text { text, .. }, .. }) = self.model.marks.get(i) {
            self.buffer = text.clone();
            self.editing = Some(Editing::Mark(i));
            self.sel = Some(Sel::Mark(i));
            self.snapshot_taken = false;
            self.open_editor(cx);
        }
    }

    /// Tab: the next editable text field after the one being edited.
    fn next_field(&mut self, back: bool, cx: &mut Cx<Self>) {
        let Some(Editing::Field(f, _)) = self.editing else { return };
        let n = self.model.fields.len();
        for k in 1..=n {
            let i = if back { (f + n - k) % n } else { (f + k) % n };
            let field = &self.model.fields[i];
            if !field.read_only && matches!(field.kind, FieldKind::Text { .. } | FieldKind::Choice { editable: true, .. }) {
                let page = field.widgets[0].page;
                let rect = field.widgets[0].rect;
                self.start_field(i, 0, cx);
                self.goto_rect(page, rect);
                return;
            }
        }
    }

    /// Add a signature (normalised strokes and aspect) to the middle of
    /// the visible part of the current page.
    pub fn place_signature(&mut self, strokes: Vec<Vec<[f32; 2]>>, aspect: f32, cx: &mut Cx<Self>) {
        if !self.edits() || self.geoms.is_empty() {
            return;
        }
        self.end_editing(cx);
        let page = self.current_page.min(self.geoms.len() - 1);
        let g = self.geoms[page];
        let width = (g.size.0 * 0.3).clamp(80.0, 200.0);
        let height = width / aspect.max(0.1);
        // The centre of what's visible of that page, in user space.
        let pr = self.layout()[page];
        let view = Rect { x0: self.offset.x, y0: self.offset.y, x1: self.offset.x + self.view.width, y1: self.offset.y + self.view.height };
        let vis = Rect { x0: view.x0.max(pr.x0), y0: view.y0.max(pr.y0), x1: view.x1.min(pr.x1), y1: view.y1.min(pr.y1) };
        let centre = if vis.w() > 0.0 && vis.h() > 0.0 { [(vis.x0 + vis.x1) / 2.0, (vis.y0 + vis.y1) / 2.0] } else { [(pr.x0 + pr.x1) / 2.0, (pr.y0 + pr.y1) / 2.0] };
        let inv = invert(&g.transform);
        let p = apply(&inv, (centre[0] - pr.x0) / self.zoom, (centre[1] - pr.y0) / self.zoom);
        let rect = [p[0] - width / 2.0, p[1] - height / 2.0, p[0] + width / 2.0, p[1] + height / 2.0];
        self.push_undo("Signature");
        self.add_mark(page, rect, MarkKind::Ink { strokes, width: 1.6, signature: true });
        self.sel = Some(Sel::Mark(self.model.marks.len() - 1));
        self.tool = Tool::Select;
        cx.invalidate();
    }

    pub fn set_tool(&mut self, t: Tool, cx: &mut Cx<Self>) {
        self.end_editing(cx);
        self.tool = t;
        self.sel = None;
        cx.invalidate();
    }

    // ---- zoom and pages ----------------------------------------------------

    pub fn set_zoom(&mut self, z: f32, fit: Option<Fit>, cx: &mut Cx<Self>) {
        self.returning_page = None;
        let z = z.clamp(MIN_ZOOM, MAX_ZOOM);
        // Keep the middle of the view where it is.
        let mid = point(self.view.width / 2.0, self.view.height / 2.0);
        self.anchor = Some((point(self.offset.x + mid.x, self.offset.y + mid.y), mid, self.zoom));
        self.zoom = z;
        self.fit = fit;
        self.end_editing(cx);
        cx.invalidate();
    }

    pub fn set_fit(&mut self, fit: Fit, cx: &mut Cx<Self>) {
        self.returning_page = None;
        self.fit = Some(fit);
        cx.invalidate();
    }

    pub fn zoom_step(&mut self, up: bool, cx: &mut Cx<Self>) {
        const STEPS: [f32; 13] = [0.25, 0.33, 0.5, 0.67, 0.75, 0.9, 1.0, 1.25, 1.5, 2.0, 3.0, 4.0, 8.0];
        let z = if up { STEPS.iter().copied().find(|s| *s > self.zoom + 0.01).unwrap_or(MAX_ZOOM) } else { STEPS.iter().rev().copied().find(|s| *s < self.zoom - 0.01).unwrap_or(MIN_ZOOM) };
        self.set_zoom(z, None, cx);
    }

    /// Opens on `page` once the document has been read.
    pub fn starting_at(mut self, page: usize) -> Self {
        self.start = Some(page);
        self
    }

    /// A page at a time, each fitted to the whole view on black, with no
    /// scroll bars, tools or find bar (Full Screen, and Presentation:
    /// Ben, 2026-11-16: "a full screen mode where it's full screen and a
    /// presentation mode where it's still a window but with the toolbar
    /// etc gone (appropriate for sharing that window in chrome or via
    /// airplay etc)"); or back as it was, on the page it was showing.
    pub fn set_show(&mut self, on: bool, cx: &mut Cx<Self>) {
        if on == self.show {
            return;
        }
        self.end_editing(cx);
        self.show = on;
        self.swipe = None;
        self.returning_page = None;
        self.turned = 0.0;
        if on {
            self.before_show = Some((self.fit, self.zoom));
            self.fit = Some(Fit::Page);
            self.find = None;
        } else {
            if let Some((fit, zoom)) = self.before_show.take() {
                (self.fit, self.zoom) = (fit, zoom);
            }
            self.goto = Some(self.current_page);
            if self.fit.is_some() && cx.resize_pending() && !cx.held_state().held() {
                self.returning_page = Some((self.current_page, cx.viewport_size()));
            }
        }
        cx.invalidate();
    }

    pub fn go_to_page(&mut self, page: usize, cx: &mut Cx<Self>) {
        if !self.geoms.is_empty() {
            self.returning_page = None;
            self.goto = Some(page.min(self.geoms.len() - 1));
            cx.invalidate();
        }
    }

    /// Page rects in content coordinates at the current zoom.
    fn layout(&self) -> Vec<Rect> {
        if self.show {
            return show_layout(&self.geoms, self.zoom, self.view, self.current_page);
        }
        let widest = self.geoms.iter().map(|g| g.size.0).fold(0.0, f32::max) * self.zoom;
        let content_w = (widest + 2.0 * GAP).max(self.view.width);
        let mut y = GAP;
        self.geoms
            .iter()
            .map(|g| {
                let (w, h) = ((g.size.0 * self.zoom).round(), (g.size.1 * self.zoom).round());
                let x = ((content_w - w) / 2.0).round();
                let r = Rect { x0: x, y0: y.round(), x1: x + w, y1: y.round() + h };
                y += g.size.1 * self.zoom + GAP;
                r
            })
            .collect()
    }

    fn content_size(&self, layout: &[Rect]) -> Size<f32> {
        let w = layout.iter().map(Rect::w).fold(0.0, f32::max) + 2.0 * GAP;
        let h = layout.last().map_or(0.0, |r| r.y1 + GAP);
        size(w.max(self.view.width), h.max(self.view.height))
    }

    fn goto_rect(&mut self, page: usize, r: PdfRect) {
        let layout = self.layout();
        let Some(pr) = layout.get(page) else { return };
        let sr = to_screen(&self.geoms[page], self.zoom, (pr.x0, pr.y0), r);
        self.reveal = Some((sr.y0 - GAP, sr.y1 + GAP));
    }

    /// The content point under window point `at`.
    fn content_at(&self, at: Point<Pixels>) -> [f32; 2] {
        [f32::from(at.x - self.origin.x), f32::from(at.y - self.origin.y)]
    }

    /// The page under content point `at`.
    fn page_at(&self, at: [f32; 2]) -> Option<(usize, Rect)> {
        self.layout().into_iter().enumerate().find(|(_, r)| r.contains(at))
    }

    /// The mark on `page` under content point `at` (the topmost).
    fn mark_at(&self, page: usize, pr: Rect, at: [f32; 2]) -> Option<usize> {
        let g = self.geoms[page];
        self.model.marks.iter().rposition(|mk| mk.page == page && to_screen(&g, self.zoom, (pr.x0, pr.y0), mk.rect).expand(2.0).contains(at))
    }

    /// Which corner of the selected mark (on `page`) is under `at`.
    fn corner_at(&self, page: usize, pr: Rect, at: [f32; 2]) -> Option<(usize, usize)> {
        let Some(Sel::Mark(i)) = self.sel else { return None };
        let mk = self.model.marks.get(i).filter(|mk| mk.page == page)?;
        let r = to_screen(&self.geoms[page], self.zoom, (pr.x0, pr.y0), mk.rect).expand(2.0);
        let corners = [(r.x0, r.y1), (r.x1, r.y1), (r.x1, r.y0), (r.x0, r.y0)];
        corners.iter().position(|c| (c.0 - at[0]).abs() <= HANDLE && (c.1 - at[1]).abs() <= HANDLE).map(|k| (i, k))
    }

    /// The field widget under `at` (one that can be filled in).
    fn field_at(&self, at: [f32; 2]) -> Option<(usize, usize, Rect)> {
        let layout = self.layout();
        for (fi, field) in self.model.fields.iter().enumerate() {
            for (wi, w) in field.widgets.iter().enumerate() {
                let Some(pr) = layout.get(w.page) else { continue };
                let r = to_screen(&self.geoms[w.page], self.zoom, (pr.x0, pr.y0), w.rect);
                if r.contains(at) && !field.read_only && self.edits() {
                    return Some((fi, wi, r));
                }
            }
        }
        None
    }

    fn user_point(&self, page: usize, pr: Rect, at: [f32; 2]) -> [f32; 2] {
        let inv = invert(&self.geoms[page].transform);
        apply(&inv, (at[0] - pr.x0) / self.zoom, (at[1] - pr.y0) / self.zoom)
    }

    // ---- the pointer -------------------------------------------------------

    /// Where the pages' content is in the window now, for the pointer's
    /// handlers (run on the content's own element).
    fn place(&mut self, cx: &Cx<Self>) {
        let (s, o) = (cx.scale_factor(), cx.listener_bounds().origin);
        self.origin = point(px((f32::from(o.x) * s).round() / s), px((f32::from(o.y) * s).round() / s));
    }

    fn press(&mut self, e: &MouseDownEvent, cx: &mut Cx<Self>) {
        self.place(cx);
        let at = self.content_at(e.position);
        let Some((page, pr)) = self.page_at(at) else {
            self.end_editing(cx);
            self.sel = None;
            self.text_sel = None;
            cx.invalidate();
            return;
        };
        // On a mark (or a selected one's corner), the mark first.
        let on_mark = self.tool == Tool::Select && (self.corner_at(page, pr, at).is_some() || self.mark_at(page, pr, at).is_some());
        if !on_mark && self.tool == Tool::Select {
            if let Some((fi, wi, r)) = self.field_at(at) {
                self.click_field(fi, wi, r, at, cx);
                return;
            }
        }
        if !self.edits() {
            if self.tool == Tool::Select {
                self.start_text(page, pr, at, e);
                cx.invalidate();
            }
            return;
        }
        match self.tool {
            Tool::Text => {
                self.new_text(page, pr, at, cx);
            }
            Tool::Draw => {
                self.end_editing(cx);
                self.stroke.clear();
                self.stroke.push(self.user_point(page, pr, at));
                self.drag = Some(Drag::Draw { page });
            }
            Tool::Select => {
                if let Some((i, corner)) = self.corner_at(page, pr, at) {
                    self.end_editing(cx);
                    self.push_undo("Resize");
                    self.drag = Some(Drag::Resize { mark: i, corner, start: self.model.marks[i].rect });
                } else if let Some(i) = self.mark_at(page, pr, at) {
                    if self.editing != Some(Editing::Mark(i)) {
                        self.end_editing(cx);
                    }
                    self.sel = Some(Sel::Mark(i));
                    if e.click_count >= 2 && matches!(self.model.marks[i].kind, MarkKind::Text { .. }) {
                        self.start_mark_text(i, cx);
                    } else {
                        self.push_undo("Move");
                        self.drag = Some(Drag::Move { mark: i, start: self.model.marks[i].rect, grab: self.user_point(page, pr, at), moved: false });
                    }
                } else {
                    self.end_editing(cx);
                    self.sel = None;
                    self.start_text(page, pr, at, e);
                }
            }
        }
        cx.invalidate();
    }

    fn click_field(&mut self, fi: usize, wi: usize, r: Rect, at: [f32; 2], cx: &mut Cx<Self>) {
        let field = self.model.fields[fi].clone();
        match &field.kind {
            FieldKind::Choice { combo: true, options, .. } => {
                // The pop-up's choices, under the field.
                self.end_editing(cx);
                let mut menu = Menu::new("");
                for (k, (export, label)) in options.iter().enumerate() {
                    menu = menu.item(label.clone(), format!("{k}")).checked(field.value == Value::Text(export.clone()));
                }
                let me = cx.view_ref();
                let anchor = r.on(self.origin);
                olo_kit::menu::popup(cx, menu, anchor, olo_kit::Corner::BottomLeft, move |cmd, cx| {
                    let cmd = cmd.to_owned();
                    me.update(cx, move |v, cx| {
                        if let Some(FieldKind::Choice { options, .. }) = v.model.fields.get(fi).map(|f| &f.kind)
                            && let Some((export, _)) = cmd.parse::<usize>().ok().and_then(|k| options.get(k))
                        {
                            let value = Value::Text(export.clone());
                            if v.model.fields[fi].value != value {
                                v.push_undo("Choice");
                                v.model.fields[fi].value = value;
                                cx.invalidate();
                            }
                        }
                    })
                });
            }
            FieldKind::Choice { combo: false, options, .. } => {
                // A list box: the row clicked.
                let size = field_size(&field, &field.widgets[wi], self.zoom);
                let row = ((at[1] - r.y0 - 1.0) / (size * 1.15)).floor().max(0.0) as usize;
                if let Some((export, _)) = options.get(row) {
                    let value = Value::Text(export.clone());
                    if field.value != value {
                        self.push_undo("Choice");
                        self.model.fields[fi].value = value;
                        cx.invalidate();
                    }
                }
            }
            _ => self.start_field(fi, wi, cx),
        }
    }

    fn moved(&mut self, e: &MouseMoveEvent, cx: &mut Cx<Self>) {
        self.place(cx);
        if e.pressed_button != Some(MouseButton::Left) {
            return;
        }
        let at = self.content_at(e.position);
        let layout = self.layout();
        match self.drag {
            Some(Drag::Draw { page }) => {
                let pr = layout[page];
                let at = [at[0].clamp(pr.x0, pr.x1), at[1].clamp(pr.y0, pr.y1)];
                let u = self.user_point(page, pr, at);
                if self.stroke.last().is_none_or(|l| (l[0] - u[0]).hypot(l[1] - u[1]) * self.zoom > 1.5) {
                    self.stroke.push(u);
                    cx.invalidate();
                }
            }
            Some(Drag::Move { mark, start, grab, .. }) => {
                let page = self.model.marks[mark].page;
                let u = self.user_point(page, layout[page], at);
                let (dx, dy) = (u[0] - grab[0], u[1] - grab[1]);
                self.model.marks[mark].rect = [start[0] + dx, start[1] + dy, start[2] + dx, start[3] + dy];
                self.drag = Some(Drag::Move { mark, start, grab, moved: true });
                cx.invalidate();
            }
            Some(Drag::Resize { mark, corner, start }) => {
                let page = self.model.marks[mark].page;
                let u = self.user_point(page, layout[page], at);
                self.resize_mark(mark, corner, start, u);
                cx.invalidate();
            }
            Some(Drag::Text) => {
                if let (Some(focus), Some((anchor, old))) = (self.caret_near(at), self.text_sel)
                    && focus != old
                {
                    self.text_sel = Some((anchor, focus));
                    cx.invalidate();
                }
            }
            None => {}
        }
    }

    fn released(&mut self, cx: &mut Cx<Self>) {
        match self.drag.take() {
            Some(Drag::Draw { page }) => self.finish_stroke(page),
            Some(Drag::Move { moved: false, .. }) => {
                // A click: nothing moved, nothing to undo.
                self.undo.pop();
            }
            _ => {}
        }
        cx.invalidate();
    }

    fn wheel(&mut self, e: &ScrollWheelEvent, cx: &mut Cx<Self>) {
        self.returning_page = None;
        if self.show {
            use olo_kit::{ScrollKind, TouchPhase};

            cx.stop_propagation();
            if matches!(e.touch_phase, TouchPhase::Ended) {
                self.turned = 0.0;
                if e.kind == ScrollKind::Glide {
                    self.swipe = None;
                }
                return;
            }
            let distance = if e.kind == ScrollKind::Wheel {
                // A mouse notch arrives in several smaller steps.
                self.swipe = None;
                if self.turned_at.is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(250)) {
                    return;
                }
                &mut self.turned
            } else {
                // The kit ends the finger motion and starts its glide
                // separately. Only fresh finger contact starts a new turn.
                if e.kind == ScrollKind::Fingers && matches!(e.touch_phase, TouchPhase::Started) {
                    self.swipe = Some(0.0);
                }
                let Some(travel) = self.swipe.as_mut() else { return };
                travel
            };
            *distance += match e.delta {
                ScrollDelta::Pixels(p) => f32::from(p.y),
                ScrollDelta::Lines(l) => l.y * 40.0,
            };
            if distance.abs() >= 8.0 {
                let back = *distance > 0.0;
                if e.kind == ScrollKind::Wheel {
                    (self.turned, self.turned_at) = (0.0, Some(std::time::Instant::now()));
                } else {
                    self.swipe = None;
                }
                let page = self.goto.unwrap_or(self.current_page);
                self.go_to_page(if back { page.saturating_sub(1) } else { page + 1 }, cx);
            }
            return;
        }
        if !(e.modifiers.control || e.modifiers.platform) {
            return;
        }
        // ⌘ and the wheel zoom about the pointer.
        self.place(cx);
        let d = match e.delta {
            ScrollDelta::Pixels(p) => f32::from(p.y),
            ScrollDelta::Lines(l) => l.y * 40.0,
        };
        let at = point(f32::from(e.position.x - self.origin.x) - self.offset.x, f32::from(e.position.y - self.origin.y) - self.offset.y);
        self.anchor = Some((point(self.offset.x + at.x, self.offset.y + at.y), at, self.zoom));
        self.zoom = (self.zoom * 1.0025f32.powf(d)).clamp(MIN_ZOOM, MAX_ZOOM);
        self.fit = None;
        self.end_editing(cx);
        cx.stop_propagation();
        cx.invalidate();
    }

    /// Two fingers pinching (a touchpad's, a touch screen's): zoomed by
    /// as much about the fingers, as ⌘ and the wheel.
    fn pinch(&mut self, e: &olo_kit::PinchEvent, cx: &mut Cx<Self>) {
        if !matches!(e.phase, olo_kit::TouchPhase::Moved) || !e.step.is_finite() || e.step <= 0.0 {
            return;
        }
        self.place(cx);
        let at = point(f32::from(e.position.x - self.origin.x) - self.offset.x, f32::from(e.position.y - self.origin.y) - self.offset.y);
        self.anchor = Some((point(self.offset.x + at.x, self.offset.y + at.y), at, self.zoom));
        self.zoom = (self.zoom * e.step).clamp(MIN_ZOOM, MAX_ZOOM);
        self.fit = None;
        self.end_editing(cx);
        cx.stop_propagation();
        cx.invalidate();
    }

    fn resize_mark(&mut self, i: usize, corner: usize, start: PdfRect, u: [f32; 2]) {
        let mark = &mut self.model.marks[i];
        let mut r = start;
        // Corners: 0 bottom-left, 1 bottom-right, 2 top-right, 3 top-left
        // (in screen terms; user space is y-up on unrotated pages).
        let (xi, yi) = match corner {
            0 => (0, 1),
            1 => (2, 1),
            2 => (2, 3),
            _ => (0, 3),
        };
        r[xi] = u[0];
        r[yi] = u[1];
        let mut r = [r[0].min(r[2]), r[1].min(r[3]), r[0].max(r[2]), r[1].max(r[3])];
        match &mark.kind {
            MarkKind::Ink { .. } => {
                // Keep the drawing's proportions, anchored at the far corner.
                let aspect = (start[2] - start[0]) / (start[3] - start[1]).max(1e-3);
                let w = (r[2] - r[0]).max(12.0);
                let h = w / aspect;
                let (fx, fy) = (if xi == 0 { start[2] } else { start[0] }, if yi == 1 { start[3] } else { start[1] });
                r = if xi == 0 { [fx - w, 0.0, fx, 0.0] } else { [fx, 0.0, fx + w, 0.0] };
                if yi == 1 {
                    r[1] = fy - h;
                    r[3] = fy;
                } else {
                    r[1] = fy;
                    r[3] = fy + h;
                }
            }
            MarkKind::Text { text, size } => {
                // Width follows the pointer; height follows the text.
                let w = (r[2] - r[0]).max(size * 2.0);
                if xi == 0 {
                    r[0] = start[2] - w;
                    r[2] = start[2];
                } else {
                    r[0] = start[0];
                    r[2] = start[0] + w;
                }
                let h = pdfdoc::text_mark_height(text, *size, w);
                r[3] = start[3];
                r[1] = start[3] - h;
            }
        }
        mark.rect = r;
    }

    fn new_text(&mut self, page: usize, pr: Rect, at: [f32; 2], cx: &mut Cx<Self>) {
        self.end_editing(cx);
        let g = self.geoms[page];
        let u = self.user_point(page, pr, at);
        let size = 12.0;
        let width = 180.0f32.min(g.size.0 - ((at[0] - pr.x0) / self.zoom) - 8.0).max(60.0);
        let h = pdfdoc::text_mark_height("", size, width);
        self.push_undo("Text Box");
        self.snapshot_taken = true;
        self.add_mark(page, [u[0], u[1] - h / 2.0, u[0] + width, u[1] + h / 2.0], MarkKind::Text { text: String::new(), size });
        let i = self.model.marks.len() - 1;
        self.buffer.clear();
        self.editing = Some(Editing::Mark(i));
        self.sel = Some(Sel::Mark(i));
        self.tool = Tool::Select;
        self.open_editor(cx);
    }

    fn finish_stroke(&mut self, page: usize) {
        let pts = std::mem::take(&mut self.stroke);
        if pts.is_empty() {
            return;
        }
        let width = 1.5;
        let pad = width;
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in &pts {
            x0 = x0.min(p[0]);
            y0 = y0.min(p[1]);
            x1 = x1.max(p[0]);
            y1 = y1.max(p[1]);
        }
        let rect = [x0 - pad, y0 - pad, x1 + pad, y1 + pad];
        let (w, h) = (rect[2] - rect[0], rect[3] - rect[1]);
        let stroke = pts.iter().map(|p| [(p[0] - rect[0]) / w, (p[1] - rect[1]) / h]).collect();
        self.push_undo("Drawing");
        self.add_mark(page, rect, MarkKind::Ink { strokes: vec![stroke], width, signature: false });
    }

    // ---- drawing -----------------------------------------------------------

    /// Before drawing: the zoom for a fit mode, scrolls asked for, pages
    /// to render; the hitboxes the pointer's shape follows.
    /// Where it's scrolled to and how much shows, as the scroller has
    /// them now.
    fn look(&mut self) {
        if self.show {
            (self.view, self.offset) = (self.shown, point(0.0, 0.0));
            return;
        }
        let view = self.scroll.bounds();
        self.view = size(f32::from(view.size.width), f32::from(view.size.height));
        let off = self.scroll.offset();
        self.offset = point(-f32::from(off.x), -f32::from(off.y));
    }

    /// For where it's scrolled to: which page is the current one, the
    /// pages near the view asked of the worker at this zoom and scale,
    /// those far from it let go. Whether what its window says of it
    /// changed.
    /// How long the zoom stands still before pages rendered for a zoom
    /// close to it are rendered again for exactly it.
    const SHARPEN_AFTER: std::time::Duration = std::time::Duration::from_millis(150);

    /// The pages near the view whose picture isn't for exactly `want`
    /// (pixels a point), nor asked for at it, where a render at it would
    /// look any different (not past the size cap).
    fn inexact(&self, want: f32) -> Vec<usize> {
        let near = Rect { x0: self.offset.x, y0: self.offset.y - self.view.height, x1: self.offset.x + self.view.width, y1: self.offset.y + 2.0 * self.view.height };
        self.layout()
            .iter()
            .enumerate()
            .filter(|(_, pr)| pr.intersects(&near))
            .filter(|(i, _)| {
                let max_scale = crate::pdfwork::MAX_PX / self.geoms[*i].size.0.max(self.geoms[*i].size.1).max(1.0);
                wants_exact(self.pages.get(i).map(|p| p.scale), self.asked.get(i).copied(), want, max_scale)
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// A page rendered for a zoom within 2% of the one it's shown at is
    /// stretched to fit. That is what a pinch, or a window being sized,
    /// wants while it moves (a render at every step would never be in
    /// time), and not what's wanted once it stops: a stretched page is
    /// soft, with bands across it where the two grids drift apart, and
    /// one whose zoom moved by a fraction of a percent was left so for
    /// good (a window fitting its width as it opens: a third of a percent
    /// on a 1.5× display, where the fit isn't a round number; Ben,
    /// 2026-11-16: "it is showing as lower quality with visible
    /// artifacts"). Once the zoom has stood still for a moment, the pages
    /// near the view that aren't for exactly it are asked for again, and
    /// drawn a pixel to a pixel when they come.
    fn sharpen_soon(&mut self, cx: &mut Cx<Self>) {
        let want = self.zoom * cx.scale_factor();
        if self.sharpen.is_some_and(|(due, _)| due == want) {
            return;
        }
        // (The zoom moved on: the timer out for where it was is no use.)
        if let Some((_, timer)) = self.sharpen.take() {
            cx.cancel(timer);
        }
        if self.inexact(want).is_empty() {
            return;
        }
        let timer = cx.after_do(Self::SHARPEN_AFTER, move |v: &mut Self, cx| {
            v.sharpen = None;
            if v.zoom * cx.scale_factor() != want {
                return;
            }
            for i in v.inexact(want) {
                let _ = v.tx.send(Request::Render { page: i, scale: want });
                v.asked.insert(i, want);
            }
        });
        self.sharpen = Some((want, timer));
    }

    fn settle(&mut self, s: f32) -> bool {
        self.look();
        let layout = self.layout();
        // The page in the middle of the view is the current one. (Shown
        // a page at a time, the page turned to is: the view places it,
        // not the other way about, and its size may not be known yet.)
        let mid = self.offset.y + self.view.height / 2.0;
        if !self.show
            && let Some(i) = layout.iter().position(|r| r.y1 + GAP > mid)
        {
            self.current_page = i;
        }
        let near = Rect { x0: self.offset.x, y0: self.offset.y - self.view.height, x1: self.offset.x + self.view.width, y1: self.offset.y + 2.0 * self.view.height };
        // The scroller still reports the old offset until layout. Keep
        // the destination's image while it moves, including a pending
        // resize when leaving Presentation.
        let keep = self.goto.or_else(|| self.returning_page.map(|(page, _)| page));
        let far = Rect { x0: f32::MIN, y0: self.offset.y - 4.0 * self.view.height, x1: f32::MAX, y1: self.offset.y + 5.0 * self.view.height };
        let want = self.zoom * s;
        for (i, pr) in layout.iter().enumerate() {
            if keep != Some(i) && !pr.intersects(&far) {
                self.pages.remove(&i);
                self.asked.remove(&i);
                continue;
            }
            if !pr.intersects(&near) {
                continue;
            }
            let have = self.pages.get(&i).map(|p| p.scale);
            let asked = self.asked.get(&i).copied();
            let stale = |s: Option<f32>| s.is_none_or(|s| (s / want - 1.0).abs() > 0.02);
            if stale(have) && stale(asked) {
                let max_scale = crate::pdfwork::MAX_PX / self.geoms[i].size.0.max(self.geoms[i].size.1).max(1.0);
                // Past the size cap a new render would look the same.
                if !(have.is_some_and(|h| h >= max_scale * 0.99) && want > max_scale) {
                    let _ = self.tx.send(Request::Render { page: i, scale: want });
                    self.asked.insert(i, want);
                }
            }
        }
        let now = self.telling();
        std::mem::replace(&mut self.told, now) != now
    }

    /// What its window says of it (its tool bar, its menus, its title),
    /// as one number: `Changed` is told when it's another.
    fn telling(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::hash::DefaultHasher::new();
        (self.current_page, self.geoms.len(), self.zoom.to_bits(), self.fit.map(|f| f as u8), self.tool as u8, self.ink.map(f32::to_bits)).hash(&mut h);
        (self.editable, self.saving, self.dirty(), self.has_selection(), self.has_text_selection(), self.finding()).hash(&mut h);
        (self.undo_name(), self.redo_name()).hash(&mut h);
        h.finish()
    }

    /// The pointer's shape over what's on the pages in view (what comes
    /// later is over what came before, and wins).
    fn cursors(&self, layout: &[Rect], visible: Rect, o: Point<Pixels>, g: &mut Painter) {
        let page_cursor = match (self.edits(), self.tool) {
            (true, Tool::Text) => Some(CursorStyle::IBeam),
            (true, Tool::Draw) => Some(CursorStyle::Crosshair),
            _ => None,
        };
        for (i, pr) in layout.iter().enumerate() {
            if !pr.intersects(&visible) {
                continue;
            }
            if let Some(c) = page_cursor {
                g.set_cursor_style(c, pr.on(o));
                continue;
            }
            if self.tool != Tool::Select {
                continue;
            }
            // Over its text, an I-beam (fields and marks over it come
            // after, and win).
            if let Some(t) = self.texts.get(&i) {
                for line in &t.lines {
                    let r = Rect { x0: pr.x0 + line.rect[0] * self.zoom, y0: pr.y0 + line.rect[1] * self.zoom, x1: pr.x0 + line.rect[2] * self.zoom, y1: pr.y0 + line.rect[3] * self.zoom };
                    if r.intersects(&visible) {
                        g.set_cursor_style(CursorStyle::IBeam, r.on(o));
                    }
                }
            }
            for field in &self.model.fields {
                for w in field.widgets.iter().filter(|w| w.page == i) {
                    if field.read_only || !self.edits() {
                        continue;
                    }
                    let r = to_screen(&self.geoms[i], self.zoom, (pr.x0, pr.y0), w.rect);
                    let c = if matches!(field.kind, FieldKind::Text { .. }) { CursorStyle::IBeam } else { CursorStyle::PointingHand };
                    g.set_cursor_style(c, r.on(o));
                }
            }
            if self.edits() {
                for (k, mk) in self.model.marks.iter().enumerate().filter(|(_, mk)| mk.page == i) {
                    let r = to_screen(&self.geoms[i], self.zoom, (pr.x0, pr.y0), mk.rect).expand(2.0);
                    g.set_cursor_style(CursorStyle::OpenHand, r.on(o));
                    if self.sel == Some(Sel::Mark(k)) && self.editing != Some(Editing::Mark(k)) {
                        for (n, (x, y)) in [(r.x0, r.y1), (r.x1, r.y1), (r.x1, r.y0), (r.x0, r.y0)].into_iter().enumerate() {
                            let h = Rect { x0: x - HANDLE, y0: y - HANDLE, x1: x + HANDLE, y1: y + HANDLE };
                            let c = if n % 2 == 0 { CursorStyle::ResizeUpRightDownLeft } else { CursorStyle::ResizeUpLeftDownRight };
                            g.set_cursor_style(c, h.on(o));
                        }
                    }
                }
            }
        }
    }

    /// The pages that show, drawn in the content's place `b` (drawn
    /// again as it's scrolled: only what's in view is).
    fn paint(&self, g: &mut Painter, b: Bounds<Pixels>) {
        let p = theme::palette();
        let s = g.scale_factor();
        let o = point(px((f32::from(b.origin.x) * s).round() / s), px((f32::from(b.origin.y) * s).round() / s));
        let seen = g.visible_bounds();
        let visible = Rect { x0: f32::from(seen.left() - o.x), y0: f32::from(seen.top() - o.y), x1: f32::from(seen.right() - o.x), y1: f32::from(seen.bottom() - o.y) };
        let layout = self.layout();
        if self.show {
            g.paint_quad(olo_kit::fill(visible.on(o), olo_kit::black()));
        } else {
            self.cursors(&layout, visible, o, g);
            g.paint_quad(olo_kit::fill(visible.on(o), style::shade(&p, p.panel_background, 1.18)));
        }
        let want = self.zoom * s;
        let mut budget = UPLOAD_BUDGET;
        let mut more = false;
        for (i, pr) in layout.iter().enumerate() {
            if !pr.intersects(&visible) {
                continue;
            }
            let pb = pr.on(o);
            // Shadow (not on black), then the page (white until it's
            // rendered).
            if !self.show {
                g.paint_quad(olo_kit::fill(Bounds::new(pb.origin + point(px(0.0), px(0.0)), pb.size + size(px(2.0), px(2.0))), style::shade(&p, p.panel_background, 1.45)));
            }
            g.paint_quad(olo_kit::fill(pb, olo_kit::white()));
            agent::record(g, agent::Node { role: "Page", name: Some(format!("Page {}", i + 1).into()), bounds: pb, enabled: true, ..Default::default() });
            let Some(img) = self.pages.get(&i) else { continue };
            // Rendered for this zoom and scale: a texture pixel to a
            // device pixel, from a whole one. Until then, stretched to fit.
            let exact = (img.scale / want - 1.0).abs() < 1e-4;
            let k = if exact { 1.0 / s } else { f32::from(pb.size.width) / img.size.0.max(1) as f32 };
            let at = if exact { point(px((f32::from(pb.origin.x) * s).round() / s), px((f32::from(pb.origin.y) * s).round() / s)) } else { pb.origin };
            g.with_content_mask(Some(olo_kit::ContentMask { bounds: pb }), |g| {
                for (n, t) in img.tiles.iter().enumerate() {
                    let tb = Bounds::new(point(at.x + px(t.x as f32 * k), at.y + px(t.y as f32 * k)), size(px(t.w as f32 * k), px(t.h as f32 * k)));
                    if !tb.intersects(&visible.on(o)) {
                        continue;
                    }
                    if !img.uploaded[n].get() {
                        let bytes = (t.w * t.h * 4) as usize;
                        if bytes > budget && budget < UPLOAD_BUDGET {
                            more = true;
                            continue;
                        }
                        budget = budget.saturating_sub(bytes);
                        img.uploaded[n].set(true);
                    }
                    let _ = g.paint_image(tb, olo_kit::Corners::default(), t.image.clone(), 0, false);
                }
            });
        }
        // (The rest of its tiles go to the GPU a frame at a time.)
        if more {
            g.paint_again_within(0.0);
        }
        self.paint_overlays(&layout, visible, o, g);
    }

    /// The text in view: each line for agents, what's found, what's
    /// selected (over the page's picture, where its text is).
    fn paint_text(&self, layout: &[Rect], visible: Rect, o: Point<Pixels>, g: &mut Painter) {
        let p = theme::palette();
        let zoom = self.zoom;
        let on_page = |pr: &Rect, r: [f32; 4]| Rect { x0: pr.x0 + r[0] * zoom, y0: pr.y0 + r[1] * zoom, x1: pr.x0 + r[2] * zoom, y1: pr.y0 + r[3] * zoom };
        let sel = self.text_sel.map(Self::ordered);
        let found = olo_kit::style::c(p.hue(olo_kit::palette::Hue::Yellow)).opacity(0.45);
        let selected = style::selection_over(&p, self.active);
        for (page, pr) in layout.iter().enumerate() {
            if !pr.intersects(&visible) {
                continue;
            }
            let Some(t) = self.texts.get(&page) else { continue };
            for line in &t.lines {
                let r = on_page(pr, line.rect);
                if r.intersects(&visible) {
                    agent::record(g, agent::Node::label(SharedString::from(line.text.clone()), r.on(o)));
                }
            }
            if let Some(f) = &self.find {
                for (k, m) in f.matches.iter().enumerate().filter(|(_, m)| m.0 == page) {
                    if f.current == Some(k) {
                        continue;
                    }
                    for r in t.boxes(m.1, m.2) {
                        g.paint_quad(olo_kit::fill(on_page(pr, r).on(o), found));
                    }
                }
            }
            if let Some((a, b)) = sel
                && (a.0..=b.0).contains(&page)
            {
                let from = if page == a.0 { a.1 } else { 0 };
                let to = if page == b.0 { b.1 } else { usize::MAX };
                for r in t.boxes(from, to) {
                    g.paint_quad(olo_kit::fill(on_page(pr, r).on(o), selected));
                }
            }
        }
    }

    /// Fields and marks over the pages in view, the stroke being drawn.
    fn paint_overlays(&self, layout: &[Rect], visible: Rect, o: Point<Pixels>, g: &mut Painter) {
        self.paint_text(layout, visible, o, g);
        let p = theme::palette();
        let zoom = self.zoom;
        for (fi, field) in self.model.fields.iter().enumerate() {
            for (wi, w) in field.widgets.iter().enumerate() {
                let Some(pr) = layout.get(w.page) else { continue };
                let r = to_screen(&self.geoms[w.page], zoom, (pr.x0, pr.y0), w.rect);
                if !r.intersects(&visible) {
                    continue;
                }
                let editing = self.editing == Some(Editing::Field(fi, wi));
                draw_field(g, &p, field, w, r.on(o), zoom, &self.font, editing, self.edits());
            }
        }
        for (i, mark) in self.model.marks.iter().enumerate() {
            let Some(pr) = layout.get(mark.page) else { continue };
            let r = to_screen(&self.geoms[mark.page], zoom, (pr.x0, pr.y0), mark.rect);
            if !r.expand(HANDLE).intersects(&visible) {
                continue;
            }
            if self.editing != Some(Editing::Mark(i)) {
                draw_mark(g, mark, r.on(o), zoom, &self.font);
            }
            if self.sel == Some(Sel::Mark(i)) {
                draw_selection(g, &p, r.on(o), self.editing != Some(Editing::Mark(i)));
            }
        }
        // The stroke so far.
        if let Some(Drag::Draw { page }) = self.drag
            && let Some(pr) = layout.get(page)
        {
            let geom = self.geoms[page];
            let pts: Vec<Point<Pixels>> = self
                .stroke
                .iter()
                .map(|u| {
                    let q = apply(&geom.transform, u[0], u[1]);
                    point(o.x + px(pr.x0 + q[0] * zoom), o.y + px(pr.y0 + q[1] * zoom))
                })
                .collect();
            for w in pts.windows(2) {
                g.paint_segment(w[0], w[1], px(1.5 * zoom), true, rgb(self.ink));
            }
        }
    }

    /// Where the editor goes (content points), and its padding.
    fn editor_rect(&self) -> Option<(Rect, bool)> {
        let layout = self.layout();
        match self.editing? {
            Editing::Field(fi, wi) => {
                let w = &self.model.fields[fi].widgets[wi];
                let pr = layout.get(w.page)?;
                let multiline = matches!(self.model.fields[fi].kind, FieldKind::Text { multiline: true, .. });
                Some((to_screen(&self.geoms[w.page], self.zoom, (pr.x0, pr.y0), w.rect), multiline))
            }
            Editing::Mark(i) => {
                let mark = &self.model.marks[i];
                let pr = layout.get(mark.page)?;
                let MarkKind::Text { size, .. } = mark.kind else { return None };
                let mut r = to_screen(&self.geoms[mark.page], self.zoom, (pr.x0, pr.y0), mark.rect);
                // Grow the box with the text as it is typed.
                let width = mark.rect[2] - mark.rect[0];
                let h = pdfdoc::text_mark_height(&self.buffer, size, width) * self.zoom;
                r.y1 = r.y0 + h.max(r.h());
                Some((r, true))
            }
        }
    }
}

impl View for PdfView {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.active = cx.is_window_active();
        self.look();
        // Fit modes follow the window size.
        if self.show {
            // The page turned to, and it fitted to the whole view.
            if let Some(page) = self.goto.take() {
                self.current_page = page;
            }
            let (pw, ph) = self.geoms.get(self.current_page).map_or((612.0, 792.0), |g| g.size);
            if self.view.width > 0.0 {
                self.zoom = (self.view.width / pw).min(self.view.height / ph).clamp(MIN_ZOOM, MAX_ZOOM);
            }
            if self.settle(cx.scale_factor()) {
                cx.emit(Changed);
            }
            self.sharpen_soon(cx);
            let sized = cx.listener(|v: &mut PdfView, b: &Bounds<Pixels>, cx| {
                let now = size(f32::from(b.size.width), f32::from(b.size.height));
                if now != v.shown {
                    v.shown = now;
                    cx.invalidate();
                }
            });
            // A click is the next page, a right click the one before.
            let turn = |by: isize| {
                cx.listener(move |v: &mut PdfView, _: &MouseDownEvent, cx| {
                    let to = if by < 0 { v.current_page.saturating_sub(1) } else { v.current_page + 1 };
                    v.go_to_page(to, cx);
                })
            };
            return div()
                .id("pdf-show")
                .size_full()
                .bg(olo_kit::black())
                .on_bounds_changed(sized)
                .child(cx.canvas(|v: &PdfView, g, b| v.paint(g, b)).size_full())
                .on_mouse_down(MouseButton::Left, turn(1))
                .on_mouse_down(MouseButton::Right, turn(-1))
                .on_scroll_wheel(cx.listener(|v: &mut PdfView, e: &ScrollWheelEvent, cx| v.wheel(e, cx)))
                .into_any_element();
        }
        if self.view.width > 0.0 {
            let inner_w = self.view.width - 2.0 * GAP - 4.0;
            let inner_h = self.view.height - 2.0 * GAP - 4.0;
            let (pw, ph) = self.geoms.get(self.current_page).map_or((612.0, 792.0), |g| g.size);
            match self.fit {
                Some(Fit::Width) => self.zoom = (inner_w / pw).clamp(MIN_ZOOM, MAX_ZOOM),
                Some(Fit::Page) => self.zoom = (inner_w / pw).min(inner_h / ph).clamp(MIN_ZOOM, MAX_ZOOM),
                None => {}
            }
        }
        // Scrolls asked for: a zoom about a point, a page, a range. (Once
        // the pages are laid out at the zoom they have now: how far it
        // scrolls changes with it.)
        if let Some((at, rel, old)) = self.anchor.take() {
            let k = self.zoom / old;
            let off = point((at.x * k - rel.x).max(0.0), (at.y * k - rel.y).max(0.0));
            self.scroll.set_offset_once_laid_out(cx, point(px(-off.x), px(-off.y)));
            self.offset = off;
        }
        let layout = self.layout();
        if let Some(page) = self.goto
            && let Some(r) = layout.get(page)
        {
            self.scroll.set_offset_once_laid_out(cx, point(px(-self.offset.x), px(-(r.y0 - GAP).max(0.0))));
        }
        if let Some((top, bottom)) = self.reveal.take() {
            self.goto = None;
            self.returning_page = None;
            let (y0, h) = (self.offset.y, self.view.height);
            let y = if top < y0 {
                top
            } else if bottom > y0 + h {
                bottom - h
            } else {
                y0
            };
            self.scroll.set_offset_once_laid_out(cx, point(px(-self.offset.x), px(-y.max(0.0))));
        }
        let content = self.content_size(&layout);
        let changed = self.settle(cx.scale_factor());
        self.goto = None;
        if changed {
            cx.emit(Changed);
        }
        self.sharpen_soon(cx);
        let pages = cx.canvas(|v: &PdfView, g, b| v.paint(g, b)).size_full();
        let mut body = div()
            .id("pdf-pages")
            .relative()
            .w(px(content.width))
            .h(px(content.height))
            .child(pages)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|v: &mut PdfView, e: &MouseDownEvent, cx| {
                    v.press(e, cx);
                    // A press that starts typing keeps the keyboard there
                    // (else the window's focus takes it back after us).
                    if v.editing.is_some() {
                        cx.prevent_default();
                    }
                }),
            )
            // (A drag's alone: the pointer's shapes over the pages are
            // the drawing's cursor areas, `cursors`.)
            .moves_matter_while_pressed()
            .on_mouse_move(cx.listener(|v: &mut PdfView, e: &MouseMoveEvent, cx| v.moved(e, cx)))
            .on_mouse_up(MouseButton::Left, cx.listener(|v: &mut PdfView, _: &MouseUpEvent, cx| v.released(cx)))
            .on_scroll_wheel(cx.listener(|v: &mut PdfView, e: &ScrollWheelEvent, cx| v.wheel(e, cx)))
            .on_pinch(cx.listener(|v: &mut PdfView, e: &olo_kit::PinchEvent, cx| v.pinch(e, cx)));
        // The field or text box being typed in, over it.
        if let (Some(editor), Some((r, multiline))) = (&self.editor, self.editor_rect()) {
            let p = theme::palette();
            let pad = if matches!(self.editing, Some(Editing::Mark(_))) { pdfdoc::TEXT_PAD * self.zoom } else { 2.0 * self.zoom };
            let frame = canvas(move |g, b| {
                g.paint_quad(olo_kit::fill(b, olo_kit::white()));
                let ring = Bounds::from_corners(b.origin - point(px(1.0), px(1.0)), b.bottom_right() + point(px(1.0), px(1.0)));
                style::frame_rect(g, ring, style::c(p.keyboard_navigation));
            })
            .absolute()
            .size_full();
            let opened = self.editors;
            let mut holder = div()
                .id(SharedString::from(format!("pdf-editor-{opened}")))
                .absolute()
                .left(px(r.x0))
                .top(px(r.y0))
                .w(px(r.w()))
                .h(px(r.h()))
                // Tab and ⇧Tab go from field to field, Escape ends the
                // typing: taken on their way to the field.
                .capture_key_down(cx.listener(|v: &mut PdfView, e: &KeyDownEvent, cx| {
                    let m = &e.keystroke.modifiers;
                    if m.control || m.alt || m.platform {
                        return;
                    }
                    match e.keystroke.key.as_str() {
                        "tab" => v.next_field(m.shift, cx),
                        "escape" if !m.shift => v.end_editing(cx),
                        _ => return,
                    }
                    cx.stop_propagation();
                }))
                // The keyboard gone from the field ends the typing too.
                .on_focus_changed(cx.listener(move |v: &mut PdfView, has: &bool, cx| {
                    if !*has && v.editors == opened {
                        v.end_editing(cx);
                    }
                }))
                .on_mouse_down(MouseButton::Left, |_, cx| {
                    cx.prevent_default();
                    cx.stop_propagation();
                })
                .child(frame);
            let inner = div().absolute().left(px(pad)).right(px(pad)).top(px(if multiline { pad } else { 0.0 })).bottom(px(if multiline { pad } else { 0.0 })).flex().items_center().child(editor);
            holder = holder.child(if multiline { inner.items_start() } else { inner });
            body = body.child(holder);
        }
        // A right-click: the text's commands.
        body = body.on_mouse_down(
            MouseButton::Right,
            cx.listener(|v: &mut PdfView, e: &MouseDownEvent, cx| {
                let mut menu = Menu::new("Text");
                if v.has_text_selection() {
                    menu = menu.item("Copy", "copy").separator();
                }
                menu = menu.item("Select All", "select-all").item("Find…", "find");
                let me = cx.view_ref();
                olo_kit::menu::context_menu(cx, menu, e.position, move |cmd, cx| {
                    let cmd = cmd.to_owned();
                    me.update(cx, move |v, cx| match cmd.as_str() {
                        "copy" => v.copy(cx),
                        "select-all" => v.select_all(cx),
                        "find" => v.open_find(cx),
                        _ => {}
                    })
                });
            }),
        );
        let p = theme::palette();
        // (Scrolled: the pages near the view are asked for, and the tool
        // bar's page told. Sized: the fit follows, in the same turn.)
        let scroll = ScrollView::new(&self.scroll)
            .horizontal(true)
            .border(false)
            .background(p.panel_background)
            .on_scroll(cx.listener(|v: &mut PdfView, _: &Point<Pixels>, cx| {
                if v.settle(cx.scale_factor()) {
                    cx.emit(Changed);
                }
                // (A page scrolled in may be one rendered for a zoom
                // close to this one.)
                v.sharpen_soon(cx);
            }))
            .child(body);
        let bar = self.find.as_ref().map(|f| self.find_bar(f, cx));
        let sized = cx.listener(|v: &mut PdfView, b: &Bounds<Pixels>, cx| {
            // Recalculate the offset with the restored view's width.
            if let Some((page, _)) = v.returning_page.take_if(|(_, old)| *old != cx.viewport_size()) {
                v.current_page = page;
                v.goto = Some(page);
                cx.invalidate();
            } else if (f32::from(b.size.width), f32::from(b.size.height)) != (v.view.width, v.view.height) {
                cx.invalidate();
            }
        });
        div().size_full().flex().flex_col().children(bar).child(div().flex_1().min_h(px(0.0)).on_bounds_changed(sized).child(scroll)).into_any_element()
    }
}

impl PdfView {
    /// Find's bar over the pages: the field, how many it found (or that
    /// it's still reading pages), Previous, Next and Close.
    fn find_bar(&self, f: &Find, cx: &mut Cx<Self>) -> Element {
        // At the kit bar's compact size the buttons stay, the count
        // gives way whole, and the field still has room for its hint.
        let compact = cx.viewport_size().width < px(olo_kit::widgets::find_bar::MIN_WIDTH);
        let hint = if compact { "Find" } else { "Find in document" };
        f.field.update(cx, |field, cx| field.set_hint(hint, cx));
        let said = if compact {
            String::new()
        } else {
            let reading = self.texts.len() < self.geoms.len();
            let looking = reading.then(|| olo_kit::tr!("{} of {} pages", self.texts.len(), self.geoms.len()));
            olo_kit::widgets::find_said(&f.query, f.matches.len(), f.current, looking)
        };
        let step = cx.listener(|v: &mut PdfView, back: &bool, cx| v.find_step(*back, cx));
        let close = cx.listener(|v: &mut PdfView, _: &(), cx| v.close_find(cx));
        olo_kit::widgets::find_bar(cx, &f.field, said, !f.matches.is_empty(), step, close)
    }
}

/// A user-space rect on screen (axis-aligned, any page rotation), in
/// content points from the page's top left at `page_min`.
fn to_screen(g: &PageGeom, zoom: f32, page_min: (f32, f32), r: PdfRect) -> Rect {
    let corners = [[r[0], r[1]], [r[2], r[1]], [r[0], r[3]], [r[2], r[3]]].map(|[x, y]| apply(&g.transform, x, y));
    let x0 = corners.iter().map(|p| p[0]).fold(f32::MAX, f32::min);
    let x1 = corners.iter().map(|p| p[0]).fold(f32::MIN, f32::max);
    let y0 = corners.iter().map(|p| p[1]).fold(f32::MAX, f32::min);
    let y1 = corners.iter().map(|p| p[1]).fold(f32::MIN, f32::max);
    Rect { x0: x0 * zoom + page_min.0, y0: y0 * zoom + page_min.1, x1: x1 * zoom + page_min.0, y1: y1 * zoom + page_min.1 }
}

/// Font size of a field's text on screen.
fn field_size(field: &Field, w: &pdfdoc::Widget, zoom: f32) -> f32 {
    pdfdoc::field_font_size(field, w.rect, &pdfdoc::display_text(field)) * zoom
}

/// Text in the PDF face, its left at `x`, on `baseline`.
fn pdf_text(g: &mut Painter, x: Pixels, baseline: Pixels, align: Align, text: &str, size: f32, font: &Font, color: Hsla) -> Bounds<Pixels> {
    style::label_on_baseline(g, x, baseline, align, text.to_owned(), size.max(1.0), font.clone(), color)
}

/// A field as the saved file will show it, with a tint marking it
/// fillable.
#[allow(clippy::too_many_arguments)]
fn draw_field(g: &mut Painter, p: &olo_kit::palette::Palette, field: &Field, w: &pdfdoc::Widget, r: Bounds<Pixels>, zoom: f32, font: &Font, editing: bool, editable: bool) {
    if let Some(bg) = w.background {
        g.paint_quad(olo_kit::fill(r, rgb(bg)));
    }
    if editable && !field.read_only && !editing {
        // Fields to fill in, tinted in the focus colour (on the page,
        // which is paper white whatever the look).
        g.paint_quad(olo_kit::fill(r, style::c(p.keyboard_navigation).opacity(34.0 / 255.0)));
    }
    if let Some(bc) = w.border {
        let t = px(zoom.max(1.0));
        let inner = Bounds::from_corners(r.origin + point(px(0.5 * zoom), px(0.5 * zoom)), r.bottom_right() - point(px(0.5 * zoom), px(0.5 * zoom)));
        g.paint_quad(olo_kit::outline(inner, rgb(bc), olo_kit::BorderStyle::Solid).border_widths(t));
    }
    // What agents read it as: a check box or radio button is on when
    // the field's state is this widget's.
    let on = matches!(&field.value, Value::State(Some(s)) if w.on.as_deref() == Some(s.as_str()));
    let (role, value, checked) = match &field.kind {
        FieldKind::Check => ("CheckBox", None, Some(on)),
        FieldKind::Radio => ("RadioButton", w.on.clone(), Some(on)),
        FieldKind::Choice { combo: true, .. } => ("ComboBox", Some(pdfdoc::display_text(field)), None),
        FieldKind::Choice { .. } => ("ListBox", Some(pdfdoc::display_text(field)), None),
        FieldKind::Text { .. } => ("TextInput", Some(pdfdoc::display_text(field)), None),
    };
    // (While it's being typed in, its editor is what agents read.)
    if editing {
        return;
    }
    let usable = editable && !field.read_only;
    agent::record(g, agent::Node { role, name: Some(field.name.clone().into()), value: value.map(Into::into), bounds: r, enabled: usable, clickable: usable, checked, ..Default::default() });
    let color = rgb(field.color);
    let (rw, rh) = (f32::from(r.size.width), f32::from(r.size.height));
    match (&field.kind, &field.value) {
        (FieldKind::Check, Value::State(Some(s))) if w.on.as_deref() == Some(s.as_str()) => {
            let side = rw.min(rh);
            let c = r.center();
            let at = |x: f32, y: f32| point(c.x - px(side / 2.0) + px(x * side), c.y - px(side / 2.0) + px((1.0 - y) * side));
            let t = px((side * 0.12).max(1.0));
            g.paint_segment(at(0.2, 0.52), at(0.42, 0.28), t, true, color);
            g.paint_segment(at(0.42, 0.28), at(0.8, 0.76), t, true, color);
        }
        (FieldKind::Radio, Value::State(Some(s))) if w.on.as_deref() == Some(s.as_str()) => {
            g.paint_sector(r.center(), px(0.0), px(rw.min(rh) * 0.25), 0.0, std::f32::consts::TAU, color);
        }
        (FieldKind::Check | FieldKind::Radio, _) => {}
        (FieldKind::Choice { combo: false, options, .. }, Value::Text(v)) => {
            let size = field_size(field, w, zoom);
            let lead = size * 1.15;
            for (k, (export, label)) in options.iter().enumerate() {
                let top = f32::from(r.top()) + 1.0 + k as f32 * lead;
                if top + lead > f32::from(r.bottom()) + 0.5 {
                    break;
                }
                let row = Bounds::new(point(r.left() + px(1.0), px(top)), size_px(rw - 2.0, lead));
                if export == v {
                    g.paint_quad(olo_kit::fill(row, olo_kit::rgb(0x99c1da)));
                }
                let baseline = style::baseline_at(g, row.center().y, size);
                pdf_text(g, row.left() + px(2.0 * zoom), baseline, Align::Left, label, size, font, color);
            }
        }
        _ => {
            let text = pdfdoc::display_text(field);
            let size = field_size(field, w, zoom);
            let pt = size / zoom;
            let (x, align) = match field.align {
                1 => (r.center().x, Align::Center),
                2 => (r.right() - px(2.0 * zoom), Align::Right),
                _ => (r.left() + px(2.0 * zoom), Align::Left),
            };
            g.with_content_mask(Some(olo_kit::ContentMask { bounds: r }), |g| match field.kind {
                FieldKind::Text { multiline: true, .. } => {
                    let width = w.rect[2] - w.rect[0];
                    for (k, line) in pdfdoc::wrap(&text, pt, width - 4.0).iter().enumerate() {
                        let baseline = r.top() + px((2.0 + pt * 0.93 + k as f32 * pt * 1.15) * zoom);
                        pdf_text(g, x, baseline, align, line, size, font, color);
                    }
                }
                FieldKind::Text { comb: true, max_len: Some(n), .. } if n > 0 => {
                    let cell = rw / n as f32;
                    let baseline = style::baseline_at(g, r.center().y, size);
                    for (k, ch) in text.chars().take(n).enumerate() {
                        pdf_text(g, r.left() + px(cell * k as f32 + cell / 2.0), baseline, Align::Center, &ch.to_string(), size, font, color);
                    }
                }
                _ => {
                    let baseline = style::baseline_at(g, r.center().y, size);
                    pdf_text(g, x, baseline, align, &text, size, font, color);
                }
            });
            if matches!(field.kind, FieldKind::Choice { combo: true, .. }) && editable {
                // The pop-up arrow.
                let a = rh.min(14.0 * zoom) * 0.3;
                let (cx_, cy) = (r.right() - px(a * 2.0), r.center().y);
                let mut path = PathBuilder::fill();
                path.move_to(point(cx_ - px(a), cy - px(a / 2.0)));
                path.line_to(point(cx_ + px(a), cy - px(a / 2.0)));
                path.line_to(point(cx_, cy + px(a / 2.0)));
                path.close();
                if let Ok(path) = path.build() {
                    g.paint_path(path, olo_kit::rgb(0x5a5a5a));
                }
            }
        }
    }
}

fn size_px(w: f32, h: f32) -> Size<Pixels> {
    size(px(w), px(h))
}

fn draw_mark(g: &mut Painter, mark: &Mark, r: Bounds<Pixels>, zoom: f32, font: &Font) {
    let color = rgb(mark.color);
    match &mark.kind {
        MarkKind::Text { text, size } => {
            let width = mark.rect[2] - mark.rect[0];
            for (k, line) in pdfdoc::wrap(text, *size, width - 2.0 * pdfdoc::TEXT_PAD).iter().enumerate() {
                let top = r.top() + px((pdfdoc::TEXT_PAD + k as f32 * size * 1.15) * zoom);
                pdf_text(g, r.left() + px(pdfdoc::TEXT_PAD * zoom), top + px(size * zoom * 0.905), Align::Left, line, size * zoom, font, color);
            }
            agent::record(
                g,
                agent::Node { role: "TextInput", name: Some(olo_kit::words::tr("Text Box").into()), value: Some(text.clone().into()), bounds: r, enabled: true, clickable: true, ..Default::default() },
            );
        }
        MarkKind::Ink { strokes, width, signature } => {
            let sw = px(width * zoom);
            let (rw, rh) = (r.size.width, r.size.height);
            for s in strokes {
                let pts: Vec<Point<Pixels>> = s.iter().map(|p| point(r.left() + rw * p[0], r.bottom() - rh * p[1])).collect();
                if pts.len() == 1 {
                    g.paint_sector(pts[0], px(0.0), sw / 2.0, 0.0, std::f32::consts::TAU, color);
                    continue;
                }
                for w in pts.windows(2) {
                    g.paint_segment(w[0], w[1], sw, true, color);
                }
            }
            let name = if *signature { "Signature" } else { "Drawing" };
            agent::record(g, agent::Node { role: "Image", name: Some(name.into()), bounds: r, enabled: true, clickable: true, ..Default::default() });
        }
    }
}

/// A dotted frame with corner handles, in the focus colour.
fn draw_selection(g: &mut Painter, p: &olo_kit::palette::Palette, r: Bounds<Pixels>, handles: bool) {
    let blue = style::c(p.keyboard_navigation);
    let r = Bounds::from_corners(r.origin - point(px(2.0), px(2.0)), r.bottom_right() + point(px(2.0), px(2.0)));
    let t = style::hairline(g);
    let dash = |g: &mut Painter, horizontal: bool, at: Pixels, from: Pixels, to: Pixels| {
        let mut x = from;
        while x < to {
            let e = (x + px(3.0)).min(to);
            let b = if horizontal { Bounds::from_corners(point(x, at), point(e, at + t)) } else { Bounds::from_corners(point(at, x), point(at + t, e)) };
            g.paint_quad(olo_kit::fill(b, blue));
            x += px(5.0);
        }
    };
    dash(g, true, r.top(), r.left(), r.right());
    dash(g, true, r.bottom() - t, r.left(), r.right());
    dash(g, false, r.left(), r.top(), r.bottom());
    dash(g, false, r.right() - t, r.top(), r.bottom());
    if handles {
        for c in [r.origin, point(r.right(), r.top()), r.bottom_right(), point(r.left(), r.bottom())] {
            let h = style::snap_centred(g, c, HANDLE, HANDLE);
            g.paint_quad(olo_kit::fill(h, olo_kit::white()));
            style::frame_rect(g, h, blue);
        }
    }
}

/// The pages' places when one is shown at a time (`PdfView::set_show`):
/// page `now` in the middle of a view of `view`; the one before just
/// above the view and the one after just below, out of sight but near,
/// so they're rendered by the time they're turned to; the rest far off
/// (and so let go).
fn show_layout(geoms: &[PageGeom], zoom: f32, view: Size<f32>, now: usize) -> Vec<Rect> {
    geoms
        .iter()
        .enumerate()
        .map(|(i, g)| {
            let (w, h) = ((g.size.0 * zoom).round(), (g.size.1 * zoom).round());
            let x = ((view.width - w) / 2.0).round();
            let y = match i {
                i if i == now => ((view.height - h) / 2.0).round(),
                i if i + 1 == now => -h - 1.0,
                i if i == now + 1 => view.height + 1.0,
                i if i < now => -1.0e6,
                _ => 1.0e6,
            };
            Rect { x0: x, y0: y, x1: x + w, y1: y + h }
        })
        .collect()
}

/// Whether a page wants a render for exactly `want` (pixels a point):
/// its picture (`have`: the scale it was rendered at, the size cap
/// counted) isn't for it, none is asked for at it (`asked`), and one
/// would look different (a picture already at the size cap, `max_scale`,
/// with more wanted, wouldn't).
fn wants_exact(have: Option<f32>, asked: Option<f32>, want: f32, max_scale: f32) -> bool {
    let exact = |s: Option<f32>| s.is_some_and(|s| (s / want - 1.0).abs() < 1e-4);
    let capped = have.is_some_and(|h| h >= max_scale * 0.99) && want > max_scale;
    !exact(have) && !exact(asked) && !capped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exporting_the_field_being_typed_does_not_ask_twice_before_moving_on() {
        use crate::{
            After, Content, Purpose,
            key_tests::{answer_alert, open, picture_fixture, shown_document},
        };
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::new("viewer-export-typing-");
        let path = dir.path().join("Typing.pdf");
        std::fs::write(&path, pdfdoc::tests::sample_form()).unwrap();
        let next = dir.path().join("Picture.png");
        picture_fixture(&next);
        let export = dir.path().join("Copy.pdf");
        let to = export.clone();
        let window = open(path, false);
        olo_kit::lint::until_drawn(&window, "the form", |d, cx| matches!(&d.content, Content::Pdf(pdf) if pdf.read(cx).loaded()));
        window.update(move |d, cx| {
            let Content::Pdf(pdf) = &d.content else { panic!("expected a PDF") };
            pdf.update(cx, |pdf, cx| {
                pdf.start_field(0, 0, cx);
                pdf.buffer = "June".into();
            });
            d.leave(After::Open(next), cx);
            d.chosen(Purpose::Export, to, After::Nothing, cx);
        });
        olo_kit::lint::until_drawn(&window, "the export", |d, _| !d.writes_pending());
        assert!(export.is_file());
        assert_eq!(answer_alert("Save changes to “Typing.pdf” before moving on?", "Don’t Save"), 1);
        let shown = shown_document(&window);
        window.close();
        assert_eq!(shown, ("Picture.png".into(), false));
    }

    #[test]
    fn viewer_keeps_pdf_typing_during_save() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("typing.pdf");
        std::fs::write(&path, pdfdoc::tests::sample_form()).unwrap();
        let (events, replies) = std::sync::mpsc::channel();
        let work = crate::pdfwork::start(path.clone(), move |event| {
            let _ = events.send(event);
        });
        let guard = std::time::Duration::from_secs(30);
        assert!(matches!(replies.recv_timeout(guard).unwrap(), Event::Found(_)));
        let opened = replies.recv_timeout(guard).unwrap();
        assert!(matches!(&opened, Event::Opened { editable: true, .. }));
        let view = olo_kit::open_window(olo_kit::WindowOptions::new("PDF typing", 560.0, 630.0), move |cx| {
            let mut view = PdfView::new(work);
            view.event(opened, cx);
            view
        });
        let save_to = path.clone();
        view.update(move |v, cx| {
            v.add_mark(0, [72.0, 500.0, 272.0, 520.0], MarkKind::Text { text: "Before".into(), size: 12.0 });
            v.start_field(0, 0, cx);
            v.buffer = "First".into();
            let model = v.edits_to_save(cx);
            v.start_field(0, 0, cx);
            v.buffer = "Second".into();
            v.save_snapshot(save_to, model, false).unwrap();
            v.model.marks[0].kind = MarkKind::Text { text: "After".into(), size: 12.0 };
        });
        let saved = || {
            let until = std::time::Instant::now() + guard;
            loop {
                match replies.recv_timeout(until.saturating_duration_since(std::time::Instant::now())).expect("PDF save reply") {
                    event @ Event::Saved { .. } => break event,
                    Event::SaveFailed { reason, .. } | Event::Failed(reason) => panic!("PDF save failed: {reason}"),
                    _ => {}
                }
            }
        };
        let first = saved();
        let first_bytes = std::fs::read(&path).unwrap();
        let first_doc = lopdf::Document::load_mem(&first_bytes).unwrap();
        assert_eq!(pdfdoc::read_model(&first_doc).fields[0].value, Value::Text("First".into()));
        let (observed, actual) = std::sync::mpsc::channel();
        let save_to = path.clone();
        view.update(move |v, cx| {
            v.event(first, cx);
            observed.send((v.dirty(), v.buffer.clone())).unwrap();
            let model = v.edits_to_save(cx);
            v.save_snapshot(save_to, model, false).unwrap();
        });
        assert_eq!(actual.recv_timeout(guard).unwrap(), (true, "Second".into()), "the later field edit remains in the editor");
        let second = saved();
        let second_bytes = std::fs::read(&path).unwrap();
        assert!(second_bytes.starts_with(&first_bytes));
        let second_doc = lopdf::Document::load_mem(&second_bytes).unwrap();
        let second_model = pdfdoc::read_model(&second_doc);
        assert_eq!(second_model.fields[0].value, Value::Text("Second".into()));
        assert_eq!(second_model.marks.len(), 1);
        assert_eq!(second_model.marks[0].id, pdfdoc::read_model(&first_doc).marks[0].id);
        assert_eq!(second_model.marks[0].kind, MarkKind::Text { text: "After".into(), size: 12.0 });
        view.update(move |v, cx| {
            v.event(second, cx);
        });
        view.close();
    }

    /// Shown a page at a time: the current page is in the middle of the
    /// view and the only one in sight; its neighbours are within a
    /// view's height of it (rendered ahead), the others far.
    #[test]
    fn a_page_shown_by_itself_is_alone_in_the_middle() {
        let page = |w: f32, h: f32| PageGeom { size: (w, h), transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0] };
        let geoms = [page(1920.0, 1080.0), page(1920.0, 1080.0), page(1080.0, 1920.0), page(1920.0, 1080.0), page(1920.0, 1080.0)];
        let view = size(1280.0, 800.0);
        let now = 2;
        // (Fitted to the view: the tall page by its height.)
        let zoom = (view.width / geoms[now].size.0).min(view.height / geoms[now].size.1);
        let l = super::show_layout(&geoms, zoom, view, now);
        let seen = Rect { x0: 0.0, y0: 0.0, x1: view.width, y1: view.height };
        let near = Rect { x0: 0.0, y0: -view.height, x1: view.width, y1: 2.0 * view.height };
        assert_eq!((l[now].x0, l[now].y0, l[now].w(), l[now].h()), (415.0, 0.0, 450.0, 800.0));
        assert_eq!((0..5).filter(|i| l[*i].intersects(&seen)).collect::<Vec<_>>(), [now]);
        assert_eq!((0..5).filter(|i| l[*i].intersects(&near)).collect::<Vec<_>>(), [1, 2, 3]);
        // The first page: nothing before it.
        let l = super::show_layout(&geoms, 0.5, view, 0);
        assert_eq!((0..5).filter(|i| l[*i].intersects(&near)).collect::<Vec<_>>(), [0, 1]);
    }

    #[test]
    fn a_finger_sweep_turns_one_page_even_when_it_glides() {
        use olo_kit::{
            ScrollKind::{Fingers, Glide},
            TouchPhase::{Ended, Moved, Started},
        };

        let _lint = olo_kit::lint::Lint::new();
        for count in [4, 2] {
            let (tx, _worker) = std::sync::mpsc::channel();
            let page = PageGeom { size: (480.0, 720.0), transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0] };
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("PDF", 400.0, 600.0), move |cx| {
                let mut v = PdfView::new(tx);
                v.event(Event::Opened { geoms: vec![page; count], model: Model::default(), editable: false, source: None }, cx);
                v.set_show(true, cx);
                v
            });
            let expect = |name: &str| {
                olo_kit::lint::settle(&window);
                let page = olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "Page" && !n.offscreen && n.y <= 300.0 && n.y + n.height > 300.0).unwrap();
                assert_eq!(page.name.as_deref(), Some(name));
            };
            let scroll = |events: &[(olo_kit::ScrollKind, olo_kit::TouchPhase, f32)]| {
                let events = events.to_vec();
                window.update(move |v, cx| {
                    for (kind, touch_phase, dy) in events {
                        let event = ScrollWheelEvent { kind, touch_phase, delta: ScrollDelta::Pixels(point(px(0.), px(dy))), ..Default::default() };
                        v.wheel(&event, cx);
                    }
                });
            };
            expect("Page 1");
            scroll(&[(Fingers, Ended, 0.0), (Fingers, Started, -4.0), (Fingers, Ended, 0.0)]);
            expect("Page 1");
            scroll(&[(Fingers, Started, -5.0), (Fingers, Moved, -5.0), (Fingers, Moved, -40.0), (Fingers, Ended, 0.0)]);
            expect("Page 2");
            scroll(&[(Glide, Started, -30.0), (Glide, Moved, -30.0), (Glide, Ended, 0.0)]);
            expect("Page 2");
            // Two distinct flicks can reach the window before its next frame.
            for (dy, target) in [(-16.0, if count == 4 { "Page 4" } else { "Page 2" }), (16.0, if count == 4 { "Page 2" } else { "Page 1" })] {
                scroll(&[(Fingers, Started, dy), (Fingers, Ended, 0.0), (Fingers, Started, dy), (Fingers, Ended, 0.0)]);
                expect(target);
            }
            window.close();
        }
    }

    #[test]
    fn leaving_full_screen_reuses_the_rendered_page_while_the_scroll_moves() {
        let _lint = olo_kit::lint::Lint::new();
        let (tx, worker) = std::sync::mpsc::channel();
        // The third page fits the window at actual size. The first two
        // put it well outside the original scroll position's cache.
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("PDF", 400.0, 300.0), move |cx| {
            let mut v = PdfView::new(tx);
            let page = |height| PageGeom { size: (400.0, height), transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0] };
            v.event(Event::Opened { geoms: vec![page(900.0), page(900.0), page(300.0)], model: Model::default(), editable: false, source: None }, cx);
            v.set_zoom(1.0, None, cx);
            v
        });
        olo_kit::lint::settle(&window);
        window.update(|v, cx| {
            v.set_show(true, cx);
            v.go_to_page(2, cx);
        });
        olo_kit::lint::settle(&window);
        let scale = worker
            .try_iter()
            .filter_map(|r| match r {
                Request::Render { page: 2, scale } => Some(scale),
                _ => None,
            })
            .last()
            .expect("request for page three");
        window.update(move |v, cx| {
            let (w, h) = ((400.0 * scale).round() as u32, (300.0 * scale).round() as u32);
            let pixels = image::RgbaImage::from_pixel(w, h, image::Rgba([44, 80, 140, 255]));
            let image = Arc::new(olo_kit::RenderImage::new([image::Frame::new(pixels)]));
            v.event(Event::Page { page: 2, scale, size: (w, h), tiles: vec![Tile { x: 0, y: 0, w, h, image }] }, cx);
        });
        olo_kit::lint::settle(&window);
        window.update(|v, cx| v.set_show(false, cx));
        olo_kit::lint::settle(&window);
        let center = olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "Page" && !n.offscreen && n.y <= 150.0 && n.y + n.height > 150.0).unwrap();
        assert_eq!(center.name.as_deref(), Some("Page 3"));
        assert!(!worker.try_iter().any(|r| matches!(r, Request::Render { page: 2, .. })), "the worker had already supplied page three at this zoom");
        window.close();
    }

    #[test]
    fn leaving_presentation_keeps_the_page_when_fit_width_changes() {
        let _lint = olo_kit::lint::Lint::new();
        let (tx, _worker) = std::sync::mpsc::channel();
        let page = PageGeom { size: (480.0, 720.0), transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0] };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("PDF", 846.0, 534.0), move |cx| {
            let mut v = PdfView::new(tx);
            v.event(Event::Opened { geoms: vec![page; 2], model: Model::default(), editable: false, source: None }, cx);
            v
        });
        let page_at_center = || {
            olo_kit::lint::settle(&window);
            olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "Page" && !n.offscreen && n.y <= 267.0 && n.y + n.height > 267.0).unwrap().name
        };
        assert_eq!(page_at_center().as_deref(), Some("Page 1"));
        window.update(|v, cx| {
            cx.resize_window(size(px(356.0), px(534.0)));
            v.set_show(true, cx);
        });
        olo_kit::lint::settle(&window);
        window.update(|v, cx| v.go_to_page(1, cx));
        assert_eq!(page_at_center().as_deref(), Some("Page 2"));
        window.update(|v, cx| {
            cx.resize_window(size(px(846.0), px(534.0)));
            v.set_show(false, cx);
        });
        assert_eq!(page_at_center().as_deref(), Some("Page 2"));
        window.close();
    }

    /// A page is rendered again for exactly the zoom it's shown at once
    /// that stands still: one rendered for a zoom a third of a percent
    /// off (shown stretched, and left so before), one never rendered;
    /// not one that is for it, or asked for at it, or already at the
    /// size cap with more wanted.
    #[test]
    fn a_page_is_rendered_again_for_exactly_its_zoom() {
        let want = 0.518_92;
        assert!(super::wants_exact(Some(0.517_2), Some(0.517_2), want, 1.5625));
        assert!(super::wants_exact(None, None, want, 1.5625));
        assert!(!super::wants_exact(Some(want), Some(0.517_2), want, 1.5625));
        assert!(!super::wants_exact(Some(0.517_2), Some(want), want, 1.5625));
        // Past the cap (a 3840-point page at 200% on a 2× display wants
        // 4 pixels a point; 6000 pixels is 1.5625): the capped picture
        // is all there is to have.
        assert!(!super::wants_exact(Some(1.5625), Some(4.0), 4.0, 1.5625));
        assert!(super::wants_exact(Some(1.2), Some(1.2), 4.0, 1.5625));
    }

    /// An arrow's step at a PDF's foot draws nothing, and one in its
    /// middle moves it. (Each step drew the view again, at the foot too:
    /// a frame's work for every press that moved nothing.) Its pages are
    /// never rendered here, so no frame comes of a page arriving.
    #[test]
    fn a_step_at_the_foot_draws_nothing() {
        let _lint = olo_kit::lint::Lint::new();
        let (tx, worker) = std::sync::mpsc::channel();
        let page = PageGeom { size: (300.0, 400.0), transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0] };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("PDF", 480.0, 320.0), move |cx| {
            let mut v = PdfView::new(tx);
            v.event(Event::Opened { geoms: vec![page; 3], model: Model::default(), editable: false, source: None }, cx);
            v
        });
        olo_kit::lint::settle(&window);
        // The frames drawn for a step down, after `steps` steps and what
        // they drew.
        let frames = |steps: usize| {
            window.update(move |v, cx| (0..steps).for_each(|_| v.scroll_step(false, true, cx)));
            olo_kit::lint::settle(&window);
            let at = olo_kit::lint::drawn(&window, |cx| cx.commit_count());
            window.update(|v, cx| v.scroll_step(false, true, cx));
            olo_kit::lint::drawn(&window, |cx| cx.commit_count()) - at
        };
        let middle = frames(1);
        let foot = frames(500);
        window.close();
        drop(worker);
        assert!(middle > 0, "a step in the middle of three pages");
        assert_eq!(foot, 0, "a step at the foot of three pages");
    }

    #[test]
    fn affine_round_trip() {
        let t = [0.0, 1.0, -1.0, 0.0, 792.0, 0.0];
        let inv = invert(&t);
        let p = apply(&t, 100.0, 200.0);
        let q = apply(&inv, p[0], p[1]);
        assert!((q[0] - 100.0).abs() < 1e-3 && (q[1] - 200.0).abs() < 1e-3);
    }
}
