//! An archive looked into as a folder (TODO: "browsing into an archive
//! as a folder"): opening a zip, tar, 7-Zip, RAR, ISO or cpio in Tracker
//! shows what's in it, a level at a time, as a folder's list does
//! (folders first, then by name; size and modified); a folder in it
//! opens in the same window (Go ▸ Enclosing Folder, ⌘↑, back out); a
//! file in it opens with what opens its kind (taken out into Tracker's
//! cache first, once). Extract Selected… takes what's selected out into a
//! folder chosen; Extract All, everything, beside the archive (Tracker's
//! job). A password, when it has one, is asked for here: typed (and
//! kept in Passwords once it has worked, if asked), or Passwords' kept one
//! (`archives::saved_password`).

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use olo_archive::{Entry, EntryKind};
use olo_kit::{
    Child, ClickEvent, Cx, Element, IntoElement as _, Menu, MenuBar, ParentElement as _, Styled as _, View, WindowOptions, div, file_panel, px,
    widgets::{Button, Column, ColumnListView, ListModel, StatusBar, StringView, TextControl, TextField, TextFieldEvent, text_field},
};
use olo_kit_base::metrics as m;

use crate::{FolderAsk, ToHub, ops, to_hub, undo};

/// One thing at the level shown.
#[derive(Clone, Debug)]
struct Node {
    name: String,
    /// Its path in the archive.
    rel: PathBuf,
    is_dir: bool,
    size: u64,
    mtime: Option<i64>,
}

/// What's directly in `dir` (folders implied by what's deeper too).
fn children(entries: &[Entry], dir: &Path) -> Vec<Node> {
    let mut map: BTreeMap<String, Node> = BTreeMap::new();
    for e in entries {
        let Some(p) = &e.path else { continue };
        let Ok(rest) = p.strip_prefix(dir) else { continue };
        let mut parts = rest.components();
        let Some(first) = parts.next() else { continue };
        let name = first.as_os_str().to_string_lossy().into_owned();
        let deeper = parts.next().is_some();
        let n = map.entry(name.clone()).or_insert_with(|| Node { name: name.clone(), rel: dir.join(&name), is_dir: deeper, size: 0, mtime: None });
        if deeper {
            n.is_dir = true;
        } else {
            n.is_dir |= e.kind == EntryKind::Dir;
            n.size = e.size;
            n.mtime = e.mtime.or(n.mtime);
        }
    }
    let mut out: Vec<Node> = map.into_values().collect();
    out.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    out
}

/// A replacement can have the same size and modification time. The
/// inode identifies a replacement, and ctime catches in-place edits.
fn cache_for(archive: &Path) -> std::io::Result<PathBuf> {
    use std::hash::{Hash, Hasher};
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(archive)?;
    if !m.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (archive, m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()).hash(&mut h);
    Ok(olo_xdg::cache_dir().join("tracker/archives").join(format!("{:016x}", h.finish())))
}

fn cached_member(archive: &Path, member: &Path, extract: impl FnOnce(&Path) -> olo_archive::Result<Vec<PathBuf>>) -> olo_archive::Result<Vec<PathBuf>> {
    let cache = cache_for(archive)?;
    let there = cache.join(member);
    let made = if std::fs::symlink_metadata(&there).is_ok_and(|m| m.is_file()) {
        vec![there]
    } else {
        let folder = there.parent().ok_or(std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        std::fs::create_dir_all(folder)?;
        extract(folder)?
    };
    if cache_for(archive)? != cache {
        return Err(std::io::Error::other("The archive changed while Tracker was opening the file.").into());
    }
    Ok(made)
}

fn open_file(path: PathBuf) {
    #[cfg(test)]
    if let Some(opened) = tests::OPENED.get() {
        let _ = opened.send(path);
        return;
    }
    if let Err(e) = olo_protocol::launch::open(&olo_xdg::open::Target::Path(path.clone())) {
        tracing::warn!("open {}: {e}", path.display());
    }
}

// Translate the window's explanation and keep the archive reader's
// diagnostic intact. The command line uses Error's English Display.
fn archive_message(error: &olo_archive::Error) -> String {
    use olo_archive::Error;
    match error {
        Error::Bad(reason) => olo_kit::tr!("The archive is damaged or isn’t in the expected format. {}", reason),
        Error::Unsupported(reason) if reason == "This isn't an archive Olo can read." => olo_kit::words::tr("Olo can’t read this archive.").into(),
        Error::Cancelled => olo_kit::words::tr("Stopped.").into(),
        Error::Partial { error, .. } => archive_message(error),
        _ => error.to_string(),
    }
}

#[derive(Clone)]
pub enum Msg {
    Listed(Result<Arc<Vec<Entry>>, String>, bool),
    Selected,
    Up,
    Opened,
    Password,
    ExtractAll,
    ExtractTo(PathBuf),
    Extracted(Result<Vec<PathBuf>, (String, Vec<PathBuf>)>, bool, Vec<undo::Identity>),
    Progress(f32, String),
    Keep(bool),
    UseSaved,
    Saved(Result<Option<String>, String>),
}

pub struct ArchiveWin {
    path: PathBuf,
    name: String,
    entries: Option<Arc<Vec<Entry>>>,
    password: Option<String>,
    /// It wants a password: none given (false), or the one given wrong.
    wants: Option<bool>,
    /// Keep the password typed in Passwords once it has worked.
    keep: bool,
    /// A typed password not yet kept (kept once it has worked).
    to_keep: Option<String>,
    field: Child<TextField>,
    dir: PathBuf,
    rows: Rc<Vec<Node>>,
    list: ListModel,
    note: Option<(String, bool)>,
    busy: Option<(f32, String)>,
    cancel: Arc<AtomicBool>,
}

pub fn options(path: &Path) -> WindowOptions {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    WindowOptions::new(name, 620.0, 440.0).min_size(352.0, 220.0)
}

impl ArchiveWin {
    pub fn new(path: PathBuf, cx: &mut Cx<Self>) -> ArchiveWin {
        let field = text_field(cx, |f| f.name("Password").password(true));
        cx.subscribe(&field, |_: &mut ArchiveWin, e: &TextFieldEvent, cx| {
            if matches!(e, TextFieldEvent::Entered) {
                cx.send(Msg::Password);
            }
        });
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut w = ArchiveWin {
            path,
            name,
            entries: None,
            password: None,
            wants: None,
            keep: false,
            to_keep: None,
            field,
            dir: PathBuf::new(),
            rows: Rc::default(),
            list: ListModel::new(true),
            note: None,
            busy: None,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        w.read(cx);
        w
    }

    fn read(&mut self, cx: &mut Cx<Self>) {
        let (path, pw) = (self.path.clone(), self.password.clone());
        let stop = self.cancel.clone();
        self.busy = Some((0.0, "Reading…".into()));
        cx.work(
            move || match olo_archive::list(&path, pw.as_deref(), &stop) {
                Ok(e) => (Ok(Arc::new(e)), false),
                Err(olo_archive::Error::Password(wrong)) => (Err(String::new()), wrong || pw.is_some()),
                Err(e) => (Err(archive_message(&e)), false),
            },
            |(r, wrong)| Msg::Listed(r, wrong),
        );
    }

    fn show(&mut self) {
        self.rows = Rc::new(self.entries.as_ref().map(|e| children(e, &self.dir)).unwrap_or_default());
        let mut st = self.list.state_mut();
        st.selected.clear();
        st.anchor = None;
    }

    fn selected(&self) -> Vec<Node> {
        self.list.state().selected.iter().filter_map(|r| self.rows.get(*r)).cloned().collect()
    }

    /// Without a destination, open the selected file from Tracker's cache.
    fn extract(&mut self, nodes: Vec<Node>, into: Option<PathBuf>, cx: &mut Cx<Self>) {
        if self.busy.is_some() || nodes.is_empty() {
            return;
        }
        let to_open = into.is_none();
        let strip = self.dir.to_string_lossy().into_owned();
        let (path, pw) = (self.path.clone(), self.password.clone());
        let cancel = self.cancel.clone();
        let closing = self.cancel.clone();
        let progress = cx.messenger();
        self.busy = Some((0.0, if to_open { "Opening…".into() } else { "Extracting…".into() }));
        cx.work(
            move || {
                let names: Vec<String> = nodes.iter().map(|n| n.rel.to_string_lossy().into_owned()).collect();
                let mut said = |p: &olo_archive::Progress| {
                    let f = if p.total > 0 { p.done as f32 / p.total as f32 } else { 0.0 };
                    progress.send(Msg::Progress(f, p.item.rsplit('/').next().unwrap_or_default().to_owned()));
                };
                let mut published = BTreeMap::new();
                let result = {
                    let mut record = |item: &Path, metadata: std::fs::Metadata| {
                        published.insert(item.to_owned(), undo::Identity::local(&metadata));
                    };
                    let ctl = olo_archive::Control::new(&cancel, &mut said);
                    let ctl = if to_open { ctl } else { ctl.on_published(&mut record) };
                    let extract = |dir: &Path| olo_archive::extract_some(&path, &names, &strip, dir, pw.as_deref(), &ctl);
                    match into {
                        Some(folder) => extract(&folder),
                        None => cached_member(&path, &nodes[0].rel, extract),
                    }
                };
                let (result, wrong) = match result {
                    Ok(made) => (Ok(made), false),
                    Err(olo_archive::Error::Password(wrong)) => (Err((String::new(), Vec::new())), wrong || pw.is_some()),
                    Err(olo_archive::Error::Partial { made, error }) if !to_open => (Err((archive_message(&error), made)), false),
                    Err(e) => (Err((archive_message(&e), Vec::new())), false),
                };
                // Keep only the items that extraction actually returned, in
                // order. A missing receipt cannot be replaced by a later stat.
                let identities = if to_open {
                    Vec::new()
                } else {
                    let made = match &result {
                        Ok(made) | Err((_, made)) => made,
                    };
                    made.iter().map(|p| published.remove(p).unwrap_or(undo::Identity::Unverified)).collect()
                };
                (result, wrong, identities)
            },
            move |(r, wrong, identities)| match (to_open, r) {
                (true, Ok(made)) => {
                    if !closing.load(Ordering::Relaxed)
                        && let Some(p) = made.into_iter().next()
                    {
                        open_file(p);
                    }
                    Msg::Opened
                }
                (true, Err(e)) => Msg::Extracted(Err(e), wrong, identities),
                (false, r) => Msg::Extracted(r, wrong, identities),
            },
        );
    }

    fn open_row(&mut self, i: usize, cx: &mut Cx<Self>) {
        let Some(n) = self.rows.get(i).cloned() else { return };
        if n.is_dir {
            self.dir = n.rel;
            self.show();
            return;
        }
        self.extract(vec![n], None, cx);
    }

    /// The password typed has worked: kept in Passwords, if asked.
    fn keep_worked(&mut self) {
        if let Some(pw) = self.to_keep.take() {
            let path = self.path.clone();
            std::thread::spawn(move || {
                if let Err(e) = crate::archives::keep_password(&path, &pw) {
                    to_hub(FolderAsk::Said(olo_kit::tr!("The password of “{}” couldn’t be kept: {}", path.file_name().unwrap_or_default().to_string_lossy(), e)));
                }
            });
        }
    }

    fn menus(&self) -> Vec<Menu> {
        let any = !self.list.state().selected.is_empty();
        vec![
            Menu::new("File")
                .app_items(Some("tracker"))
                .item("Open", "open")
                .key("o")
                .enabled(any && self.busy.is_none())
                .separator()
                .item("Extract Selected To…", "extract-selected")
                .enabled(any && self.busy.is_none())
                .item("Extract All", "extract-all")
                .enabled(self.entries.is_some())
                .close_quit(),
            Menu::new("Go").item("Enclosing Folder", "parent").key("up").enabled(!self.dir.as_os_str().is_empty()),
        ]
    }
}

impl View for ArchiveWin {
    type Message = Msg;

    fn message(&mut self, m: Msg, cx: &mut Cx<Self>) {
        match m {
            Msg::Listed(r, wrong) => {
                self.busy = None;
                match r {
                    Ok(e) => {
                        self.entries = Some(e);
                        self.wants = None;
                        self.note = None;
                        self.keep_worked();
                        self.show();
                    }
                    Err(e) if e.is_empty() => {
                        self.wants = Some(wrong);
                        self.field.focus(cx);
                    }
                    Err(e) => self.note = Some((e, true)),
                }
            }
            Msg::Selected => {}
            Msg::Up => {
                if let Some(p) = self.dir.parent() {
                    let back_to = self.dir.clone();
                    self.dir = p.to_owned();
                    self.show();
                    // The folder come out of, selected.
                    if let Some(i) = self.rows.iter().position(|n| n.rel == back_to) {
                        self.list.state_mut().select(i);
                    }
                }
            }
            Msg::Opened => self.busy = None,
            Msg::Password => {
                let pw = self.field.read(cx).text().to_owned();
                if pw.is_empty() {
                    return;
                }
                if self.keep {
                    self.to_keep = Some(pw.clone());
                }
                self.password = Some(pw);
                self.wants = None;
                if self.entries.is_some() {
                    self.note = Some((olo_kit::words::tr("Try again now.").into(), false));
                } else {
                    self.read(cx);
                }
            }
            Msg::ExtractAll => {
                to_hub(ToHub::ArchiveJob {
                    kind: ops::Kind::Extract,
                    sources: vec![self.path.clone()],
                    dest: None,
                    targets: Vec::new().into(),
                    origin: None,
                    password: self.password.clone(),
                    keep: false,
                });
            }
            Msg::ExtractTo(into) => {
                self.extract(self.selected(), Some(into), cx);
            }
            Msg::Extracted(r, wrong, identities) => {
                self.busy = None;
                let (made, failure) = match r {
                    Ok(made) => {
                        self.keep_worked();
                        (made, None)
                    }
                    Err((e, made)) => (made, Some(e)),
                };
                if !made.is_empty() {
                    let count = olo_kit::words::count(made.len() as u64, "1 item taken out.", "{n} items taken out.");
                    self.note = Some(match failure {
                        Some(error) => (format!("{count} {error}"), true),
                        None => (count, false),
                    });
                    to_hub(ToHub::Done("Extract".into(), undo::Change::made(made, identities)));
                    to_hub(FolderAsk::ReloadAll);
                } else if failure.as_deref() == Some("") {
                    self.wants = Some(wrong);
                    self.field.focus(cx);
                } else if let Some(error) = failure {
                    self.note = Some((error, true));
                } else {
                    self.note = Some((olo_kit::words::count(0, "1 item taken out.", "{n} items taken out."), false));
                }
            }
            Msg::Keep(on) => self.keep = on,
            Msg::UseSaved => {
                let path = self.path.clone();
                self.note = Some((olo_kit::words::tr("Asking Passwords…").into(), false));
                cx.work(move || crate::archives::saved_password(&path), Msg::Saved);
            }
            Msg::Saved(r) => match r {
                Ok(Some(pw)) => {
                    self.password = Some(pw);
                    self.wants = None;
                    self.note = None;
                    if self.entries.is_some() {
                        self.note = Some((olo_kit::words::tr("Passwords’ password is used now: try again.").into(), false));
                    } else {
                        self.read(cx);
                    }
                }
                Ok(None) => self.note = Some((olo_kit::tr!("Passwords keeps no password for it (an item “{}”).", crate::archives::secret_title(&self.path)), true)),
                Err(e) => self.note = Some((e, true)),
            },
            Msg::Progress(f, item) => {
                if let Some(b) = &mut self.busy {
                    *b = (f, item);
                }
            }
        }
        cx.invalidate();
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if !olo_folder_view::holder().accepts_file_command(olo_kit::agent::invoking()) {
            return false;
        }
        match command {
            "open" => {
                let one = self.list.state().single();
                if let Some(i) = one {
                    self.open_row(i, cx);
                }
            }
            "parent" => cx.send(Msg::Up),
            "extract-all" => cx.send(Msg::ExtractAll),
            "extract-selected" => {
                let to = cx.messenger();
                let dir = self.path.parent().map(Path::to_owned).unwrap_or_default();
                crate::archives::extract_folder(dir, move |into| {
                    to.send(Msg::ExtractTo(into));
                });
            }
            "close" => {
                self.cancel.store(true, Ordering::Relaxed);
                cx.close_window();
            }
            "quit" => crate::quit(),
            _ => return false,
        }
        cx.invalidate();
        true
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = olo_kit::theme::palette();
        let bar = MenuBar::of(self, cx, |v, _| v.menus());
        // The password prompt already names the archive. In a short tile,
        // keep the path and Enclosing Folder only inside a folder.
        let short = self.wants.is_some() && f32::from(cx.viewport_size().height) < 260.0;
        let mut col = div().size_full().flex().flex_col().gap(px(if short { m::TIGHT } else { m::SPACING })).p(px(m::WINDOW_INSET));
        if !short || !self.dir.as_os_str().is_empty() {
            let mut place = vec![self.name.clone()];
            place.extend(self.dir.components().map(|c| c.as_os_str().to_string_lossy().into_owned()));
            let head = div()
                .flex()
                .items_center()
                .gap(px(m::SPACING))
                .child(Button::new("Enclosing Folder").id("parent").enabled(!self.dir.as_os_str().is_empty()).on_click(cx.msg(Msg::Up)))
                .child(div().flex_1().min_w_0().child(StringView::new(place.join(" ▸ ")).cut(true)));
            col = col.child(head);
        }
        let rows = self.rows.clone();
        let names = rows.clone();
        // An archive can open in a tab of a narrower folder window.
        let modified = file_panel::modified_width();
        let size = file_panel::size_width().max(80.0);
        let room = f32::from(cx.viewport_size().width) - 2.0 * m::WINDOW_INSET - olo_kit::widgets::SCROLL_BAR - 6.0;
        let name = (room - size - modified).clamp(96.0, 300.0);
        let columns: Rc<[Column]> = Rc::from(vec![Column::new("Name", name), Column::new("Size", size).right(), Column::new("Modified", modified)]);
        let list = ColumnListView::new(cx, "archive-list", &self.list, columns, rows.len(), move |_: &ArchiveWin, cell, g| {
            let Some(n) = rows.get(cell.row) else { return };
            match cell.column {
                0 => cell.icon_text(g, if n.is_dir { "folder" } else { "document" }, if n.is_dir { "▸" } else { "·" }, n.name.clone()),
                1 => cell.text(g, if n.is_dir { String::new() } else { olo_kit_base::files::format_size(n.size) }),
                _ => cell.text(g, n.mtime.map(date).unwrap_or_default()),
            }
        })
        .type_select(move |_: &ArchiveWin, i| names.get(i).map(|n| n.name.clone().into()).unwrap_or_default())
        .empty_text(if self.entries.is_some() { "Nothing here." } else { "" })
        .on_select(cx.msg(Msg::Selected))
        .on_open(cx.listener(|v: &mut ArchiveWin, i: &usize, cx| {
            v.open_row(*i, cx);
            cx.invalidate();
        }));
        if let Some(wrong) = self.wants {
            col = col
                .child(
                    StringView::new(if wrong { olo_kit::words::tr("That password isn’t right. Try again:").to_owned() } else { olo_kit::tr!("“{}” is protected by a password.", self.name) })
                        .wrap(true),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(m::SPACING))
                        .child(div().flex_1().child(TextControl::new(cx, &self.field).label("Password:")))
                        .child(Button::new("Open").default(true).on_click(cx.msg(Msg::Password))),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(m::SPACING))
                        .child(olo_kit::widgets::CheckBox::new("Keep it in Passwords", self.keep).id("keep").height(m::CONTROL_HEIGHT).on_toggle(cx.msg_with(|on: &bool| Msg::Keep(*on))))
                        .child(div().flex_1())
                        .child(Button::new("Use Saved Password").id("use-saved").on_click(cx.msg(Msg::UseSaved))),
                );
        }
        col = col.child(div().flex_1().min_h_0().child(list));
        let status: Element = match (&self.busy, &self.note) {
            (Some((f, item)), _) => div()
                .flex()
                .items_center()
                .gap(px(m::SPACING))
                .child(div().w(px(140.0)).child(StatusBar::new(*f).bar_height(10.0)))
                .child(StringView::new(item.clone()).dim(true).cut(true))
                .into_element(),
            (None, Some((t, failed))) => {
                let s = StringView::new(t.clone()).cut(true);
                (if *failed { s.color(olo_kit::style::failure_ink(&p, p.panel_background)) } else { s.dim(true) }).into_element()
            }
            (None, None) => StringView::new(
                self.entries
                    .as_ref()
                    .map(|e| {
                        let bytes = e.iter().map(|x| x.size).fold(0, u64::saturating_add);
                        olo_kit::tr!("{} items in it, {} unpacked", olo_kit::style::thousands(e.len()), olo_kit_base::files::format_size(bytes))
                    })
                    .unwrap_or_default(),
            )
            .dim(true)
            .cut(true)
            .into_element(),
        };
        let any = !self.list.state().selected.is_empty();
        col = col.child(
            div()
                .flex()
                .items_center()
                .gap(px(m::SPACING))
                .child(div().flex_1().min_w_0().child(status))
                .child(Button::new("Extract Selected…").id("extract-selected").enabled(any && self.busy.is_none()).on_click(cx.listener(|v: &mut ArchiveWin, _: &ClickEvent, cx| {
                    v.command("extract-selected", cx);
                })))
                .child(Button::new("Extract All").id("extract-all").default(true).enabled(self.entries.is_some()).on_click(cx.msg(Msg::ExtractAll))),
        );
        div().size_full().flex().flex_col().bg(olo_kit::style::c(p.panel_background)).child(bar).child(col).into_element()
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// "15 Nov 2026, 14:05" (the computer's time).
fn date(t: i64) -> String {
    olo_kit_base::clock::full(t, olo_kit_base::clock::twenty_four_hour())
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::lint::{DRAWN_GUARD, Lint, own_program_with, until_drawn};
    use std::sync::{OnceLock, mpsc};

    pub(super) static OPENED: OnceLock<mpsc::Sender<PathBuf>> = OnceLock::new();

    #[test]
    fn a_seven_zip_member_keeps_its_date_before_1970() {
        use std::time::{Duration, UNIX_EPOCH};

        let dir = crate::test_dir::new("tracker-archive-date-");
        if own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env_clear().env("HOME", dir.path()).env("XDG_RUNTIME_DIR", dir.path()).env("TMPDIR", dir.path()).env("OLO_LANGUAGE", "en").env("TZ", "UTC");
        })
        .is_some()
        {
            return;
        }
        let _lint = Lint::new();
        let file = dir.path().join("Letter.txt");
        let archive = dir.path().join("Letters.7z");
        std::fs::write(&file, "December").unwrap();
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(UNIX_EPOCH - Duration::from_millis(250)).unwrap();
        let cancel = AtomicBool::new(false);
        olo_archive::compress(&[file], olo_archive::Format::SevenZip, &archive, None, &olo_archive::Control::new(&cancel, &mut |_| {})).unwrap();
        let win = olo_kit::open_window(options(&archive), move |cx| ArchiveWin::new(archive, cx));
        until_drawn(&win, "the dated archive member", |view, _| view.busy.is_none() && view.rows.len() == 1);
        let text = olo_kit::lint::drawn(&win, olo_kit::review::drawn_text);
        win.close();
        let expected = olo_kit_base::clock::full(-1, olo_kit_base::clock::twenty_four_hour());
        assert!(text.iter().any(|run| run.label == expected), "missing {expected}");
    }

    #[test]
    fn a_protected_archive_fits_each_third_of_the_screen() {
        let dir = crate::test_dir::new("tracker-protected-");
        if own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env_clear().env("HOME", dir.path()).env("XDG_RUNTIME_DIR", dir.path()).env("TMPDIR", dir.path()).env("OLO_LANGUAGE", "en");
        })
        .is_some()
        {
            return;
        }
        let _lint = Lint::new();
        let file = dir.path().join("Plans.txt");
        let path = dir.path().join("Meeting notes for next week.7z");
        std::fs::write(&file, "Plans").unwrap();
        let cancel = AtomicBool::new(false);
        olo_archive::compress(&[file], olo_archive::Format::SevenZip, &path, Some("fixture"), &olo_archive::Control::new(&cancel, &mut |_| {})).unwrap();
        for (width, height) in [(407., 753.), (1254., 226.)] {
            let mut options = options(&path);
            options.size = (width, height);
            let source = path.clone();
            let win = olo_kit::open_window(options, move |cx| ArchiveWin::new(source, cx));
            until_drawn(&win, "the protected archive", |view, _| view.busy.is_none());
            let tree = olo_kit::lint::drawn(&win, |cx| olo_kit::agent::tree(cx));
            win.close();
            assert_eq!((tree.width as f32, tree.height as f32), (width, height));
            let heading = tree.nodes.iter().find(|n| n.name.as_deref() == Some("Name") && n.role == "ColumnHeader").unwrap();
            let button = tree.nodes.iter().find(|n| n.name.as_deref() == Some("Extract All")).unwrap();
            assert!(heading.y + heading.height <= button.y && button.y + button.height <= height - m::WINDOW_INSET, "no room for the archive list at {width} × {height}");
            for label in ["Password", "Open", "Keep it in Passwords", "Use Saved Password"] {
                let item = tree.nodes.iter().find(|n| n.name.as_deref() == Some(label)).unwrap_or_else(|| panic!("missing {label}"));
                assert!(item.enabled && !item.offscreen && item.width > 0.0 && item.height > 0.0);
                assert!(item.x >= 0.0 && item.y >= 0.0 && item.x + item.width <= width && item.y + item.height <= height, "{label} at {width} × {height}");
            }
        }
    }

    #[test]
    fn a_damaged_archive_has_a_localized_explanation_and_keeps_the_reason() {
        let dir = crate::test_dir::new("tracker-damaged-");
        if own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env_clear().env("HOME", dir.path()).env("XDG_RUNTIME_DIR", dir.path()).env("TMPDIR", dir.path()).env("OLO_LANGUAGE", "de");
            child.env("OLO_DATA", olo_xdg::data_dirs().iter().find(|d| d.join("words/de.txt").is_file()).expect("the German catalog"));
        })
        .is_some()
        {
            return;
        }
        let _lint = Lint::new();
        let path = dir.path().join("letters.zip");
        let mut bytes = [0; 128];
        bytes[..4].copy_from_slice(b"PK\x03\x04");
        std::fs::write(&path, bytes).unwrap();
        let Err(olo_archive::Error::Bad(reason)) = olo_archive::list(&path, None, &AtomicBool::new(false)) else { panic!("expected a damaged Zip") };
        let open = || {
            let source = path.clone();
            let win = olo_kit::open_window(options(&path), move |cx| ArchiveWin::new(source, cx));
            until_drawn(&win, "the archive message", |view, _| view.busy.is_none());
            let nodes = olo_kit::lint::nodes(&win);
            win.close();
            nodes.into_iter().filter_map(|n| n.name).collect::<Vec<_>>()
        };
        let labels = open();
        assert!(labels.iter().any(|s| s.starts_with("Das Archiv ist beschädigt") && s.matches(reason.as_str()).count() == 1), "{labels:?}");
        std::fs::write(&path, b"plain text").unwrap();
        assert!(open().iter().any(|s| s == "Olo kann dieses Archiv nicht lesen."));
    }

    #[test]
    fn opening_a_replaced_archive_reads_the_new_member() {
        let dir = crate::test_dir::new("tracker-archive-");
        let test = "archive_win::tests::opening_a_replaced_archive_reads_the_new_member";
        if own_program_with(test, |child| {
            child.env_clear().env("HOME", dir.path()).env("XDG_CACHE_HOME", dir.path()).env("TMPDIR", dir.path()).env("XDG_RUNTIME_DIR", dir.path());
        })
        .is_some()
        {
            return;
        }
        let _lint = Lint::new();
        let (opened, files) = mpsc::channel();
        OPENED.set(opened).unwrap();
        let member = dir.path().join("letter.txt");
        let path = dir.path().join("letters.tar");
        let replace = |text: &str, in_place: bool| {
            std::fs::write(&member, text).unwrap();
            let next = dir.path().join("next.tar");
            let cancel = AtomicBool::new(false);
            olo_archive::compress(std::slice::from_ref(&member), olo_archive::Format::Tar, &next, None, &olo_archive::Control::new(&cancel, &mut |_| {})).unwrap();
            if in_place {
                std::fs::copy(&next, &path).unwrap();
            } else {
                std::fs::rename(&next, &path).unwrap();
            }
            let file = std::fs::File::open(&path).unwrap();
            file.set_modified(std::time::UNIX_EPOCH).unwrap();
            file.metadata().unwrap().len()
        };
        let len = replace("one", false);
        let source = path.clone();
        let win = olo_kit::open_window(options(&path), move |cx| ArchiveWin::new(source, cx));
        let open = |expected: &str| {
            until_drawn(&win, "the archive's first row", |view, _| view.busy.is_none() && view.rows.len() == 1);
            win.update(|view, cx| view.open_row(0, cx));
            let copy = files.recv_timeout(DRAWN_GUARD).expect("the archive did not open the selected file");
            assert!(copy.starts_with(olo_xdg::cache_dir()));
            assert_eq!(std::fs::read_to_string(&copy).unwrap(), expected);
            copy
        };
        let first = open("one");
        assert_eq!(open("one"), first);
        assert_eq!(replace("two", false), len);
        assert_ne!(open("two"), first);
        assert_eq!(replace("six", true), len);
        open("six");
        win.close();
    }
}
