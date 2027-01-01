//! Go to File or Folder (as Finder's Go to Folder): a small window where
//! a path is typed or pasted (one in the clipboard is there already,
//! selected, so Return goes at once), the names in its folder that
//! what's typed could be are listed under it (each folder read once,
//! off the looper; Tab completes, ↑↓ choose), and Go hands the path
//! back. Tracker's Go menu opens it (a folder opens, a file shows
//! selected in its folder's window), and so does every Open, Save and
//! folder panel ([`crate::file_panel`]: the panel goes to the folder, or
//! to the file's folder with the file selected), by the same keys
//! ([`shortcut`]). A relative path is from the folder it was asked in.
//!
//! Whose names they are is the opener's ([`Names`]): Tracker lists its
//! own entries (its icons and marks), the panel plain ones ([`Plain`]).

use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    marker::PhantomData,
    path::{Path, PathBuf},
    sync::Arc,
};

use olo_interface::{
    Bounds, Child, ClickEvent, Cx, Element, InteractiveElement as _, IntoElement as _, KeyDownEvent, Painter, ParentElement as _, SharedString, Styled as _, View, WindowCx, WindowHandle, div, point,
    px,
};
use olo_kit_base::{
    files::{self, Kind},
    keys::Shortcut,
    metrics as m,
    tracker::RexPath,
};

use crate::{
    WindowOptions, icons, style,
    widgets::{
        Button, StringView, TextControl, TextField, TextFieldEvent,
        list::{Cell, Column, ColumnListView, ListModel},
        text_field,
    },
};

/// The window's size: the field, a few names, the buttons.
pub const WIDTH: f32 = 520.0;
pub const HEIGHT: f32 = 300.0;

/// The profile's entry for it (Preferences ▸ Keyboard): Tracker's, which
/// the panels take too.
pub const KEYS: &str = "tracker.go-to";

/// The keys that open it, as an app presses them: the profile's
/// ([`KEYS`]), ⇧⌘G unless changed.
pub fn shortcut() -> Shortcut {
    olo_kit_base::keys::shortcut_of(KEYS).unwrap_or(Shortcut::command(crate::keys::evdev("g")).shifted())
}

/// The names of a folder, as the window lists them.
pub trait Names: 'static {
    type Entry: Clone + Send + 'static;
    /// What's in `dir`, hidden names too (called off the looper).
    fn list(dir: &Path) -> Vec<Self::Entry>;
    fn name(e: &Self::Entry) -> &str;
    /// The name as stored on disk, separate from its display label.
    fn raw_name(e: &Self::Entry) -> &OsStr {
        OsStr::new(Self::name(e))
    }
    fn is_dir(e: &Self::Entry) -> bool;
    /// Its row: its icon and its name.
    fn cell(cell: &mut Cell, g: &mut Painter, e: &Self::Entry);
    /// What its row shows, as a number that changes when it does.
    fn key(e: &Self::Entry) -> u64;
}

/// A folder's names as they are on disk: a folder's icon or its kind's.
pub struct Plain;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlainName {
    pub name: String,
    pub raw_name: OsString,
    pub is_dir: bool,
    pub kind: Kind,
}

impl Names for Plain {
    type Entry = PlainName;

    fn list(dir: &Path) -> Vec<PlainName> {
        use std::os::unix::fs::PermissionsExt;
        let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
        let mut names: Vec<PlainName> = rd
            .flatten()
            .filter_map(|e| {
                let meta = std::fs::metadata(e.path()).or_else(|_| e.metadata()).ok()?;
                let is_dir = meta.is_dir();
                let raw_name = e.file_name();
                let name = files::display_basename(&raw_name);
                Some(PlainName { name, raw_name, is_dir, kind: files::kind_for(&e.path(), is_dir, meta.permissions().mode()) })
            })
            .collect();
        names.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())).then_with(|| a.raw_name.cmp(&b.raw_name)));
        names
    }

    fn name(e: &PlainName) -> &str {
        &e.name
    }

    fn raw_name(e: &PlainName) -> &OsStr {
        &e.raw_name
    }

    fn is_dir(e: &PlainName) -> bool {
        e.is_dir
    }

    fn cell(cell: &mut Cell, g: &mut Painter, e: &PlainName) {
        let ir = style::snap_centred(g, point(cell.bounds.left() + px(m::CELL_INSET + 8.0), cell.bounds.center().y), 16.0, 16.0);
        icons::paint(g, ir, if e.is_dir { "folder" } else { e.kind.icon() });
        cell.bounds = Bounds::from_corners(point(ir.right(), cell.bounds.top()), cell.bounds.bottom_right());
        cell.text(g, e.name.clone());
    }

    fn key(e: &PlainName) -> u64 {
        style::key((&e.raw_name, e.is_dir, e.kind.icon()))
    }
}

/// The path `text` names, if it names one: absolute, from home (`~`,
/// `~/…`), a `file://` or `rex://HOST/PATH` URI, or relative to `base`;
/// quoted or with a trailing newline as copied. None for nothing or more
/// than a line.
pub fn parse(text: &str, base: &Path) -> Option<PathBuf> {
    if let Some((_, path)) = files::written_path(text) {
        if let Some(local) = RexPath::from_path(&path).and_then(|r| r.local_path()) {
            return Some(local);
        }
        return Some(path);
    }
    // Keep spaces in a relative name, as written_path does for an
    // absolute one. Only a copied line ending comes off the end.
    let t = text.trim_start().trim_end_matches(['\r', '\n']);
    if t.is_empty() || t.contains(['\r', '\n']) {
        return None;
    }
    let unquoted = ['"', '\''].iter().find_map(|q| t.strip_prefix(*q).and_then(|t| t.trim_end().strip_suffix(*q))).unwrap_or(t);
    if let Some(rex) = RexPath::from_path(base) {
        return Some(rex.join(unquoted).to_path_buf());
    }
    Some(base.join(unquoted))
}

/// A path in the clipboard's text, as it's to be shown in the field:
/// only one written whole (absolute, from home as written, a `file://`
/// or `rex://` URI), not any word that could be a name here.
fn clipboard_path(text: &str) -> Option<String> {
    let (shown, path) = files::written_path(text)?;
    if files::written_path(&shown).is_none_or(|(_, decoded)| decoded != path) {
        return local_file_uri(&path);
    }
    Some(shown)
}

/// The most of one form of the clipboard read for a path: a list of one
/// file, or one path as text, is far smaller.
const COPIED_MOST: usize = 64 << 10;

/// The path one form of the clipboard (`form`) names, as the field shows
/// it: a list of files' one entry exactly, if it's a file here (a Rex
/// path only as `rex://local`), else a path written whole in its text. `Some(None)` names none and stops
/// there (a list of several entries, of one that isn't a file here, or
/// one that can't be read); None goes on to the next form (an empty
/// list, or one not given).
fn copied_path(form: &str, data: crate::clipboard::Transfer) -> Option<Option<String>> {
    let list = olo_kit_base::clipboard::FILES.contains(&form);
    let data = match data {
        Ok(data) => data,
        Err(crate::clipboard::ReadError::TooLarge) if list => return Some(None),
        Err(_) => return None,
    };
    if !list {
        return Some(clipboard_path(std::str::from_utf8(&data).ok()?));
    }
    let Some((uris, _)) = olo_kit_base::clipboard::copied_uris(form, &data) else {
        return Some(None);
    };
    match &uris[..] {
        [] => None,
        [uri] => Some(match &files::uri_list_paths(uri)[..] {
            [path] if RexPath::is_rex(path) => RexPath::from_path(path).and_then(|r| r.local_path()).and_then(|p| clipboard_path(&files::file_uri(&p))),
            [path] => clipboard_path(&files::file_uri(path)),
            _ => None,
        }),
        _ => Some(None),
    }
}

fn local_file_uri(path: &Path) -> Option<String> {
    if path.is_absolute() { Some(files::file_uri(path)) } else { Some(files::file_uri(&std::path::absolute(path).ok()?)) }
}

/// The folder `text`'s last name is looked for in, and that name so far
/// (a path ending in `/` is the folder itself, nothing typed in it yet).
fn split(text: &str, base: &Path) -> Option<(PathBuf, OsString)> {
    let t = text.trim_start().trim_end_matches(['\r', '\n']);
    if let Some(rest) = t.strip_prefix(olo_kit_base::tracker::REX_SCHEME) {
        let (_, path) = files::written_path(t)?;
        let rex = RexPath::from_path(&path);
        if !rest.contains('/') {
            let prefix = rex.map_or_else(|| rest.to_owned(), |r| r.host);
            return Some((PathBuf::from(olo_kit_base::tracker::REX_SCHEME), prefix.into()));
        }
        let rex = rex?;
        if let Some(local) = rex.local_path() {
            return split_local(local, t.ends_with('/') || rex.path == "~");
        }
        if t.ends_with('/') || rex.path == "~" {
            return Some((rex.to_path_buf(), OsString::new()));
        }
        let parent = rex.parent()?;
        return Some((parent.to_path_buf(), rex.file_name().into()));
    }
    let path = parse(text, base)?;
    if let Some(rex) = RexPath::from_path(&path) {
        if t.ends_with('/') {
            return Some((rex.to_path_buf(), OsString::new()));
        }
        let parent = rex.parent()?;
        return Some((parent.to_path_buf(), rex.file_name().into()));
    }
    split_local(path, t.ends_with('/') || t == "~")
}

fn split_local(path: PathBuf, folder: bool) -> Option<(PathBuf, OsString)> {
    if folder { Some((path, OsString::new())) } else { Some((path.parent()?.to_owned(), path.file_name()?.to_owned())) }
}

fn folded_bytes(name: &OsStr) -> Vec<u8> {
    let mut folded = Vec::with_capacity(name.len());
    for chunk in name.as_encoded_bytes().utf8_chunks() {
        folded.extend_from_slice(chunk.valid().to_lowercase().as_bytes());
        folded.extend_from_slice(chunk.invalid());
    }
    folded
}

/// The names in a folder `prefix` could be the start of: case aside, and
/// hidden ones only for a prefix that starts with a dot, as a shell's.
fn matching<N: Names>(entries: &[N::Entry], prefix: &OsStr) -> Vec<N::Entry> {
    let p = folded_bytes(prefix);
    entries
        .iter()
        .filter(|e| {
            let raw = N::raw_name(e);
            (p.starts_with(b".") || !raw.as_encoded_bytes().starts_with(b".")) && (p.is_empty() || folded_bytes(raw).starts_with(&p))
        })
        .cloned()
        .collect()
}

fn leading_text(name: &OsStr) -> &str {
    name.as_encoded_bytes().utf8_chunks().next().map_or("", |chunk| chunk.valid())
}

/// Extend incomplete matches only as far as their text agrees. A raw
/// byte has no spelling in this prefix.
fn common_completion<N: Names>(matches: &[N::Entry]) -> Option<String> {
    let first = matches.first()?;
    let fold = |s: &str| s.chars().flat_map(char::to_lowercase).collect::<Vec<char>>();
    let first = leading_text(N::raw_name(first));
    let f = fold(first);
    let mut agree = f.len();
    for e in &matches[1..] {
        let n = fold(leading_text(N::raw_name(e)));
        agree = agree.min(f.iter().zip(&n).take_while(|(a, b)| a == b).count());
    }
    let mut used = 0;
    let common: String = first
        .chars()
        .take_while(|c| {
            used += c.to_lowercase().count();
            used <= agree
        })
        .collect();
    (!common.is_empty()).then_some(common)
}

/// A path as Olo shows one to a person: the home folder written `~`.
/// (What the panel's go-to window reads back, and an app names a
/// folder with when it isn't the one a panel shows.)
pub fn shown(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into());
    match path.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// The window's options: a dialog over the window it was asked in (never
/// a tab in its group).
pub fn window_options() -> WindowOptions {
    WindowOptions::new("Go to File or Folder", WIDTH, HEIGHT).min_size(360.0, 200.0).dialog().child()
}

/// Opens it for paths from `base`, with what's typed already (`text`: a
/// `/` or `~` typed where it was asked): `on_go` is told the path that's
/// there once, as the window closes.
pub fn open<N: Names>(base: PathBuf, text: impl Into<String>, on_go: impl Fn(PathBuf) + Send + 'static) -> WindowHandle<GoTo<N>> {
    let text = text.into();
    crate::open_window(window_options(), move |cx| GoTo::<N>::new(base, text, Box::new(on_go), cx))
}

/// What the window is told by its workers.
pub enum GoMsg<E> {
    /// What the clipboard held as the window opened: a path to put in, if
    /// it held one.
    Copied(Option<String>),
    /// A folder read.
    Read(PathBuf, Vec<E>),
}

enum GoError {
    MissingHost,
    MissingPath(String),
}

pub struct GoTo<N: Names> {
    field: Child<TextField>,
    /// Where a relative path starts (the folder of the window it was
    /// asked in).
    base: PathBuf,
    list: ListModel,
    /// What the typed path's last name could be, in its folder.
    pub matches: Vec<N::Entry>,
    /// Folders read, each once.
    read: HashMap<PathBuf, Arc<Vec<N::Entry>>>,
    reading: HashSet<PathBuf>,
    /// A row chosen with ↑↓, which Return takes.
    chosen: bool,
    /// Ignore a late answer after another name is typed or chosen.
    checking: Option<PathBuf>,
    /// The clipboard has been looked at for a path (put in, if any).
    clipboard_read: bool,
    error: Option<GoError>,
    on_go: Box<dyn Fn(PathBuf) + Send>,
    names: PhantomData<N>,
}

impl<N: Names> GoTo<N> {
    pub fn new(base: PathBuf, text: String, on_go: Box<dyn Fn(PathBuf) + Send>, cx: &mut Cx<Self>) -> GoTo<N> {
        let typed = !text.is_empty();
        let field = text_field(cx, |f| f.hint("A path: /…, ~/…, rex://host/… or a name here").name("Go to").trim_pasted_line_endings().with_text(text));
        if typed {
            field.update(cx, |f, cx| f.caret_to_end(cx));
        } else {
            // A path copied, ready to go to (read off the looper; put in
            // unless something's been typed by then): a copied file by its
            // list's URI, which names it exactly, else the text.
            let to = cx.messenger();
            crate::clipboard::paste_bounded_first(
                |offered| {
                    let forms = olo_kit_base::clipboard::FILES.into_iter().chain(crate::clipboard::TEXT_TYPES);
                    forms.filter(|form| offered.iter().any(|t| t == form)).map(|form| (form, COPIED_MOST)).collect()
                },
                copied_path,
                move |found| {
                    to.send(GoMsg::Copied(found.flatten()));
                },
            );
        }
        field.focus(cx);
        cx.subscribe(&field, |g: &mut GoTo<N>, e: &TextFieldEvent, cx| match e {
            TextFieldEvent::Changed => {
                g.checking = None;
                g.error = None;
                g.chosen = false;
                g.update_matches(cx);
            }
            TextFieldEvent::Entered => g.go(cx),
            TextFieldEvent::Typed(_) => {}
        });
        let mut g = GoTo {
            field,
            base,
            list: ListModel::new(false),
            matches: Vec::new(),
            read: HashMap::new(),
            reading: HashSet::new(),
            chosen: false,
            checking: None,
            clipboard_read: false,
            error: None,
            on_go,
            names: PhantomData,
        };
        g.update_matches(cx);
        g
    }

    fn text(&self, cx: &WindowCx) -> String {
        self.field.read(cx).text().to_owned()
    }

    /// The names the typed path could go on to, from its folder as read
    /// (read now, on a worker, if it hasn't been).
    fn update_matches(&mut self, cx: &mut Cx<Self>) {
        // (Its rows are new: a press held on an old one does nothing when
        // it's let go.)
        self.list.rows_replaced();
        let Some((dir, prefix)) = split(self.field.read(cx).text(), &self.base) else {
            self.matches.clear();
            cx.invalidate();
            return;
        };
        match self.read.get(&dir) {
            Some(entries) => self.matches = matching::<N>(entries, &prefix),
            None => {
                self.matches.clear();
                if self.reading.insert(dir.clone()) {
                    let to = cx.messenger();
                    std::thread::spawn(move || {
                        let entries = N::list(&dir);
                        to.send(GoMsg::Read(dir, entries));
                    });
                }
            }
        }
        {
            let mut st = self.list.state_mut();
            st.selected.clear();
            st.cursor = None;
        }
        cx.invalidate();
    }

    /// The typed path's last name as `name` (a folder's with `/`).
    fn put(&mut self, name: &OsStr, folder: bool, cx: &mut Cx<Self>) {
        let text = self.text(cx);
        let Some((dir, _)) = split(&text, &self.base) else { return };
        let keep = text.rfind('/').map_or("", |i| &text[..=i]);
        let slash = if folder { "/" } else { "" };
        let mut new = format!("{keep}{}{slash}", name.to_string_lossy());
        if dir == Path::new(olo_kit_base::tracker::REX_SCHEME) {
            let Some(host) = name.to_str() else { return };
            let uri = RexPath::new(host, "/").to_uri();
            new = format!("{}{slash}", uri.trim_end_matches('/'));
        } else if let Some(remote) = RexPath::from_path(&dir) {
            // A remote name comes from a listing as text. Escape it
            // once when putting it in the URI, including a literal %.
            let Some(name) = name.to_str() else { return };
            let target = remote.join(name);
            if new.contains(['\r', '\n']) || parse(&new, &self.base) != Some(target.to_path_buf()) {
                new = format!("{}{slash}", target.to_uri());
            }
        } else {
            let target = dir.join(name);
            if text.trim_start().starts_with("file://") || parse(&new, &self.base).as_deref() != Some(&target) {
                let Some(uri) = local_file_uri(&target) else { return };
                new = format!("{uri}{slash}");
            }
        }
        self.field.update(cx, |f, cx| {
            f.set_text(new, cx);
            f.caret_to_end(cx);
        });
        // (Set, not typed: no `Changed` from the field.)
        self.checking = None;
        self.error = None;
        self.chosen = false;
        self.update_matches(cx);
    }

    fn put_entry(&mut self, entry: &N::Entry, cx: &mut Cx<Self>) {
        self.put(N::raw_name(entry), N::is_dir(entry), cx);
    }

    /// Tab: the chosen name, else as far as the names agree. False with
    /// none to complete to (Tab goes on to the next control then).
    fn complete(&mut self, cx: &mut Cx<Self>) -> bool {
        let chosen = self.list.state().single().and_then(|i| self.matches.get(i)).cloned();
        if let Some(entry) = chosen.or_else(|| (self.matches.len() == 1).then(|| self.matches[0].clone())) {
            self.put_entry(&entry, cx);
            return true;
        }
        let Some((_, prefix)) = split(self.field.read(cx).text(), &self.base) else { return false };
        let Some(prefix) = prefix.to_str() else { return false };
        let Some(common) = common_completion::<N>(&self.matches).filter(|common| common.to_lowercase().starts_with(&prefix.to_lowercase())) else { return false };
        self.put(OsStr::new(&common), false, cx);
        true
    }

    /// ↑↓: the next name up or down.
    fn step(&mut self, by: isize, cx: &mut Cx<Self>) {
        if self.matches.is_empty() {
            return;
        }
        let last = self.matches.len() as isize - 1;
        let at = self.list.state().single().map_or(if by > 0 { 0 } else { last }, |i| (i as isize + by).clamp(0, last)) as usize;
        self.list.state_mut().select(at);
        self.list.reveal(cx, at);
        self.checking = None;
        self.chosen = true;
        cx.invalidate();
    }

    /// Return or Go: the name chosen with ↑↓ (put in first), else what's
    /// typed. What's there is handed back; nothing there, it says so.
    fn go(&mut self, cx: &mut Cx<Self>) {
        let chosen = self.list.state().single().and_then(|i| self.matches.get(i)).cloned();
        if self.chosen
            && let Some(e) = chosen
        {
            self.chosen = false;
            return self.put_entry(&e, cx);
        }
        let text = self.text(cx);
        if text.trim() == olo_kit_base::tracker::REX_SCHEME {
            self.error = Some(GoError::MissingHost);
            cx.invalidate();
            return;
        }
        let Some(path) = parse(&text, &self.base) else { return };
        if RexPath::is_rex(&path) {
            (self.on_go)(path);
            return cx.close_window();
        }
        if self.checking.as_ref() == Some(&path) {
            return;
        }
        self.checking = Some(path.clone());
        let view = cx.view_handle();
        olo_app::pool::run(move || {
            let exists = std::fs::symlink_metadata(&path).is_ok();
            view.update(move |v, cx| {
                if v.checking.as_ref() != Some(&path) || v.text(cx) != text {
                    return;
                }
                v.checking = None;
                if exists {
                    (v.on_go)(path);
                    cx.close_window();
                } else {
                    v.error = Some(GoError::MissingPath(files::display_basename(OsStr::new(&shown(&path)))));
                    cx.invalidate();
                }
            });
        })
        .detach();
    }
}

impl<N: Names> View for GoTo<N> {
    type Message = GoMsg<N::Entry>;

    fn message(&mut self, message: GoMsg<N::Entry>, cx: &mut Cx<Self>) {
        match message {
            GoMsg::Copied(p) => {
                self.clipboard_read = true;
                if let Some(p) = p
                    && self.text(cx).is_empty()
                {
                    self.field.update(cx, |f, cx| {
                        f.set_text(p, cx);
                        f.select_all_text(cx);
                    });
                    self.update_matches(cx);
                }
            }
            GoMsg::Read(dir, entries) => {
                self.reading.remove(&dir);
                // (The rows are made again only for the folder the typed
                // path is in now: one read for a path typed before is kept
                // for later, and the name chosen stays chosen.)
                let now = split(self.field.read(cx).text(), &self.base).is_some_and(|(d, _)| d == dir);
                self.read.insert(dir, Arc::new(entries));
                if now {
                    self.update_matches(cx);
                }
            }
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let list = ColumnListView::new(cx, "go-to-names", &self.list, vec![Column::new("Name", 120.0)], self.matches.len(), |g: &GoTo<N>, cell, painter| {
            let Some(e) = g.matches.get(cell.row) else { return };
            N::cell(cell, painter, e);
        })
        // (Each key typed says what the window shows: a name still
        // matching isn't drawn again.)
        .row_key(|g: &GoTo<N>, row| g.matches.get(row).map_or(0, N::key))
        .no_header()
        .empty_text(SharedString::from(""))
        .on_select(cx.listener(|_: &mut GoTo<N>, _: &(), cx| cx.invalidate()))
        .on_open(cx.listener(|g: &mut GoTo<N>, i: &usize, cx| {
            if let Some(e) = g.matches.get(*i).cloned() {
                g.put_entry(&e, cx);
            }
        }));
        // Keep a long path on one line, with the full message in its tip.
        let note = match &self.error {
            Some(GoError::MissingPath(path)) => StringView::new(olo_kit_base::tr!("There’s nothing at {}.", path)).cut(true),
            Some(GoError::MissingHost) => StringView::new("Enter a host name after “rex://”.").wrap(true),
            None => StringView::new("Tab completes a name. ↑↓ choose one.").dim(true).wrap(true),
        };
        div()
            .size_full()
            .p(px(m::WINDOW_INSET))
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            // Tab completes, while there's a name to complete to, rather
            // than taking the keyboard to the next control; ↑↓ choose.
            .capture_key_down(cx.listener(|g: &mut GoTo<N>, e: &KeyDownEvent, cx| {
                let k = &e.keystroke;
                match k.key.as_str() {
                    "tab" if !k.modifiers.shift && !k.modifiers.modified() => {
                        if !g.complete(cx) {
                            return;
                        }
                    }
                    "down" => g.step(1, cx),
                    "up" => g.step(-1, cx),
                    "escape" => cx.close_window(),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(TextControl::new(cx, &self.field).label("Go to:"))
            .child(div().flex_1().min_h_0().flex().flex_col().child(list))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(m::SPACING))
                    .items_center()
                    .child(div().flex_1().min_w_0().child(note))
                    .child(Button::new("Cancel").min_width(80.0).on_click(|_: &ClickEvent, cx| cx.close_window()))
                    .child(Button::new("Go").default(true).min_width(80.0).on_click(cx.listener(|g: &mut GoTo<N>, _: &ClickEvent, cx| g.go(cx)))),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_as_typed_and_copied() {
        let base = Path::new("/srv/here");
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into());
        assert_eq!(parse("/etc/hosts", base), Some(PathBuf::from("/etc/hosts")));
        assert_eq!(parse("  /etc/hosts\n", base), Some(PathBuf::from("/etc/hosts")));
        assert_eq!(parse("\"/a b/c\"", base), Some(PathBuf::from("/a b/c")));
        assert_eq!(parse("'/a b/c'", base), Some(PathBuf::from("/a b/c")));
        assert_eq!(parse("~", base), Some(home.clone()));
        assert_eq!(parse("~/Documents", base), Some(home.join("Documents")));
        assert_eq!(parse("file:///tmp/a%20b", base), Some(PathBuf::from("/tmp/a b")));
        assert_eq!(parse("src/main.rs", base), Some(PathBuf::from("/srv/here/src/main.rs")));
        assert_eq!(parse("", base), None);
        assert_eq!(parse("/a\n/b", base), None);
        // Only something that is a path is taken from the clipboard.
        assert_eq!(clipboard_path("/var/log\n"), Some("/var/log".to_owned()));
        assert_eq!(clipboard_path("'~/Documents/a b'"), Some("~/Documents/a b".to_owned()));
        assert_eq!(clipboard_path("file:///tmp/a%20b"), Some("/tmp/a b".to_owned()));
        assert_eq!(clipboard_path("hello"), None);
        assert_eq!(split("/usr/lo", base), Some((PathBuf::from("/usr"), "lo".into())));
        assert_eq!(split("/usr/", base), Some((PathBuf::from("/usr/"), OsString::new())));
        assert_eq!(shown(&home.join("Pictures")), "~/Pictures");
        assert_eq!(shown(Path::new("/etc")), "/etc");
        // Remote rex:// paths & host completion.
        let rbase = Path::new("rex://dev-box/home/dev");
        assert_eq!(parse("src/olo", rbase), Some(PathBuf::from("rex://dev-box/home/dev/src/olo")));
        assert_eq!(parse("rex://dev-box/var/log", base), Some(PathBuf::from("rex://dev-box/var/log")));
        assert_eq!(clipboard_path("rex://dev-box/home/dev\n"), Some("rex://dev-box/home/dev".to_owned()));
        assert_eq!(split("rex://dev", base), Some((PathBuf::from("rex://"), "dev".into())));
        assert_eq!(split("rex://dev-box/", base), Some((PathBuf::from("rex://dev-box/"), OsString::new())));
        assert_eq!(split("rex://dev-box/home/de", base), Some((PathBuf::from("rex://dev-box/home"), "de".into())));
        assert_eq!(split("rex://dev-box/home/dev/", base), Some((PathBuf::from("rex://dev-box/home/dev"), OsString::new())));
    }

    #[test]
    fn copied_file_uris_keep_non_utf8_names() {
        use std::os::unix::ffi::OsStrExt as _;

        let encoded = "file:///tmp/notes-%FF.txt";
        let shown = clipboard_path(encoded).unwrap();
        let path = parse(&shown, Path::new("/")).unwrap();
        assert_eq!(path.as_os_str().as_bytes(), b"/tmp/notes-\xff.txt");
    }

    #[test]
    fn choosing_the_two_namesakes_hands_back_two_different_paths() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _};

        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("go-to-namesakes-");
        let raw = dir.path().join(OsStr::from_bytes(b"Draft-\xff.txt"));
        let twin = dir.path().join("Draft-\u{fffd}.txt");
        std::fs::write(&raw, "original").unwrap();
        std::fs::write(&twin, "namesake").unwrap();
        let mut chosen = Vec::new();
        let guard = crate::lint::DRAWN_GUARD;
        for row in 0..2 {
            let (send, replies) = std::sync::mpsc::channel();
            let window = open::<Plain>(dir.path().to_owned(), "Draft", move |path| send.send(path).unwrap());
            crate::lint::until_drawn(&window, "the two matching names", |v, _| v.matches.len() == 2);
            for _ in 0..=row {
                crate::lint::drawn(&window, |cx| cx.headless_key("down")).recv_timeout(guard).unwrap();
            }
            crate::lint::drawn(&window, |cx| cx.headless_key("enter")).recv_timeout(guard).unwrap();
            crate::lint::drawn(&window, |cx| cx.headless_key("enter")).recv_timeout(guard).unwrap();
            chosen.push(replies.recv_timeout(guard).unwrap());
        }
        assert!(chosen.contains(&raw) && chosen.contains(&twin), "{chosen:?}");
    }

    #[test]
    fn pasting_a_path_and_pressing_return_keeps_only_the_spaces_in_the_name() {
        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("go-to-paste-");
        let plain = dir.path().join("Draft");
        let spaced = dir.path().join("Draft ");
        std::fs::write(&plain, "plain").unwrap();
        std::fs::write(&spaced, "spaced").unwrap();
        let uri = files::file_uri(&plain);
        let guard = crate::lint::DRAWN_GUARD;
        for (text, expected) in [
            (uri.clone(), &plain),
            (plain.display().to_string(), &plain),
            (format!("{uri} "), &spaced),
            (spaced.display().to_string(), &spaced),
            (files::file_uri(&spaced), &spaced),
            ("Draft ".to_owned(), &spaced),
        ] {
            for ending in ["", "\n", "\r\n"] {
                let (send, replies) = std::sync::mpsc::channel();
                let window = open::<Plain>(dir.path().to_owned(), "Draft", move |path| send.send(path).unwrap());
                let pasted = format!("{text}{ending}");
                crate::lint::drawn(&window, move |cx| {
                    cx.update_main_view(|v: &mut GoTo<Plain>, cx| {
                        v.field.update(cx, |f, cx| {
                            f.select_all_text(cx);
                            f.insert(&pasted, cx);
                        });
                    });
                });
                crate::lint::drawn(&window, |cx| cx.headless_key("enter")).recv_timeout(guard).unwrap();
                assert_eq!(replies.recv_timeout(guard).unwrap(), *expected, "{text:?} with ending {ending:?}");
            }
        }
    }

    #[test]
    fn a_file_uri_names_the_same_file_after_paste_typing_and_undo() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _};

        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("go-to-raw-folder-");
        let folder = dir.path().join(OsStr::from_bytes(b"Folder-\xff"));
        let sub = folder.join("Sub");
        std::fs::create_dir_all(&sub).unwrap();
        for parent in [&folder, &sub] {
            std::fs::write(parent.join("A B"), "space").unwrap();
            std::fs::write(parent.join("A%20B"), "percent").unwrap();
        }
        let uri = files::file_uri(&folder);
        let guard = crate::lint::DRAWN_GUARD;
        let mut chosen = Vec::new();
        for edit in ["paste", "type", "undo", "subfolder", "space"] {
            let (send, replies) = std::sync::mpsc::channel();
            let completing_sub = edit == "subfolder";
            let initial = if completing_sub { format!("{uri}/S") } else { "Folder".into() };
            let window = open::<Plain>(dir.path().to_owned(), initial, move |path| send.send(path).unwrap());
            crate::lint::until_drawn(&window, "the folder match", |v, _| v.matches.len() == 1);
            crate::lint::drawn(&window, |cx| cx.headless_key("tab")).recv_timeout(guard).unwrap();
            let prefix = if completing_sub { format!("{uri}/Sub/") } else { format!("{uri}/") };
            let field = |cx: &mut WindowCx| cx.update_main_view(|v: &mut GoTo<Plain>, cx| v.text(cx)).unwrap();
            assert_eq!(crate::lint::drawn(&window, field), prefix);
            match edit {
                "paste" => {
                    let pasted = format!("{prefix}A%20B");
                    crate::lint::drawn(&window, move |cx| {
                        cx.update_main_view(|v: &mut GoTo<Plain>, cx| {
                            v.field.update(cx, |f, cx| {
                                f.select_all_text(cx);
                                f.insert(&pasted, cx);
                            });
                        });
                    });
                }
                _ => {
                    let suffix = if edit == "space" { "A B" } else { "A%20B" };
                    crate::lint::drawn(&window, move |cx| cx.headless_text_input(olo_interface::TextInputEvent::Insert(suffix.into())));
                    assert_eq!(crate::lint::drawn(&window, field), format!("{prefix}{suffix}"));
                    if edit == "undo" {
                        crate::lint::drawn(&window, |cx| {
                            cx.update_main_view(|v: &mut GoTo<Plain>, cx| {
                                v.field.update(cx, |f, cx| {
                                    f.select_all_text(cx);
                                    f.insert("x", cx);
                                });
                            });
                        });
                        assert_eq!(crate::lint::drawn(&window, field), "x");
                        crate::lint::drawn(&window, |cx| {
                            cx.update_main_view(|v: &mut GoTo<Plain>, cx| v.field.update(cx, |f, cx| f.undo_step(cx)));
                        });
                        assert_eq!(crate::lint::drawn(&window, field), format!("{prefix}{suffix}"));
                    }
                }
            }
            crate::lint::drawn(&window, |cx| cx.headless_key("enter")).recv_timeout(guard).unwrap();
            let expected = if completing_sub { sub.join("A B") } else { folder.join("A B") };
            chosen.push((edit, replies.recv_timeout(guard).unwrap(), expected));
        }
        assert!(chosen.iter().all(|(_, path, expected)| path == expected), "{chosen:#?}");
    }

    #[test]
    fn completing_a_rex_path_keeps_literal_percent_escapes_and_line_breaks() {
        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("go-to-rex-names-");
        let remote = RexPath::new("laptop", "/Work");
        for name in ["A%20B", "First\nSecond"] {
            std::fs::write(dir.path().join(name), "file").unwrap();
        }
        let entries = Plain::list(dir.path());
        for (prefix, name) in [("A", "A%20B"), ("First", "First\nSecond")] {
            let (send, replies) = std::sync::mpsc::channel();
            let window = open::<Plain>(dir.path().to_owned(), "Draft", move |path| send.send(path).unwrap());
            // Hand the window a remote directory listing without connecting to a host.
            window.messenger().send(GoMsg::Read(remote.to_path_buf(), entries.clone()));
            let typed = remote.join(prefix).to_uri();
            window.update(move |v, cx| {
                v.field.update(cx, |f, cx| {
                    f.select_all_text(cx);
                    f.insert(&typed, cx);
                })
            });
            crate::lint::until_drawn(&window, "the remote match", |v, _| v.matches.len() == 1);
            for key in ["tab", "enter"] {
                crate::lint::drawn(&window, move |cx| cx.headless_key(key)).recv_timeout(crate::lint::DRAWN_GUARD).unwrap();
            }
            assert_eq!(replies.recv_timeout(crate::lint::DRAWN_GUARD).unwrap(), remote.join(name).to_path_buf());
        }
    }

    #[test]
    fn file_uri_completion_preserves_a_literal_percent_and_a_shared_space() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _};

        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("go-to-uri-entries-");
        let folder = dir.path().join(OsStr::from_bytes(b"Folder-\xff"));
        std::fs::create_dir(&folder).unwrap();
        for name in ["A B", "A%20B", "Report 1.txt", "Report 2.txt"] {
            std::fs::write(folder.join(name), "file").unwrap();
        }
        let uri = files::file_uri(&folder);
        let guard = crate::lint::DRAWN_GUARD;
        for (start, completed, count, suffix, expected) in [("A%25", "A%2520B", 1, "", "A%20B"), ("Report", "Report%20", 2, "1.txt", "Report 1.txt")] {
            let (send, replies) = std::sync::mpsc::channel();
            let window = open::<Plain>(dir.path().to_owned(), format!("{uri}/{start}"), move |path| send.send(path).unwrap());
            crate::lint::until_drawn(&window, "the entries for the prefix", move |v, _| v.matches.len() == count);
            crate::lint::drawn(&window, |cx| cx.headless_key("tab")).recv_timeout(guard).unwrap();
            let field = crate::lint::drawn(&window, |cx| cx.update_main_view(|v: &mut GoTo<Plain>, cx| v.text(cx)).unwrap());
            assert_eq!(field, format!("{uri}/{completed}"));
            if !suffix.is_empty() {
                crate::lint::drawn(&window, move |cx| cx.headless_text_input(olo_interface::TextInputEvent::Insert(suffix.into())));
            }
            crate::lint::drawn(&window, |cx| cx.headless_key("enter")).recv_timeout(guard).unwrap();
            assert_eq!(replies.recv_timeout(guard).unwrap(), folder.join(expected));
        }
    }

    #[test]
    fn completing_a_raw_name_from_a_relative_base_writes_an_absolute_uri() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _};

        let scratch = crate::test_dir::new("go-to-relative-");
        let test = std::thread::current().name().unwrap().to_owned();
        if crate::lint::own_program_with(&test, |cmd| {
            cmd.current_dir(scratch.path());
        })
        .is_some()
        {
            return;
        }
        let _lint = crate::lint::Lint::new();
        let base = PathBuf::from("pics");
        std::fs::create_dir(&base).unwrap();
        let file = std::env::current_dir().unwrap().join(&base).join(OsStr::from_bytes(b"Draft-\xff.txt"));
        std::fs::write(&file, "file").unwrap();
        let (send, replies) = std::sync::mpsc::channel();
        let window = open::<Plain>(base.clone(), "Draft", move |path| send.send(path).unwrap());
        crate::lint::until_drawn(&window, "the relative base's file", |v, _| v.matches.len() == 1);
        let guard = crate::lint::DRAWN_GUARD;
        crate::lint::drawn(&window, |cx| cx.headless_key("tab")).recv_timeout(guard).unwrap();
        let completed = crate::lint::drawn(&window, |cx| cx.update_main_view(|v: &mut GoTo<Plain>, cx| v.text(cx)).unwrap());
        assert_eq!(parse(&completed, &base), Some(file.clone()), "{completed}");
        crate::lint::drawn(&window, |cx| cx.headless_key("enter")).recv_timeout(guard).unwrap();
        assert_eq!(replies.recv_timeout(guard).unwrap(), file);
    }

    #[test]
    fn clipboard_prefill_keeps_trailing_spaces_and_line_breaks() {
        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("go-to-clipboard-");
        let base = dir.path();
        let uri = files::file_uri(base);
        let mut cases = Vec::new();
        for (name, encoded) in [("Draft ", "Draft%20"), ("First\nSecond", "First%0ASecond")] {
            let file = base.join(name);
            std::fs::write(&file, "file").unwrap();
            let shown = clipboard_path(&format!("{uri}/{encoded}")).unwrap();
            cases.push((file, shown));
        }
        std::fs::write(base.join("Draft"), "namesake").unwrap();
        let parsed: Vec<_> = cases.iter().map(|(_, shown)| parse(shown, base)).collect();
        assert_eq!(parsed, cases.iter().map(|(file, _)| Some(file.clone())).collect::<Vec<_>>());
        for (file, shown) in cases {
            let (send, replies) = std::sync::mpsc::channel();
            let window = open::<Plain>(base.to_owned(), shown, move |path| send.send(path).unwrap());
            let guard = crate::lint::DRAWN_GUARD;
            crate::lint::drawn(&window, |cx| cx.headless_key("enter")).recv_timeout(guard).unwrap();
            assert_eq!(replies.recv_timeout(guard).unwrap(), file);
        }
    }

    /// A copy offering `forms` (each a type and its data as written), with
    /// `text` as its text.
    fn copied(forms: Vec<(&str, Vec<u8>)>, text: &str) -> olo_interface::ClipboardItem {
        use olo_interface::{ClipboardData, ClipboardEntry, ClipboardItem, ClipboardString};
        let mut entries: Vec<_> = forms.into_iter().map(|(mime, bytes)| ClipboardEntry::Data(ClipboardData { mime: mime.into(), bytes: bytes.into() })).collect();
        entries.push(ClipboardEntry::String(ClipboardString::new(text.to_owned())));
        ClipboardItem::from_entries(entries)
    }

    /// A file manager's lists of files (GNOME's, then `text/uri-list`)
    /// holding `uris` as written.
    fn lists(uris: &[Vec<u8>]) -> Vec<(&'static str, Vec<u8>)> {
        let gnome = [b"copy".to_vec()].iter().chain(uris).map(Vec::as_slice).collect::<Vec<_>>().join(&b'\n');
        let list: Vec<u8> = uris.iter().flat_map(|u| [u.as_slice(), b"\r\n"].concat()).collect();
        olo_kit_base::clipboard::FILES.into_iter().zip([gnome, list]).collect()
    }

    /// A copied list of files puts a path in only when it names one file
    /// on this computer, whatever its text says: not for several entries,
    /// one of another computer or another Rex host, one that isn't UTF-8,
    /// GNOME's list without its `copy` line, or a list too long to read.
    /// Another computer's URI as text puts none in either.
    #[test]
    fn a_copied_list_fills_the_field_only_when_it_names_one_file_here() {
        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("go-to-lists-");
        let one = dir.path().join("one");
        std::fs::write(&one, "file").unwrap();
        let here = one.to_string_lossy().into_owned();
        let uri = |path: &Path| files::file_uri(path).into_bytes();
        let one_uri = files::file_uri(&one);
        let at = one_uri.strip_prefix("file://").unwrap();
        let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
        let foreign = format!("not-{}", host.trim());
        assert!(!olo_xdg::open::is_this_computer(&foreign), "{foreign} is this computer");
        let elsewhere = format!("file://{foreign}{at}");
        let raw = [b"file://".as_slice(), dir.path().to_string_lossy().as_bytes(), b"/notes-\xff"].concat();
        let headless = [uri(&dir.path().join("two")), b"\n".to_vec(), uri(&one)].concat();
        let many: Vec<Vec<u8>> = (0..700).map(|i| uri(&dir.path().join(format!("{i:0>90}")))).collect();
        // A case's name, what's copied (the forms and the text) and the
        // file the field names after (none: nothing put in).
        type Case<'a> = (&'a str, Vec<(&'a str, Vec<u8>)>, &'a str, Option<&'a Path>);
        let mut cases: Vec<Case> = vec![
            ("two files", lists(&[uri(&one), uri(&dir.path().join("two"))]), &here, None),
            ("a file and a share", lists(&[uri(&one), b"smb://server/share/two".to_vec()]), &here, None),
            ("two shares", lists(&[b"smb://server/share/one".to_vec(), b"smb://server/share/two".to_vec()]), &here, None),
            ("another computer's file", lists(&[elsewhere.clone().into_bytes()]), &elsewhere, None),
            ("another computer's file as text", vec![], &elsewhere, None),
            ("another host's Rex file", lists(&[b"rex://dev-box/home/dev/report".to_vec()]), &here, None),
            ("a name that isn't UTF-8", lists(&[raw]), &here, None),
            ("GNOME's list without its copy line", vec![(olo_kit_base::clipboard::FILES[0], headless)], &here, None),
            ("a list too long to read", lists(&many), &here, None),
            ("this computer's file by localhost", lists(&[format!("file://localhost{at}").into_bytes()]), "", Some(&one)),
        ];
        let local_rex = one.to_str().map(|p| files::file_uri(&RexPath::new(olo_kit_base::tracker::LOCAL_HOST, p).to_path_buf()).into_bytes());
        if let Some(local_rex) = local_rex {
            cases.push(("this computer's file by rex://local", lists(&[local_rex]), "", Some(&one)));
        }
        let mut wrong = Vec::new();
        for (case, forms, text, want) in cases {
            crate::clipboard::write(copied(forms, text));
            let window = open::<Plain>(dir.path().to_owned(), "", |_| {});
            crate::lint::until_drawn(&window, "the clipboard read", |v, _| v.clipboard_read);
            let field = crate::lint::drawn(&window, |cx| cx.update_main_view(|v: &mut GoTo<Plain>, cx| v.text(cx)).unwrap());
            let named = (!field.is_empty()).then(|| parse(&field, dir.path()));
            if named != want.map(|p| Some(p.to_owned())) {
                wrong.push(format!("{case}: {field:?}"));
            }
            window.close();
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn a_narrow_go_to_keeps_the_hint_and_missing_host_beside_the_buttons() {
        crate::test_language::in_language("de", || {
            let _lint = crate::lint::Lint::new();
            let dir = crate::test_dir::new("go-to-host-");
            let base = dir.path().to_owned();
            let window = crate::open_window(WindowOptions::new("Go to File or Folder", 360., 200.).dialog().child(), move |cx| {
                GoTo::<Plain>::new(base, "rex://".into(), Box::new(|_| panic!("opened an incomplete address")), cx)
            });
            let check = |message: &str| {
                crate::lint::settle(&window);
                let nodes = crate::lint::nodes(&window);
                let shown =
                    |role: &str, text: &str| nodes.iter().find(|n| !n.offscreen && n.role == role && n.name.as_deref() == Some(text)).unwrap_or_else(|| panic!("missing {text:?} in {nodes:?}"));
                let label = shown("Label", message);
                let cancel = shown("Button", "Abbrechen");
                let go = shown("Button", "Gehe zu");
                assert!(label.x + label.width <= cancel.x && cancel.x + cancel.width <= go.x && go.x + go.width <= 360., "{nodes:?}");
            };
            check("Tab ergänzt den Namen. Mit ↑↓ wählen Sie aus.");
            crate::lint::drawn(&window, |cx| cx.headless_key("enter")).recv_timeout(crate::lint::DRAWN_GUARD).unwrap();
            check("Geben Sie nach „rex://“ einen Hostnamen ein.");
            window.close();
        });
    }

    /// A path with a line break in it that names nothing is said on one
    /// line.
    #[test]
    fn a_missing_path_with_a_line_break_is_said_on_one_line() {
        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("go-to-line-break-");
        let end = "a".repeat(120);
        let typed = format!("{}/First%0ASecond{end}", files::file_uri(dir.path()));
        let window = open::<Plain>(dir.path().to_owned(), typed, |_| {});
        crate::lint::drawn(&window, |cx| cx.headless_key("enter")).recv_timeout(crate::lint::DRAWN_GUARD).unwrap();
        crate::lint::until_drawn(&window, "the missing path", |v, _| v.error.is_some());
        let expected = olo_kit_base::tr!("There’s nothing at {}.", shown(&dir.path().join(format!("First Second{end}"))));
        assert!(crate::lint::drawn(&window, move |cx| {
            cx.agent_nodes().iter().any(|n| n.name.as_ref().is_some_and(|name| name.as_ref() == expected.as_str())) && cx.cut_texts().iter().any(|(_, text)| text.as_ref() == expected.as_str())
        }));
        window.close();
    }

    /// The names of a folder read for a path typed before, come after the
    /// typed path's folder is listed, leave the name chosen there chosen.
    #[test]
    fn a_late_reply_for_another_folder_keeps_the_chosen_name() {
        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("go-to-late-");
        for name in ["a1", "a2"] {
            std::fs::write(dir.path().join(name), name).unwrap();
        }
        let window = open::<Plain>(dir.path().to_owned(), "a", |_| {});
        crate::lint::until_drawn(&window, "the two names", |v, _| v.matches.len() == 2);
        let guard = crate::lint::DRAWN_GUARD;
        crate::lint::drawn(&window, |cx| cx.headless_key("down")).recv_timeout(guard).unwrap();
        let elsewhere = dir.path().join("elsewhere");
        crate::lint::drawn(&window, move |cx| {
            cx.update_main_view(|v: &mut GoTo<Plain>, cx| v.message(GoMsg::Read(elsewhere, Vec::new()), cx));
        });
        crate::lint::drawn(&window, |cx| cx.headless_key("enter")).recv_timeout(guard).unwrap();
        let field = crate::lint::drawn(&window, |cx| cx.update_main_view(|v: &mut GoTo<Plain>, cx| v.text(cx)).unwrap());
        assert_eq!(field, "a1");
        window.close();
    }

    /// A double click held on a folder while Tab puts it in opens none of
    /// the names in it when it is let go.
    #[test]
    fn a_double_click_held_through_tab_opens_nothing_in_the_folder() {
        use olo_interface::{Modifiers, MouseButton};

        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("go-to-held-");
        std::fs::create_dir(dir.path().join("Sub")).unwrap();
        std::fs::write(dir.path().join("Sub/inside"), "file").unwrap();
        let window = open::<Plain>(dir.path().to_owned(), "Su", |_| {});
        crate::lint::until_drawn(&window, "the folder", |v, _| v.matches.len() == 1);
        let guard = crate::lint::DRAWN_GUARD;
        let at = crate::lint::drawn(&window, |cx| cx.update_main_view(|v: &mut GoTo<Plain>, _| v.list.row_bounds(0).center()).unwrap());
        for (down, clicks) in [(true, 1), (false, 1), (true, 2)] {
            crate::lint::drawn(&window, move |cx| cx.headless_clicks(at, MouseButton::Left, down, Modifiers::default(), clicks)).recv_timeout(guard).unwrap();
        }
        crate::lint::drawn(&window, |cx| cx.headless_key("tab")).recv_timeout(guard).unwrap();
        crate::lint::until_drawn(&window, "the folder's names", |v, _| v.matches.first().is_some_and(|e| e.name == "inside"));
        crate::lint::drawn(&window, move |cx| cx.headless_clicks(at, MouseButton::Left, false, Modifiers::default(), 2)).recv_timeout(guard).unwrap();
        let field = crate::lint::drawn(&window, |cx| cx.update_main_view(|v: &mut GoTo<Plain>, cx| v.text(cx)).unwrap());
        assert_eq!(field, "Sub/");
        window.close();
    }

    #[test]
    fn names_and_completions() {
        use std::os::unix::ffi::OsStrExt as _;

        let e = |name: &OsStr, is_dir: bool| PlainName { name: name.to_string_lossy().into_owned(), raw_name: name.to_owned(), is_dir, kind: if is_dir { Kind::Folder } else { Kind::Document } };
        let e_text = |name: &str, is_dir: bool| e(OsStr::new(name), is_dir);
        let all = vec![e_text("Documents", true), e_text("Downloads", true), e_text("dotfile", false), e_text(".config", true), e_text("Music", true)];
        let names = |v: Vec<PlainName>| v.into_iter().map(|e| e.name).collect::<Vec<_>>();
        assert_eq!(names(matching::<Plain>(&all, "do".as_ref())), ["Documents", "Downloads", "dotfile"]);
        assert_eq!(names(matching::<Plain>(&all, ".".as_ref())), [".config"]);
        assert_eq!(names(matching::<Plain>(&all, "".as_ref())), ["Documents", "Downloads", "dotfile", "Music"]);
        assert_eq!(common_completion::<Plain>(&matching::<Plain>(&all, "Do".as_ref())), Some("Do".into()));
        let twins = [e(OsStr::from_bytes(b"Draft-\xff.txt"), false), e_text("Draft-\u{fffd}.txt", false)];
        assert_eq!(common_completion::<Plain>(&twins), Some("Draft-".into()));
        assert_eq!(matching::<Plain>(&twins, OsStr::from_bytes(b"dRaFt-\xff")), [twins[0].clone()]);
    }

    /// A folder as it is on disk: folders first, hidden names too.
    #[test]
    fn a_folder_listed() {
        // (On disk: /tmp is memory here.)
        let scratch = crate::test_dir::new("go-to-");
        let dir = scratch.path();
        std::fs::create_dir_all(dir.join("Sub")).unwrap();
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join(".hidden"), b"").unwrap();
        let listed: Vec<(String, bool)> = Plain::list(dir).into_iter().map(|e| (e.name, e.is_dir)).collect();
        assert_eq!(listed, [("Sub".to_owned(), true), (".hidden".to_owned(), false), ("a.txt".to_owned(), false)]);
        assert!(Plain::list(Path::new("/nonexistent-olo")).is_empty());
    }
}
