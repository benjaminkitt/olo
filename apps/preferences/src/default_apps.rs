//! Default Apps: which app each kind of file (and of link) opens in, and
//! what Open With offers for it, as the person chose (in Tracker's Always
//! Open With or here), else Olo's own choice; and kinds of the person's
//! own (a name and the extensions it covers). Three tabs:
//!
//! * **File Types**: find a kind, then choose from the apps Open With offers
//!   for it (`olo_xdg::open::handlers_for`); a choice is the kind's for
//!   Olo and, through `olo-mimeapps.list`, for other programs.
//! * **Your Own Kinds**: the person's kinds (`olo_xdg::mime::own_kinds`),
//!   each with its app (any that opens files) and Remove; Add a Kind
//!   names one by its extensions (an unknown extension becomes a type of
//!   Olo's own).
//! * **Open With**: for a kind, the apps Open With ▸ offers, in order:
//!   moved up and down, removed, added; Olo's Choice to let Olo choose
//!   again (`open::set_offered`).
//!
//! BeOS's FileTypes, as macOS's Get Info ▸ Open With ▸ Change All does
//! it. What's offered is worked out, and every change written, on a
//! worker (both read the applications' desktop entries); the panel
//! redraws as it comes.

use std::sync::{Arc, mpsc};

use olo_kit::{
    self, Child, ParentElement as _, SharedString, Styled as _, WindowCx, div, metrics as m, px,
    widgets::{
        Button, EmptyState, ListModel, MenuField, TabView, TextControl, TextField, button_width,
        list::{Column, ColumnListView},
    },
};
use olo_sync::Mutex;
use olo_xdg::{
    mime::{self, OwnKind},
    open::{self, Handler},
};

use crate::{Msg, PanelView, form::Ui, panel};

/// Search includes common suffixes even when the name is translated.
/// The first MIME type supplies the menu. A choice applies to them all.
pub struct Kind {
    pub name: &'static str,
    aliases: &'static str,
    types: &'static [&'static str],
}

const fn kind(name: &'static str, aliases: &'static str, types: &'static [&'static str]) -> Kind {
    Kind { name, aliases, types }
}

pub const KINDS: &[(&str, &[Kind])] = &[
    (
        "Documents",
        &[
            kind("Text", "txt text log md", &["text/plain"]),
            kind("PDF documents", "pdf", &["application/pdf"]),
            kind(
                "Word documents",
                "doc docx odt rtf",
                &["application/vnd.openxmlformats-officedocument.wordprocessingml.document", "application/vnd.oasis.opendocument.text", "application/msword", "application/rtf"],
            ),
            kind("Spreadsheets", "xls xlsx ods csv", &["application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", "application/vnd.oasis.opendocument.spreadsheet", "text/csv"]),
            kind("Presentations", "ppt pptx odp", &["application/vnd.openxmlformats-officedocument.presentationml.presentation", "application/vnd.oasis.opendocument.presentation"]),
        ],
    ),
    (
        "Pictures, Movies and Music",
        &[
            kind(
                "Pictures",
                "png jpg jpeg gif webp heic avif tif tiff bmp svg",
                &["image/png", "image/jpeg", "image/gif", "image/webp", "image/heic", "image/avif", "image/tiff", "image/bmp", "image/svg+xml"],
            ),
            kind("Movies", "mp4 webm mkv mov", &["video/mp4", "video/webm", "video/x-matroska", "video/quicktime"]),
            kind("Music", "mp3 flac ogg wav m4a", &["audio/mpeg", "audio/flac", "audio/ogg", "audio/x-wav", "audio/mp4"]),
        ],
    ),
    (
        "Everything Else",
        &[
            kind("Archives", "zip tar tar.gz tgz gz 7z", &["application/zip", "application/x-compressed-tar", "application/x-tar", "application/gzip", "application/x-7z-compressed"]),
            kind("Folders", "", &["inode/directory"]),
            kind("Web pages and links", "html htm http https", &["x-scheme-handler/https", "x-scheme-handler/http", "text/html"]),
            kind("Email links", "mailto", &["x-scheme-handler/mailto"]),
        ],
    ),
];

pub const WIDTH: f32 = 532.0;
const TABS: [&str; 3] = ["File Types", "Your Own Kinds", "Open With"];
const LABEL_W: f32 = 128.0;
const MENU_W: f32 = 230.0;

pub fn is_tab(name: &str) -> bool {
    name.eq_ignore_ascii_case("Default Apps") || TABS.iter().any(|t| t.eq_ignore_ascii_case(name))
}

fn page_width(ui: &Ui) -> f32 {
    crate::windows::page_width(WIDTH.min(ui.width()))
}

/// The Open With tab's kind label, and its buttons' least width.
const KIND_W: f32 = 50.0;
const BUTTON_W: f32 = 80.0;

/// An app: its id (`olo.viewer.desktop`), name and icon.
#[derive(Clone, Default, PartialEq)]
struct App {
    id: String,
    name: String,
    icon: String,
}

impl App {
    fn of(h: &Handler) -> Option<App> {
        Some(App { id: open::handler_id(h)?, name: h.name(), icon: h.icon() })
    }
}

/// A kind as the panel shows it: the apps offered and which it opens in.
#[derive(Clone, Default)]
struct Row {
    apps: Vec<App>,
    current: Option<usize>,
}

/// What Open With offers for a kind: the person's list (`set`) or Olo's.
#[derive(Clone, Default)]
struct Offered {
    set: bool,
    apps: Vec<App>,
}

/// What the worker found.
#[derive(Clone, Default)]
struct Found {
    builtin: Vec<Vec<Row>>,
    own: Vec<(OwnKind, Row)>,
    every: Vec<App>,
    /// For each kind on the Open With tab (the built-in ones, then the
    /// person's): its name, first type, and what's offered.
    offered: Vec<(SharedString, String, Offered)>,
}

/// A scan can still be running when Experimental changes the list of apps.
#[derive(Default)]
struct Scan {
    generation: u64,
    found: Option<Found>,
    save_error: Option<String>,
    added: Option<bool>,
}

impl Scan {
    fn changed(&mut self, generation: u64) -> bool {
        if self.generation == generation {
            return false;
        }
        self.generation = generation;
        self.found = None;
        true
    }

    fn finish(&mut self, generation: u64, found: Found) -> bool {
        if self.generation != generation {
            return false;
        }
        self.found = Some(found);
        true
    }
}

/// What the panel asks of the worker.
enum Job {
    Refresh,
    /// Built-in kind (box, row) opens in app.
    Default(usize, usize, String),
    /// The kind as it was when the person chose an app for it.
    OwnDefault(OwnKind, String),
    AddKind {
        name: String,
        extensions: Vec<String>,
        app: Option<String>,
    },
    RemoveKind(OwnKind),
    /// What Open With offers for a type (empty: Olo's choice again).
    Offer(String, Vec<String>),
}

/// The extensions typed in "Extensions:", as they are kept: between
/// commas, spaces or semicolons, without their dot, in small letters.
fn extensions_of(typed: &str) -> Vec<String> {
    typed.split([',', ' ', ';']).map(|e| e.trim().trim_start_matches('.').to_lowercase()).filter(|e| !e.is_empty()).collect()
}

pub struct State {
    tab: usize,
    types: std::rc::Rc<crate::windows::AppList>,
    kinds: ListModel,
    selected: Option<OwnKind>,
    scan: Arc<Mutex<Scan>>,
    tx: mpsc::Sender<Job>,
    name: Child<TextField>,
    extensions: Child<TextField>,
    /// The two fields as submitted. Leave a newer edit alone on reply.
    adding: Option<(String, String)>,
    /// Keep the chosen app when a rescan changes the order of the list.
    new_app: Option<String>,
    /// The kind the Open With tab shows, by its name and type (gone: the
    /// first of its type, else the first of `offered`), and its apps'
    /// list.
    offer_kind: Option<(SharedString, String)>,
    offers: ListModel,
}

fn state_of(v: &mut PanelView) -> Option<&mut State> {
    match &mut v.state {
        panel::State::DefaultApps(st) => Some(st),
        _ => None,
    }
}

impl State {
    pub fn tab_name(&self) -> &'static str {
        TABS[self.tab]
    }

    pub fn show(&mut self, tab: &str, name: Option<&str>, cx: &mut olo_kit::Cx<PanelView>) {
        self.tab = TABS.iter().position(|t| t.eq_ignore_ascii_case(tab)).unwrap_or(0);
        if self.tab == 0
            && let Some(name) = name
        {
            self.types.select_id(name, cx);
            if let Some(i) = KINDS.iter().flat_map(|(_, kinds)| *kinds).position(|k| k.name == name) {
                self.types.model.reveal(cx, i);
            }
        }
    }

    pub fn new(cx: &mut olo_kit::Cx<PanelView>) -> State {
        let scan = Arc::new(Mutex::new(Scan { generation: olo_xdg::experimental::generation(), ..Default::default() }));
        let (tx, rx) = mpsc::channel::<Job>();
        let name = crate::form::text_field(cx, |f| f.hint("Game saves").name("Name"));
        let extensions = crate::form::text_field(cx, |f| f.hint("sav, sv2").name("Extensions"));
        // (Add Kind, which they enable, is drawn again as they're typed in.)
        for field in [&name, &extensions] {
            cx.subscribe(field, |_, _: &olo_kit::widgets::TextFieldEvent, cx| cx.notify());
        }
        let st = State {
            tab: 0,
            types: crate::windows::AppList::new(cx, "Find a file type or extension…"),
            kinds: ListModel::new(false),
            selected: None,
            scan: scan.clone(),
            tx,
            name,
            extensions,
            adding: None,
            new_app: None,
            offer_kind: None,
            offers: ListModel::new(false),
        };
        // (Tests: made-up apps at once, not this computer's.)
        if cfg!(test) {
            let app = |id: &str, name: &str, icon: &str| App { id: id.into(), name: name.into(), icon: icon.into() };
            let apps = vec![app("olo.viewer.desktop", "Viewer", "viewer"), app("org.example.Long.desktop", "A Much Longer Application Name", "application")];
            let row = Row { apps: apps.clone(), current: Some(0) };
            let own = vec![(OwnKind { name: olo_kit::words::tr("Game saves").into(), extensions: vec!["sav".into(), "sv2".into()], mime: "application/x-olo-kind-sav".into() }, row.clone())];
            let kinds: Vec<OwnKind> = own.iter().map(|(k, _)| k.clone()).collect();
            let offered = kinds_offered(&kinds).into_iter().map(|(n, t)| (n, t, Offered { set: false, apps: apps.clone() })).collect();
            scan.lock().unwrap().found = Some(Found { builtin: KINDS.iter().map(|(_, kinds)| kinds.iter().map(|_| row.clone()).collect()).collect(), own, every: apps, offered });
            return st;
        }
        let proxy = olo_kit::proxy();
        let _ = std::thread::Builder::new().name("default-apps".into()).spawn(move || {
            let refresh = || {
                let generation = olo_xdg::experimental::generation();
                let found = work_out();
                if scan.lock().unwrap().finish(generation, found) {
                    proxy.send(Msg::Redraw);
                }
            };
            refresh();
            while let Ok(job) = rx.recv() {
                apply(job, &scan);
                refresh();
            }
        });
        st
    }
}

/// The kinds the Open With tab offers a choice of: (name, first type).
fn kinds_offered(own: &[OwnKind]) -> Vec<(SharedString, String)> {
    let builtin = KINDS.iter().flat_map(|(_, kinds)| kinds.iter().map(|k| (SharedString::from(k.name), k.types[0].to_owned())));
    builtin.chain(own.iter().map(|k| (SharedString::from(one_line(&k.name)), k.mime.clone()))).collect()
}

/// A kind's name or extensions as shown, on one line: kinds.list keeps a
/// line break saved in them, and a list row or menu draws a single line.
fn one_line(text: &str) -> String {
    text.replace("\r\n", " ").replace(['\r', '\n'], " ")
}

/// Everything the panel shows, read now.
fn work_out() -> Found {
    let every: Vec<App> = open::every_app().iter().filter_map(App::of).collect();
    let row = |mime: &str, apps: Vec<App>| {
        let default = open::handler(mime).as_ref().and_then(open::handler_id);
        let current = apps.iter().position(|a| Some(&a.id) == default.as_ref());
        Row { apps, current }
    };
    let builtin = KINDS.iter().map(|(_, kinds)| kinds.iter().map(|k| row(k.types[0], open::handlers_for(k.types[0]).iter().filter_map(App::of).collect())).collect()).collect();
    let kinds = mime::own_kinds();
    // (A kind of one's own: any app may open it.)
    let own = kinds.iter().map(|k| (k.clone(), row(&k.mime, every.clone()))).collect();
    let offered = kinds_offered(&kinds)
        .into_iter()
        .map(|(name, t)| {
            let o = Offered { set: open::is_offered_set(&t), apps: open::handlers_for(&t).iter().filter_map(App::of).collect() };
            (name, t, o)
        })
        .collect();
    Found { builtin, own, every, offered }
}

/// Whether `mime` is a type of one's own kind's that none of `kinds` has
/// any more, so the person's choices for it go (a known type keeps its
/// app).
fn retired(mime: &str, kinds: &[OwnKind]) -> bool {
    mime.starts_with("application/x-olo-kind-") && !kinds.iter().any(|k| k.mime == mime)
}

/// Saves `list` as the person's kinds after the choices: those of the
/// types in `forget` go, and `set` gives a type its app. Both are checked
/// before either is written, and the choices are put back if the list
/// can't be saved, so a refused edit changes no kind's apps.
fn save_kinds(list: mime::OwnKindsList, forget: &[String], set: Option<(&str, &Handler)>) -> std::io::Result<()> {
    let saved = if forget.is_empty() && set.is_none() {
        None
    } else {
        let mut choices = open::Choices::read()?;
        for t in forget {
            choices.forget(t);
        }
        if let Some((t, h)) = set {
            choices.set_default(t, Some(h));
        }
        Some(choices.save()?)
    };
    if let Err(e) = list.save() {
        if let Some(saved) = saved
            && let Err(error) = saved.undo()
        {
            tracing::warn!("default apps: the apps chosen were not put back: {error}");
        }
        return Err(e);
    }
    Ok(())
}

fn apply(job: Job, scan: &Mutex<Scan>) {
    if matches!(job, Job::Refresh) {
        return;
    }
    let adding = matches!(job, Job::AddKind { .. });
    let error = run(job).err().map(|e| {
        tracing::warn!("default apps: {e}");
        one_line(&e.to_string())
    });
    let mut scan = scan.lock().unwrap();
    if adding {
        scan.added = Some(error.is_none());
    }
    scan.save_error = error;
}

fn run(job: Job) -> std::io::Result<()> {
    let default = |types: &[&str], id: &str| -> std::io::Result<()> {
        let Some(h) = open::handler_of_id(id) else { return Ok(()) };
        let mut choices = open::Choices::read()?;
        for t in types {
            choices.set_default(t, Some(&h));
        }
        choices.save().map(drop)
    };
    match job {
        Job::Refresh => {}
        Job::Default(b, k, id) => default(KINDS[b].1[k].types, &id)?,
        Job::OwnDefault(k, id) => {
            if mime::own_kinds().contains(&k) {
                default(&[&k.mime], &id)?;
            }
        }
        Job::AddKind { name, extensions, app } => {
            let mut edit = mime::edit_own_kinds()?;
            // Its extensions are this kind's alone now.
            for k in &mut edit.kinds {
                k.extensions.retain(|e| !extensions.contains(e));
            }
            let emptied: Vec<OwnKind>;
            (edit.kinds, emptied) = edit.kinds.into_iter().partition(|k| !k.extensions.is_empty());
            let mime = mime::type_for_extensions(&extensions, &edit.kinds);
            // The choices of a kind left with none of its extensions go,
            // and any a kind removed before left on the new one's type.
            let forget: Vec<String> = emptied.into_iter().map(|k| k.mime).chain([mime.clone()]).filter(|t| retired(t, &edit.kinds)).collect();
            let handler = app.and_then(|id| open::handler_of_id(&id));
            edit.kinds.push(OwnKind { name, extensions, mime: mime.clone() });
            save_kinds(edit.list()?, &forget, handler.as_ref().map(|h| (mime.as_str(), h)))?;
        }
        Job::RemoveKind(kind) => {
            let mut edit = mime::edit_own_kinds()?;
            if let Some(i) = edit.kinds.iter().position(|k| *k == kind) {
                let gone = edit.kinds.remove(i);
                let forget: Vec<String> = [gone.mime].into_iter().filter(|t| retired(t, &edit.kinds)).collect();
                save_kinds(edit.list()?, &forget, None)?;
            }
        }
        Job::Offer(t, ids) => {
            let handlers: Vec<Handler> = ids.iter().filter_map(|id| open::handler_of_id(id)).collect();
            open::set_offered(&t, &handlers)?;
        }
    }
    Ok(())
}

pub fn ui(ui: &mut Ui, st: &mut State) {
    let (found, error, added) = {
        let mut scan = st.scan.lock().unwrap();
        if scan.changed(olo_xdg::experimental::generation()) {
            st.offers.state_mut().selected.clear();
            let _ = st.tx.send(Job::Refresh);
        }
        (scan.found.clone(), scan.save_error.clone(), scan.added.take())
    };
    if let Some(saved) = added
        && let Some((name, extensions)) = st.adding.take()
        && saved
        && st.name.read(ui.cx).text() == name
        && st.extensions.read(ui.cx).text() == extensions
    {
        st.name.update(ui.cx, |f, cx| f.set_text("", cx));
        st.extensions.update(ui.cx, |f, cx| f.set_text("", cx));
    }
    let Some(found) = found else {
        return ui.add(EmptyState::new("Looking for apps…").icon("default-apps"));
    };
    let items = ui.collect(|ui| {
        match st.tab {
            0 => defaults(ui, st, &found),
            1 => own_kinds(ui, st, &found),
            _ => offered(ui, st, &found),
        }
        if let Some(why) = error {
            ui.problem_note(olo_kit::tr!("Couldn’t save: {}", why));
        }
    });
    let pick = ui.on_view(|v, i: &usize, cx| {
        if let Some(st) = state_of(v) {
            st.tab = *i;
        }
        cx.notify();
    });
    let tabs: Vec<SharedString> = TABS.into_iter().map(SharedString::from).collect();
    crate::windows::tabbed(ui, TabView::new("default-apps-tabs", tabs, st.tab).on_select(pick), items, WIDTH);
}

/// A kind's pop-up, `width` wide: its apps, the one it opens in chosen
/// (greyed with none); `send` the job for another.
fn apps_field(id: String, row: &Row, width: f32, send: impl Fn(String) + 'static) -> MenuField {
    if row.apps.is_empty() {
        return MenuField::new(id, vec![olo_kit::words::tr("No app opens these").into()], 0).width(width).enabled(false);
    }
    let names = row.apps.iter().map(|a| a.name.clone().into()).collect();
    let (ids, current) = (row.apps.iter().map(|a| a.id.clone()).collect::<Vec<_>>(), row.current);
    MenuField::new(id, names, current.unwrap_or(0)).width(width).on_change(move |i, _| {
        if Some(*i) != current
            && let Some(id) = ids.get(*i)
        {
            send(id.clone());
        }
    })
}

fn defaults(ui: &mut Ui, st: &State, found: &Found) {
    let query = st.types.query(ui);
    let query = query.trim_start_matches('.');
    let mut types = Vec::new();
    let mut cells = Vec::new();
    for (b, (_, kinds)) in KINDS.iter().enumerate() {
        for (k, kind) in kinds.iter().enumerate() {
            let label = olo_kit::words::tr(kind.name);
            if !label.to_lowercase().contains(query) && !kind.aliases.split_whitespace().any(|ext| ext.starts_with(query)) {
                continue;
            }
            let row = &found.builtin[b][k];
            let app = row.apps.get(row.current.unwrap_or(0)).map_or_else(|| olo_kit::words::tr("No app opens these").to_owned(), |a| a.name.clone());
            types.push((b, k, kind.name));
            cells.push((label, app));
        }
    }
    let columns = vec![Column::new("Kind", 195.), Column::new("Default app", 240.)];
    let list = ColumnListView::new(ui.cx, "file-types", &st.types.model, columns, cells.len(), move |_: &PanelView, cell, g| {
        let (name, app) = &cells[cell.row];
        if cell.column == 0 { cell.text(g, *name) } else { cell.text(g, app.clone()) }
    })
    .empty_text("No matches");
    let selected = st.types.show(ui, types.iter().map(|(_, _, n)| n.to_string()).collect(), list);
    if let Some((b, k, name)) = types.into_iter().find(|(_, _, n)| Some(*n) == selected.as_deref()) {
        let tx = st.tx.clone();
        let label = format!("{}:", olo_kit::words::tr(name));
        let divider = LABEL_W.max(crate::form::divider_for(&[&label]));
        let menu = apps_field(format!("default-app-{b}-{k}"), &found.builtin[b][k], page_width(ui), move |id| {
            let _ = tx.send(Job::Default(b, k, id));
        })
        .label(label)
        .divider(divider);
        ui.add(div().relative().child(crate::security::section_group(KINDS[b].0)).child(menu));
    }
    ui.note("These choices apply wherever you open files and links.");
}

fn own_kinds(ui: &mut Ui, st: &State, found: &Found) {
    let divider = LABEL_W.max(crate::form::divider_for(&["Name:", "Extensions:", "Opens in:"]));
    let width = page_width(ui);
    let cells: Vec<_> = found.own.iter().map(|(kind, _)| (one_line(&kind.name), one_line(&kind.extensions.join(", ")))).collect();
    let rows: Vec<OwnKind> = found.own.iter().map(|(kind, _)| kind.clone()).collect();
    // (The row chosen. If a new kind took some of its extensions, the
    // first row of its type that has one of them, which is the row itself
    // when it kept any: new kinds go last. Else a row of its type, since
    // two kinds may share a known type.)
    let at = st
        .selected
        .as_ref()
        .and_then(|s| {
            let kept = |k: &OwnKind| k.mime == s.mime && k.extensions.iter().any(|e| s.extensions.contains(e));
            rows.iter().position(|k| k == s).or_else(|| rows.iter().position(kept)).or_else(|| rows.iter().position(|k| k.mime == s.mime))
        })
        .unwrap_or(0);
    if !rows.is_empty() && st.kinds.state().single() != Some(at) {
        st.kinds.state_mut().select(at);
    }
    let model = st.kinds.clone();
    let list = ColumnListView::new(ui.cx, "own-kinds", &st.kinds, vec![Column::new("Kind", 190.), Column::new("Extensions", 240.)], cells.len(), move |_: &PanelView, cell, g| {
        let (name, extensions) = &cells[cell.row];
        cell.text(g, if cell.column == 0 { name.clone() } else { extensions.clone() });
    })
    .empty_text("No custom kinds")
    .on_select(ui.on_view(move |v, _: &(), cx| {
        if let Some(st) = state_of(v) {
            st.selected = model.state().single().and_then(|i| rows.get(i).cloned());
        }
        cx.notify();
    }));
    ui.add(div().flex_1().min_h(px(m::LIST_ROW * 4.)).child(list));
    if let Some((kind, row)) = found.own.get(at) {
        let (tx, remove) = (st.tx.clone(), st.tx.clone());
        let chosen = kind.clone();
        let removing = kind.clone();
        let menu = apps_field(format!("own-kind-{at}"), row, width - m::SPACING - button_width("Remove", false), move |id| {
            let _ = tx.send(Job::OwnDefault(chosen.clone(), id));
        })
        .label("Opens in:")
        .divider(divider)
        .name(one_line(&format!("{} ({})", kind.name, kind.extensions.join(", "))));
        ui.add(div().relative().mb(px(m::SECTION - m::SPACING)).flex().flex_row().gap(px(m::SPACING)).child(crate::security::section_group("Your Kinds")).child(menu).child(
            Button::new("Remove").on_click(move |_, _| {
                let _ = remove.send(Job::RemoveKind(removing.clone()));
            }),
        ));
    }
    ui.settings_section("Add a Kind", |ui| {
        ui.add(TextControl::new(ui.cx, &st.name).label("Name:").divider(divider).width(width));
        ui.add(TextControl::new(ui.cx, &st.extensions).label("Extensions:").divider(divider).width(width));
        let names: Vec<SharedString> = found.every.iter().map(|a| a.name.clone().into()).collect();
        let chosen = found.every.iter().position(|app| Some(&app.id) == st.new_app.as_ref()).unwrap_or(0);
        let ids: Vec<_> = found.every.iter().map(|app| app.id.clone()).collect();
        let choose = ui.on_view(move |v, i: &usize, cx| {
            if let Some(st) = state_of(v) {
                st.new_app = ids.get(*i).cloned();
            }
            cx.notify();
        });
        if !names.is_empty() {
            ui.add(MenuField::new("new-kind-app", names, chosen).label("Opens in:").divider(divider).width(width).on_change(choose));
        }
        ui.note("Assigning an existing extension moves it to this kind.");
        let chosen = found.every.get(chosen).map(|app| app.id.clone());
        // (Live once there is a name and an extension to add: with both
        // empty it looked ready and did nothing. QA 009.)
        let ready = st.adding.is_none() && !st.name.read(ui.cx).text().trim().is_empty() && !extensions_of(st.extensions.read(ui.cx).text()).is_empty();
        let add = ui.on_click_view(move |v, cx| {
            let Some(st) = state_of(v) else { return };
            let name = st.name.read(cx).text().trim().to_owned();
            let extensions = extensions_of(st.extensions.read(cx).text());
            if st.adding.is_some() || name.is_empty() || extensions.is_empty() {
                return;
            }
            match st.tx.send(Job::AddKind { name, extensions, app: chosen.clone() }) {
                Ok(()) => st.adding = Some((st.name.read(cx).text().to_owned(), st.extensions.read(cx).text().to_owned())),
                Err(e) => st.scan.lock().unwrap().save_error = Some(e.to_string()),
            }
            cx.notify();
        });
        ui.row(|ui| {
            ui.add(div().flex_1());
            ui.add(Button::new("Add Kind").enabled(ready).on_click(add));
        });
    });
}

/// The Open With tab's kind chosen: the `i`th of `rows`, the kinds in its
/// menu by name and type. It's kept by both, so it stays chosen when the
/// kinds are read again and beside another kind of its type.
fn choose_offered(st: &mut State, rows: &[(SharedString, String)], i: usize) {
    st.offer_kind = rows.get(i).cloned();
}

fn offered(ui: &mut Ui, st: &State, found: &Found) {
    if found.offered.is_empty() {
        return;
    }
    let at = st.offer_kind.as_ref().and_then(|(name, t)| found.offered.iter().position(|(n, o, _)| n == name && o == t).or_else(|| found.offered.iter().position(|(_, o, _)| o == t))).unwrap_or(0);
    let names = found.offered.iter().map(|(name, _, _)| name.clone()).collect();
    let rows: Vec<(SharedString, String)> = found.offered.iter().map(|(n, t, _)| (n.clone(), t.clone())).collect();
    let choose = ui.on_view(move |v, i: &usize, cx| {
        if let Some(st) = state_of(v) {
            choose_offered(st, &rows, *i);
            st.offers.state_mut().selected.clear();
        }
        cx.notify();
    });
    let across = page_width(ui);
    ui.add(MenuField::new("open-with-kind", names, at).label("Kind:").divider(KIND_W).width(across).on_change(choose));
    let (_, mime, offer) = &found.offered[at];
    let ids: Vec<String> = offer.apps.iter().map(|a| a.id.clone()).collect();
    let selected = st.offers.state().single().filter(|&i| i < ids.len());
    // A change to the order: sent, and the app moved stays chosen.
    let send = |order: Option<(Vec<String>, Option<usize>)>| {
        let mime = mime.clone();
        ui.on_click_view(move |v, cx| {
            let Some(st) = state_of(v) else { return };
            let Some((order, then)) = order.clone() else { return };
            let _ = st.tx.send(Job::Offer(mime.clone(), order));
            match then {
                Some(i) => st.offers.state_mut().select(i),
                None => st.offers.state_mut().selected.clear(),
            }
            cx.notify();
        })
    };
    let moved = |by: isize| {
        let from = selected?;
        let to = from.checked_add_signed(by).filter(|&to| to < ids.len())?;
        let mut o = ids.clone();
        o.swap(from, to);
        Some((o, Some(to)))
    };
    // (Never none: a kind keeps an app to open it.)
    let removed = selected.filter(|_| ids.len() > 1).map(|i| {
        let mut o = ids.clone();
        o.remove(i);
        (o, None)
    });
    let (up, down) = (moved(-1), moved(1));
    let (can_up, can_down, can_remove) = (up.is_some(), down.is_some(), removed.is_some());
    let (up, down, remove) = (send(up), send(down), send(removed));
    let addable: Vec<&App> = found.every.iter().filter(|a| !ids.contains(&a.id)).collect();
    let mut add_names: Vec<SharedString> = vec![olo_kit::words::tr("Add an App…").into()];
    add_names.extend(addable.iter().map(|a| SharedString::from(a.name.clone())));
    let add_ids: Vec<String> = addable.iter().map(|a| a.id.clone()).collect();
    let (tx, add_mime, base) = (st.tx.clone(), mime.clone(), ids.clone());
    let add = move |i: &usize, _: &mut WindowCx| {
        if let Some(id) = i.checked_sub(1).and_then(|i| add_ids.get(i)) {
            let mut o = base.clone();
            o.push(id.clone());
            let _ = tx.send(Job::Offer(add_mime.clone(), o));
        }
    };
    let apps = offer.apps.clone();
    let list = ColumnListView::new(ui.cx, "open-with-apps", &st.offers, vec![Column::new("Order", 74.), Column::new("Open With", 340.)], apps.len(), move |_: &PanelView, cell, g| {
        let a = &apps[cell.row];
        if cell.column == 0 { cell.text(g, (cell.row + 1).to_string()) } else { cell.icon_text(g, &a.icon, "application", a.name.clone()) }
    })
    .empty_text("No app opens these yet: add one.")
    .on_select(ui.cx.listener(|_: &mut PanelView, _: &(), cx| cx.notify()));
    let button = |label: &'static str, on: bool, f| Button::new(label).enabled(on).min_width(BUTTON_W).on_click(f);
    ui.add(
        div().relative().flex_1().flex().flex_col().gap(px(m::SPACING)).child(crate::security::section_group("Open With Offers")).child(div().flex_1().min_h(px(m::LIST_ROW * 5.)).child(list)).child(
            div()
                .flex()
                .flex_row()
                .gap(px(m::SPACING))
                .child(MenuField::new("open-with-add", add_names, 0).width(MENU_W - BUTTON_W).enabled(!addable.is_empty()).on_change(add))
                .child(div().flex_1())
                .child(button("Move Up", can_up, up))
                .child(button("Move Down", can_down, down))
                .child(button("Remove", can_remove, remove)),
        ),
    );
    let (reset_tx, reset_mime) = (st.tx.clone(), mime.clone());
    ui.row(|ui| {
        // (The note takes what the button leaves, wrapped.)
        let note = ui.collect(|ui| ui.note("Tracker’s Open With ▸ offers these for this kind, in this order."));
        ui.add(div().flex_1().min_w(px(0.0)).children(note));
        ui.enabled_if(offer.set, |ui| {
            ui.button("Olo’s Choice", move |_, _| {
                let _ = reset_tx.send(Job::Offer(reset_mime.clone(), Vec::new()));
            })
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};

    #[test]
    fn changing_otalk_retires_cached_apps_and_in_flight_scans() {
        let mut scan = Scan::default();
        let first = scan.generation;
        assert!(scan.finish(first, Found::default()));
        assert!(!scan.changed(first));
        assert!(scan.found.is_some());
        assert!(scan.changed(1));
        assert!(scan.found.is_none());
        let enabled = scan.generation;
        assert!(scan.finish(enabled, Found::default()));
        assert!(scan.changed(2));
        assert!(scan.found.is_none());
        assert!(!scan.finish(enabled, Found::default()));
        assert!(!scan.finish(first, Found::default()));
        assert!(scan.found.is_none());
        assert!(scan.finish(scan.generation, Found::default()));
    }

    /// The Default Apps pane drawn headlessly after `change` has had its
    /// state and what its worker found, and what it shows then.
    fn drawn_after(change: impl FnOnce(&mut State, &mut Found) + Send + 'static) -> Vec<olo_kit::commands::UiNode> {
        let mut lint = olo_kit::lint::Lint::new();
        crate::set_for_tests(crate::lint::fresh_prefs());
        let panel = crate::panel::Panel::DefaultApps;
        let (w, h) = panel.design();
        let options = olo_kit::WindowOptions::new(panel.window_title(), w, h).fits_content();
        lint.tree_after(
            &options,
            move |cx| crate::PanelView::new(panel, olo_protocol::Settings::default(), cx),
            |v, cx| {
                let crate::panel::State::DefaultApps(st) = &mut v.state else { panic!("not the Default Apps pane") };
                let scan = st.scan.clone();
                change(st, scan.lock().unwrap().found.as_mut().unwrap());
                cx.notify();
            },
        )
    }

    /// The kind chosen on the Open With tab stays chosen when the kinds
    /// are read again with one before it gone, and beside another kind
    /// of the same type (one's own for `.pdf`, two of one's own JPEGs).
    #[test]
    fn the_open_with_kind_chosen_stays_chosen() {
        let shown_after = |rows: &[(&str, &str)], chosen: usize, gone: Option<usize>| {
            let rows: Vec<_> = rows.iter().map(|(n, t)| (SharedString::from(n.to_string()), t.to_string(), Offered { set: false, apps: Vec::new() })).collect();
            let names: Vec<String> = rows.iter().map(|(n, _, _)| n.to_string()).collect();
            let nodes = drawn_after(move |st, found| {
                st.tab = 2;
                found.offered = rows;
                let keys: Vec<_> = found.offered.iter().map(|(n, t, _)| (n.clone(), t.clone())).collect();
                choose_offered(st, &keys, chosen);
                if let Some(i) = gone {
                    found.offered.remove(i);
                }
            });
            nodes.iter().filter_map(|n| n.value.clone()).filter(|v| names.contains(v)).collect::<Vec<_>>()
        };
        let shown = [
            shown_after(&[("Alpha", "x-test/a"), ("Beta", "x-test/b"), ("Gamma", "x-test/c")], 1, Some(0)),
            shown_after(&[("PDF documents", "application/pdf"), ("Reports", "application/pdf")], 1, None),
            shown_after(&[("Photos", "image/jpeg"), ("Scans", "image/jpeg"), ("Other", "x-test/o")], 1, Some(2)),
        ];
        assert_eq!(shown, [["Beta"], ["Reports"], ["Scans"]]);
    }

    /// A kind chosen in Your Own Kinds stays chosen when a new kind takes
    /// one of its extensions, though another kind shares its type.
    #[test]
    fn a_kind_stays_chosen_when_one_of_its_extensions_goes() {
        let jpeg = |name: &str, extensions: &[&str]| OwnKind { name: name.into(), extensions: extensions.iter().map(|e| e.to_string()).collect(), mime: "image/jpeg".into() };
        let nodes = drawn_after(move |st, found| {
            st.tab = 1;
            let row = found.own[0].1.clone();
            // (Photos was chosen when it had jpeg too, and Scans was added
            // with jpeg.)
            found.own = vec![(jpeg("Pictures", &["jpg"]), row.clone()), (jpeg("Photos", &["jpe"]), row.clone()), (jpeg("Scans", &["jpeg"]), row)];
            st.selected = Some(jpeg("Photos", &["jpeg", "jpe"]));
        });
        let chosen: Vec<_> = nodes.iter().filter(|n| n.role == "Row" && n.selected == Some(true)).filter_map(|n| n.name.as_deref()).collect();
        assert!(matches!(chosen[..], [name] if name.starts_with("Photos")), "the rows shown chosen: {chosen:?}");
    }

    /// A kind's name or extension saved with a line break in it is shown
    /// on one line, in Your Own Kinds and in Open With.
    #[test]
    fn a_kind_saved_with_a_line_break_is_shown_on_one_line() {
        let kind = OwnKind { name: "Two\r\nlines".into(), extensions: vec!["x\ny".into()], mime: "application/x-olo-kind-x-0ay".into() };
        for tab in [1, 2] {
            let kind = kind.clone();
            let nodes = drawn_after(move |st, found| {
                st.tab = tab;
                let row = found.own[0].1.clone();
                let apps = row.apps.clone();
                found.own = vec![(kind.clone(), row)];
                found.offered = kinds_offered(std::slice::from_ref(&kind)).into_iter().map(|(n, t)| (n, t, Offered { set: false, apps: apps.clone() })).collect();
                let rows: Vec<_> = found.offered.iter().map(|(n, t, _)| (n.clone(), t.clone())).collect();
                choose_offered(st, &rows, rows.len() - 1);
                st.selected = Some(kind);
            });
            let shown: Vec<_> = nodes.iter().flat_map(|n| [n.name.clone(), n.value.clone()]).flatten().filter(|t| t.contains("Two")).collect();
            assert!(!shown.is_empty(), "tab {tab}: the kind wasn't drawn");
            assert!(shown.iter().all(|t| !t.contains(['\r', '\n'])), "tab {tab} showed {shown:?}");
        }
    }

    #[test]
    fn kind_edits_keep_the_list_and_each_kinds_app() {
        let thread = std::thread::current();
        let test = thread.name().unwrap();
        let invocation = crate::test_invocation::Invocation { marker: "OLO_TEST_OVERSIZED_KINDS_EDIT", test, args: &["--exact", test, "--nocapture"] };
        if invocation.is_child() {
            let root = std::env::current_dir().unwrap();
            // JPEG is a known type here (read once, before any kind is).
            let globs = root.join("home/.local/share/mime");
            fs::create_dir_all(&globs).unwrap();
            fs::write(globs.join("globs2"), "50:image/jpeg:*.jpg\n").unwrap();
            let path = mime::own_kinds_file();
            assert!(path.starts_with(&root), "{} is outside the test's own folder", path.display());
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut original = String::from("Existing|kept|application/x-olo-kind-kept\n#");
            original.extend(std::iter::repeat_n('x', 4 * 1024 * 1024));
            original.push('\n');
            fs::write(&path, &original).unwrap();
            let job = || Job::AddKind { name: "New kind".into(), extensions: vec!["newkind".into()], app: None };
            let edit = || run(job());
            let result = edit();
            let preserved = fs::read(&path).unwrap() == original.as_bytes();
            assert!(result.is_err() && preserved, "edit returned {result:?}, original bytes preserved: {preserved}");

            // The worker used to log the refusal and show the unchanged
            // list with no explanation in the panel.
            let scan = Arc::new(Mutex::new(Scan { generation: olo_xdg::experimental::generation(), ..Default::default() }));
            apply(job(), &scan);
            let nodes = drawn_after(move |st, found| {
                st.tab = 1;
                scan.lock().unwrap().found = Some(found.clone());
                st.scan = scan;
            });
            let why = result.unwrap_err().to_string();
            assert!(nodes.iter().any(|n| n.name.as_ref().is_some_and(|name| name.contains(&why))), "the panel didn't explain why the edit failed");

            fs::remove_file(&path).unwrap();
            let missing = path.with_file_name("missing-kinds");
            std::os::unix::fs::symlink(&missing, &path).unwrap();
            assert!(edit().is_err());
            assert_eq!(fs::read_link(&path).unwrap(), missing);

            fs::remove_file(&path).unwrap();
            edit().unwrap();
            assert_eq!(mime::own_kinds()[0].name, "New kind");

            let kept = OwnKind { name: "Existing".into(), extensions: vec!["kept".into()], mime: "text/x-kept".into() };
            fs::write(&path, b"Existing|kept|text/x-kept\n").unwrap();
            edit().unwrap();
            assert_eq!(mime::own_kinds()[0], kept);

            // The old row on screen may be removed after the file has changed.
            fs::write(&path, b"Existing|kept|text/x-kept\nAlso here|other|text/x-other\n").unwrap();
            run(Job::RemoveKind(kept)).unwrap();
            let kinds = mime::own_kinds();
            assert_eq!(kinds.len(), 1);
            assert_eq!(kinds[0].name, "Also here");

            // Each kind added has a type of its own, so removing one leaves
            // the others' apps.
            let apps = root.join("home/.local/share/applications");
            fs::create_dir_all(&apps).unwrap();
            fs::write(apps.join("olo-test-fixture.desktop"), "[Desktop Entry]\nType=Application\nName=Fixture\nExec=fixture %f\n").unwrap();
            fs::write(apps.join("olo-test-other.desktop"), "[Desktop Entry]\nType=Application\nName=Other\nExec=other %f\n").unwrap();
            fs::remove_file(&path).unwrap();
            let add = |name: &str, extensions: &[&str]| {
                run(Job::AddKind { name: name.into(), extensions: extensions.iter().map(|e| e.to_string()).collect(), app: Some("olo-test-fixture.desktop".into()) }).unwrap()
            };
            let named = |name: &str| mime::own_kinds().iter().find(|k| k.name == name).cloned().unwrap();
            let mut wrong = Vec::new();
            add("Dashed", &["zq-7"]);
            add("Plain", &["zq7"]);
            run(Job::RemoveKind(named("Dashed"))).unwrap();
            if !open::is_chosen(&named("Plain").mime) {
                wrong.push("removing zq-7 cleared zq7's app");
            }
            add("First", &["zq8", "foo"]);
            add("Took", &["zq8"]);
            run(Job::RemoveKind(named("First"))).unwrap();
            if !open::is_chosen(&named("Took").mime) {
                wrong.push("removing a kind cleared the app of the one that took its first extension");
            }
            fs::write(&path, "Old one|zq5|application/x-olo-kind-zq5\nOld two|zq-5|application/x-olo-kind-zq5\n").unwrap();
            open::set_default("application/x-olo-kind-zq5", open::handler_of_id("olo-test-fixture.desktop").as_ref()).unwrap();
            run(Job::RemoveKind(OwnKind { name: "Old one".into(), extensions: vec!["zq5".into()], mime: "application/x-olo-kind-zq5".into() })).unwrap();
            if !open::is_chosen("application/x-olo-kind-zq5") {
                wrong.push("removing one of two kinds of one type cleared the other's app");
            }
            // A kind whose app can't be cleared stays, so its type isn't
            // given to the next kind with that app still chosen.
            add("Zed", &["zq9"]);
            let zed = named("Zed");
            let mirror = root.join("config/olo-mimeapps.list");
            let good = fs::read(&mirror).unwrap();
            fs::write(&mirror, b"[Default Applications]\nx-test/y=\xff.desktop;\n").unwrap();
            if run(Job::RemoveKind(zed.clone())).is_ok() || !mime::own_kinds().contains(&zed) {
                wrong.push("a kind whose app couldn't be cleared was removed");
            }
            fs::write(&mirror, &good).unwrap();
            run(Job::AddKind { name: "Zed again".into(), extensions: vec!["zq9".into()], app: None }).unwrap();
            if open::is_chosen(&named("Zed again").mime) {
                wrong.push("a new kind took the app of a kind removed before");
            }
            let choices = open::choices_file();
            let readable = fs::read(&choices).unwrap();
            fs::write(&choices, b"[Default Applications]\n\xff\n").unwrap();
            let before = mime::own_kinds_for_edit().unwrap();
            if run(Job::RemoveKind(named("Zed again"))).is_ok() || mime::own_kinds_for_edit().unwrap() != before {
                wrong.push("a kind was removed over choices that couldn't be read");
            }
            fs::write(&choices, readable).unwrap();
            // A kind whose mirror can't be written stays, its choices as
            // they were; removed once it can be, its app leaves the mirror
            // too. (Root writes there anyway.)
            // SAFETY: geteuid takes no arguments.
            if unsafe { libc::geteuid() } != 0 {
                use std::os::unix::fs::PermissionsExt;
                add("Locked", &["zq4"]);
                let locked = named("Locked");
                let chosen = fs::read(&choices).unwrap();
                let config = root.join("config");
                fs::set_permissions(&config, fs::Permissions::from_mode(0o500)).unwrap();
                let refused = run(Job::RemoveKind(locked.clone())).is_err();
                fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).unwrap();
                if !refused || !mime::own_kinds_for_edit().unwrap().contains(&locked) || fs::read(&choices).unwrap() != chosen {
                    wrong.push("a kind whose mirror couldn't be written was removed or lost its choices");
                }
                run(Job::RemoveKind(locked.clone())).unwrap();
                if fs::read_to_string(&mirror).unwrap().contains(&format!("\n{}=", locked.mime)) {
                    wrong.push("the mirror kept a removed kind's app");
                }
            }
            // Kinds kept as a link to the choices are never saved over them,
            // nor is an app chosen for the new kind.
            let kinds_before = fs::read(&path).unwrap();
            let chosen = fs::read(&choices).unwrap();
            fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(&choices, &path).unwrap();
            let aliased = run(Job::AddKind { name: "Aliased".into(), extensions: vec!["zq3".into()], app: Some("olo-test-fixture.desktop".into()) });
            if aliased.is_ok() || fs::read(&choices).unwrap() != chosen {
                wrong.push("kinds kept as a link to the choices were saved over them");
            }
            fs::remove_file(&path).unwrap();
            fs::write(&path, kinds_before).unwrap();
            // A list just short of its limit: an edit it can't take
            // changes no one's apps.
            add("Full", &["zq6"]);
            let full = named("Full");
            run(Job::Offer(full.mime.clone(), vec!["olo-test-fixture.desktop".into()])).unwrap();
            let mut kinds = mime::own_kinds_for_edit().unwrap();
            kinds.push(OwnKind { name: String::new(), extensions: vec!["zqpad".into()], mime: "application/x-olo-kind-zqpad".into() });
            mime::set_own_kinds(&kinds).unwrap();
            kinds.last_mut().unwrap().name = "p".repeat((4 << 20) - 8 - fs::metadata(&path).unwrap().len() as usize);
            mime::set_own_kinds(&kinds).unwrap();
            let listed = fs::read(&path).unwrap();
            let longer = |extension: &str| Job::AddKind { name: "A longer name than any before".into(), extensions: vec![extension.into()], app: Some("olo-test-other.desktop".into()) };
            let app_of = |t: &str| open::handler(t).as_ref().and_then(open::handler_id);
            if run(longer("zq6")).is_ok() || fs::read(&path).unwrap() != listed || app_of(&full.mime).as_deref() != Some("olo-test-fixture.desktop") || !open::is_offered_set(&full.mime) {
                wrong.push("an edit the full list refused changed the apps of the kind it would replace");
            }
            if run(longer("jpg")).is_ok() || open::is_chosen("image/jpeg") {
                wrong.push("an edit the full list refused chose an app for a known type");
            }
            assert!(wrong.is_empty(), "{wrong:?}");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        let result = invocation.prepare(command.env_clear()).current_dir(&root).env("HOME", root.join("home")).env("XDG_CONFIG_HOME", root.join("config")).env("XDG_DATA_DIRS", "").output().unwrap();
        assert!(result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"), "{result:?}");
    }
}
