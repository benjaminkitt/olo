//! Native pickers return their choice to the request that opened them.
#[path = "../files/activation.rs"]
pub(super) mod activation;
pub(super) mod picker;
mod preview_links;
#[cfg(test)]
mod recent_test;
use super::*;
use crate::hub::files::{BrowserInput, Directory, PREVIEW_LIMIT, Pane, PathAction, TRANSFER_CANCELLED, VisibleLink};
use crate::ui::automation::Permit;
use olo_kit::{
    Cx,
    file_panel::{self, FilePanel, PanelResult},
    widgets::{CheckBox, Column, ColumnListView, ListModel, text_field},
};
use tokio::sync::oneshot;

// The automation deadline closes a visible prompt. Dropping a server reply
// can also abandon a prompt, including before its future was first polled.
struct Prompt<T> {
    receive: oneshot::Receiver<T>,
    permit: Permit,
    dismiss: Option<Box<dyn FnOnce() + Send>>,
}

impl<T> Prompt<T> {
    fn new<V: View>(permit: &Permit, window: WindowHandle<V>, receive: oneshot::Receiver<T>) -> Result<Self, String> {
        permit.prompt(&window)?;
        Ok(Self { receive, permit: permit.clone(), dismiss: Some(Box::new(move || window.close())) })
    }

    async fn choice(&mut self) -> Result<T, String> {
        let answer = (&mut self.receive).await.map_err(|_| "The dialog closed.")?;
        self.dismiss = None;
        Ok(answer)
    }

    async fn answer(mut self) -> Result<T, String> {
        let answer = self.choice().await?;
        self.permit.waiting()?;
        Ok(answer)
    }
}

impl Prompt<Option<usize>> {
    async fn confirm_link(mut self) -> Result<(), String> {
        // A refusal ends the prompt. Only Open queues a link operation.
        if self.choice().await? != Some(0) {
            return Err("Opening the link was cancelled.".into());
        }
        self.permit.waiting()
    }
}

#[cfg(test)]
pub(super) async fn mock_link_reply(permit: Permit, choice: Option<usize>) -> Result<(), String> {
    let (send, receive) = oneshot::channel();
    send.send(choice).unwrap();
    Prompt { receive, permit, dismiss: None }.confirm_link().await
}

impl<T> Drop for Prompt<T> {
    fn drop(&mut self) {
        if let Some(close) = self.dismiss.take() {
            close();
        }
    }
}

impl RexWindow {
    pub(super) fn file_action(&mut self, provider: &str, args: Option<&Value>, origin: Option<&str>, source: Option<&BlockKey>, cx: &mut Cx<Self>) -> Option<ProviderRun> {
        if !matches!(provider, "files.quick_look" | "client.quick_look" | "client.url.open" | "pane.copy_id" | "pane.go_to_directory" | "pane.insert_path" | "pane.insert_photo" | "pane.insert_file") {
            return None;
        }
        let Some(key) = source else { return Some(ProviderRun::refused("Choose a pane first.")) };
        if self.active_screen.is_some() || self.overlay.is_some() || self.focused_block_key().as_ref() != Some(key) {
            return Some(ProviderRun::refused("Choose the source pane first."));
        }
        let pane = match the_hub().file_pane(key).and_then(|p| p.for_command(origin.is_some())) {
            Ok(p) => p,
            Err(e) => return Some(ProviderRun::refused(e)),
        };
        if provider != "pane.copy_id"
            && let Err(e) = pane.permit.waiting()
        {
            return Some(ProviderRun::refused(e));
        }
        let foreground = self.window_active && cx.is_window_active();
        Some(match provider {
            "pane.copy_id" if origin.is_none() => windows::copy_returning(key.block_id.clone(), json!(key.block_id)),
            "pane.copy_id" => ProviderRun::done(json!(key.block_id)),
            "client.url.open" => {
                let Some(url) = args.and_then(|a| a["url"].as_str()) else { return Some(ProviderRun::refused("Enter a URL.")) };
                match pane.url(url) {
                    Err(e) => ProviderRun::refused(e),
                    Ok(request) => {
                        let approval = if let Some(question) = request.question() {
                            if !foreground {
                                return Some(ProviderRun::refused("Bring the source pane to the front to confirm this link."));
                            }
                            let (tx, rx) = oneshot::channel();
                            let answer = Mutex::new(Some(tx));
                            let window = widgets::alert::open_protected_alert_over(cx.window_id(), "Open Link", "warning", &question, &["Open", "Cancel"], move |chosen| {
                                if let Some(tx) = answer.lock().unwrap_or_else(|e| e.into_inner()).take() {
                                    let _ = tx.send(chosen);
                                }
                            });
                            match Prompt::new(&pane.permit, window, rx) {
                                Ok(prompt) => Some(prompt),
                                Err(e) => return Some(ProviderRun::refused(e)),
                            }
                        } else {
                            None
                        };
                        match (origin, approval) {
                            (Some(_), Some(prompt)) => ProviderRun::reviewed(prompt.confirm_link(), request.open()),
                            // Local intents keep their prompt permit until approval.
                            (_, approval) => ProviderRun::pending(async move {
                                if let Some(prompt) = approval {
                                    prompt.confirm_link().await?;
                                }
                                request.open().await?;
                                Ok(Value::Null)
                            }),
                        }
                    }
                }
            }
            _ if !foreground => ProviderRun::refused("Bring the source pane to the front first."),
            "pane.insert_file" | "pane.insert_photo" => choose_files(pane, provider == "pane.insert_photo"),
            "files.quick_look" | "client.quick_look" => {
                if !pane.is_terminal() {
                    ProviderRun::pending(async move {
                        pane.preview_selected().await?;
                        Ok(Value::Null)
                    })
                } else if let Some(path) = pane.selection() {
                    ProviderRun::pending(async move {
                        pane.preview(path).await?;
                        Ok(Value::Null)
                    })
                } else {
                    choose_path(self.id, pane, PathAction::Preview)
                }
            }
            _ => choose_path(self.id, pane, if provider == "pane.go_to_directory" { PathAction::Change } else { PathAction::Insert }),
        })
    }
}

fn file_selection(result: PanelResult, send: oneshot::Sender<Vec<PathBuf>>) {
    let paths = match result {
        PanelResult::Chosen(path) => vec![path],
        PanelResult::Several(paths) if !paths.is_empty() => paths,
        // Dropping the sender keeps a cancelled panel out of the transfer queue.
        PanelResult::Several(_) | PanelResult::Cancelled => return,
    };
    let _ = send.send(paths);
}

fn choose_files(pane: Pane, photo: bool) -> ProviderRun {
    let Some(home) = crate::hub::local_home() else { return ProviderRun::failed("Rex couldn’t find your home folder.") };
    let (tx, rx) = oneshot::channel();
    let mut panel = FilePanel::open(home).multiple().message(olo_kit::tr!("Insert in {}.", pane.destination()));
    if photo {
        panel = panel.types(&["jpg", "jpeg", "png", "gif", "webp", "bmp", "heic", "avif", "tiff"]);
    }
    let window = file_panel::show(if photo { "Insert Photo" } else { "Insert File" }, panel, move |answer| file_selection(answer.result, tx));
    let prompt = match Prompt::new(&pane.permit, window, rx) {
        Ok(answer) => answer,
        Err(e) => return ProviderRun::refused(e),
    };
    ProviderRun::pending(async move {
        let paths = prompt.answer().await?;
        pane.check()?;
        pane.insert_files(paths).await?;
        Ok(Value::Null)
    })
}

fn choose_path(owner: WinId, pane: Pane, action: PathAction) -> ProviderRun {
    if !pane.is_terminal() || (!pane.supports("list_dir") && !(action == PathAction::Preview && pane.offers_links())) {
        return ProviderRun::unsupported("This pane doesn’t support folder browsing.");
    }
    let Some(pane) = picker::bind(owner, pane) else { return ProviderRun::refused("Choose the source pane first.") };
    let title = match action {
        PathAction::Insert => "Insert Path",
        PathAction::Change => "Go to Directory",
        PathAction::Preview => "Quick Look",
    };
    let (tx, rx) = oneshot::channel();
    let picker = pane.clone();
    let options = WindowOptions::new(title, 510., 396.).min_size(380., 260.).floating();
    let window = olo_kit::open_window(options, move |cx| PathPicker::new(picker, action, tx, cx));
    let prompt = match Prompt::new(&pane.permit, window, rx) {
        Ok(prompt) => prompt,
        Err(e) => return ProviderRun::refused(e),
    };
    ProviderRun::pending(async move {
        match prompt.answer().await? {
            Pick::Path(path, file) => pane.use_path(action, path, file).await?,
            Pick::Files(paths, index) => pane.preview_files(paths, index).await?,
            Pick::Link(link) => pane.preview_link(link).await?,
        }
        Ok(Value::Null)
    })
}

enum Pick {
    Path(String, bool),
    Files(Vec<String>, usize),
    Link(VisibleLink),
}

enum Choice {
    Changed,
    Enter,
    Loaded(u64, Result<Directory, String>),
    Links(u64, Result<Vec<VisibleLink>, String>),
    Forgotten(u64, Result<Vec<(String, bool)>, String>),
    Refine(u64),
}

struct Row {
    name: String,
    path: String,
    file: bool,
    link: bool,
    recent: bool,
}

fn recent_rows(dir: &Directory, action: PathAction, prefix: &str, hidden: bool) -> Vec<Row> {
    dir.recent
        .iter()
        .filter(|(path, file)| {
            (!*file || action != PathAction::Change)
                && (hidden || prefix.starts_with('.') || !path.split('/').any(|part| part.starts_with('.')))
                && (prefix.is_empty() || path.rsplit('/').next().is_some_and(|name| name.to_lowercase().starts_with(prefix)))
        })
        .map(|(path, file)| Row { name: path.clone(), path: path.clone(), file: *file, link: false, recent: true })
        .collect()
}

fn preview_start(rows: &[Row], list: &olo_kit_base::list::ListState, recent: bool) -> Result<usize, String> {
    let mut paths = std::collections::HashSet::new();
    for &i in &list.selected {
        let Some(row) = rows.get(i).filter(|r| r.file && (!r.recent || recent)) else {
            return Err(olo_kit::words::tr("Select files without folders.").to_owned());
        };
        if !paths.insert(&row.path) || paths.len() > PREVIEW_LIMIT {
            return Err(olo_kit::tr!("Choose up to {} different files.", PREVIEW_LIMIT));
        }
    }
    let cursor = list.cursor();
    Ok(list.selected.iter().position(|&i| Some(i) == cursor).unwrap_or(0))
}

struct PathPicker {
    pane: Pane,
    _watch: Arc<WindowHandle<Self>>,
    action: PathAction,
    answer: Option<oneshot::Sender<Pick>>,
    list: ListModel,
    field: Child<TextField>,
    path: String,
    prefix: String,
    fetched_prefix: String,
    hidden: bool,
    directory: Option<Directory>,
    visible: Vec<Row>,
    links: Option<preview_links::Page>,
    forgetting: bool,
    history_error: Option<String>,
    empty: String,
    serial: u64,
    load: Option<tokio::task::AbortHandle>,
}

impl PathPicker {
    fn new(pane: Pane, action: PathAction, reply: oneshot::Sender<Pick>, cx: &mut Cx<Self>) -> Self {
        let field = text_field(cx, |f| f.name("Name prefix").hint("Filter by name…").max_len(255));
        cx.subscribe(&field, |_: &mut Self, event: &TextFieldEvent, cx| match event {
            TextFieldEvent::Changed => cx.send(Choice::Changed),
            TextFieldEvent::Entered => cx.send(Choice::Enter),
            _ => {}
        });
        field.focus(cx);
        let mut this = Self {
            pane,
            _watch: picker::watch(cx),
            action,
            answer: Some(reply),
            list: ListModel::new(false),
            field,
            path: String::new(),
            prefix: String::new(),
            fetched_prefix: String::new(),
            hidden: false,
            directory: None,
            visible: vec![],
            links: None,
            forgetting: false,
            history_error: None,
            empty: String::new(),
            serial: 0,
            load: None,
        };
        if action == PathAction::Preview && this.pane.offers_links() && !this.can_browse() {
            this.show_links(cx);
        } else {
            this.load(cx);
        }
        this
    }

    fn load(&mut self, cx: &mut Cx<Self>) {
        if self.links.is_some() {
            return;
        }
        if let Some(task) = self.load.take() {
            task.abort();
        }
        self.serial += 1;
        self.fetched_prefix.clone_from(&self.prefix);
        let (pane, path, prefix, action, serial) = (self.pane.clone(), self.path.clone(), self.prefix.clone(), self.action, self.serial);
        self.directory = None;
        self.history_error = None;
        self.visible.clear();
        self.empty = olo_kit::words::tr("Reading the folder…").to_owned();
        self.list = ListModel::new(false);
        let to = cx.messenger();
        self.load = Some(
            the_hub()
                .rt
                .spawn(async move {
                    to.send(Choice::Loaded(serial, pane.directory(path, prefix, action).await));
                })
                .abort_handle(),
        );
        cx.invalidate();
    }

    fn filter(&mut self) {
        let Some(d) = &self.directory else { return };
        self.list = ListModel::new(self.action == PathAction::Preview && crate::alternate::profile().is_some());
        self.empty = olo_kit::words::tr("No matching files or folders.").to_owned();
        let prefix = self.prefix.to_lowercase();
        let entries = d
            .entries
            .iter()
            .filter(|entry| (prefix.is_empty() || entry.name.to_lowercase().starts_with(&prefix)) && (self.hidden || !entry.name.starts_with('.') || self.prefix.starts_with('.')))
            .map(|e| Row { path: format!("{}/{}", d.path.trim_end_matches('/'), e.name), name: e.name.clone(), file: e.file, link: e.symlink, recent: false });
        let recent = recent_rows(d, self.action, &prefix, self.hidden);
        self.visible = if self.action == PathAction::Insert { recent.into_iter().chain(entries).collect() } else { entries.chain(recent).collect() };
        // Show which file Return will insert and let the button insert it too.
        // Keep the current directory as the default before the user types.
        if self.action == PathAction::Insert && !prefix.is_empty() && !d.truncated && self.visible.len() == 1 && !self.visible[0].recent {
            self.list.select_row(0);
        }
    }

    fn preview_start(&self) -> Option<Result<usize, String>> {
        let state = self.list.state();
        (self.action == PathAction::Preview && state.selected.len() > 1).then(|| preview_start(&self.visible, &state, crate::settings::otalk::current().recent_paths()))
    }

    fn forget(&mut self, cx: &mut Cx<Self>) {
        if self.list.state().selected.len() != 1 {
            return;
        }
        let Some(row) = self.list.selected_row().and_then(|i| self.visible.get(i)).filter(|r| r.recent) else { return };
        if self.forgetting || !crate::settings::otalk::current().recent_paths() {
            return;
        }
        self.forgetting = true;
        self.history_error = None;
        let (pane, path, serial, to) = (self.pane.clone(), row.path.clone(), self.serial, cx.messenger());
        the_hub().rt.spawn(async move {
            to.send(Choice::Forgotten(serial, pane.forget_recent(path).await));
        });
        cx.invalidate();
    }

    fn visit(&mut self, path: String, cx: &mut Cx<Self>) {
        self.path = path;
        self.prefix.clear();
        self.field.update(cx, |field, cx| field.set_text("", cx));
        self.load(cx);
    }

    fn choose(&mut self, index: Option<usize>, enter: bool, cx: &mut Cx<Self>) {
        if self.links.is_some() {
            return;
        }
        let Some(dir) = &self.directory else { return };
        if let Some(start) = self.preview_start() {
            let Ok(start) = start else { return };
            let paths = self.list.selected_rows().into_iter().map(|i| self.visible[i].path.clone()).collect();
            if let Some(reply) = self.answer.take() {
                let _ = reply.send(Pick::Files(paths, start));
            }
            cx.request_close();
            return;
        }
        let row = index.and_then(|i| self.visible.get(i));
        if index.is_some() && row.is_none() || row.is_some_and(|r| r.recent && !crate::settings::otalk::current().recent_paths()) {
            return;
        }
        if let Some(folder) = row.filter(|r| !r.file && (enter || self.action == PathAction::Preview)) {
            self.visit(folder.path.clone(), cx);
            return;
        }
        if row.is_none() && (self.action == PathAction::Preview || !self.prefix.is_empty()) {
            return;
        }
        if let Some(reply) = self.answer.take() {
            let _ = reply.send(Pick::Path(row.map_or_else(|| dir.path.clone(), |r| r.path.clone()), row.is_some_and(|r| r.file)));
        }
        cx.request_close();
    }
}

impl View for PathPicker {
    type Message = Choice;

    fn message(&mut self, msg: Choice, cx: &mut Cx<Self>) {
        if !self.active(cx) {
            return;
        }
        match msg {
            Choice::Links(n, result) if n == self.serial => {
                self.load = None;
                if let Some(page) = self.links.as_mut() {
                    page.loaded(result);
                }
            }
            Choice::Changed if self.links.is_none() => {
                let prefix = self.field.read(cx).text().to_owned();
                if prefix == self.prefix {
                    return;
                }
                self.prefix = prefix;
                if self.directory.as_ref().is_none_or(|d| d.truncated) || !self.prefix.starts_with(&self.fetched_prefix) || self.load.is_some() {
                    self.serial += 1;
                    self.visible.clear();
                    self.directory = None;
                    self.empty = olo_kit::words::tr("Looking for names…").to_owned();
                    cx.after(Duration::from_millis(150), Choice::Refine(self.serial));
                } else {
                    self.filter();
                }
            }
            Choice::Enter if self.links.is_none() => {
                if self.action == PathAction::Insert {
                    self.choose(self.list.selected_row(), false, cx);
                } else if !self.visible.is_empty() {
                    self.choose(Some(self.list.selected_row().unwrap_or(0)), true, cx);
                }
            }
            Choice::Forgotten(n, result) => {
                self.forgetting = false;
                match result {
                    Ok(recent) => {
                        if let Some(dir) = &mut self.directory {
                            dir.recent = recent;
                            self.filter();
                        } else if n != self.serial && self.load.is_some() {
                            self.load(cx);
                        }
                    }
                    Err(error) => self.history_error = Some(providers::command_message(&error)),
                }
            }
            Choice::Refine(n) if n == self.serial => self.load(cx),
            Choice::Loaded(n, result) if n == self.serial => {
                self.load = None;
                match result {
                    Ok(directory) => {
                        self.path.clone_from(&directory.path);
                        self.directory = Some(directory);
                        self.filter();
                    }
                    Err(e) => self.empty = providers::command_message(&e),
                }
            }
            _ => return,
        }
        cx.invalidate();
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        if let Some(job) = self.load.take() {
            job.abort();
        }
        self.answer.take();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        if !self.active(cx) {
            return div().into_element();
        }
        self.hide_recents(cx);
        let width = f32::from(cx.viewport_size().width) - 2. * m::WINDOW_INSET;
        if let Some(page) = &self.links {
            return self.link_page(page, width, cx);
        }
        let rows = ColumnListView::new(
            cx,
            "rex-directory",
            &self.list,
            vec![Column::new("Name", (width - 112.).max(80.)).no_sort(), Column::new("Kind", 88.).no_sort()],
            self.visible.len(),
            |v: &Self, cell, g| {
                let Some(row) = v.visible.get(cell.row) else { return };
                if cell.column == 0 {
                    cell.text(g, row.name.clone());
                } else {
                    cell.text(
                        g,
                        olo_kit::words::tr(match (row.recent, row.file, row.link) {
                            (true, true, _) => "Recent file",
                            (true, false, _) => "Recent folder",
                            (_, true, false) => "File",
                            (_, false, false) => "Folder",
                            (_, true, true) => "File link",
                            (_, false, true) => "Folder link",
                        }),
                    );
                }
            },
        )
        .empty_text(self.empty.clone())
        .on_select(cx.listener(|_: &mut Self, _, cx| cx.invalidate()))
        .on_open(cx.listener(|v: &mut Self, i: &usize, cx| v.choose(Some(*i), true, cx)));
        let up = PathBuf::from(&self.path).parent().and_then(|p| p.to_str()).map(str::to_owned);
        let home = self.directory.as_ref().map(|d| d.home.clone()).filter(|p| !p.is_empty()).unwrap_or_else(|| "~".into());
        let batch = self.preview_start();
        let selected = self.list.selected_row().and_then(|i| self.visible.get(i)).filter(|_| batch.is_none());
        let label = match self.action {
            PathAction::Preview if selected.is_some_and(|r| !r.file) => "Open Folder",
            PathAction::Preview => "Quick Look",
            PathAction::Insert => "Insert",
            PathAction::Change => "Insert cd",
        };
        let can_choose = self.directory.is_some() && (matches!(batch, Some(Ok(_))) || selected.is_some() || self.prefix.is_empty() && self.action != PathAction::Preview);
        let mut body = div()
            .size_full()
            .flex()
            .flex_col()
            .p(px(m::WINDOW_INSET))
            .gap(px(m::SPACING))
            .capture_key_down(cx.listener(|v: &mut Self, e: &KeyDownEvent, cx| {
                let k = &e.keystroke;
                if k.composing || !v.list.is_focused(cx) || v.list.selected_row().is_none() {
                    return;
                }
                let mods = k.modifiers;
                if k.key == "backspace" {
                    let plain = (mods.control || mods.platform) && mods.number_of_modifiers() == 1;
                    let command = mods.control && mods.shift && mods.number_of_modifiers() == 2 && olo_kit_base::keys::command_here(olo_kit::keys::evdev("backspace")).shift;
                    if plain || command {
                        cx.stop_propagation();
                        v.forget(cx);
                    }
                } else if k.key == "enter" && !mods.modified() && v.action == PathAction::Insert {
                    cx.stop_propagation();
                    v.choose(v.list.selected_row(), false, cx);
                }
            }))
            .on_window_key_down(cx.listener(|v: &mut Self, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() && !v.field.read(cx).is_composing() {
                    cx.stop_propagation();
                    cx.request_close();
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(m::SPACING))
                    .child(div().flex_1().min_w_0().child(StringView::new(self.pane.destination()).bold(true).cut(true)))
                    .children((self.action == PathAction::Preview && self.pane.offers_links()).then(|| Button::new("Visible Links").on_click(cx.listener(|v: &mut Self, _, cx| v.show_links(cx))))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(m::SPACING))
                    .child(Button::new("Up").enabled(up.is_some()).on_click(cx.listener(move |v: &mut Self, _, cx| {
                        if let Some(path) = &up {
                            v.visit(path.clone(), cx);
                        }
                    })))
                    .child(Button::new("Home").on_click(cx.listener(move |v: &mut Self, _, cx| v.visit(home.clone(), cx))))
                    .child(div().flex_1().min_w_0().child(StringView::new(self.path.clone()).cut(true))),
            )
            .child(div().flex().items_center().gap(px(m::SPACING)).child(div().flex_1().child(TextControl::new(cx, &self.field))).child(CheckBox::new("Show hidden", self.hidden).on_toggle(
                cx.listener(|v: &mut Self, on: &bool, cx| {
                    v.hidden = *on;
                    v.filter();
                    cx.invalidate();
                }),
            )))
            .child(div().min_h_0().flex_1().child(rows));
        if let Some(Err(problem)) = batch {
            body = body.child(StringView::new(problem).wrap(true));
        }
        if let Some(error) = &self.history_error {
            body = body.child(StringView::new(error.clone()).cut(true));
        }
        if self.action == PathAction::Change {
            body = body.child(StringView::new("Review the cd command in the terminal, then press Return.").wrap(true).dim(true));
        }
        if self.directory.as_ref().is_some_and(|d| d.truncated) {
            body = body.child(StringView::new("More names match. Type a longer prefix.").dim(true));
        }
        body.child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(m::SPACING))
                .children(selected.filter(|r| r.recent).map(|_| {
                    let shortcut = olo_kit::keys::Shortcut::command(olo_kit::keys::evdev("backspace")).label();
                    Button::new("Forget")
                        .tip(format!("{} ({shortcut})", olo_kit::words::tr("Forget")))
                        .agent_value(shortcut)
                        .enabled(!self.forgetting)
                        .on_click(cx.listener(|v: &mut Self, _, cx| v.forget(cx)))
                }))
                .child(Button::new("Cancel").on_click(cx.listener(|_: &mut Self, _, cx| cx.request_close())))
                .child(Button::new(label).enabled(can_choose).default(true).on_click(cx.listener(|v: &mut Self, _, cx| v.choose(v.list.selected_row(), false, cx)))),
        )
    }
}

const PANE_ITEM: &str = "application/x-olo-rex-files";
type Cell = (u16, u16);

pub(super) struct DropTarget {
    pane: Pane,
    mime: String,
    id: String,
}

struct Source {
    id: uuid::Uuid,
    pane: Pane,
    items: oneshot::Receiver<Result<crate::hub::files::DragItems, String>>,
    confirmed: oneshot::Receiver<()>,
    until: Instant,
    _offered: oneshot::Sender<()>,
}

// An internal drop and a desktop claim share one source. Neither can use
// the other one's offer, and only one can take the items.
static SOURCE: std::sync::Mutex<Option<Source>> = std::sync::Mutex::new(None);

fn take_source(id: &[u8]) -> Option<Source> {
    SOURCE.lock().unwrap_or_else(|e| e.into_inner()).take_if(|s| s.id.as_bytes().as_slice() == id)
}

fn to_desktop(id: uuid::Uuid, window: WinId, folder: crate::hub::files::DragFolder) {
    let Some(source) = take_source(id.as_bytes()) else { return };
    the_hub().rt.spawn(async move {
        // If the compositor cancelled the drag, a claim alone cannot write.
        if source.confirmed.await.is_err() {
            return;
        }
        let feedback = Feedback::start(window);
        if let Err(e) = source.pane.keep_drag(source.items, folder, source.until).await
            && e != TRANSFER_CANCELLED
        {
            feedback.command_problem("Couldn’t copy the dragged files.", e);
        }
    });
}

struct Press {
    pane: Pane,
    at: Cell,
    click: Option<olo_kit::Modifiers>,
}

#[derive(Default)]
struct DragPress(Option<Press>);

pub(super) fn cancel_press(cx: &mut WindowCx) {
    cx.window_state::<DragPress>().0 = None;
}

pub(super) fn remember_press(key: &BlockKey, cell: Cell, mods: olo_kit::Modifiers, cx: &mut WindowCx) -> bool {
    let slot = &mut cx.window_state::<DragPress>().0;
    *slot = None;
    if mods.shift {
        return false;
    }
    let Ok(pane) = the_hub().file_pane(key) else { return false };
    let click = (crate::alternate::profile().is_some() && pane.browser_tracks_mouse()).then_some(mods);
    if click.is_some() || pane.can_drag() {
        *slot = Some(Press { pane, at: cell, click });
    }
    click.is_some()
}

fn queue_browser(pane: Pane, at: Cell, mods: olo_kit::Modifiers, input: BrowserInput) {
    let (key, ctrl) = (pane.key.clone(), pane.ctrl.clone());
    the_hub().queue_terminal_action(&key, &ctrl, false, async move {
        if let Err(error) = pane.browser_input(at, mods, input).await {
            tracing::debug!(%error, "Rex browser input failed");
        }
    });
}

pub(super) fn browser_wheel(key: &BlockKey, cell: Cell, mods: olo_kit::Modifiers, lines_up: i32) {
    if lines_up != 0
        && let Ok(pane) = the_hub().file_pane(key)
        && pane.browser_tracks_mouse()
    {
        queue_browser(pane, cell, mods, BrowserInput::Wheel { lines_up });
    }
}

// Wait for release before selecting a row. A desktop drag consumes
// the original press and never clicks a file under the pointer.
pub(super) fn release_press(key: &BlockKey, cell: Option<Cell>, cx: &mut WindowCx) -> bool {
    let Some(Press { pane, at, click: Some(mods) }) = cx.window_state::<DragPress>().0.take_if(|press| &press.pane.key == key) else { return false };
    if cell == Some(at) && the_hub().has_focus(key) && pane.browser_tracks_mouse() {
        queue_browser(pane, at, mods, BrowserInput::Click);
    }
    true
}

pub(super) fn start_drag(key: &BlockKey, cell: Cell, window: WinId, cx: &mut WindowCx) -> bool {
    let press = &mut cx.window_state::<DragPress>().0;
    let Some(held) = press.as_ref().filter(|p| &p.pane.key == key) else { return false };
    if held.at == cell {
        return held.click.is_some();
    }
    let Some(Press { pane, at, click }) = press.take() else { return false };
    if !pane.can_drag() || pane.check().is_err() {
        return click.is_some();
    }
    let id = uuid::Uuid::new_v4();
    let until = Instant::now() + Duration::from_secs(600);
    let mut types = vec![(PANE_ITEM.into(), Arc::<[u8]>::from(id.as_bytes().as_slice()))];
    let mut token = None;
    if crate::alternate::profile().is_some()
        && let Some(promise) = pane.promise_drag(move |folder| to_desktop(id, window, folder))
        && let Ok(data) = serde_json::to_vec(&promise.offer)
    {
        types.push((olo_kit_base::promise::MIME.into(), data.into()));
        token = Some(promise.offer.token);
    }
    let (mut send, items) = oneshot::channel();
    let read = pane.clone();
    the_hub().rt.spawn(async move {
        tokio::select! {
            _ = send.closed() => {}
            rows = read.begin_drag(at) => { let _ = send.send(rows); }
        }
    });
    let (copied, confirmed) = oneshot::channel();
    let (offered, taken) = oneshot::channel();
    *SOURCE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Source { id, pane, items, confirmed, until, _offered: offered });
    let done = cx.start_drag(olo_kit::OutgoingDrag { types, copy: true, move_: false, ask: false, icon: None });
    the_hub().rt.spawn(async move {
        let finish = async {
            if matches!(done.await, Ok(Some(DragAction::Copy))) {
                let _ = copied.send(());
                // The destination can still be reading the offer after release.
                if token.is_some() {
                    let _ = taken.await;
                } else {
                    let _ = tokio::time::timeout(Duration::from_secs(5), taken).await;
                }
            }
        };
        let _ = tokio::time::timeout_at(until.into(), finish).await;
        drop(take_source(id.as_bytes()));
        if let Some(token) = token
            && let Some(held) = olo_kit_base::promise::hold(&token)
        {
            held.use_up();
        }
    });
    true
}

impl RexWindow {
    fn pane_at(&self, at: Point<Pixels>, cx: &mut Cx<Self>) -> Option<(BlockKey, Cell)> {
        if !self.shows_terminals(f32::from(cx.viewport_size().width)) {
            return None;
        }
        let (key, settings, rect, shift) = {
            let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
            let host = state.hosts.get(&self.active_host)?;
            let session = host.sessions.get(self.active_session.as_ref()?)?;
            let tab = session.active_window().or_else(|| session.windows.first())?;
            let visuals = &cx.window_state::<PaneVisuals>().0;
            crate::workspace::visible_blocks(tab).into_iter().rev().find_map(|id| {
                let key = BlockKey { host_key: host.key.clone(), session_id: session.session_id.clone(), block_id: id.into() };
                let visual = visuals.get(&key)?;
                let rect = visual.bounds.get();
                rect.contains(&at).then(|| (key, state.settings.clone(), rect, visual.shift.get()))
            })?
        };
        let metrics = Metrics::from_settings(cx.scale_factor(), &settings);
        Some((key, metrics.cell_at(rect, metrics.padding, at, shift)))
    }

    pub(super) fn file_offer(&mut self, offer: Option<&DropOffer>, at: Point<Pixels>, cx: &mut Cx<Self>) -> Option<DropAccept> {
        let accepted = offer.filter(|o| o.copy).and_then(|offer| {
            let (key, _) = self.pane_at(at, cx)?;
            let pane = the_hub().file_pane(&key).ok()?;
            let mime = if offer.from_us && offer.has(PANE_ITEM) && pane.can_drop() {
                PANE_ITEM
            } else if offer.has("text/uri-list") && (pane.accepts("file") || pane.accepts("directory") || pane.is_terminal()) {
                "text/uri-list"
            } else if pane.is_terminal() || pane.accepts("text/plain") {
                ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"].into_iter().find(|t| offer.has(t))?
            } else {
                return None;
            };
            let id = self
                .file_drop
                .as_ref()
                .filter(|d| d.pane.key == key && d.mime == mime && d.pane.ctrl.same_connection(&pane.ctrl) && d.pane.check().is_ok())
                .map(|d| d.id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            self.file_drop = Some(DropTarget { pane, id: id.clone(), mime: mime.into() });
            Some(DropAccept { target: id, mime: mime.into(), action: DragAction::Copy, allow_copy: false })
        });
        if self.dropping != accepted.is_some() {
            self.dropping = accepted.is_some();
            cx.invalidate();
        }
        // The kit sends None immediately before dropped() as well as on exit.
        if offer.is_none() {
            cx.after_do(Duration::ZERO, |w, _| {
                if !w.dropping {
                    w.file_drop = None;
                }
            });
        } else if accepted.is_none() {
            self.file_drop = None;
        }
        accepted
    }

    pub(super) fn receive_drop(&mut self, drop: Dropped, cx: &mut Cx<Self>) {
        self.dropping = false;
        cx.invalidate();
        let Some(dest) = self.file_drop.take() else { return };
        let Some((key, cell)) = self.pane_at(drop.position, cx) else { return };
        if drop.target != dest.id || drop.mime != dest.mime || drop.action != DragAction::Copy || dest.pane.key != key || dest.pane.check().is_err() {
            Feedback::start(self.id).command_problem("Couldn’t drop the files.", "The destination pane changed.");
            return;
        }
        let pane = dest.pane;
        match drop.mime.as_str() {
            PANE_ITEM if drop.from_us => {
                let source = take_source(&drop.data);
                let Some(source) = source else { return };
                let feedback = Feedback::start(self.id);
                the_hub().rt.spawn(async move {
                    if let Err(e) = pane.receive_drag(source.pane, source.items, source.confirmed, source.until, cell).await
                        && e != TRANSFER_CANCELLED
                    {
                        feedback.command_problem("Couldn’t drop the files.", e);
                    }
                });
            }
            PANE_ITEM => {}
            "text/uri-list" => {
                let paths = drop.paths();
                let count = std::str::from_utf8(&drop.data).ok().map(|s| s.lines().filter(|l| !l.is_empty() && !l.starts_with('#')).count());
                if count != Some(paths.len()) || paths.is_empty() {
                    Feedback::start(self.id).command_problem("Couldn’t drop the files.", "Choose files on this computer.");
                    return;
                }
                if pane.can_drop() {
                    let feedback = Feedback::start(self.id);
                    the_hub().rt.spawn(async move {
                        if let Err(e) = pane.drop_files(paths, Some(cell)).await
                            && e != TRANSFER_CANCELLED
                        {
                            feedback.command_problem("Couldn’t drop the files.", e);
                        }
                    });
                } else {
                    pane.upload_files(paths, Feedback::start(self.id));
                }
            }
            _ => {
                if let Ok(text) = std::str::from_utf8(&drop.data)
                    && !text.is_empty()
                    && paste_is_safe(text)
                {
                    if pane.is_terminal() {
                        the_hub().write_input(&key, drop.data, Some(&pane.ctrl));
                    } else {
                        let text = text.to_owned();
                        let feedback = Feedback::start(self.id);
                        the_hub().rt.spawn(async move {
                            if let Err(e) = pane.drop_text(text, cell).await {
                                feedback.command_problem("Couldn’t drop the text.", e);
                            }
                        });
                    }
                }
            }
        }
    }
}

pub(super) const UPLOAD_FOLDER: &str = "files.upload_folder";
pub(super) const DOWNLOAD: &str = "files.download";
const OPEN: &str = "files.open_selection";

pub(super) fn extend_menu(mut menu: Menu, pane: &Pane) -> Menu {
    if pane.can_open_selected() {
        menu = menu.item("Open Selection", OPEN);
    }
    if pane.supports("selected") {
        menu = menu.item("Quick Look", "files.preview_selection");
    }
    if pane.upload_folder().is_some() {
        menu = menu.item("Upload Folder…", UPLOAD_FOLDER);
    }
    if pane.can_copy_tree(false) && (pane.supports("selected") || pane.is_terminal() && pane.selection().is_some()) {
        menu = menu.item("Download Selection…", DOWNLOAD);
    }
    menu
}

pub(super) fn file_menu_command(pane: &Pane, command: &str, window: WinId) -> bool {
    if !matches!(command, DOWNLOAD | UPLOAD_FOLDER | OPEN | "files.preview_selection") {
        return false;
    }
    if let Err(e) = pane.check() {
        Feedback::start(window).command_problem("Couldn’t use the selected pane.", e);
        return true;
    }
    let pane = pane.clone();
    if command == OPEN || command == "files.preview_selection" {
        let viewer = command == OPEN;
        ProviderRun::pending(async move {
            if viewer {
                pane.open_selected().await?;
            } else {
                pane.preview_selected().await?;
            }
            Ok(Value::Null)
        })
        .local(window);
        return true;
    }
    let Some(home) = olo_xdg::home_dir() else { return true };
    if command == UPLOAD_FOLDER {
        let Some(folder) = pane.upload_folder() else { return true };
        let question = olo_kit::tr!("Upload to {} in {}.", folder, pane.destination());
        file_panel::show("Upload Folder", FilePanel::folder(home).message(question), move |answer| {
            if let PanelResult::Chosen(path) = answer.result {
                ProviderRun::pending(async move {
                    pane.upload_tree(path, folder).await?;
                    Ok(Value::Null)
                })
                .local(window);
            }
        });
    } else {
        let Some(handle) = wins().map.get(&window).map(|w| w.handle.clone()) else { return true };
        the_hub().rt.spawn(async move {
            let (path, dir) = match pane.download_selection().await {
                Ok(item) => item,
                Err(e) => return Feedback::start(window).command_problem("Couldn’t download the selection.", e),
            };
            handle.update(move |view, cx| {
                if !cx.is_window_active() || view.focused_block_key().as_ref() != Some(&pane.key) || pane.check().is_err() {
                    return;
                }
                let question = olo_kit::tr!("Save {} from {} in this folder.", path, pane.destination());
                file_panel::show("Download Selection", FilePanel::folder(home).message(question), move |answer| {
                    if let PanelResult::Chosen(to) = answer.result {
                        ProviderRun::pending(async move {
                            pane.download_tree(path, dir, to).await?;
                            Ok(Value::Null)
                        })
                        .local(window);
                    }
                });
            });
        });
    }
    true
}

struct BrowserAction {
    name: String,
    args: Option<Value>,
    destructive: bool,
    title: String,
}

fn add_rows(mut menu: Menu, rows: &[Value], actions: &mut Vec<BrowserAction>, depth: usize) -> Menu {
    for row in rows.iter().take(128) {
        if actions.len() >= 128 || depth > 4 {
            break;
        }
        if row["separator"] == true {
            menu = menu.separator();
            continue;
        }
        let Some(title) = row["title"].as_str().filter(|s| !s.is_empty() && s.len() <= 512 && !s.contains(olo_kit::links::hidden_in_link)) else { continue };
        if let Some(items) = row["items"].as_array() {
            menu = menu.submenu(add_rows(Menu::new(title.to_owned()), items, actions, depth + 1));
            continue;
        }
        let Some(name) = row["action"].as_str().filter(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')) else { continue };
        if !row["args"].is_null() && !row["args"].is_object() {
            continue;
        }
        let disabled = row["disabled_reason"].as_str().is_some_and(|s| !s.is_empty());
        menu = menu.item(title.to_owned(), format!("files.browser.{}", actions.len())).checked(row["checked"] == true).enabled(!disabled);
        actions.push(BrowserAction { name: format!("com.superlogical.fs.{name}"), args: row.get("args").cloned(), destructive: row["destructive"] == true, title: title.into() });
    }
    menu
}

pub(super) fn browser_menu(key: &BlockKey, cell: Cell, at: Point<Pixels>, win: WinId) -> bool {
    let Ok(pane) = the_hub().file_pane(key) else { return false };
    if !pane.has_browser_menu() {
        return false;
    }
    let Some(handle) = wins().map.get(&win).map(|w| w.handle.clone()) else { return false };
    the_hub().focus_block(&key.host_key, &key.session_id, &key.block_id);
    the_hub().rt.spawn(async move {
        let rows = match pane.menu_at(cell).await {
            Ok(rows) => rows,
            Err(e) => return Feedback::start(win).command_problem("Couldn’t read the file browser menu.", e),
        };
        handle.update(move |view, cx| {
            if !cx.is_window_active() || view.pane_at(at, cx) != Some((pane.key.clone(), cell)) || pane.check().is_err() {
                return;
            }
            let mut actions = Vec::new();
            let mut menu = add_rows(Menu::new(""), &rows, &mut actions, 0);
            if !actions.is_empty() {
                menu = menu.separator();
            }
            let menu = extend_menu(menu, &pane).item("Close Pane", "pane.close");
            menu::context_menu(cx, menu, at, move |cmd, _| {
                if file_menu_command(&pane, cmd, win) {
                    return;
                }
                let Some(window) = wins().map.get(&win).map(|w| w.handle.clone()) else { return };
                if cmd == "pane.close" {
                    if pane.check().is_ok() {
                        window.messenger().send(WinMsg::PaneCommand(pane.key.clone(), cmd.into()));
                    }
                    return;
                }
                let Some(action) = cmd.strip_prefix("files.browser.").and_then(|s| s.parse::<usize>().ok()).and_then(|i| actions.get(i)) else { return };
                let (pane, name, args) = (pane.clone(), action.name.clone(), action.args.clone());
                let parent = window.id();
                let run = move || {
                    let (pane, name, args) = (pane.clone(), name.clone(), args.clone());
                    window.update(move |v, _| {
                        if pane.check().is_ok() && v.current_destination().and_then(|d| d.block()).as_ref() == Some(&pane.key) {
                            v.server_action(name, args, true, "menu").local(v.id);
                        }
                    });
                };
                if action.destructive {
                    let message = olo_kit::tr!("{} in this file browser?", action.title);
                    widgets::alert::open_protected_alert_over(parent, "File Browser", "warning", &message, &["Continue", "Cancel"], move |answer| {
                        if answer == Some(0) {
                            run();
                        }
                    });
                } else {
                    run();
                }
            });
        });
    });
    true
}

// The kit can rebuild a menu while its popup is still on screen. Keep the
// original command IDs only while the same pane and selection remain current.
#[derive(Default)]
pub(super) struct FileMenu {
    serial: u64,
    pane: Option<Pane>,
    selected: bool,
}

impl FileMenu {
    fn enabled(&self, command: &str) -> bool {
        let Some(p) = &self.pane else { return false };
        match command {
            "pane.go_to_directory" => p.is_terminal() && p.can_insert() && p.supports("list_dir") && p.supports("input_mode") && p.supports("process") && p.supports("write"),
            "pane.insert_path" => p.is_terminal() && p.can_insert() && p.supports("list_dir") && p.supports("write"),
            "pane.insert_file" | "pane.insert_photo" => p.can_send_files(),
            UPLOAD_FOLDER => p.upload_folder().is_some(),
            DOWNLOAD => p.can_copy_tree(false) && (p.supports("selected") || p.is_terminal() && self.selected),
            "files.quick_look" => p.can_preview(self.selected),
            "pane.copy_id" => true,
            _ => false,
        }
    }

    fn item(&self, menu: Menu, title: &'static str, command: &'static str) -> Menu {
        menu.item(title, format!("files.menu.{}:{command}", self.serial)).keyed_as(command).enabled(self.enabled(command))
    }

    pub(super) fn refresh(&mut self, key: Option<&BlockKey>, selected: bool) {
        if self.selected == selected && self.pane.as_ref().is_some_and(|p| Some(&p.key) == key && p.check().is_ok()) {
            return;
        }
        let current = key.and_then(|k| the_hub().file_pane(k).ok());
        if current.is_none() && self.pane.is_none() {
            return;
        }
        self.pane = current;
        self.selected = selected;
        self.serial = self.serial.wrapping_add(1);
    }

    pub(super) fn submenu(&self) -> Menu {
        let menu = self.item(Menu::new("Files"), "Go to Directory…", "pane.go_to_directory");
        let menu = self.item(menu, "Insert Path…", "pane.insert_path");
        let menu = self.item(menu, "Insert File…", "pane.insert_file");
        let menu = self.item(menu, "Insert Photo…", "pane.insert_photo");
        self.item(menu.separator(), "Copy Pane ID", "pane.copy_id")
    }

    pub(super) fn transfer(&self, command: &'static str) -> Option<String> {
        self.enabled(command).then(|| format!("files.menu.{}:{command}", self.serial))
    }

    pub(super) fn quick_look(&self) -> String {
        format!("files.menu.{}:files.quick_look", self.serial)
    }

    pub(super) fn can_preview(&self) -> bool {
        self.enabled("files.quick_look")
    }

    fn command<'a>(&self, id: &'a str, target: Option<&BlockKey>) -> Option<&'a str> {
        let (serial, action) = id.split_once(':')?;
        let pane = self.pane.as_ref()?;
        if serial.parse::<u64>().ok()? != self.serial || target != Some(&pane.key) || pane.check().is_err() || pane.has_selection() != self.selected || !self.enabled(action) {
            return None;
        }
        Some(action)
    }
}

impl RexWindow {
    pub(super) fn run_file_menu(&mut self, id: &str, cx: &mut Cx<Self>) {
        let key = self.current_destination().and_then(|d| d.block());
        if let Some(action) = self.file_menu.command(id, key.as_ref())
            && self.terminals_shown.get()
            && self.overlay.is_none()
        {
            if let Some(pane) = self.file_menu.pane.as_ref()
                && file_menu_command(pane, action, self.id)
            {
                return;
            }
            self.execute_action(action, None, cx);
        } else {
            Feedback::start(self.id).command_problem("Couldn’t use the Files menu.", "The pane or selection changed. Open the menu again.");
        }
    }
}

#[cfg(test)]
mod tests;
