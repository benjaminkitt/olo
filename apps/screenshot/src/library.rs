//! The recordings (`olo-screenshot --library`; Screenshot's Record ▸
//! Recordings…, Deskbar's recording menu): every screen recording in the
//! recordings folder ("Screen Recording …" in Videos, their edited copies
//! too), as CleanShot X's capture history. A list (the kit's
//! BColumnListView) of each one's picture, name, length, size and date,
//! newest first (a header click sorts), found by name as it's typed; and
//! Play (the Viewer), Edit (the Viewer's editor), Show in Tracker,
//! Rename… and Delete (to the Trash). A double click plays. What each is
//! (its length and pixels, `olo_preview::video::probe`) and its picture
//! (`picture_at`, a tenth in) are made on a worker as they're needed and
//! kept; the folder is followed (inotify), so a new recording, a rename
//! or a deletion elsewhere shows at once. ⌘Z undoes a Delete (put back
//! from the Trash) or a Rename…, ⇧⌘Z redoes it. `olo-screenshot --recordings`
//! prints the same list as JSON, for agents.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::SystemTime,
};

use olo_kit::app_kit::Messenger;
use olo_kit::{
    Bounds, Child, ClickEvent, Corners, Cx, Element, InteractiveElement as _, KeyDownEvent, ParentElement as _, RenderImage, Styled as _, View, WindowOptions, div, instance, metrics as m, point, px,
    size, style, theme,
    undo::{History, Purpose},
    widgets::{Button, Column, ColumnListView, ListModel, StringView, TextControl, TextField, TextFieldEvent, button_width, text_field},
};
use olo_protocol::notifications::FileId;

const APP_ID: &str = "olo.screenshot-library";
/// Check for an upgrade and start work under the same lock. Otherwise
/// an upgrade could see no transfer just before a recording moves aside.
struct Activity {
    transferring: bool,
    upgrading: bool,
}

fn activity() -> MutexGuard<'static, Activity> {
    static ACTIVE: Mutex<Activity> = Mutex::new(Activity { transferring: false, upgrading: false });
    ACTIVE.lock().unwrap_or_else(|e| e.into_inner())
}

type RenameReply = Messenger<Result<(), String>>;

/// A row's picture (points), and the row.
const PICTURE: (f32, f32) = (64.0, 40.0);
const ROW_H: f32 = 48.0;

/// One recording.
#[derive(Clone, Debug)]
struct Recording {
    path: PathBuf,
    id: FileId,
    name: String,
    bytes: u64,
    modified: SystemTime,
    /// Its length and pixels, once read.
    seconds: Option<f64>,
    pixels: Option<(u32, u32)>,
    /// A failed read counts too. Retry when the file or the scale changes.
    preview: Option<(f32, Option<Arc<RenderImage>>)>,
}

impl Recording {
    fn same_file(&self, other: &Recording) -> bool {
        self.id == other.id && self.bytes == other.bytes && self.modified == other.modified
    }
}

enum Msg {
    /// The folder's recordings, as listed now.
    Listed(Vec<Recording>),
    /// The next few recordings with their lengths, sizes and previews.
    Read(Vec<Recording>),
    /// The folder changed.
    Changed,
    /// The dialog waits for the result while the Library does the work.
    Rename {
        from: PathBuf,
        to: PathBuf,
        id: FileId,
        reply: RenameReply,
    },
    Turned {
        purpose: Purpose,
        name: String,
        done: Result<Change, (Change, String)>,
        reply: Option<RenameReply>,
    },
}

/// Where recordings go (the Videos folder).
pub fn folder() -> PathBuf {
    olo_xdg::user_dir("VIDEOS").unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Videos"))
}

fn recording_name(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("mp4") || e.eq_ignore_ascii_case("gif"))
}

/// The recordings in `dir`: MP4s and GIFs Olo made (its mark in them,
/// `olo_video::made_by_olo`: renamed, they're still known), and those
/// named as it names them ("Screen Recording …", made before the mark).
fn list(dir: &Path) -> Vec<Recording> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<Recording> = rd
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if !recording_name(&path) {
                return None;
            }
            let md = e.metadata().ok().filter(|m| m.is_file())?;
            let name = e.file_name().to_string_lossy().into_owned();
            if !(name.starts_with("Screen Recording") || olo_video::made_by_olo(&path)) {
                return None;
            }
            let id = FileId::of_meta(&md);
            Some(Recording { path, id, name, bytes: md.len(), modified: md.modified().unwrap_or(SystemTime::UNIX_EPOCH), seconds: None, pixels: None, preview: None })
        })
        .collect();
    out.sort_by(|a, b| b.modified.cmp(&a.modified));
    out
}

/// `m:ss` (or `h:mm:ss`).
fn length(seconds: f64) -> String {
    let s = seconds.round() as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

fn bytes(n: u64) -> String {
    match n {
        n if n >= 1 << 30 => format!("{:.1} GB", n as f64 / f64::from(1u32 << 30)),
        n if n >= 1 << 20 => format!("{:.1} MB", n as f64 / f64::from(1u32 << 20)),
        n if n >= 1 << 10 => format!("{} KB", n >> 10),
        n => olo_kit::words::count(n, "1 byte", "{n} bytes"),
    }
}

/// When, as the person reads it ("6 Nov 2026, 14:23").
fn when(t: SystemTime) -> String {
    let secs = t.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    olo_kit::when::full(secs, olo_kit::when::twenty_four_hour())
}

/// What a recording is, and its picture `PICTURE` big at `scale` (exact
/// device pixels, its shape kept), read on a worker.
fn read(recording: &Recording, scale: f32) -> (Option<f64>, Option<(u32, u32)>, Option<Arc<RenderImage>>) {
    let Ok(file) = crate::saved::open_saved(&recording.path, recording.id) else { return (None, None, None) };
    let (seconds, picture) = crate::saved::library_frame(file, &recording.path);
    let pixels = picture.as_ref().map(|p| p.dimensions());
    let image = picture.and_then(|p| {
        let (pw, ph) = p.dimensions();
        let k = (PICTURE.0 / pw as f32).min(PICTURE.1 / ph as f32);
        let (w, h) = (((pw as f32 * k * scale).round() as u32).max(1), ((ph as f32 * k * scale).round() as u32).max(1));
        crate::preview_of(&p, w, h)
    });
    (seconds, pixels, image)
}

/// What Undo takes back here.
#[derive(Debug, Clone)]
enum Change {
    Trashed(Box<olo_xdg::trash::Receipt>),
    Delete { path: PathBuf, id: FileId },
    Rename { from: PathBuf, to: PathBuf, id: FileId },
}

impl Change {
    fn apply(&self) -> std::io::Result<Self> {
        match self {
            Self::Trashed(receipt) => crate::saved::put_back(receipt).map(|(path, id)| Self::Delete { path, id }),
            Self::Delete { path, id } => crate::saved::trash_saved(path, *id, &olo_xdg::trash::trash_dir()).map(|receipt| Self::Trashed(Box::new(receipt))),
            Self::Rename { from, to, id } => {
                crate::saved::rename_saved(from, *id, to)?;
                Ok(Self::Rename { from: to.clone(), to: from.clone(), id: *id })
            }
        }
    }
}

struct Library {
    /// Undo and Redo (⌘Z, ⇧⌘Z: the window has no menu bar).
    history: History<Change>,
    all: Vec<Recording>,
    /// The rows shown (indexes into `all`), as found and sorted.
    shown: Vec<usize>,
    reading: bool,
    changing: bool,
    closing: bool,
    scan: std::sync::mpsc::Sender<()>,
    list: ListModel,
    search: Child<TextField>,
}

impl Library {
    fn new(cx: &mut Cx<Self>) -> Library {
        let search = text_field(cx, |f| f.name("Search").hint("Search"));
        cx.subscribe(&search, |l: &mut Library, _: &TextFieldEvent, cx| {
            l.refilter(cx);
            cx.invalidate();
        });
        let to = cx.messenger();
        let (scan, requests) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let dir = folder();
            let changed = to.clone();
            let _watch = olo_kit::watch::watch([dir.clone()], move |paths| {
                // A recording in progress writes to a .part file.
                if paths.len() == 1 || paths.iter().skip(1).any(|p| recording_name(p)) {
                    changed.send(Msg::Changed);
                }
            });
            while requests.recv().is_ok() {
                while requests.try_recv().is_ok() {}
                if !to.send(Msg::Listed(list(&dir))) {
                    break;
                }
            }
        });
        let _ = scan.send(());
        let list = ListModel::new(false);
        list.state_mut().sort = Some((4, false));
        Library { history: History::default(), all: Vec::new(), shown: Vec::new(), reading: false, changing: false, closing: false, scan, list, search }
    }

    /// The rows: those whose name has what's typed, sorted as the header
    /// says (newest first until it says otherwise).
    fn refilter(&mut self, cx: &mut Cx<Self>) {
        let typed = self.search.read(cx).text().to_lowercase();
        let mut shown: Vec<usize> = (0..self.all.len()).filter(|&i| typed.is_empty() || self.all[i].name.to_lowercase().contains(&typed)).collect();
        let sort = self.list.state().sort;
        let all = &self.all;
        if let Some((col, up)) = sort {
            shown.sort_by(|&a, &b| {
                let (a, b) = (&all[a], &all[b]);
                let o = match col {
                    1 => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                    2 => a.seconds.unwrap_or(0.0).total_cmp(&b.seconds.unwrap_or(0.0)),
                    3 => a.bytes.cmp(&b.bytes),
                    _ => a.modified.cmp(&b.modified),
                };
                if up { o } else { o.reverse() }
            });
        }
        if shown != self.shown {
            self.list.state_mut().selected.clear();
        }
        self.shown = shown;
    }

    /// Read one batch at a time. A redraw while a worker is reading must
    /// not start more workers for the rest of the folder.
    fn ask(&mut self, cx: &mut Cx<Self>) {
        if self.reading {
            return;
        }
        let scale = cx.scale_factor();
        let mut want: Vec<_> = self.shown.iter().map(|&i| &self.all[i]).filter(|r| r.preview.as_ref().is_none_or(|(s, _)| *s != scale)).take(8).cloned().collect();
        if want.is_empty() {
            return;
        }
        self.reading = true;
        cx.work(
            move || {
                for r in &mut want {
                    let (seconds, pixels, picture) = read(r, scale);
                    r.seconds = seconds;
                    r.pixels = pixels;
                    r.preview = Some((scale, picture));
                }
                want
            },
            Msg::Read,
        );
    }

    fn chosen(&self) -> Option<(PathBuf, FileId)> {
        let row = self.list.state().single()?;
        self.shown.get(row).map(|&i| (self.all[i].path.clone(), self.all[i].id))
    }

    fn act(&mut self, command: &str, cx: &mut Cx<Self>) {
        self.act_with_viewer(command, cx, |args| match olo_xdg::find_program("olo-viewer") {
            Some(v) => {
                let mut argv = vec![v.into_os_string()];
                argv.extend(args.iter().map(|a| a.to_os_string()));
                if let Err(e) = olo_xdg::open::spawn(&argv) {
                    eprintln!("olo-screenshot: couldn't open the Viewer: {e}");
                }
            }
            None => eprintln!("olo-screenshot: no Viewer here"),
        });
    }

    fn act_with_viewer(&mut self, command: &str, cx: &mut Cx<Self>, viewer: impl FnOnce(&[&std::ffi::OsStr])) {
        let Some((path, id)) = self.chosen() else { return };
        match command {
            "play" | "edit" => {
                let action = if command == "edit" { "--edit" } else { "--play" };
                let receipt = format!("--saved-recording={id}");
                viewer(&[action.as_ref(), receipt.as_ref(), path.as_os_str()]);
            }
            "show" => {
                let _ = olo_kit::tracker::open(&path);
            }
            "delete" | "rename" if self.changing || activity().upgrading => {}
            "delete" => self.change(Purpose::Do, "Delete".into(), Change::Delete { path, id }, None, cx),
            "rename" => {
                let to = cx.messenger();
                olo_kit::open_window_here(cx, WindowOptions::new("Rename", 360.0, 120.0).dialog(), move |cx| Rename::new(to, path, id, cx));
            }
            _ => {}
        }
    }

    /// ⌘Z (`redo` false) or ⇧⌘Z: a Delete or a Rename… taken back, or
    /// done again. (The folder is followed: the list shows it.)
    fn undo_redo(&mut self, redo: bool, cx: &mut Cx<Self>) {
        if self.changing || activity().upgrading {
            return;
        }
        let Some(step) = (if redo { self.history.take_redo() } else { self.history.take_undo() }) else { return };
        let purpose = if redo { Purpose::Redo } else { Purpose::Undo };
        self.change(purpose, step.name, step.change, None, cx);
    }

    fn change(&mut self, purpose: Purpose, name: String, change: Change, reply: Option<RenameReply>, cx: &mut Cx<Self>) {
        {
            let mut active = activity();
            if self.changing || active.transferring || active.upgrading {
                self.history.put_back(purpose, name, change);
                if let Some(reply) = reply {
                    reply.send(Err(std::io::Error::from(std::io::ErrorKind::WouldBlock).to_string()));
                }
                return;
            }
            active.transferring = true;
        }
        self.changing = true;
        cx.work(
            move || {
                let result = change.apply().map_err(|e| {
                    let why = match &change {
                        Change::Rename { to, .. } if e.kind() == std::io::ErrorKind::AlreadyExists => format!("“{}” is taken.", to.file_name().unwrap_or_default().to_string_lossy()),
                        _ => e.to_string(),
                    };
                    (change, why)
                });
                // Release the upgrade even if the display went away while
                // the copy was in progress and the window gets no reply.
                activity().transferring = false;
                olo_kit::upgrade_may_be_free();
                result
            },
            move |done| Msg::Turned { purpose, name, done, reply },
        );
        cx.invalidate();
    }
}

impl View for Library {
    type Message = Msg;

    fn message(&mut self, m: Msg, cx: &mut Cx<Self>) {
        match m {
            Msg::Listed(all) => {
                let selected = self.chosen();
                let mut known: HashMap<_, _> = self.all.drain(..).map(|r| (r.path.clone(), r)).collect();
                self.all = all.into_iter().map(|r| known.remove(&r.path).filter(|old| old.same_file(&r)).unwrap_or(r)).collect();
                self.refilter(cx);
                // A replacement can occupy the same row under the same
                // name. It must not inherit the old recording's selection.
                if let Some((path, id)) = selected {
                    if let Some(row) = self.shown.iter().position(|&i| self.all[i].path == path && self.all[i].id == id) {
                        self.list.select_row(row);
                    } else {
                        self.list.state_mut().selected.clear();
                    }
                }
            }
            Msg::Read(batch) => {
                self.reading = false;
                for read in batch {
                    if let Some(r) = self.all.iter_mut().find(|r| r.path == read.path && r.same_file(&read)) {
                        *r = read;
                    }
                }
                self.refilter(cx);
            }
            Msg::Changed => {
                let _ = self.scan.send(());
                return;
            }
            Msg::Rename { from, to, id, reply } => self.change(Purpose::Do, "Rename".into(), Change::Rename { from, to, id }, Some(reply), cx),
            Msg::Turned { purpose, name, done, reply } => {
                self.changing = false;
                if let Some(reply) = &reply {
                    reply.send(done.as_ref().map(|_| ()).map_err(|(_, why)| why.clone()));
                }
                match done {
                    Ok(change) => self.history.record(purpose, name, change),
                    Err((change, error)) => {
                        if reply.is_none() {
                            eprintln!("olo-screenshot: {name} failed ({error})");
                        }
                        self.history.put_back(purpose, name, change);
                    }
                }
                let _ = self.scan.send(());
                if self.closing {
                    cx.close_window();
                }
            }
        }
        cx.invalidate();
    }

    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        self.closing = self.changing;
        if self.closing {
            cx.defer_close();
        }
        !self.closing
    }

    /// Edit's Undo and Redo (⌘Z, ⇧⌘Z: the window has no menu bar).
    fn command(&mut self, name: &str, cx: &mut Cx<Self>) -> bool {
        match name {
            "undo" => self.undo_redo(false, cx),
            "redo" => self.undo_redo(true, cx),
            _ => return false,
        }
        true
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.ask(cx);
        let p = theme::palette();
        let columns = vec![
            Column::new("Picture", PICTURE.0 + 2.0 * m::CELL_INSET),
            Column::new("Name", 300.0),
            Column::new("Length", 70.0).right(),
            Column::new("Size", 80.0).right(),
            Column::new("Date", 150.0),
        ];
        let list = ColumnListView::new(cx, "recordings", &self.list, columns, self.shown.len(), |l: &Library, cell, g| {
            let Some(r) = l.shown.get(cell.row).map(|&i| &l.all[i]) else { return };
            match cell.column {
                0 => {
                    let b = cell.bounds;
                    let frame = style::snap(g, Bounds::centered_at(b.center(), size(px(PICTURE.0), px(PICTURE.1))));
                    let p = theme::palette();
                    style::fill_rect(g, frame, olo_kit::black());
                    let s = g.scale_factor();
                    if let Some((_, Some(img))) = r.preview.as_ref().filter(|(made, _)| *made == s) {
                        let sz = img.size(0);
                        let (w, h) = (sz.width.0 as f32 / s, sz.height.0 as f32 / s);
                        let at = style::snap(g, Bounds::new(point(frame.center().x - px(w / 2.0), frame.center().y - px(h / 2.0)), size(px(w), px(h))));
                        let _ = g.paint_image(Bounds::new(at.origin, size(px(w), px(h))), Corners::default(), img.clone(), 0, false);
                    }
                    style::frame_rect(g, frame, style::tint(p.panel_background, 1.4));
                    cell.say(match r.pixels {
                        Some((w, h)) => olo_kit::tr!("{}, {}", olo_kit::words::tr("Picture"), olo_kit::tr!("{} × {}", w, h)),
                        None => olo_kit::words::tr("Picture").to_owned(),
                    });
                }
                1 => cell.text(g, r.name.clone()),
                2 => cell.text(g, r.seconds.map(length).unwrap_or_else(|| if r.name.to_lowercase().ends_with(".gif") { "GIF".into() } else { String::new() })),
                3 => cell.text(g, bytes(r.bytes)),
                _ => cell.text(g, when(r.modified)),
            }
        })
        .row_height(ROW_H)
        .empty_text("No screen recordings yet. Record one with ⌘⇧6.")
        .type_select(|l: &Library, i| l.shown.get(i).map(|&i| l.all[i].name.clone()).unwrap_or_default().into())
        .on_open(cx.listener(|l: &mut Library, _: &usize, cx| l.act("play", cx)))
        .on_sort(cx.listener(|l: &mut Library, _: &(), cx| {
            l.refilter(cx);
            cx.invalidate();
        }))
        .on_select(cx.listener(|_: &mut Library, _: &(), cx| cx.invalidate()));
        let chosen = self.list.state().single().is_some();
        let can_change = chosen && !self.changing;
        let cmd = |c: &'static str| cx.listener(move |l: &mut Library, _: &ClickEvent, cx| l.act(c, cx));
        let count = match (self.shown.len(), self.all.len()) {
            (n, t) if n == t => olo_kit::words::count(n as u64, "1 recording", "{n} recordings"),
            (n, t) => olo_kit::words::fill(&olo_kit::words::count(t as u64, "{} of 1 recording", "{} of {n} recordings"), &[&n]),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .p(px(m::WINDOW_INSET))
            .gap(px(m::SPACING))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(m::SPACING))
                    .child(div().w(px(240.0)).child(TextControl::new(cx, &self.search)))
                    .child(div().flex_1().child(StringView::new(count).color(style::disabled_text(&p)))),
            )
            .child(div().flex_1().min_h_0().child(list))
            .child(
                div()
                    .flex()
                    .gap(px(m::TIGHT))
                    .child(Button::new("Play").enabled(chosen).on_click(cmd("play")))
                    .child(Button::new("Edit").enabled(chosen).on_click(cmd("edit")))
                    .child(Button::new("Show in Tracker").enabled(chosen).on_click(cmd("show")))
                    .child(div().flex_1())
                    .child(Button::new("Rename…").enabled(can_change).on_click(cmd("rename")))
                    .child(Button::new("Delete").enabled(can_change).on_click(cmd("delete"))),
            )
    }
}

/// Rename…: a recording's new name (its extension kept).
struct Rename {
    /// The library, told what was renamed (for Undo).
    library: Messenger<Msg>,
    path: PathBuf,
    id: FileId,
    field: Child<TextField>,
    error: Option<String>,
    pending: bool,
}

impl Rename {
    fn new(library: Messenger<Msg>, path: PathBuf, id: FileId, cx: &mut Cx<Self>) -> Rename {
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let field = text_field(cx, |f| f.name("Name").with_text(stem));
        cx.subscribe(&field, |r: &mut Rename, e: &TextFieldEvent, cx| match e {
            TextFieldEvent::Entered => r.done(true, cx),
            _ => {
                r.error = None;
                cx.invalidate();
            }
        });
        field.focus(cx);
        Rename { library, path, id, field, error: None, pending: false }
    }

    fn done(&mut self, rename: bool, cx: &mut Cx<Self>) {
        if self.pending {
            return;
        }
        if rename {
            let name = self.field.read(cx).text().trim().replace('/', "-");
            if name.is_empty() {
                return;
            }
            let ext = self.path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
            let to = self.path.with_file_name(format!("{name}{ext}"));
            if to != self.path {
                if self.library.send(Msg::Rename { from: self.path.clone(), to, id: self.id, reply: cx.messenger() }) {
                    self.pending = true;
                    self.field.update(cx, |f, cx| f.set_enabled(false, cx));
                    return cx.invalidate();
                }
            }
        }
        cx.close_window();
    }
}

impl View for Rename {
    type Message = Result<(), String>;

    fn message(&mut self, result: Self::Message, cx: &mut Cx<Self>) {
        match result {
            Ok(()) => cx.close_window(),
            Err(why) => {
                self.pending = false;
                self.error = Some(why);
                self.field.update(cx, |f, cx| f.set_enabled(true, cx));
                self.field.focus(cx);
                cx.invalidate();
            }
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let bw = button_width("Rename", false).max(button_width("Cancel", false));
        div()
            .p(px(m::WINDOW_INSET))
            .flex()
            .flex_col()
            .gap(px(m::STACK))
            .on_key_down(cx.listener(|r: &mut Rename, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" {
                    r.done(false, cx);
                }
            }))
            .child(TextControl::new(cx, &self.field))
            .child(StringView::new(self.error.clone().unwrap_or_else(|| "Its file’s name, in its folder.".into())).color(if self.error.is_some() {
                style::failure_ink(&p, p.panel_background)
            } else {
                style::disabled_text(&p)
            }))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(m::SPACING))
                    .child(Button::new("Cancel").enabled(!self.pending).min_width(bw).on_click(cx.listener(|r: &mut Rename, _: &ClickEvent, cx| r.done(false, cx))))
                    .child(Button::new("Rename").enabled(!self.pending).default(true).min_width(bw).on_click(cx.listener(|r: &mut Rename, _: &ClickEvent, cx| r.done(true, cx)))),
            )
    }
}

/// `--recordings`: the recordings as JSON (path, name, seconds, width,
/// height, bytes, modified as seconds since the epoch), newest first.
pub fn print() -> i32 {
    let all: Vec<serde_json::Value> = list(&folder())
        .into_iter()
        .map(|r| {
            let info = olo_preview::video::probe(&olo_preview::input::Input::file(&r.path)).ok();
            serde_json::json!({
                "path": r.path, "name": r.name, "seconds": info.as_ref().and_then(|i| i.duration),
                "width": info.as_ref().map(|i| i.width), "height": info.as_ref().map(|i| i.height), "bytes": r.bytes,
                "modified": r.modified.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs()),
            })
        })
        .collect();
    println!("{}", serde_json::to_string_pretty(&all).unwrap_or_default());
    0
}

/// `--library`: the window (one: a second `--library` brings it forward).
pub fn run(args: &[String]) -> std::process::ExitCode {
    if instance::forward(APP_ID, args) {
        return std::process::ExitCode::SUCCESS;
    }
    olo_kit::on_upgrade_due(|| activity().upgrading = true);
    olo_kit::on_upgrade_failed(|| activity().upgrading = false);
    olo_kit::upgrade_waits_while(|| activity().transferring);
    olo_kit::run(APP_ID, move |app| {
        instance::listen(APP_ID, olo_kit::proxy());
        let window = olo_kit::open_window(WindowOptions::new("Recordings", 760.0, 520.0).min_size(560.0, 360.0).keep_size("recordings"), Library::new);
        olo_kit::message_handler(app, move |m, _| {
            if m.downcast_ref::<instance::Launch>().is_some() {
                olo_kit::raise(Some(&window));
            }
        });
    });
    std::process::ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_delete_and_redo_leave_a_newer_recording_alone() {
        use olo_kit::lint::{Lint, own_program_with, until_drawn};
        let mut scratch = None;
        if own_program_with(std::thread::current().name().unwrap(), |child| {
            let home = scratch.insert(crate::test_dir::new("recordings.")).path();
            child.env_clear().env("HOME", home).env("TMPDIR", home).env("XDG_RUNTIME_DIR", home).env("OLO_LANGUAGE", "de").env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
        })
        .is_some()
        {
            return;
        }
        let _lint = Lint::new();
        olo_kit::words::set("de");
        let dir = folder();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Screen Recording 1.gif");
        image::RgbaImage::new(40, 24).save(&path).unwrap();
        let original = std::fs::read(&path).unwrap();
        let window = olo_kit::open_window(WindowOptions::new("Recordings", 760.0, 520.0), Library::new);
        until_drawn(&window, "the first recording", |l, _| l.shown.len() == 1);
        assert!(olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes.iter().any(|n| n.name.as_deref() == Some("1 Aufnahme"))));
        window.update(|l, cx| {
            l.list.state_mut().select(0);
            l.act("delete", cx);
        });
        until_drawn(&window, "Delete", |l, _| l.history.can_undo());
        assert!(!path.exists());
        window.update(|l, cx| l.undo_redo(false, cx));
        until_drawn(&window, "Undo Delete", |l, _| l.history.can_redo());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        std::fs::rename(&path, dir.join("earlier.gif")).unwrap();
        std::fs::write(&path, b"newer").unwrap();
        window.update(|l, cx| l.undo_redo(true, cx));
        until_drawn(&window, "Redo Delete", |l, _| !l.changing);
        assert_eq!(std::fs::read(&path).unwrap(), b"newer");
        assert_eq!(std::fs::read(dir.join("earlier.gif")).unwrap(), original);
        window.close();
    }

    #[test]
    fn a_queued_library_preview_cannot_show_a_replacement_recording() {
        let folder = crate::test_dir::new("library-poster.");
        let path = folder.path().join("Screen Recording 1.gif");
        let next = folder.path().join("Next.gif");
        image::RgbaImage::new(40, 24).save(&path).unwrap();
        let queued = list(folder.path()).pop().unwrap();
        let held = crate::saved::open_saved(&path, queued.id).unwrap();
        std::fs::rename(&path, folder.path().join("Earlier.gif")).unwrap();
        image::RgbaImage::new(64, 48).save(&next).unwrap();
        std::fs::rename(&next, &path).unwrap();

        // A reader that started before the rename still has the original.
        let (_, original) = crate::saved::library_frame(held, &path);
        assert_eq!(original.unwrap().dimensions(), (40, 24));
        // The folder watcher has not sent the next list yet.
        let (_, pixels, poster) = read(&queued, 1.);
        assert_eq!(pixels, None, "a later file supplied the queued row’s picture");
        assert!(poster.is_none());
        let current = list(folder.path()).pop().unwrap();
        let (_, pixels, poster) = read(&current, 1.);
        assert_eq!(pixels, Some((64, 48)));
        assert!(poster.is_some());
    }

    /// Replacing a recording must drop both a stale picture and a failed
    /// attempt to read one. The Library stays open across both changes.
    #[test]
    fn the_library_updates_a_broken_recording_when_it_is_replaced() {
        use olo_kit::lint::{Lint, own_program_with, until_drawn};
        let mut scratch = None;
        if own_program_with(std::thread::current().name().unwrap(), |child| {
            let home = scratch.insert(crate::test_dir::new("recordings.")).path();
            child.env_clear().env("HOME", home).env("TMPDIR", home).env("XDG_RUNTIME_DIR", home).env("OLO_LANGUAGE", "en");
        })
        .is_some()
        {
            return;
        }
        let _lint = Lint::new();
        let dir = folder();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Screen Recording 1.gif");
        let part = dir.join(".part");
        image::RgbaImage::new(40, 24).save(&path).unwrap();
        let window = olo_kit::open_window(WindowOptions::new("Recordings", 760.0, 520.0), Library::new);
        let picture = |label: &'static str| {
            until_drawn(&window, label, move |_, cx| {
                olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "Row" && n.name.as_deref().is_some_and(|name| name.contains("Screen Recording 1.gif") && name.contains(label)))
            });
        };
        picture("40 × 24");
        window.update(|l, cx| {
            l.list.select_row(0);
            cx.invalidate();
        });
        until_drawn(&window, "the selection", |l, _| l.chosen().is_some());
        // Viewer can receive either request after a replacement has
        // taken this name. Both must identify the file in the row.
        let id = FileId::of(&path).unwrap();
        let (send, received) = std::sync::mpsc::channel();
        window.update(move |l, cx| {
            for command in ["play", "edit"] {
                l.act_with_viewer(command, cx, |args| send.send(args.iter().map(|s| s.to_os_string()).collect::<Vec<_>>()).unwrap());
            }
        });
        for command in ["--play", "--edit"] {
            let args = received.recv_timeout(olo_kit::lint::DRAWN_GUARD).unwrap();
            assert_eq!(args, [std::ffi::OsString::from(command), format!("--saved-recording={id}").into(), path.clone().into_os_string()]);
        }
        std::fs::write(&part, b"broken").unwrap();
        std::fs::rename(&part, &path).unwrap();
        until_drawn(&window, "the old preview to go", |_, cx| {
            olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "Row" && n.name.as_deref().is_some_and(|name| name.contains("6 bytes") && !name.contains("40 × 24")))
        });
        window.update(|l, cx| l.act("delete", cx));
        until_drawn(&window, "Delete to finish", |l, _| !l.changing);
        assert_eq!(std::fs::read(&path).unwrap(), b"broken", "the replacement inherited the selection");
        image::RgbaImage::new(64, 48).save_with_format(&part, image::ImageFormat::Gif).unwrap();
        std::fs::rename(&part, &path).unwrap();
        picture("64 × 48");
        window.close();
    }

    #[test]
    fn local_dates_recordings_include_the_year_and_minutes() {
        crate::test_language::in_language("ja", || {
            let at = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_794_614_400 + 15 * 3600 + 21 * 60);
            olo_kit::clock::set_twenty_four_hour(false);
            assert_eq!(when(at), "2026年11月14日 午後3:21");
        });
    }

    #[test]
    fn lists_screen_recordings_newest_first() {
        let folder = crate::test_dir::new("olo-library-test-");
        let dir = folder.path();
        for (name, age) in [("Screen Recording a.mp4", 30), ("Screen Recording b (edited).mp4", 10), ("Screen Recording c.gif", 20), ("holiday.mp4", 5), ("Screen Recording d.txt", 1)] {
            let p = dir.join(name);
            std::fs::write(&p, b"x").unwrap();
            let t = SystemTime::now() - std::time::Duration::from_secs(age);
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(t).unwrap();
        }
        let names: Vec<String> = list(dir).into_iter().map(|r| r.name).collect();
        assert_eq!(names, ["Screen Recording b (edited).mp4", "Screen Recording c.gif", "Screen Recording a.mp4"]);
        assert_eq!(length(61.4), "1:01");
        assert_eq!(bytes(3 << 20), "3.0 MB");
    }
}
