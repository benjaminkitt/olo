//! Find: a window that looks for items by name or what is in them, its results in a list
//! (Tracker's, through `olo_find` on this computer, and the Armada app's on a host's home,
//! through the host: each a [`FindSource`]).

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use olo_files::progress::CancelWake;
use olo_find as find;
use olo_kit::Child;
#[cfg(test)]
use olo_kit::WindowOptions;
use olo_kit::{
    ClickEvent, Cx, Element, InteractiveElement as _, IntoElement as _, KeyDownEvent, Menu, ParentElement as _, Pixels, Point, SharedString, Styled as _, View, canvas, div, menu, px, style, theme,
    widgets::{
        Button, CheckBox, MenuField, StringView, TextControl, TextField, TextFieldEvent,
        list::{Column, ColumnListView, ListModel},
        text_field,
    },
};
use olo_kit_base::metrics as m;

use crate::{
    FolderAsk, WinInfo, ask as to_hub,
    folder::{self, name_cell},
    fs::{self, Entry},
    watch,
};

/// The most folders of a Find's results followed for changes.
pub const FIND_FOLLOWS: usize = 256;

/// A search asked of a [`FindSource`].
pub struct Search {
    /// The folder looked in.
    pub root: PathBuf,
    pub text: String,
    pub mode: find::Mode,
    /// Hidden files and those `.gitignore` leaves out too.
    pub everything: bool,
    /// Set to stop it, and rung then: a source waiting for an answer waits no longer.
    pub cancel: Arc<AtomicBool>,
    pub wake: Arc<CancelWake>,
    /// How far it has looked, as it goes.
    pub progress: Arc<find::Progress>,
    /// Set while the source's index of names is still being made: its results may be
    /// incomplete till it ends.
    pub indexing: Arc<AtomicBool>,
    /// Set where it ended at the most results its source gives: there are others.
    pub more: Arc<AtomicBool>,
}

/// Where a Find window looks.
pub trait FindSource: Send + Sync + 'static {
    /// The folders its In: pop-up offers, by name, the first chosen at first.
    fn places(&self) -> Vec<(String, PathBuf)>;
    /// Why it can't look or act on its results now (not connected), or none.
    fn unable(&self) -> Option<String> {
        None
    }
    /// The host it looks on, by name (empty: this computer's own, through its daemon), or
    /// none: this computer's files. A host's window says so in its result menu, and in the
    /// footer while the host's index is being made.
    fn host(&self) -> Option<String> {
        None
    }
    /// `search` started: its hits given to `found` as they come, `true` with the last. False
    /// where it couldn't be, and `found` hears nothing.
    fn start(&self, search: Search, found: Box<dyn Fn(Vec<find::Hit<Entry>>, bool) + Send>) -> bool;
}

/// This computer's Find, by `olo_find`: in the home folder or the entire disk.
pub struct Local;

impl FindSource for Local {
    fn places(&self) -> Vec<(String, PathBuf)> {
        vec![(olo_kit::words::tr("Home").to_string(), fs::home()), (olo_kit::words::tr("Entire disk").to_string(), PathBuf::from("/"))]
    }

    fn start(&self, s: Search, found: Box<dyn Fn(Vec<find::Hit<Entry>>, bool) + Send>) -> bool {
        let query = find::Query { root: s.root, text: s.text, mode: s.mode, everything: s.everything, threads: 0, reader: None };
        let failed = || crate::ask(crate::FolderAsk::Said(olo_kit::tr!("Find couldn’t start.").to_owned()));
        let started = find::spawn(query, s.cancel, s.progress, fs::worker_reader(), move |hits, step| {
            if step == find::Step::Failed {
                failed();
            }
            found(hits, step != find::Step::Going);
        });
        if started.is_err() {
            failed();
        }
        started.is_ok()
    }
}

/// Folder `p` as the window says it: a host's by its path there, the title having named it.
fn place(p: &Path) -> String {
    fs::rex_path(p).map_or_else(|| fs::display_path(p), |at| at.path)
}

/// What a Find window is told.
pub enum FindMsg {
    /// Results came (of search `.0`): the last, with `.2`.
    Found(u64, Vec<find::Hit<Entry>>, bool),
    /// Changes seen on disk.
    Changed(Arc<Vec<watch::Change>>),
    /// Quick Look's arrows: the selection a step on.
    Step(isize),
    /// What its source can do changed (connected again, or not): drawn again.
    Refresh,
    Close,
}

pub struct FindWin {
    /// The app's number for this window.
    id: u64,
    source: Arc<dyn FindSource>,
    /// Its In: pop-up's folders.
    places: Vec<(String, PathBuf)>,
    /// What it keeps across a reload, as its app has it.
    saved: Option<String>,
    query: Child<TextField>,
    root: usize,
    /// Index into `find::Mode::LABELS`.
    mode: usize,
    everything: bool,
    pub results: Vec<find::Hit<Entry>>,
    launcher_generation: u64,
    /// The mode the current results were found with.
    shown_mode: find::Mode,
    pub list: ListModel,
    pub running: bool,
    pub generation: u64,
    pub cancel: Arc<AtomicBool>,
    wake: Arc<CancelWake>,
    progress: Arc<find::Progress>,
    indexing: Arc<AtomicBool>,
    more: Arc<AtomicBool>,
    /// The last search was stopped before it finished.
    stopped: bool,
    started: Instant,
    pub took: Duration,
    /// The results' folders to follow, as of so many results.
    follow: (usize, Vec<PathBuf>),
    polling: bool,
    told: Option<WinInfo>,
}

impl FindWin {
    /// Window `id` (the app's number for it), looking where `source` does; `saved`: what
    /// it keeps across a reload, as its app has it.
    pub fn new(id: u64, source: Arc<dyn FindSource>, saved: Option<String>, cx: &mut Cx<Self>) -> FindWin {
        let query = text_field(cx, |f| f.hint("Name or text").name("Find"));
        query.focus(cx);
        cx.subscribe(&query, |_: &mut FindWin, _: &TextFieldEvent, cx| cx.invalidate());
        let places = source.places();
        FindWin {
            id,
            source,
            places,
            saved,
            query,
            root: 0,
            mode: 0,
            everything: false,
            results: Vec::new(),
            launcher_generation: olo_xdg::experimental::generation(),
            shown_mode: find::Mode::Names,
            list: ListModel::new(false),
            running: false,
            generation: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            wake: Arc::default(),
            progress: Arc::default(),
            indexing: Arc::default(),
            more: Arc::default(),
            stopped: false,
            started: Instant::now(),
            took: Duration::ZERO,
            follow: (0, Vec::new()),
            polling: false,
            told: None,
        }
    }

    pub fn followed(&mut self) -> &[PathBuf] {
        if self.follow.0 != self.results.len() {
            let dirs: BTreeSet<PathBuf> = self.results.iter().filter_map(|h| h.entry.path.parent().map(Path::to_owned)).collect();
            self.follow = (self.results.len(), dirs.into_iter().take(FIND_FOLLOWS).collect());
        }
        &self.follow.1
    }

    /// The one result selected.
    pub fn selected(&self) -> Option<Entry> {
        self.list.state().single().and_then(|i| self.results.get(i)).map(|h| h.entry.clone())
    }

    /// Move the selection by `d` results (Quick Look's arrow keys).
    pub fn step_selection(&mut self, d: isize, cx: &mut Cx<Self>) -> Option<Entry> {
        let n = self.results.len();
        if n == 0 {
            return None;
        }
        let k = {
            let mut st = self.list.state_mut();
            let k = st.single().map_or(0, |k| (k as isize + d).clamp(0, n as isize - 1) as usize);
            st.select(k);
            k
        };
        self.list.reveal(cx, k);
        self.results.get(k).map(|h| h.entry.clone())
    }

    fn stop(&self) {
        self.cancel.store(true, Ordering::Release);
        self.wake.wake();
    }

    /// Find (or Stop, while it runs).
    fn go(&mut self, cx: &mut Cx<Self>) {
        self.stop();
        if self.running {
            self.running = false;
            self.stopped = true;
            self.generation += 1;
            cx.invalidate();
            return;
        }
        let text = self.query.read(cx).text().to_owned();
        if text.trim().is_empty() || self.source.unable().is_some() {
            return;
        }
        let Some(root) = self.places.get(self.root).or_else(|| self.places.first()).map(|(_, p)| p.clone()) else { return };
        self.stopped = false;
        self.started = Instant::now();
        self.generation += 1;
        self.running = true;
        self.results.clear();
        *self.list.state_mut() = Default::default();
        self.cancel = Arc::new(AtomicBool::new(false));
        self.wake = Arc::default();
        self.progress = Arc::default();
        self.indexing = Arc::default();
        self.more = Arc::default();
        self.shown_mode = find::Mode::from_index(self.mode);
        let search = Search {
            root,
            text,
            mode: self.shown_mode,
            everything: self.everything,
            cancel: self.cancel.clone(),
            wake: self.wake.clone(),
            progress: self.progress.clone(),
            indexing: self.indexing.clone(),
            more: self.more.clone(),
        };
        let (to, generation) = (cx.messenger(), self.generation);
        self.running = self.source.start(
            search,
            Box::new(move |hits, done| {
                to.send(FindMsg::Found(generation, hits, done));
            }),
        );
        cx.invalidate();
    }

    /// Progress lives in the workers' counters: shown again a few times
    /// a second while they run.
    fn poll_while_running(&mut self, cx: &mut Cx<Self>) {
        if !self.running || self.polling {
            return;
        }
        self.polling = true;
        cx.after_do(Duration::from_millis(100), |f, cx| {
            f.polling = false;
            cx.invalidate();
        });
    }

    /// Results came: `done` once the search is over.
    pub fn found(&mut self, generation: u64, mut hits: Vec<find::Hit<Entry>>, done: bool, cx: &mut Cx<Self>) {
        if generation != self.generation {
            return;
        }
        fs::refresh_launchers(hits.iter_mut().map(|h| &mut h.entry));
        self.results.extend(hits);
        if done {
            self.running = false;
            self.took = self.started.elapsed();
        }
        cx.invalidate();
    }

    /// Items changed on disk (`now` says how each is: None, gone).
    pub fn changed(&mut self, mut now: impl FnMut(&Path) -> Option<Option<Entry>>, cx: &mut Cx<Self>) {
        let before = self.results.len();
        let mut changed = false;
        self.results.retain_mut(|h| match now(&h.entry.path) {
            Some(None) => false,
            Some(Some(e)) => {
                changed = true;
                h.entry = e;
                true
            }
            None => true,
        });
        if self.results.len() != before {
            self.list.state_mut().selected.clear();
        }
        if changed {
            fs::refresh_launchers(self.results.iter_mut().map(|h| &mut h.entry));
        }
        if changed || self.results.len() != before {
            cx.invalidate();
        }
    }

    /// What the result menu (or its keys) chose, for the selection.
    fn run(&mut self, cmd: &str, _: &mut Cx<Self>) {
        let Some(e) = self.selected() else { return };
        // (On a host not reached now, its results stay, and nothing is done with them.)
        if self.source.unable().is_some() {
            return;
        }
        match cmd {
            // (A host's folder: shown in the File Manager the window was opened from.)
            "open" if e.is_dir && self.source.host().is_some() => to_hub(FolderAsk::GoIn { win: self.id, path: e.path, select: None }),
            "open" if e.is_dir => to_hub(FolderAsk::Open { path: e.path, from: None }),
            "open" => fs::open(&e),
            "parent" if self.source.host().is_some() => {
                if let Some(folder) = e.path.parent() {
                    to_hub(FolderAsk::GoIn { win: self.id, path: folder.to_owned(), select: Some(e.path) });
                }
            }
            "parent" => to_hub(FolderAsk::Reveal(e.path, true)),
            "quick-look" => to_hub(FolderAsk::QuickLook(self.id)),
            "info" => to_hub(FolderAsk::GetInfo(vec![e])),
            "copy-path" => {
                let path = fs::rex_path(&e.path).map_or_else(|| e.path.display().to_string(), |r| r.path);
                olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(path));
            }
            _ => {}
        }
    }

    fn key_down(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) {
        let k = &e.keystroke;
        // Escape stops, as the Stop button does.
        if k.key == "escape" && self.running {
            self.go(cx);
            cx.stop_propagation();
            return;
        }
        // Space is Quick Look on the selected result, as in a folder
        // window, unless it goes into the Find field.
        if k.key == "space" && !self.list.typing() && self.selected().is_some() && !self.query.is_focused(cx) {
            self.run("quick-look", cx);
            cx.stop_propagation();
            return;
        }
        // The menu's keys, as there is no menu bar to take them (the Find
        // field keeps its own).
        for c in ["parent", "open", "quick-look"] {
            if crate::folder::folder_shortcut(c).is_some_and(|s| olo_kit::keys::pressed(&s, k)) {
                self.run(c, cx);
                cx.stop_propagation();
                return;
            }
        }
    }

    /// What the app knows of this window, told when it changes: its
    /// results' folders (to watch), its one selected result (Quick Look
    /// follows it).
    fn tell_app(&mut self, surface: Option<u32>) {
        let info = WinInfo { path: PathBuf::new(), surface, watched: self.followed().to_vec(), selected: self.selected(), folder: None, find: true };
        if self.told.as_ref().is_none_or(|t| !t.same(&info)) {
            crate::publish(self.id, info.clone());
            self.told = Some(info);
        }
    }
}

impl View for FindWin {
    type Message = FindMsg;

    fn message(&mut self, message: FindMsg, cx: &mut Cx<Self>) {
        match message {
            FindMsg::Found(generation, hits, done) => self.found(generation, hits, done, cx),
            FindMsg::Changed(changes) => {
                let mut reread = Vec::new();
                self.changed(|path| crate::now_on_disk(&changes, path, &mut reread), cx);
                if !reread.is_empty() {
                    to_hub(FolderAsk::Reread(reread));
                }
            }
            FindMsg::Step(d) => {
                if let Some(e) = self.step_selection(d, cx) {
                    to_hub(FolderAsk::Look(self.id, e));
                }
                cx.invalidate();
            }
            FindMsg::Refresh => cx.invalidate(),
            FindMsg::Close => cx.close_window(),
        }
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if !crate::holder().accepts_file_command(olo_kit::agent::invoking()) {
            return false;
        }
        self.run(command, cx);
        true
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.stop();
        to_hub(FolderAsk::Closed(self.id));
    }

    fn save_state(&mut self, _: &mut Cx<Self>) -> Option<String> {
        self.saved.clone()
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let generation = olo_xdg::experimental::generation();
        if self.launcher_generation != generation {
            self.launcher_generation = generation;
            fs::refresh_launchers(self.results.iter_mut().map(|h| &mut h.entry));
        }
        self.poll_while_running(cx);
        self.tell_app(cx.surface_id());
        let contents = self.shown_mode != find::Mode::Names;
        let mut cols = vec![Column::new("Name", 200.0), Column::new("Location", 170.0)];
        if contents {
            cols.push(Column::new("Line", 44.0).right());
            cols.push(Column::new("Match", 300.0));
        } else {
            cols.push(Column::new("Size", olo_kit::file_panel::size_width().max(70.0)).right());
            cols.push(Column::new("Modified", olo_kit::file_panel::modified_width().max(170.0)));
        }
        let list = ColumnListView::new(cx, "find-results", &self.list, cols, self.results.len(), move |f: &FindWin, cell, g| {
            let Some(h) = f.results.get(cell.row) else { return };
            let e = &h.entry;
            match (cell.column, contents) {
                (0, _) => name_cell(cell, g, e, true),
                (1, _) => cell.text(g, e.path.parent().map(place).unwrap_or_default()),
                (2, true) => cell.text(g, h.line.as_ref().map(|(n, _)| n.to_string()).unwrap_or_default()),
                (_, true) => cell.text(g, h.line.as_ref().map(|(_, t)| t.clone()).unwrap_or_default()),
                (2, false) => cell.text(g, e.shown().size.clone()),
                _ => cell.text(g, e.modified_text()),
            }
        })
        // (Results come in while it's drawn: a row already found isn't
        // drawn again for them.)
        .row_key(move |f: &FindWin, row| f.results.get(row).map_or(0, |h| style::key((if contents { folder::row_key(&h.entry) } else { folder::dated_row_key(&h.entry) }, &h.line, contents))))
        .type_select(|f: &FindWin, i| f.results.get(i).map(|h| SharedString::from(h.entry.label().to_owned())).unwrap_or_default())
        .on_select(cx.listener(|_: &mut FindWin, _: &(), cx| cx.invalidate()))
        .on_open(cx.listener(|f: &mut FindWin, _: &usize, cx| f.run("open", cx)))
        .on_context(cx.listener(|f: &mut FindWin, (_, at): &(usize, Point<Pixels>), cx| {
            let me = cx.view_ref();
            let menu = if f.source.host().is_some() {
                // (A host's: as its File Manager's item menu, and the path to copy.)
                let off = f.source.unable().is_some();
                Menu::new("")
                    .item("Open", "open")
                    .enabled(!off)
                    .item("Show in Folder", "parent")
                    .enabled(!off)
                    .item("Quick Look", "quick-look")
                    .enabled(!off)
                    .item("Get Info", "info")
                    .enabled(!off)
                    .separator()
                    .item("Copy Path", "copy-path")
                    .enabled(!off)
            } else {
                Menu::new("").item("Open", "open").key("o").item("Open Parent", "parent").key("up").item("Quick Look", "quick-look").key("y")
            };
            menu::context_menu(cx, menu, *at, move |cmd, cx| {
                let cmd = cmd.to_owned();
                me.update(cx, move |f, cx| f.run(&cmd, cx));
            });
        }));
        let unable = self.source.unable();
        let status = if let Some(why) = &unable {
            why.clone()
        } else if self.running {
            let scanned = self.progress.scanned.load(Ordering::Relaxed);
            let folder = self.progress.folder.lock().map(|f| place(&f)).unwrap_or_default();
            olo_kit::tr!("{} found · {} items searched · {}", style::thousands(self.results.len()), style::integer(scanned), folder)
        } else if self.generation > 0 {
            let found = olo_kit::words::grouped_count(self.results.len() as u64, "1 item found", "{n} items found");
            if self.stopped {
                olo_kit::tr!("Stopped · {}", found)
            } else if self.more.load(Ordering::Relaxed) {
                olo_kit::tr!("The first {} items found. Type more to narrow the search.", style::thousands(self.results.len()))
            } else {
                olo_kit::tr!("{} in {} s", found, style::decimal(self.took.as_secs_f64()))
            }
        } else {
            String::new()
        };
        let modes: Vec<SharedString> = find::Mode::LABELS.iter().map(|l| SharedString::from(*l)).collect();
        let places: Vec<SharedString> = self.places.iter().map(|(name, _)| SharedString::from(name.clone())).collect();
        // (While a host's index of names is being made: a ring, and that its results may
        // be incomplete. It goes when the search ends.)
        let indexing = self.running && unable.is_none() && self.indexing.load(Ordering::Relaxed);
        let footer = match (indexing, self.source.host()) {
            (true, Some(host)) => {
                let said = if host.is_empty() {
                    olo_kit::tr!("Indexing the home folder. Results may be incomplete.").to_owned()
                } else {
                    olo_kit::tr!("Indexing the home folder on {}. Results may be incomplete.", host)
                };
                let ring = canvas(|g, b| style::spinner(g, b.center(), style::SPINNER_SIZE / 2.0, style::disabled_text(&theme::palette())))
                    .w(px(style::SPINNER_SIZE))
                    .h(px(style::SPINNER_SIZE))
                    .flex_shrink_0();
                div().flex().flex_row().gap(px(m::TIGHT)).items_center().child(ring).child(StringView::new(said).dim(true)).into_any_element()
            }
            _ => StringView::new(status).dim(true).into_any_element(),
        };
        div()
            .size_full()
            .p(px(m::WINDOW_INSET))
            .flex()
            .flex_col()
            .gap(px(m::TIGHT))
            .on_key_down(cx.listener(|f: &mut FindWin, e: &KeyDownEvent, cx| f.key_down(e, cx)))
            .child(
                div().flex().flex_row().gap(px(m::SPACING)).items_center().child(div().flex_1().child(TextControl::new(cx, &self.query).label("Find:"))).child(
                    Button::new(if self.running { "Stop" } else { "Find" })
                        .default(true)
                        .min_width(80.0)
                        .enabled(self.running || unable.is_none())
                        .on_click(cx.listener(|f: &mut FindWin, _: &ClickEvent, cx| f.go(cx))),
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(m::SPACING))
                    .items_center()
                    .child(MenuField::new("find-mode", modes, self.mode).label("Match:").on_change(cx.listener(|f: &mut FindWin, i: &usize, cx| {
                        f.mode = *i;
                        cx.invalidate();
                    })))
                    .child(MenuField::new("find-root", places, self.root).label("In:").on_change(cx.listener(|f: &mut FindWin, i: &usize, cx| {
                        f.root = *i;
                        cx.invalidate();
                    })))
                    .child(CheckBox::new("Hidden and ignored files", self.everything).on_toggle(cx.listener(|f: &mut FindWin, on: &bool, cx| {
                        f.everything = *on;
                        cx.invalidate();
                    }))),
            )
            .child(div().flex_1().min_h_0().flex().flex_col().child(list))
            .child(div().h(px(m::CONTROL_HEIGHT)).flex().items_center().child(footer))
            .into_any_element()
    }
}

#[cfg(test)]
#[test]
fn locale_figures_in_find_while_searching_and_when_finished() {
    crate::test_language::in_language("de", || {
        let mut lint = olo_kit::lint::Lint::new();
        for (running, expected) in [(true, "1.206 gefunden · 2.345 Objekte durchsucht · ~/Projects"), (false, "1.206 Objekte gefunden in 0,3 s")] {
            let nodes = lint.tree_after(
                &WindowOptions::new("Find", 680.0, 420.0),
                |cx| FindWin::new(1, Arc::new(Local), None, cx),
                move |f, cx| {
                    let entry = fs::entry(&Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")).unwrap();
                    f.results = vec![find::Hit { entry, line: None }; 1206];
                    f.generation = 1;
                    f.running = running;
                    f.progress.scanned.store(2345, Ordering::Relaxed);
                    *f.progress.folder.lock().unwrap() = fs::home().join("Projects");
                    f.took = Duration::from_millis(300);
                    cx.invalidate();
                },
            );
            let status = nodes.iter().filter_map(|n| n.name.as_deref()).find(|text| text.contains("gefunden"));
            assert_eq!(status, Some(expected));
        }
    });
}
