//! A native font library for OTalk. The app chooses the preview mode.
//! The kit owns search, text input, font files and changes to the library.

mod controls;
mod library;
mod manage;
mod preview;
#[cfg(test)]
mod tests;

use std::{
    io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use olo_kit::{
    Bounds, Child, Cx, Element, InteractiveElement as _, KeyDownEvent, Menu, ParentElement as _, Pixels, ScrollHandle, Size, Styled as _, View, WindowCx, div,
    file_panel::{self, FilePanel, PanelResult},
    search::{SearchEvent, SearchField, search_field},
    theme, tr, undo, watch,
    widgets::{ListModel, TextField, TextFieldEvent, open_alert},
    words,
};
use serde_json::{Value, json};

use library::{Batch, Family, Font, Source};
use manage::Change;
use preview::{Mode, Request, Sheet};

type Stop = Arc<AtomicBool>;

fn cancel(job: &mut Option<Stop>) {
    if let Some(stop) = job.take() {
        stop.store(true, Ordering::Relaxed);
    }
}

fn begin(job: &mut Option<Stop>) -> Stop {
    cancel(job);
    job.insert(Arc::new(AtomicBool::new(false))).clone()
}

pub struct Message(Event);

enum Event {
    Idle,
    Fonts(Stop, Batch),
    Filtered(Stop, Vec<Family>),
    Preview(Stop, io::Result<Sheet>),
    Panel(Box<FilePanel>, bool),
    Opened(Stop, io::Result<Vec<Font>>, bool),
    Picked(PanelResult, bool),
    Inspected(Stop, io::Result<Change>),
    Approved(bool),
    Changed(io::Result<PathBuf>),
    Refresh,
}

enum Wanted {
    Saved { family: String, style: String, weight: u16, page: usize, opened: Option<library::Opened> },
    File(PathBuf),
}

pub struct Workspace {
    room: Size<Pixels>,
    mode: Mode,
    filter: usize,
    search: Child<SearchField>,
    sample: Child<TextField>,
    jump: Child<TextField>,
    list: ListModel,
    scroll: ScrollHandle,
    fonts: Vec<Font>,
    opened: Vec<Font>,
    incoming: Vec<Font>,
    families: Vec<Family>,
    selected: Option<Font>,
    wanted: Option<Wanted>,
    size: u16,
    weight: u16,
    page: usize,
    marked: Option<char>,
    reveal: Option<usize>,
    request: Option<Request>,
    sheet: Option<Arc<Sheet>>,
    preview_error: Option<String>,
    notice: Option<String>,
    skipped: usize,
    scanning: Option<Stop>,
    filtering: Option<Stop>,
    rendering: Option<Stop>,
    inspecting: Option<Stop>,
    changing: Option<Stop>,
    picking: bool,
    confirming: Option<Change>,
    watch: Option<watch::Watch>,
    show_list: bool,
    refresh_pending: bool,
}

impl Drop for Workspace {
    fn drop(&mut self) {
        cancel(&mut self.scanning);
        cancel(&mut self.filtering);
        cancel(&mut self.rendering);
        cancel(&mut self.inspecting);
        cancel(&mut self.changing);
    }
}

impl Workspace {
    pub fn new(cx: &mut Cx<Self>) -> Self {
        let search = search_field(cx, "Find a font");
        let sample = cx.new_view(|_| TextField::new().name("Sample text").hint(preview::SAMPLE).max_len(240).no_controls());
        let jump = cx.new_view(|_| TextField::new().name("Find character").hint("A or U+0041").max_len(8).no_controls().keeps_enter());
        cx.subscribe(&search, |v: &mut Self, event: &SearchEvent, cx| match event {
            SearchEvent::Changed => {
                v.wanted = None;
                v.filter(cx);
            }
            SearchEvent::Entered => {
                if v.selected.is_some() {
                    v.show_list = false;
                    v.list.focus(cx);
                    cx.invalidate();
                }
            }
        });
        cx.subscribe(&sample, |v: &mut Self, event: &TextFieldEvent, cx| {
            if matches!(event, TextFieldEvent::Changed) {
                v.scroll = ScrollHandle::new();
                cx.invalidate();
            }
        });
        cx.subscribe(&jump, |v: &mut Self, event: &TextFieldEvent, cx| {
            if matches!(event, TextFieldEvent::Entered) {
                v.find_character(cx);
            }
        });
        let mut v = Self {
            room: Size::default(),
            mode: Mode::Specimen,
            filter: 0,
            search,
            sample,
            jump,
            list: ListModel::new(false),
            scroll: ScrollHandle::new(),
            fonts: Vec::new(),
            opened: Vec::new(),
            incoming: Vec::new(),
            families: Vec::new(),
            selected: None,
            wanted: Some(Wanted::Saved { family: "Noto Sans".into(), style: "Regular".into(), weight: 400, page: 0, opened: None }),
            size: 28,
            weight: 400,
            page: 0,
            marked: None,
            reveal: None,
            request: None,
            sheet: None,
            preview_error: None,
            notice: None,
            skipped: 0,
            scanning: None,
            filtering: None,
            rendering: None,
            inspecting: None,
            changing: None,
            picking: false,
            confirming: None,
            watch: None,
            show_list: false,
            refresh_pending: false,
        };
        v.scan(cx);
        v
    }

    pub fn configure(&mut self, mode: &str, cx: &mut Cx<Self>) {
        let mode = Mode::parse(mode);
        if mode != self.mode {
            self.mode = mode;
            self.scroll = ScrollHandle::new();
            self.notice = None;
            self.show_list = false;
            cx.invalidate();
        }
    }

    /// The desktop sends one file to each new window. These entries
    /// stay read-only even if the same file is in a managed folder.
    pub fn open_files(&mut self, files: Vec<PathBuf>, cx: &mut Cx<Self>) {
        let Some(path) = files.into_iter().next().filter(|p| p.is_absolute()) else { return };
        let stop = begin(&mut self.inspecting);
        cx.work(
            move || {
                let (stamp, data) = library::read(&path, None)?;
                library::inspect(&path, stamp, &data, Source::Opened)
            },
            move |result| Message(Event::Opened(stop, result, false)),
        );
        cx.invalidate();
    }

    pub fn snapshot(&self, cx: &WindowCx) -> Value {
        let mut saved = json!({
            "search": self.search.read(cx).text(cx).chars().take(160).collect::<String>(),
            "sample": self.sample.read(cx).text(),
            "filter": self.filter,
            "size": self.size,
            "weight": self.weight,
            "page": self.page,
        });
        if let Some(font) = &self.selected {
            saved["family"] = json!(font.family);
            saved["style"] = json!(font.style);
            if let Some(opened) = library::Opened::snapshot(font) {
                saved["preview"] = opened;
            }
        }
        saved
    }

    pub fn restore(&mut self, state: &Value, cx: &mut Cx<Self>) {
        let text = |key: &str, count: usize| state[key].as_str().filter(|s| s.len() <= count * 4).unwrap_or_default().chars().filter(|c| !c.is_control()).take(count).collect::<String>();
        let number = |key: &str| state[key].as_u64().unwrap_or_default();
        self.filter = (number("filter") as usize).min(library::FILTERS.len() - 1);
        self.size = preview::SIZES.iter().copied().find(|s| u64::from(*s) == number("size")).unwrap_or(28);
        let opened = library::Opened::restore(&state["preview"]);
        if let Some(preview) = opened.clone() {
            let stop = begin(&mut self.inspecting);
            cx.work(move || preview.read(), move |result| Message(Event::Opened(stop, result, true)));
        }
        self.wanted =
            Some(Wanted::Saved { family: text("family", 160), style: text("style", 160), weight: number("weight") as u16, page: number("page").min(0x110000 / preview::PAGE as u64) as usize, opened });
        self.search.update(cx, |f, cx| f.set_text(text("search", 160), cx));
        self.sample.update(cx, |f, cx| f.set_text(text("sample", 240), cx));
        self.filter(cx);
    }

    fn scan(&mut self, cx: &mut Cx<Self>) {
        self.incoming.clear();
        self.refresh_pending = false;
        let stop = begin(&mut self.scanning);
        let previous = self.fonts.clone();
        let me = cx.messenger();
        cx.work(
            move || {
                library::scan(library::roots(), previous, &stop, |batch| {
                    me.send(Message(Event::Fonts(stop.clone(), batch)));
                })
            },
            |_| Message(Event::Idle),
        );
        cx.invalidate();
    }

    fn receive(&mut self, batch: Batch, cx: &mut Cx<Self>) {
        self.incoming.extend(batch.entries);
        self.skipped = batch.skipped;
        if batch.complete {
            self.scanning = None;
            self.fonts = std::mem::take(&mut self.incoming);
            if let Some(watch) = &self.watch {
                watch.set(batch.folders);
            } else {
                let me = cx.messenger();
                self.watch = watch::watch(batch.folders, move |_| {
                    me.send(Message(Event::Refresh));
                });
            }
            self.filter(cx);
            if self.refresh_pending {
                self.scan(cx);
            }
        } else if self.fonts.is_empty() {
            self.filter(cx);
        } else {
            cx.invalidate();
        }
    }

    fn filter(&mut self, cx: &mut Cx<Self>) {
        let stop = begin(&mut self.filtering);
        let mut entries = if self.fonts.is_empty() { self.incoming.clone() } else { self.fonts.clone() };
        if let Some(first) = self.opened.first() {
            entries.retain(|f| f.path != first.path);
            entries.extend_from_slice(&self.opened);
        }
        let filter = self.filter;
        let search: String = self.search.read(cx).text(cx).chars().take(160).collect();
        cx.work(
            move || {
                if stop.load(Ordering::Relaxed) {
                    return (stop, Vec::new());
                }
                (stop, library::families(&entries, filter, &search))
            },
            |(stop, groups)| Message(Event::Filtered(stop, groups)),
        );
        cx.invalidate();
    }

    fn filtered(&mut self, groups: Vec<Family>, cx: &mut Cx<Self>) {
        self.filtering = None;
        self.families = groups;
        let locate = |test: &dyn Fn(&Font) -> bool| self.families.iter().enumerate().find_map(|(i, f)| f.styles.iter().find(|font| test(font)).map(|font| (i, font.clone())));
        let wanted = self.wanted.as_ref().and_then(|w| {
            locate(&|font| match w {
                Wanted::Saved { family, style, opened: None, .. } => font.family == *family && font.style == *style,
                Wanted::File(path) => font.path == *path,
                Wanted::Saved { opened: Some(preview), .. } => preview.matches(font),
            })
        });
        let current = self.selected.as_ref().and_then(|old| locate(&|font| old.path == font.path && old.index == font.index));
        let found = wanted.is_some();
        let restoring = matches!(self.wanted, Some(Wanted::Saved { opened: Some(_), .. }));
        let choice = if restoring { wanted } else { wanted.or(current).or_else(|| locate(&|_| true)) };
        if let Some((row, font)) = choice {
            self.list.state_mut().select(row);
            self.reveal_family(cx, f32::from(self.list.scroll().bounds().size.height));
            self.select(font.clone(), cx);
            if found && let Some(Wanted::Saved { weight, page, .. }) = &self.wanted {
                if font.weights.contains(weight) {
                    self.weight = *weight;
                }
                self.page = *page;
            }
        } else {
            self.list.state_mut().selected.clear();
            self.selected = None;
            self.sheet = None;
            self.request = None;
            cancel(&mut self.rendering);
        }
        if found || (!restoring && self.scanning.is_none()) {
            self.wanted = None;
        }
        cx.invalidate();
    }

    fn select(&mut self, font: Font, cx: &mut Cx<Self>) {
        if self.selected.as_ref() != Some(&font) {
            self.weight = font.weight;
            self.selected = Some(font);
            self.page = 0;
            self.marked = None;
            self.reveal = None;
            self.scroll = ScrollHandle::new();
            self.jump.update(cx, |f, cx| f.set_text("", cx));
            self.notice = None;
            cx.invalidate();
        }
    }

    fn show_family(&mut self, cx: &mut Cx<Self>) {
        let row = self.list.state().single();
        if let Some(i) = row
            && let Some(font) = self.families.get(i).and_then(|f| f.styles.first()).cloned()
        {
            self.wanted = None;
            self.select(font, cx);
        }
    }

    fn preview(&mut self, cx: &mut Cx<Self>) {
        let Some(font) = self.selected.clone() else { return };
        let request = Request {
            font,
            mode: self.mode,
            sample: self.sample.read(cx).text().to_owned(),
            size: self.size,
            weight: self.weight,
            page: self.page,
            scale: cx.scale_factor(),
            ink: theme::palette().document_text,
        };
        if self.request.as_ref() == Some(&request) {
            return;
        }
        let cached = self.sheet.as_ref().map(|s| s.data.clone());
        if self.request.as_ref().is_none_or(|old| old.mode != request.mode || old.page != request.page || old.font != request.font || old.scale != request.scale || old.ink != request.ink) {
            self.sheet = None;
        }
        self.preview_error = None;
        self.request = Some(request.clone());
        let stop = begin(&mut self.rendering);
        cx.work(
            move || {
                let result = request.render(cached, &stop);
                (stop, result)
            },
            |(stop, result)| Message(Event::Preview(stop, result)),
        );
    }

    fn find_character(&mut self, cx: &mut Cx<Self>) {
        let Some(sheet) = &self.sheet else { return };
        let query = self.jump.read(cx).text().trim();
        let ch = if query.chars().count() == 1 { query.chars().next() } else { u32::from_str_radix(query.trim_start_matches(['U', 'u', '+']), 16).ok().and_then(char::from_u32) };
        if let Some((ch, index)) = ch.and_then(|c| sheet.data.chars.binary_search_by_key(&c, |&(ch, _)| ch).ok().map(|n| (c, n))) {
            self.page = index / preview::PAGE;
            self.marked = Some(ch);
            self.reveal = Some(index);
            self.notice = Some(format!("U+{:04X}", ch as u32));
            self.scroll = ScrollHandle::new();
        } else {
            self.notice = Some(tr!("This face has no matching character.").into());
        }
        cx.invalidate();
    }

    fn editing<'a>(&'a self, cx: &'a WindowCx) -> Option<&'a Child<TextField>> {
        [self.search.read(cx).field(), &self.sample, &self.jump].into_iter().find(|f| f.is_focused(cx))
    }

    pub fn menus(&self, cx: &WindowCx) -> Vec<Menu> {
        let change = self.selected.as_ref().and_then(Change::for_font);
        let field = self.editing(cx).map(|f| f.read(cx)).filter(|f| !f.is_composing());
        let selection = field.is_some_and(|f| !f.selection().is_empty());
        let file = Menu::new("File")
            .app_items(None)
            .item("New Window", "new-window")
            .keyed_as("new")
            .item("Open…", "open")
            .key("o")
            .enabled(!self.busy())
            .separator()
            .item("Install Font…", "install")
            .enabled(!self.busy())
            .item(self.manage_label(), "manage")
            .enabled(!self.busy() && change.is_some())
            .close_quit();
        let edit = undo::edit_items_named(Menu::new("Edit"), field.filter(|f| f.can_undo()).map(|_| ""), field.filter(|f| f.can_redo()).map(|_| ""))
            .separator()
            .item("Cut", "cut")
            .key("x")
            .enabled(selection)
            .item("Copy", "copy")
            .key("c")
            .enabled(selection)
            .item("Paste", "paste")
            .key("v")
            .enabled(field.is_some() && olo_kit::clipboard::has_text())
            .item("Select All", "select-all")
            .key("a")
            .enabled(field.is_some_and(|f| !f.text().is_empty()))
            .separator()
            .item("Find…", "find")
            .key("f");
        let view = Menu::new("View")
            .item("Specimen", "specimen")
            .checked(self.mode == Mode::Specimen)
            .item("Glyphs", "glyphs")
            .checked(self.mode == Mode::Glyphs)
            .item("Font Info", "info")
            .checked(self.mode == Mode::Info)
            .separator()
            .item("Refresh", "refresh")
            .key("r")
            .enabled(self.scanning.is_none())
            .item("Stop", "stop")
            .enabled(self.can_stop());
        vec![file, edit, view]
    }

    fn manage_label(&self) -> &'static str {
        if self.filter == 4 { "Restore Font…" } else { "Remove Font…" }
    }

    fn busy(&self) -> bool {
        self.picking || self.inspecting.is_some() || self.changing.is_some() || self.confirming.is_some()
    }

    pub fn session_blocked(&self, _cx: &WindowCx) -> bool {
        self.busy()
    }

    fn can_stop(&self) -> bool {
        self.scanning.is_some() || self.inspecting.is_some() || self.changing.is_some()
    }

    fn stop(&mut self, cx: &mut Cx<Self>) {
        cancel(&mut self.inspecting);
        if let Some(stop) = &self.changing {
            stop.store(true, Ordering::Relaxed);
        }
        if self.scanning.is_some() {
            cancel(&mut self.scanning);
            if self.fonts.is_empty() {
                self.fonts = std::mem::take(&mut self.incoming);
            }
            self.filter(cx);
        }
        self.notice = Some(tr!("Stopped").into());
        cx.invalidate();
    }

    fn pick(&mut self, install: bool, cx: &mut Cx<Self>) {
        if self.busy() {
            return;
        }
        self.picking = true;
        cx.work(
            move || {
                let folder = olo_xdg::user_dir("DOWNLOAD").or_else(olo_xdg::home_dir).unwrap_or_else(|| PathBuf::from("/"));
                let prompt = if install { "Choose a TrueType or OpenType font for this account." } else { "Choose a font to preview without installing it." };
                Box::new(FilePanel::open(folder).types(library::EXTENSIONS).message(words::tr(prompt)))
            },
            move |panel| Message(Event::Panel(panel, install)),
        );
        cx.invalidate();
    }

    fn problem(&mut self, cx: &mut Cx<Self>, reason: impl Into<String>) {
        let why = reason.into();
        if open_alert(cx, "Font Book", "stop", &why, &["OK"], |_, _| {}).is_none() {
            self.notice = Some(why);
        }
        cx.invalidate();
    }

    fn confirm(&mut self, change: Change, cx: &mut Cx<Self>) {
        let font = change.font();
        let file = library::safe_name(&font.path.file_name().unwrap_or_default().to_string_lossy());
        let action = change.action();
        let (title, details) = match &change {
            Change::Install(..) => {
                (tr!("Install “{} {}” for your account?", font.family, font.style), tr!("Font Book will copy this file into your account’s fonts folder. The original stays where it is."))
            }
            Change::Remove(_) => (tr!("Remove “{} {}” from your account?", font.family, font.style), tr!("Apps will lose access to this copy. You can restore the file from Removed in Font Book.")),
            Change::Restore(_) => (tr!("Restore “{} {}” to your account?", font.family, font.style), tr!("Font Book will move this file back into your account’s fonts folder.")),
        };
        let mut question = format!("{title}\n{details}\n\n{file}");
        if font.faces > 1 {
            question.push('\n');
            question.push_str(&tr!("This affects all {} faces in the collection.", font.faces));
        }
        let answer = cx.msg_with(|choice: &Option<usize>| Message(Event::Approved(*choice == Some(0))));
        if open_alert(cx, "Font Book", "warning", &question, &[action, "Cancel"], answer).is_some() {
            self.confirming = Some(change);
        } else {
            self.notice = Some(tr!("Font Book couldn’t open the confirmation window.").into());
        }
        cx.invalidate();
    }

    fn approve(&mut self, approved: bool, cx: &mut Cx<Self>) {
        let Some(change) = self.confirming.take().filter(|_| approved) else { return };
        let Some(data) = olo_xdg::user_data_home() else {
            return self.problem(cx, "Font Book couldn’t locate your account’s data folder.");
        };
        let stop = begin(&mut self.changing);
        cx.work(move || change.apply(&data, &stop), |result| Message(Event::Changed(result)));
    }
}

impl View for Workspace {
    type Message = Message;

    fn message(&mut self, message: Message, cx: &mut Cx<Self>) {
        match message.0 {
            Event::Idle => return,
            Event::Fonts(stop, batch) if !stop.load(Ordering::Relaxed) => self.receive(batch, cx),
            Event::Filtered(stop, groups) if !stop.load(Ordering::Relaxed) => self.filtered(groups, cx),
            Event::Preview(stop, result) if !stop.load(Ordering::Relaxed) => {
                self.rendering = None;
                match result {
                    Ok(sheet) => {
                        self.page = self.page.min(sheet.data.chars.len().saturating_sub(1) / preview::PAGE);
                        if self.mode == Mode::Specimen
                            && self.sample.read(cx).text().is_empty()
                            && let Some(first) = sheet.lines.first()
                        {
                            let hint = if first.text == words::tr(preview::SAMPLE) { preview::SAMPLE } else { "Sample text" };
                            self.sample.update(cx, |field, cx| field.set_hint(hint, cx));
                        }
                        self.sheet = Some(Arc::new(sheet));
                    }
                    Err(e) => {
                        self.sheet = None;
                        self.preview_error = Some(e.to_string());
                    }
                }
            }
            Event::Panel(panel, install) => {
                let me = cx.messenger();
                let title = if install { "Install Font" } else { "Open Font" };
                if file_panel::show_here(cx, title, *panel, move |answer| {
                    me.send(Message(Event::Picked(answer.result, install)));
                })
                .is_none()
                {
                    self.picking = false;
                    self.problem(cx, "Font Book couldn’t open a file panel.");
                }
            }
            Event::Picked(result, install) => {
                self.picking = false;
                if let PanelResult::Chosen(path) = result {
                    if install {
                        let stop = begin(&mut self.inspecting);
                        cx.work(move || Change::open(&path), move |result| Message(Event::Inspected(stop, result)));
                    } else {
                        self.open_files(vec![path], cx);
                    }
                }
            }
            Event::Opened(stop, result, restoring) if !stop.load(Ordering::Relaxed) => {
                self.inspecting = None;
                match result {
                    Ok(fonts) => {
                        if !restoring {
                            self.wanted = fonts.first().map(|f| Wanted::File(f.path.clone()));
                            self.filter = 0;
                            self.search.update(cx, |field, cx| field.set_text("", cx));
                        }
                        self.opened = fonts;
                        self.filter(cx);
                    }
                    Err(e) => self.problem(cx, e.to_string()),
                }
            }
            Event::Inspected(stop, result) if !stop.load(Ordering::Relaxed) => {
                self.inspecting = None;
                match result {
                    Ok(change) => self.confirm(change, cx),
                    Err(e) => self.problem(cx, e.to_string()),
                }
            }
            Event::Approved(approved) => self.approve(approved, cx),
            Event::Changed(result) => {
                self.changing = None;
                match result {
                    Ok(path) => {
                        self.filter = if path.parent().is_some_and(|p| p.ends_with(library::REMOVED)) { 4 } else { 1 };
                        self.wanted = Some(Wanted::File(path));
                        self.search.update(cx, |field, cx| field.set_text("", cx));
                        self.scan(cx);
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => self.problem(cx, "The destination already has a file with that name. Font Book left both files in place."),
                    Err(e) => self.problem(cx, format!("{}\n{e}", tr!("Font Book couldn’t change this font."))),
                }
                if self.refresh_pending {
                    self.scan(cx);
                }
            }
            Event::Refresh => {
                if self.scanning.is_some() || self.changing.is_some() {
                    self.refresh_pending = true;
                } else {
                    self.scan(cx);
                }
            }
            _ => return,
        }
        cx.invalidate();
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        match command {
            "open" | "install" => self.pick(command == "install", cx),
            "manage" if !self.busy() => {
                let Some(change) = self.selected.as_ref().and_then(Change::for_font) else { return false };
                self.confirm(change, cx);
            }
            "find" => {
                self.show_list = true;
                self.search.focus(cx);
                cx.invalidate();
            }
            "refresh" => self.scan(cx),
            "stop" if self.can_stop() => self.stop(cx),
            "specimen" | "glyphs" | "info" => {
                self.configure(command, cx);
                cx.emit(self.mode.id().to_owned());
            }
            "undo" | "redo" | "cut" | "copy" | "paste" | "select-all" => {
                let Some(field) = self.editing(cx).map(Child::downgrade) else { return false };
                let command = command.to_owned();
                field.update(cx, move |f, cx| {
                    if f.is_composing() {
                        return;
                    }
                    match command.as_str() {
                        "undo" => f.undo_step(cx),
                        "redo" => f.redo_step(cx),
                        "copy" | "cut" if !f.selection().is_empty() => {
                            f.copy_to_clipboard();
                            if command == "cut" {
                                f.insert("", cx);
                            }
                        }
                        "paste" => f.paste_from_clipboard(cx),
                        "select-all" => f.select_all_text(cx),
                        _ => (),
                    }
                });
            }
            _ => return false,
        }
        true
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.preview(cx);
        if self.mode == Mode::Glyphs && self.rendering.is_none() {
            self.reveal_character(cx);
        }
        div()
            .size_full()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .on_key_down(cx.listener(|v, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" && v.can_stop() {
                    v.stop(cx);
                    cx.stop_propagation();
                }
            }))
            .on_bounds_changed(cx.listener(|v, b: &Bounds<Pixels>, cx| {
                if v.room != b.size {
                    v.room = b.size;
                    cx.invalidate();
                }
            }))
            .child(self.controls(cx))
    }
}
