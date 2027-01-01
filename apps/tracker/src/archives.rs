//! Compress and Extract (Ben, 2026-11-14: "olo's tracker should have
//! native support for compression/archives so that it can compress files
//! and folders (i.e. multi select them then right click and Compress ->
//! Compress as ... and e.g. Extract -> Extract to ...)"), done by
//! `olo_archive` as Tracker's jobs: on a worker, in Tracker Status with
//! Stop, what they made selected after, and undone by Edit ▸ Undo (into
//! the Trash, as a copy is).
//!
//! - Compress ▸ Zip, Tar (gzip, xz, zstd, bzip2), Tar, 7-Zip: beside the
//!   selection, "name.zip" for one item, "Archive.zip" for several (a
//!   name taken gets a number); Compress As… names it, chooses its
//!   format, and protects it with a password (zip's AES-256, 7-Zip's).
//! - Extract Here: each archive's contents beside it (one item at its
//!   top as it is, several in a folder named for it); Extract To… into a
//!   folder chosen.
//! - A password-protected archive asks for its password, and again if
//!   it's wrong; Passwords is offered (TODO: "a password asked for
//!   (Passwords offered)"): Use Saved Password reads the one kept for
//!   that archive (a Password item "Archive: NAME", asked only when
//!   pressed, as reading may bring Passwords up to be unlocked), and Keep
//!   It in Passwords keeps the one typed once it has worked (Compress
//!   As…'s password too). Compress As… can also use the password
//!   already saved under the new archive's exact name.

use std::path::PathBuf;

use olo_archive::Format;
use olo_kit::{
    Child, Cx, Element, InteractiveElement as _, IntoElement as _, KeyDownEvent, Menu, ParentElement as _, Styled as _, View, WindowOptions, div,
    file_panel::{self, FilePanel, PanelResult},
    px,
    widgets::{Button, CheckBox, MenuField, StringView, TextControl, TextField, TextFieldEvent, button_row, text_field},
};
use olo_kit_base::metrics as m;

use crate::{ToHub, fs::Entry, ops, to_hub};

/// The title of the Password item a password for `archive` is kept as.
pub fn secret_title(archive: &std::path::Path) -> String {
    format!("Archive: {}", archive.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
}

/// What Passwords said, in words.
fn passwords_said(r: Result<olo_keychain::Response, olo_keychain::CallError>) -> Result<olo_keychain::Response, String> {
    use olo_keychain::{CallError, Response};
    // (A Response wipes its secrets when dropped: looked at, not taken apart.)
    match r {
        Ok(resp) => match &resp {
            Response::Locked => Err(olo_kit::words::tr("Passwords is locked.").into()),
            Response::NotSetUp => Err(olo_kit::words::tr("Passwords isn’t set up yet.").into()),
            Response::Error { message } => Err(format!("Passwords: {message}")),
            _ => Ok(resp),
        },
        Err(CallError::NotRunning) => Err(olo_kit::words::tr("Passwords isn’t running.").into()),
        Err(e) => Err(olo_kit::tr!("Passwords can’t be reached ({}).", e)),
    }
}

/// The password Passwords keeps for `archive`, if it keeps one
/// (blocking: Passwords may ask to be unlocked first).
pub fn saved_password(archive: &std::path::Path) -> Result<Option<String>, String> {
    match &lookup(archive)? {
        olo_keychain::Response::Secrets { values } => Ok(values.iter().find(|v| !v.is_empty()).cloned()),
        _ => Err(olo_kit::words::tr("Passwords answered something else.").into()),
    }
}

fn lookup(archive: &std::path::Path) -> Result<olo_keychain::Response, String> {
    passwords_said(olo_keychain::call(&olo_keychain::Request::Secrets { title: secret_title(archive) }))
}

/// A new archive cannot tell us which of several different passwords
/// the user meant. Keep the answer in the type that wipes it on drop.
fn for_creation(archive: &std::path::Path) -> Result<olo_keychain::Response, String> {
    let answer = lookup(archive)?;
    let olo_keychain::Response::Secrets { values } = &answer else {
        return Err(olo_kit::words::tr("Passwords answered something else.").into());
    };
    let mut choices = values.iter().filter(|v| !v.is_empty());
    let Some(first) = choices.next() else {
        return Err(olo_kit::tr!("Passwords keeps no password for it (an item “{}”).", secret_title(archive)));
    };
    if choices.any(|other| other != first) {
        return Err(olo_kit::words::tr("Passwords has more than one password for this archive. Type the one you want to use.").into());
    }
    Ok(answer)
}

/// Keep `password` for `archive` in Passwords (blocking).
pub fn keep_password(archive: &std::path::Path, password: &str) -> Result<(), String> {
    let name = archive.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let request = olo_keychain::Request::KeepSecret { title: secret_title(archive), secret: password.to_owned(), note: format!("The password of the archive “{name}” (kept here by Tracker).") };
    match &passwords_said(olo_keychain::call(&request))? {
        olo_keychain::Response::Saved { .. } => Ok(()),
        _ => Err(olo_kit::words::tr("Passwords didn’t keep it.").into()),
    }
}

/// The Compress ▸ submenu, and Extract's items when everything chosen is
/// an archive (by its kind: nothing is read on the UI thread).
pub fn menu_items(menu: Menu, entries: &[Entry]) -> Menu {
    if entries.is_empty() {
        return menu;
    }
    let mut compress = Menu::new("Compress");
    for f in Format::ALL {
        compress = compress.item(f.label(), format!("compress:{}", f.extension().trim_start_matches('.')));
    }
    let mut menu = menu.submenu(compress.separator().item("Compress As…", "compress-as"));
    if entries.iter().all(|e| !e.is_dir && e.kind == olo_kit_base::files::Kind::Archive) {
        menu = menu.item("Extract Here", "extract-here").item("Extract To…", "extract-to");
    }
    menu
}

/// Both the archive window and a folder use the command's translated
/// name as the title. German leaves a space before the ellipsis.
pub(crate) fn extract_folder(dir: PathBuf, chosen: impl FnOnce(PathBuf) + Send + 'static) {
    let title = olo_kit::words::command_name(olo_kit::words::tr("Extract To…"));
    file_panel::show(title.to_owned(), FilePanel::folder(dir), move |a| {
        if let PanelResult::Chosen(into) = a.result {
            chosen(into);
        }
    });
}

/// Run a menu's command on what's selected (`origin`: the window), or
/// say it isn't one of these.
pub fn command(command: &str, selected: Vec<PathBuf>, dir: PathBuf, origin: u64) -> bool {
    if selected.is_empty() {
        return false;
    }
    let job = |kind| to_hub(ToHub::ArchiveJob { kind, sources: selected.clone(), dest: None, targets: Vec::new().into(), origin: Some(origin), password: None, keep: false });
    match command {
        c if c.starts_with("compress:") => match Format::of_word(&c[9..]) {
            Some(f) => job(ops::Kind::Compress(f)),
            None => return false,
        },
        "compress-as" => {
            CompressAs::open(selected, dir, origin);
        }
        "extract-here" => job(ops::Kind::Extract),
        "extract-to" => {
            let sources = selected;
            extract_folder(dir, move |into| {
                to_hub(ToHub::ArchiveJob { kind: ops::Kind::Extract, sources, dest: Some(into), targets: Vec::new().into(), origin: Some(origin), password: None, keep: false });
            });
        }
        _ => return false,
    }
    true
}

/// What a job needs to run again, with a password.
#[derive(Clone)]
pub struct Again {
    pub kind: ops::Kind,
    pub sources: Vec<PathBuf>,
    pub dest: Option<PathBuf>,
    pub origin: Option<u64>,
}

/// "“photos.zip” is protected by a password": a field, and Extract.
pub struct AskPassword {
    field: Child<TextField>,
    again: Again,
    wrong: bool,
    /// Keep the password typed in Passwords once it has worked.
    keep: bool,
    /// Passwords being asked for a kept one, or what it said.
    note: Option<String>,
    asking: bool,
}

#[derive(Clone)]
pub enum AskMsg {
    Go,
    Cancel,
    Keep(bool),
    UseSaved,
    Saved(Result<Option<String>, String>),
}

impl AskPassword {
    pub fn open(again: Again, wrong: bool) {
        // (As tall as what it shows: `fixed` with `fits_content`.)
        let options = WindowOptions { fixed: true, ..WindowOptions::new("Password", 420.0, 80.0).dialog().fits_content() };
        olo_kit::open_window(options, move |cx| {
            let field = text_field(cx, |f| f.name("Password").password(true));
            cx.subscribe(&field, |_: &mut AskPassword, e: &TextFieldEvent, cx| {
                if matches!(e, TextFieldEvent::Entered) {
                    cx.send(AskMsg::Go);
                }
            });
            field.focus(cx);
            AskPassword { field, again, wrong, keep: false, note: None, asking: false }
        });
    }
}

impl View for AskPassword {
    type Message = AskMsg;

    fn message(&mut self, m: AskMsg, cx: &mut Cx<Self>) {
        match m {
            AskMsg::Go => {
                let pw = self.field.read(cx).text().to_owned();
                if pw.is_empty() {
                    return;
                }
                self.run(pw, self.keep);
                cx.close_window();
            }
            AskMsg::Cancel => cx.close_window(),
            AskMsg::Keep(on) => self.keep = on,
            AskMsg::UseSaved => {
                let Some(archive) = self.again.sources.first().cloned() else { return };
                self.asking = true;
                self.note = Some(olo_kit::words::tr("Asking Passwords…").into());
                cx.work(move || saved_password(&archive), AskMsg::Saved);
            }
            AskMsg::Saved(r) => {
                self.asking = false;
                match r {
                    Ok(Some(pw)) => {
                        self.run(pw, false);
                        cx.close_window();
                        return;
                    }
                    Ok(None) => {
                        self.note =
                            Some(olo_kit::tr!("Passwords keeps no password for it (an item “{}”).", secret_title(self.again.sources.first().map(PathBuf::as_path).unwrap_or(std::path::Path::new("")))))
                    }
                    Err(e) => self.note = Some(e),
                }
            }
        }
        cx.invalidate();
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if command == "close" {
            cx.close_window();
            return true;
        }
        false
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = olo_kit::theme::palette();
        let extra_note = self.note.clone();
        let keep = self.keep;
        let asking = self.asking;
        let name = match self.again.sources.as_slice() {
            [one] => format!("“{}”", one.file_name().unwrap_or_default().to_string_lossy()),
            many => format!("{} archives", many.len()),
        };
        let said = if self.wrong { olo_kit::words::tr("That password isn’t right. Try again:").to_owned() } else { olo_kit::tr!("{} is protected by a password.", name) };
        let verb = if matches!(self.again.kind, ops::Kind::Extract) { "Extract" } else { "Open" };
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .p(px(m::WINDOW_INSET))
            .bg(olo_kit::style::c(p.panel_background))
            // (Escape cancels, as every form's does.)
            .on_window_key_down(cx.listener(|_: &mut AskPassword, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" {
                    cx.close_window();
                }
            }))
            .child(StringView::new(said).wrap(true))
            .child(TextControl::new(cx, &self.field).label("Password:"))
            .child(CheckBox::new("Keep it in Passwords", keep).id("keep").on_toggle(cx.msg_with(|on: &bool| AskMsg::Keep(*on))))
            .children(extra_note.map(|n| StringView::new(n).dim(true).wrap(true)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(m::SPACING))
                    .child(Button::new("Use Saved Password").id("use-saved").enabled(!asking).on_click(cx.msg(AskMsg::UseSaved)))
                    .child(div().flex_1())
                    .child(Button::new("Cancel").on_click(cx.msg(AskMsg::Cancel)))
                    .child(Button::new(verb).id("extract").default(true).on_click(cx.msg(AskMsg::Go))),
            )
            .into_element()
    }
}

impl AskPassword {
    /// The job again, with `password` (kept in Passwords if it works and
    /// `keep`).
    fn run(&self, password: String, keep: bool) {
        let a = self.again.clone();
        to_hub(ToHub::ArchiveJob { kind: a.kind, sources: a.sources, dest: a.dest, targets: Vec::new().into(), origin: a.origin, password: Some(password), keep });
    }
}

/// Compress As…: the archive's name, its format, and a password if it
/// should have one.
pub struct CompressAs {
    name: Child<TextField>,
    password: Child<TextField>,
    format: usize,
    protect: bool,
    /// Keep the password in Passwords (on: an archive's password is easy
    /// to lose).
    keep: bool,
    sources: Vec<PathBuf>,
    dir: PathBuf,
    origin: u64,
    note: Option<String>,
    request: u64,
    choice: Option<Choice>,
}

/// The name and both edit counters bind a reply to one request, even if
/// the name changes back. The password itself never enters the text field.
struct Choice {
    target: PathBuf,
    edits: [u64; 2],
    answer: Option<olo_keychain::Response>,
}

#[derive(Clone)]
pub enum AsMsg {
    Format(usize),
    Protect(bool),
    Edited,
    UseSaved(bool),
    Saved(u64, Result<olo_keychain::Response, String>),
    Keep(bool),
    Go,
    Cancel,
}

/// The formats Compress As… offers, most used first.
const AS_FORMATS: [Format; 7] = Format::ALL;

impl CompressAs {
    fn title() -> &'static str {
        olo_kit::words::command_name(olo_kit::words::tr("Compress As…"))
    }

    pub fn open(sources: Vec<PathBuf>, dir: PathBuf, origin: u64) -> olo_kit::WindowHandle<Self> {
        let options = WindowOptions { fixed: true, ..WindowOptions::new(Self::title().to_owned(), 460.0, 120.0).dialog().fits_content() };
        olo_kit::open_window(options, move |cx| {
            let stem = olo_archive::archive_name(&sources, Format::Zip).trim_end_matches(".zip").to_owned();
            let name = text_field(cx, |f| f.name("Name").with_text(stem));
            let password = text_field(cx, |f| f.name("Password").password(true));
            for f in [&name, &password] {
                cx.subscribe(f, |_: &mut CompressAs, e: &TextFieldEvent, cx| match e {
                    TextFieldEvent::Entered => cx.send(AsMsg::Go),
                    TextFieldEvent::Changed => cx.send(AsMsg::Edited),
                    _ => {}
                });
            }
            name.focus(cx);
            CompressAs { name, password, format: 0, protect: false, keep: true, sources, dir, origin, note: None, request: 0, choice: None }
        })
    }

    fn target(&self, cx: &Cx<Self>) -> Option<PathBuf> {
        let stem = self.name.read(cx).text().trim();
        if stem.is_empty() || stem.contains('/') {
            return None;
        }
        let ext = AS_FORMATS[self.format].extension();
        Some(if stem.to_lowercase().ends_with(ext) { self.dir.join(stem) } else { self.dir.join(format!("{stem}{ext}")) })
    }

    fn edits(&self, cx: &Cx<Self>) -> [u64; 2] {
        [self.name.read(cx).written(), self.password.read(cx).written()]
    }

    fn forget(&mut self, cx: &mut Cx<Self>) {
        if self.choice.take().is_some() {
            self.password.update(cx, |field, cx| field.set_hint("", cx));
            cx.invalidate();
        }
        self.note = None;
    }
}

impl View for CompressAs {
    type Message = AsMsg;

    fn message(&mut self, m: AsMsg, cx: &mut Cx<Self>) {
        if self.choice.as_ref().is_some_and(|c| c.edits != self.edits(cx) || self.target(cx).as_ref() != Some(&c.target)) {
            self.forget(cx);
        }
        match m {
            AsMsg::Edited => self.note = None,
            AsMsg::Format(i) => {
                if i != self.format {
                    self.forget(cx);
                    self.format = i;
                }
            }
            AsMsg::Protect(on) => {
                self.forget(cx);
                self.protect = on;
                if on {
                    self.password.focus(cx);
                }
            }
            AsMsg::Keep(on) => self.keep = on,
            AsMsg::Cancel => cx.close_window(),
            AsMsg::UseSaved(false) => self.forget(cx),
            AsMsg::UseSaved(true) | AsMsg::Go => {
                let format = AS_FORMATS[self.format];
                let protected = self.protect && format.takes_password();
                let Some(target) = self.target(cx) else {
                    self.note = Some(olo_kit::words::tr("A name, without “/”.").into());
                    cx.invalidate();
                    return;
                };
                let typed = self.password.read(cx).text();
                if matches!(m, AsMsg::UseSaved(true)) {
                    if protected && typed.is_empty() && self.choice.is_none() {
                        self.note = None;
                        self.request += 1;
                        let request = self.request;
                        self.choice = Some(Choice { target: target.clone(), edits: self.edits(cx), answer: None });
                        cx.work(move || for_creation(&target), move |answer| AsMsg::Saved(request, answer));
                        cx.invalidate();
                    }
                    return;
                }
                let saved = self.choice.is_some();
                let password = if let Some(choice) = &mut self.choice {
                    let Some(olo_keychain::Response::Secrets { values }) = &mut choice.answer else { return };
                    values.iter_mut().find(|v| !v.is_empty()).map(std::mem::take)
                } else {
                    (protected && !typed.is_empty()).then(|| typed.to_owned())
                };
                if protected && password.is_none() {
                    self.note = Some(olo_kit::words::tr("Type the password it’s to be opened with.").into());
                    cx.invalidate();
                    return;
                }
                to_hub(ToHub::ArchiveJob {
                    kind: ops::Kind::Compress(format),
                    sources: self.sources.clone(),
                    dest: Some(self.dir.clone()),
                    targets: if saved { ops::Targets::SavedArchive(target) } else { vec![target].into() },
                    origin: Some(self.origin),
                    keep: !saved && self.keep && password.is_some(),
                    password,
                });
                cx.close_window();
            }
            AsMsg::Saved(request, result) => {
                let Some(choice) = self.choice.as_mut().filter(|c| request == self.request && c.answer.is_none()) else { return };
                match result {
                    Ok(answer) => {
                        choice.answer = Some(answer);
                        self.password.update(cx, |field, cx| field.set_hint("••••••••", cx));
                    }
                    Err(reason) => {
                        self.forget(cx);
                        self.note = Some(reason);
                    }
                }
            }
        }
        cx.invalidate();
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if command == "close" {
            cx.close_window();
            return true;
        }
        false
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        cx.set_window_title(Self::title());
        let p = olo_kit::theme::palette();
        let format = AS_FORMATS[self.format];
        let labels = AS_FORMATS.iter().map(|f| f.label().into()).collect();
        let what = match self.sources.as_slice() {
            [one] => format!("“{}”", one.file_name().unwrap_or_default().to_string_lossy()),
            many => format!("{} items", many.len()),
        };
        let mut col = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .p(px(m::WINDOW_INSET))
            .bg(olo_kit::style::c(p.panel_background))
            .on_window_key_down(cx.listener(|_: &mut CompressAs, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" {
                    cx.close_window();
                }
            }))
            .child(
                StringView::new(if self.sources.len() == 1 {
                    olo_kit::tr!("Compress {} into a new archive beside it:", what)
                } else {
                    olo_kit::tr!("Compress {} into a new archive beside them:", what)
                })
                .wrap(true),
            )
            .child(TextControl::new(cx, &self.name).label("Name:").divider(72.0))
            .child(MenuField::new("compress-format", labels, self.format).label("Format:").divider(72.0).on_change(cx.msg_with(|i: &usize| AsMsg::Format(*i))))
            .child(
                CheckBox::new("Protect it with a password", self.protect && format.takes_password())
                    .id("protect")
                    .enabled(format.takes_password())
                    .on_toggle(cx.msg_with(|on: &bool| AsMsg::Protect(*on))),
            );
        if self.protect && format.takes_password() {
            col = col.child(TextControl::new(cx, &self.password).label("Password:").divider(72.0)).child(
                div()
                    .pl(px(72.0 + m::TIGHT))
                    .flex()
                    .flex_col()
                    .gap(px(m::SPACING))
                    .child(
                        CheckBox::new("Use Saved Password", self.choice.is_some())
                            .id("use-saved")
                            .enabled(self.password.read(cx).text().is_empty())
                            .on_toggle(cx.msg_with(|on: &bool| AsMsg::UseSaved(*on))),
                    )
                    .child(CheckBox::new("Keep it in Passwords", self.keep && self.choice.is_none()).id("keep").enabled(self.choice.is_none()).on_toggle(cx.msg_with(|on: &bool| AsMsg::Keep(*on)))),
            );
        }
        if !format.takes_password() {
            col = col.child(StringView::new("Only Zip and 7-Zip archives can have a password.").dim(true).small(true));
        }
        let asking = self.choice.as_ref().is_some_and(|c| c.answer.is_none());
        if asking {
            col = col.child(StringView::new("Asking Passwords…"));
        } else if let Some(n) = &self.note {
            col = col.child(StringView::new(n.clone()).color(olo_kit::style::failure_ink(&p, p.panel_background)).wrap(true));
        }
        col.child(button_row().child(Button::new("Cancel").on_click(cx.msg(AsMsg::Cancel))).child(Button::new("Compress").id("compress").enabled(!asking).default(true).on_click(cx.msg(AsMsg::Go))))
            .into_element()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        io::{BufRead, BufReader, Write},
        os::unix::net::UnixListener,
        path::Path,
        sync::{Arc, Mutex},
    };

    use olo_keychain::{Request, Response};

    #[test]
    fn archive_panels_use_the_translated_commands_without_their_ellipses() {
        let dir = crate::test_dir::new("tracker-extract-");
        if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child
                .env_clear()
                .env("HOME", dir.path())
                .env("XDG_RUNTIME_DIR", dir.path())
                .env("TMPDIR", dir.path())
                .env("OLO_LANGUAGE", "de")
                .env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
        })
        .is_some()
        {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        assert_ne!(olo_kit::words::tr("Extract To…"), "Extract To…", "the test needs the German catalog");
        assert!(super::command("extract-to", vec![dir.path().join("Fotos.zip")], dir.path().to_owned(), 1));
        let titles = olo_kit::ask_windows(std::time::Duration::from_secs(10), |cx| {
            let title = cx.window_title().to_string();
            cx.close_window();
            Some(title)
        });
        assert_eq!(titles, ["Entpacken nach"]);

        let compress = super::CompressAs::open(vec![dir.path().join("Fotos")], dir.path().to_owned(), 1);
        let title = || olo_kit::lint::drawn(&compress, |cx| cx.window_title().to_string());
        assert_eq!(title(), "Komprimieren als");
        compress.update(|_, cx| {
            olo_kit::words::set("en");
            cx.invalidate();
        });
        assert_eq!(title(), "Compress As");
        compress.close();
    }

    #[test]
    fn compress_as_uses_saved_passwords_only_for_the_chosen_name() {
        use super::{AS_FORMATS, AsMsg, CompressAs, Format, ToHub, ops};
        use olo_kit::{agent, lint};
        use std::sync::mpsc;
        use std::time::Duration;

        let scratch = crate::test_dir::with_limit("compress-", 107 - "/kc.sock".len());
        if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            let dir = scratch.path();
            child.env_clear().env("HOME", dir).env("XDG_RUNTIME_DIR", dir).env("TMPDIR", dir).env("OLO_LANGUAGE", "en").env("OLO_KEYCHAIN_SOCKET", dir.join("kc.sock"));
        })
        .is_some()
        {
            return;
        }
        let dir = std::env::temp_dir();
        let listener = UnixListener::bind(dir.join("kc.sock")).unwrap();
        let (asked, requests) = mpsc::channel();
        let server = std::thread::spawn(move || {
            for stream in listener.incoming().take(6) {
                let stream = stream.unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                let request = serde_json::from_str::<Request>(&line).unwrap();
                let Request::Secrets { title } = &request else { panic!("unexpected keychain request") };
                asked.send((title.clone(), stream)).unwrap();
            }
        });
        let (tx, jobs) = mpsc::channel();
        let ended = lint::program_that_ends(move |app| {
            olo_kit::message_handler(app, move |m, _| {
                if let Ok(job) = m.downcast::<ToHub>() {
                    tx.send(*job).unwrap();
                }
            });
        });
        let window = CompressAs::open(vec![dir.join("Trip")], dir.clone(), 1);
        let visible = |label: &'static str| lint::drawn(&window, move |cx| agent::tree(cx).nodes.into_iter().find(|n| n.name.as_deref() == Some(label)));
        let click = |label: &'static str| {
            lint::settle(&window);
            let at = lint::drawn(&window, move |cx| cx.agent_nodes().into_iter().find(|n| n.enabled && n.name.as_ref().map(|s| s.as_str()) == Some(label)).unwrap().bounds.center());
            for down in [true, false] {
                lint::drawn(&window, move |cx| cx.headless_button(at, olo_kit::MouseButton::Left, down)).recv_timeout(lint::DRAWN_GUARD).unwrap();
            }
        };
        let choose = |expected: &str| {
            click("Use Saved Password");
            let (title, stream) = requests.recv_timeout(lint::DRAWN_GUARD).unwrap();
            assert_eq!(title, expected);
            assert!(!visible("Compress").unwrap().enabled);
            stream
        };
        let answer = |mut stream: std::os::unix::net::UnixStream, words: &[&str]| {
            let response = Response::Secrets { values: words.iter().map(|s| s.to_string()).collect() };
            writeln!(stream, "{}", serde_json::to_string(&response).unwrap()).unwrap();
        };
        let wait = |text: &'static str| lint::until_drawn(&window, text, move |_, cx| agent::tree(cx).nodes.iter().any(|n| n.name.as_deref() == Some(text) && (n.role != "Button" || n.enabled)));
        assert!(visible("Use Saved Password").is_none());
        click("Protect it with a password");
        let pending = choose("Archive: Trip.zip");
        window.messenger().send(AsMsg::Go);
        window.messenger().send(AsMsg::Format(AS_FORMATS.iter().position(|f| *f == Format::Tar).unwrap()));
        assert!(visible("Use Saved Password").is_none());
        window.messenger().send(AsMsg::Format(AS_FORMATS.iter().position(|f| *f == Format::SevenZip).unwrap()));
        let name = |text: &'static str| window.update(move |v, cx| v.name.update(cx, |f, cx| f.replace_all(text, cx)));
        name("Trip.7Z");
        let next = choose("Archive: Trip.7Z");
        answer(pending, &["earlier"]);
        answer(next, &["one", "two"]);
        wait("Passwords has more than one password for this archive. Type the one you want to use.");
        assert_eq!(visible("Use Saved Password").unwrap().checked, Some(false));

        let use_saved = || {
            answer(choose("Archive: Trip.7Z"), &["", "synthetic"]);
            wait("Compress");
            assert_eq!(visible("Use Saved Password").unwrap().checked, Some(true));
            let keep = visible("Keep it in Passwords").unwrap();
            assert!(!keep.enabled && keep.checked == Some(false));
            let masked = lint::drawn(&window, |cx| agent::tree(cx).nodes.into_iter().any(|n| n.role == "PasswordInput" && n.value.is_none()));
            assert!(masked);
        };
        use_saved();
        name("Another");
        name("Trip.7Z");
        click("Compress");
        wait("Type the password it’s to be opened with.");
        use_saved();
        click("Protect it with a password");
        click("Protect it with a password");
        assert_eq!(visible("Use Saved Password").unwrap().checked, Some(false));
        use_saved();
        assert!(jobs.try_recv().is_err());
        let manual = CompressAs::open(vec![dir.join("Typed")], dir.clone(), 2);
        window.messenger().send(AsMsg::Go);
        let ToHub::ArchiveJob { targets, password, keep, .. } = jobs.recv_timeout(lint::DRAWN_GUARD).unwrap() else { panic!("missing archive job") };
        assert!(matches!(targets, ops::Targets::SavedArchive(to) if to == dir.join("Trip.7Z")));
        assert!(password.as_deref() == Some("synthetic") && !keep);
        manual.messenger().send(AsMsg::Protect(true));
        manual.messenger().send(AsMsg::UseSaved(true));
        let (title, held) = requests.recv_timeout(lint::DRAWN_GUARD).unwrap();
        assert_eq!(title, "Archive: Typed.zip");
        manual.update(|v, cx| v.password.update(cx, |f, cx| f.replace_all("manual", cx)));
        lint::until_drawn(&manual, "typing canceled the request", |_, cx| agent::tree(cx).nodes.iter().any(|n| n.name.as_deref() == Some("Use Saved Password") && !n.enabled));
        answer(held, &["earlier"]);
        manual.messenger().send(AsMsg::Go);
        let ToHub::ArchiveJob { targets, password, keep, .. } = jobs.recv_timeout(lint::DRAWN_GUARD).unwrap() else { panic!("missing manual job") };
        assert!(matches!(targets, ops::Targets::Paths(paths) if paths == [dir.join("Typed.zip")]));
        assert!(password.as_deref() == Some("manual") && keep);
        server.join().unwrap();
        ended.recv_timeout(lint::DRAWN_GUARD).unwrap();
    }

    /// Passwords kept and read for an archive, through a stand-in for
    /// Passwords on a socket of the test's own (never the person's).
    #[test]
    fn passwords_keep_an_archives_password() {
        let scratch = crate::test_dir::with_limit("kc-", 107 - "/kc.sock".len());
        let sock = scratch.path().join("kc.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        // SAFETY: set before the calls that read it; nothing else here asks Passwords.
        unsafe { std::env::set_var("OLO_KEYCHAIN_SOCKET", &sock) };
        let kept: Arc<Mutex<HashMap<String, String>>> = Arc::default();
        let store = kept.clone();
        let server = std::thread::spawn(move || {
            for s in listener.incoming().take(3) {
                let s = s.unwrap();
                let mut line = String::new();
                BufReader::new(&s).read_line(&mut line).unwrap();
                let request = serde_json::from_str::<Request>(&line).unwrap();
                // (A Request wipes its secrets when dropped: looked at, not taken apart.)
                let reply = match &request {
                    Request::KeepSecret { title, secret, .. } => {
                        store.lock().unwrap().insert(title.clone(), secret.clone());
                        Response::Saved { title: title.clone(), updated: false }
                    }
                    Request::Secrets { title } => Response::Secrets { values: store.lock().unwrap().get(title).cloned().into_iter().collect() },
                    _ => Response::Error { message: "not this".into() },
                };
                let mut out = serde_json::to_string(&reply).unwrap();
                out.push('\n');
                (&s).write_all(out.as_bytes()).unwrap();
            }
        });
        let a = Path::new("/somewhere/photos.7z");
        assert_eq!(super::secret_title(a), "Archive: photos.7z");
        assert_eq!(super::saved_password(a), Ok(None));
        super::keep_password(a, "hunter2").unwrap();
        assert_eq!(kept.lock().unwrap().get("Archive: photos.7z").map(String::as_str), Some("hunter2"));
        assert_eq!(super::saved_password(a), Ok(Some("hunter2".into())));
        server.join().unwrap();
    }
}
