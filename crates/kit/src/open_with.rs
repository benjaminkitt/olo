//! Open With, the same wherever a file is: Tracker's windows, the
//! desktop, Quick Look and the file panels. [`menu`] is the submenu for
//! files of one kind (the apps worked out for it, `olo_xdg::open::
//! offer_cached`, the one it opens in marked; Other…; Always Open With ▸
//! to make another the kind's), its commands are [`is_command`]'s, and
//! [`run`] does what one asks. Other… is [`OpenWithWin`]: every app that
//! can open files (`olo_xdg::open::every_app`, Olo's own first), found by
//! typing part of its name, and "Always open files like this one with
//! it". BeOS: Tracker's Open With ▸ and its Open With window.
//!
//! The menu is built on the window's looper from what was worked out
//! before (`olo_xdg::open::warm`, run where the files were listed: off
//! it); finding an app, opening with it and writing a choice read and
//! write files, so they run on a thread.

use std::path::PathBuf;

use olo_interface::{Child, ClickEvent, Cx, Element, InteractiveElement as _, KeyDownEvent, ParentElement as _, SharedString, Styled as _, View, div, px};
use olo_kit_base::metrics as m;
use olo_xdg::{
    experimental,
    open::{self, Handler},
};

use crate::{
    WindowOptions,
    menu::Menu,
    widgets::{Button, CheckBox, Column, ColumnListView, ListModel, StringView, TextControl, TextField, TextFieldEvent, text_field},
};

/// Open With ▸ Other…: the window to choose any app.
pub const OTHER: &str = "open-with-other";

/// The kind files named so (`(name, is_dir)`) all are, for Open With
/// (None: none, or mixed).
pub fn kind_of<'a>(items: impl IntoIterator<Item = (&'a str, bool)>) -> Option<String> {
    let mut kinds = items.into_iter().map(|(name, is_dir)| open::kind_of(name, is_dir));
    let first = kinds.next()?;
    kinds.all(|k| k == first).then_some(first)
}

/// Open With ▸ for files of `kind`: the apps worked out for it (now,
/// if they weren't ahead), the one it opens in marked, Other…, and
/// Always Open With ▸ to make another the kind's. No app knows the kind:
/// Other… alone.
pub fn menu(kind: &str) -> Option<Menu> {
    // (Worked out ahead as a folder is listed; a kind that wasn't there
    // then, or any after a choice was changed (Always Open With forgot
    // them all and worked out only its own again), is worked out now:
    // `open::offer`. The submenu was simply missing for such a file:
    // Ben, 2026-11-17, "the open with in tracker doesn't seem to
    // consistently work. it doesn't appear for this file".)
    let offer = open::offer(kind);
    let ids: Vec<(String, String)> = offer.handlers.iter().filter_map(|h| Some((open::handler_id(h)?, h.name()))).collect();
    if ids.is_empty() {
        return Some(Menu::new("Open With").item("Other…", OTHER));
    }
    let mut menu = Menu::new("Open With");
    for (id, name) in &ids {
        let label = if offer.default.as_ref() == Some(id) { format!("{name} (default)") } else { name.clone() };
        menu = menu.item(label, format!("open-with:{id}"));
    }
    let mut always = Menu::new("Always Open With");
    for (id, name) in &ids {
        always = always.item(name.clone(), format!("always-open-with:{id}")).checked(offer.default.as_ref() == Some(id));
    }
    Some(menu.separator().item("Other…", OTHER).submenu(always))
}

/// Whether `cmd` is one of Open With's.
pub fn is_command(cmd: &str) -> bool {
    cmd == OTHER || cmd.starts_with("open-with:") || cmd.starts_with("always-open-with:")
}

/// Open With's `cmd` for `paths` (of `kind`): opened with the app it
/// names (and, Always, the kind's from now on), or Other…'s window
/// opened, over the window in front.
pub fn run(cmd: &str, kind: String, paths: Vec<PathBuf>) {
    if cmd == OTHER {
        other(kind, paths);
        return;
    }
    let always = cmd.starts_with("always-");
    let id = cmd.split_once(':').map(|(_, id)| id.to_owned()).unwrap_or_default();
    open_with(id, kind, paths, always);
}

/// Open `paths` with the app `id` names (`always`: and make it `kind`'s
/// from now on). On a thread: finding the app and writing the choice
/// read and write files.
pub fn open_with(id: String, kind: String, paths: Vec<PathBuf>, always: bool) {
    std::thread::spawn(move || {
        let Some(h) = open::handler_of_id(&id) else { return };
        if always {
            if let Err(e) = open::set_default(&kind, Some(&h)) {
                tracing::warn!("couldn't make {id} the app for {kind}: {e}");
            }
            open::warm([kind]);
        }
        if let Err(e) = olo_protocol::launch::open_with(&h, &paths) {
            tracing::warn!("open with {id}: {e}");
        }
    });
}

/// Other…'s window: a dialog over the window it was asked in, never a
/// tab.
pub fn window_options() -> WindowOptions {
    WindowOptions::new("Open With", WIDTH, HEIGHT).min_size(320.0, 260.0).dialog().child()
}

/// Other…'s window, on a looper of its own: it closes itself once an app
/// is chosen or it's cancelled.
pub fn other(kind: String, paths: Vec<PathBuf>) {
    crate::open_window(window_options(), move |cx| OpenWithWin::new(kind, paths, cx));
}

/// The window's size: the field, a screen of apps, the buttons.
pub const WIDTH: f32 = 420.0;
pub const HEIGHT: f32 = 420.0;

/// An app as the list shows it: its id, name and icon.
#[derive(Clone)]
pub struct AppRow {
    id: String,
    name: String,
    icon: String,
}

impl AppRow {
    fn of(h: &Handler) -> Option<AppRow> {
        Some(AppRow { id: open::handler_id(h)?, name: h.name(), icon: h.icon() })
    }
}

pub struct OpenWithWin {
    /// What's opened, and the kind they are.
    paths: Vec<PathBuf>,
    kind: String,
    field: Child<TextField>,
    list: ListModel,
    /// Every app (None: still reading them), and those the typing finds.
    apps: Option<Vec<AppRow>>,
    shown: Vec<usize>,
    generation: u64,
    reselect: Option<String>,
    always: bool,
}

#[derive(Clone)]
pub enum OpenWithMsg {
    /// Every app, read.
    Apps(u64, Vec<AppRow>),
    /// A row chosen.
    Selected,
    Always(bool),
    Open,
    Cancel,
}

impl OpenWithWin {
    pub fn new(kind: String, paths: Vec<PathBuf>, cx: &mut Cx<Self>) -> OpenWithWin {
        let field = text_field(cx, |f| f.hint("Part of an app's name").name("Find an app"));
        field.focus(cx);
        cx.subscribe(&field, |w: &mut OpenWithWin, e: &TextFieldEvent, cx| match e {
            TextFieldEvent::Changed => w.filter(cx),
            TextFieldEvent::Entered => w.open(cx),
            TextFieldEvent::Typed(_) => {}
        });
        let generation = Self::load(cx);
        OpenWithWin { paths, kind, field, list: ListModel::new(false), apps: None, shown: Vec::new(), generation, reselect: None, always: false }
    }

    fn load(cx: &mut Cx<Self>) -> u64 {
        let generation = experimental::generation();
        cx.work(|| open::every_app().iter().filter_map(AppRow::of).collect::<Vec<_>>(), move |apps| OpenWithMsg::Apps(generation, apps));
        generation
    }

    /// The apps whose names have every word typed, the first chosen.
    fn filter(&mut self, cx: &mut Cx<Self>) {
        let typed = self.field.read(cx).text().to_lowercase();
        let words: Vec<&str> = typed.split_whitespace().collect();
        let apps = self.apps.as_deref().unwrap_or_default();
        self.shown = apps.iter().enumerate().filter(|(_, a)| words.iter().all(|w| a.name.to_lowercase().contains(w))).map(|(i, _)| i).collect();
        self.list.cancel_row_press();
        self.list.state_mut().remap_rows(|_| None);
        let at = match self.reselect.take() {
            Some(id) => self.shown.iter().position(|&i| apps[i].id == id),
            None => (!self.shown.is_empty()).then_some(0),
        };
        if let Some(row) = at {
            self.list.state_mut().select(row);
            self.list.reveal(cx, row);
        }
        cx.invalidate();
    }

    fn chosen(&self) -> Option<AppRow> {
        let i = self.list.state().single()?;
        self.apps.as_ref()?.get(*self.shown.get(i)?).cloned()
    }

    /// ↑↓: the next app up or down.
    fn step(&mut self, by: isize, cx: &mut Cx<Self>) {
        if self.shown.is_empty() {
            return;
        }
        let last = self.shown.len() as isize - 1;
        let at = self.list.state().single().map_or(0, |i| (i as isize + by).clamp(0, last)) as usize;
        self.list.state_mut().select(at);
        self.list.reveal(cx, at);
        cx.invalidate();
    }

    /// Open with the app chosen (and, Always, make it the kind's).
    fn open(&mut self, cx: &mut Cx<Self>) {
        if self.generation != experimental::generation() {
            return;
        }
        let Some(app) = self.chosen() else { return };
        open_with(app.id, self.kind.clone(), self.paths.clone(), self.always);
        cx.close_window();
    }
}

impl View for OpenWithWin {
    type Message = OpenWithMsg;

    fn message(&mut self, message: OpenWithMsg, cx: &mut Cx<Self>) {
        match message {
            OpenWithMsg::Apps(generation, apps) => {
                if generation != self.generation || generation != experimental::generation() {
                    return;
                }
                self.apps = Some(apps);
                self.filter(cx);
            }
            OpenWithMsg::Selected => cx.invalidate(),
            OpenWithMsg::Always(on) => {
                self.always = on;
                cx.invalidate();
            }
            OpenWithMsg::Open => self.open(cx),
            OpenWithMsg::Cancel => cx.close_window(),
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        if self.generation != experimental::generation() {
            // Keep the search and follow the app by ID. A held press must
            // never transfer to the app that takes its place.
            if self.apps.is_some() {
                self.reselect = self.chosen().map(|app| app.id);
            }
            self.list.cancel_row_press();
            self.list.state_mut().remap_rows(|_| None);
            self.apps = None;
            self.shown.clear();
            self.generation = Self::load(cx);
        }
        let looking = self.apps.is_none();
        let list = ColumnListView::new(cx, "open-with-apps", &self.list, vec![Column::new("App", 120.0)], self.shown.len(), |w: &OpenWithWin, cell, g| {
            let Some(app) = w.shown.get(cell.row).and_then(|&i| w.apps.as_ref()?.get(i)) else { return };
            cell.icon_text(g, &app.icon, "application", app.name.clone());
        })
        .no_header()
        .empty_text(SharedString::from(if looking { "Looking for apps…" } else { "No app's name has that in it." }))
        .on_open(cx.msg(OpenWithMsg::Open))
        .on_select(cx.msg(OpenWithMsg::Selected));
        let name = self.paths.first().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let always = if self.paths.len() == 1 { format!("Always open files like “{name}” with it") } else { "Always open files like these with it".to_owned() };
        let can_open = self.list.state().single().is_some();
        div()
            .size_full()
            .p(px(m::WINDOW_INSET))
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .capture_key_down(cx.listener(|w: &mut Self, e: &KeyDownEvent, cx| {
                match e.keystroke.key.as_str() {
                    "down" => w.step(1, cx),
                    "up" => w.step(-1, cx),
                    "escape" => cx.close_window(),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(TextControl::new(cx, &self.field).label("Find:"))
            .child(div().flex_1().min_h_0().flex().flex_col().child(list))
            .child(CheckBox::new(always, self.always).on_toggle(cx.msg_with(|on: &bool| OpenWithMsg::Always(*on))))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(m::SPACING))
                    .items_center()
                    .child(div().flex_1().child(StringView::new("↑↓ choose an app.").dim(true)))
                    .child(Button::new("Cancel").min_width(80.0).on_click(cx.msg::<ClickEvent>(OpenWithMsg::Cancel)))
                    .child(Button::new("Open").default(true).enabled(can_open).min_width(80.0).on_click(cx.msg::<ClickEvent>(OpenWithMsg::Open))),
            )
    }
}

#[cfg(all(test, feature = "lint"))]
#[test]
fn ui_lint_open_with_keeps_the_search_and_never_moves_a_choice_to_another_app() {
    use crate::lint;
    let scratch = crate::test_dir::new("open-with-");
    let test = std::thread::current().name().unwrap().to_owned();
    if lint::own_program_with(&test, |child| {
        let home = scratch.path();
        let apps = home.join("applications");
        std::fs::create_dir(&apps).unwrap();
        for (id, name) in [("olo.otalk.notebook", "A"), ("writer", "B")] {
            std::fs::write(apps.join(format!("{id}.desktop")), format!("[Desktop Entry]\nType=Application\nName=ChoiceFixture {name}\nExec=writer %f\n")).unwrap();
        }
        child.env("HOME", home).env("XDG_DATA_HOME", home).env("XDG_DATA_DIRS", home.join("other")).env("XDG_CACHE_HOME", home.join("cache"));
        child.env_remove("OLO_SOCKET").env_remove("WAYLAND_DISPLAY");
    })
    .is_some()
    {
        return;
    }
    let _lint = lint::Lint::new();
    let window = crate::open_window(window_options(), |cx| OpenWithWin::new("text/plain".into(), vec!["Notes".into()], cx));
    lint::drawn(&window, |cx| cx.headless_text_input(olo_interface::TextInputEvent::Insert("ChoiceFixture".into())));
    let expect = |count, selected: Option<&'static str>| {
        lint::until_drawn(&window, "the filtered Open With choices", move |w, _| {
            w.generation == experimental::generation() && w.shown.len() == count && w.chosen().as_ref().map(|a| a.id.as_str()) == selected
        });
    };
    expect(1, Some("writer.desktop"));
    experimental::set_otalk_enabled(true);
    olo_interface::refresh_all_windows();
    expect(2, Some("writer.desktop"));
    lint::drawn(&window, |cx| cx.headless_key("up")).recv_timeout(lint::DRAWN_GUARD).unwrap();
    expect(2, Some("olo.otalk.notebook.desktop"));
    experimental::set_otalk_enabled(false);
    olo_interface::refresh_all_windows();
    expect(1, None);
    window.close();
}
