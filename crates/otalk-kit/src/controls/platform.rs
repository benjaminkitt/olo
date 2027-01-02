//! Keep native resources with the approved host and outside the VM.
//! A live layer can arrange a component and receive its documented events.
//! Menu commands, file paths, process handles and pictures stay here.

pub(crate) use documents::{Binding, component as document};
pub(crate) use models::{DocumentModels, DocumentSurface, primary_document};
pub(crate) use sample::vault_choices;
pub(crate) use services::{rex_vault, service_model};
pub(crate) use tabs::Reply as DocumentReply;
pub(crate) use themes::Target as ThemeTarget;
mod documents;
mod mixed;
mod models;
pub(crate) mod rex_tools;
mod sample;
mod services;
mod tabs;
mod themes;

use super::*;
use crate::{Foundation, HubEvent};
use olo_kit::{Child, DropAccept, DropOffer, Dropped, Menu, Pixels, Point, View as _, WindowCx};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
pub(crate) struct Presentation<'a> {
    pub(crate) options: &'a crate::Options,
    pub(crate) host: Foundation,
    pub(crate) serial: u64,
    pub(crate) changed: bool,
    pub(crate) saved: Option<&'a Value>,
    pub(crate) files: &'a crate::native::Files,
    pub(crate) logins: &'a std::collections::BTreeMap<String, crate::bridge::model_access::Login>,
    pub(crate) models: &'a DocumentModels,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sample {
    Illustration,
    Interactive,
}

#[derive(Default)]
pub(crate) struct Platform {
    pub(crate) sample: Option<Sample>,
    personal_rex_tools: bool,
    mixed: mixed::Mixed,
    primary: Option<String>,
    display_login: Option<std::sync::Weak<()>>,
    service_target: Option<(String, String)>,
    models: DocumentModels,
    session: Option<Session>,
    binding: Option<Arc<()>>,
    pending: Option<String>,
    menu_choice: Option<Box<(Instant, MenuTool)>>,
    pub(crate) workspace: Option<olo_rex::NewWorkspace>,
    requested: String,
    capture_on_open: bool,
    terminal_editor: bool,
    pane_scroll: Option<(String, ScrollHandle)>,
    layout_error: Option<String>,
}

enum Session {
    Terminal(olo_rex::TerminalSurface),
    Files(Child<olo_tracker::FolderPane>),
    Activity(Child<olo_activity::Activity>),
    RemoteDisplay(Child<olo_remote_display::RemoteDisplay>),
    Workspace(Box<tabs::Tabs>),
    Disk(Child<olo_disk_usage::UsagePane>),
    Capture(olo_screenshot::CaptureParts),
}

pub(super) fn component(n: &Node) -> bool {
    matches!(n.kind.as_str(), "FolderView" | "ActivityBrowser" | "RemoteDisplay" | "TerminalLayout" | "VolumePicker" | "UsageMap" | "CapturePreview" | "CaptureDestination" | "CaptureActions")
        || document(&n.kind)
        || services::provider(&n.kind).is_some()
}

// A native child belongs to a single visible slot. An enclosing script
// control must never intercept clicks meant for a file or process view.
fn safe(n: &Node, host: Foundation, blocked: bool, seen: &mut HashSet<String>) -> bool {
    let blocked = blocked || n.flag("away") || n.flag("disabled") || host == Foundation::RemoteDisplay && (n.flag("hidden") || n.props.contains_key("drag"));
    if component(n) {
        if document(&n.kind) {
            return false;
        }
        if host == Foundation::RemoteDisplay && (!(n.kind == "DisplayModel" || n.kind == "RemoteDisplay" && n.children.is_empty()) || !n.callbacks.contains_key("change")) {
            return false;
        }
        return !blocked && n.callbacks.keys().all(|name| name == "change") && seen.insert(n.kind.clone());
    }
    let blocked = blocked
        || !n.callbacks.is_empty()
        || !matches!(n.kind.as_str(), "Panel" | "Split" | "Pane" | "Workspace" | "ActionBar" | "Section" | "ItemList" | "Form" | "Labeled" | "FieldRow" | "Column" | "Row");
    n.children.iter().all(|c| safe(c, host, blocked, seen))
}

pub(crate) fn slot(view: &View, host: Foundation) -> Option<&Node> {
    if matches!(host, Foundation::None | Foundation::Calculator) {
        return None;
    }
    if let Some(kind) = host.workspace() {
        return documents::slot(view, kind);
    }
    let mut seen = HashSet::new();
    if !view.nodes.iter().all(|n| safe(n, host, false, &mut seen)) {
        return None;
    }
    let mut nodes = view.walk().filter(|n| {
        !n.flag("away")
            && match host {
                Foundation::Files => matches!(n.kind.as_str(), "FolderView" | "FolderModel"),
                Foundation::Activity => matches!(n.kind.as_str(), "ActivityBrowser" | "MonitorModel"),
                Foundation::RemoteDisplay => {
                    matches!(n.kind.as_str(), "RemoteDisplay" | "DisplayModel")
                        && otalk_lang::library::REMOTE_RESOLUTIONS.contains(&n.string("resolution"))
                        && n.props.get("fit").is_some_and(Value::is_boolean)
                }
                Foundation::Rex => n.kind == "TerminalLayout",
                Foundation::Storage => matches!(n.kind.as_str(), "VolumePicker" | "UsageMap" | "UsageModel"),
                Foundation::Capture => n.kind == "CapturePreview",
                _ => false,
            }
    });
    if host == Foundation::Capture && !services::capture_layout(view) {
        return None;
    }
    let first = nodes.next()?;
    nodes.next().is_none().then_some(first)
}

// Only controls in the body can leave the keyboard behind. Skip menu
// commands and the workspace description, including all its preferences.
fn terminal_editor(view: &View) -> bool {
    terminal_body(view, None)
}

// A pending navigation needs an enabled tool in the accepted body. A name
// in a menu or a translated caption cannot acknowledge the request.
fn terminal_body(view: &View, sheet: Option<&str>) -> bool {
    fn visible(n: &Node, sheet: Option<&str>) -> bool {
        if n.flag("away") || n.flag("hidden") || sheet.is_some() && n.flag("disabled") {
            return false;
        }
        match n.kind.as_str() {
            "Title" | "WindowStyle" | "Commands" => false,
            "TerminalLayout" => n.children.iter().any(|child| child.kind == "PaneContent" && visible(child, sheet)),
            "TerminalTool" | "RexHostTool" | "RexSessionTool" | "RexSetupTool" => {
                sheet.is_none_or(|id| rex_tools::tool_name(n).unwrap_or_else(|| n.string("sheet")) == id && n.callbacks.is_empty() && n.string("data").is_empty())
            }
            _ => sheet.is_none() && (!n.callbacks.is_empty() || n.needs_row_tab_order()) || n.children.iter().any(|child| visible(child, sheet)),
        }
    }
    view.nodes.iter().any(|n| visible(n, sheet))
}

fn terminal_sheet(n: &Node) -> Option<olo_rex::TerminalSheet> {
    if n.kind != "TerminalTool" {
        return rex_tools::sheet(n);
    }
    let sheet = olo_rex::TerminalSheet::named(n.string("sheet"))?;
    let data = n.string("data");
    (data.is_empty() || (sheet == olo_rex::TerminalSheet::QuickApply && data.len() <= 1024)).then_some(sheet)
}

pub(super) fn terminal_title(n: &Node) -> &'static str {
    terminal_sheet(n).map_or("Unavailable", |sheet| sheet.title())
}

// A direct button and the same tool in More must open the same sheet
// on the same terminal, even if the user leaves the menu open.
pub(super) struct TerminalTarget {
    binding: Arc<()>,
    origin: (u32, u32),
    sheet: olo_rex::TerminalSheet,
    data: String,
}

impl TerminalTarget {
    fn available(n: &Node) -> bool {
        matches!(n.kind.as_str(), "TerminalTool" | "RexHostTool" | "RexSessionTool" | "RexSetupTool") && !n.flag("away") && !n.flag("hidden") && !n.flag("disabled") && n.callbacks.is_empty()
    }

    fn new(n: &Node, binding: &Arc<()>) -> Option<Self> {
        if !Self::available(n) {
            return None;
        }
        Some(Self { sheet: terminal_sheet(n)?, binding: binding.clone(), origin: (n.start, n.end), data: n.string("data").to_owned() })
    }

    fn matches(&self, n: &Node, binding: &Arc<()>) -> bool {
        Arc::ptr_eq(binding, &self.binding) && Self::available(n) && self.origin == (n.start, n.end) && terminal_sheet(n) == Some(self.sheet) && n.string("data") == self.data
    }

    pub(super) fn invoke(&self, platform: &Platform, n: &Node, cx: &mut WindowCx) {
        if let (Some(binding), Some(Session::Terminal(pane))) = (&platform.binding, &platform.session)
            && platform.layout_error.is_none()
            && self.matches(n, binding)
        {
            pane.open_tool(self.sheet, &self.data, cx);
        }
    }
}

pub(super) enum MenuTool {
    Terminal(ToolChoice),
    Personal(Arc<rex_tools::Request>),
}

pub(super) struct ToolChoice {
    pub(super) parent: String,
    pub(super) caption: String,
    pub(super) origin: (u32, u32),
    pub(super) key: String,
    pub(super) target: Arc<TerminalTarget>,
    pub(super) revision: Option<String>,
}

impl ToolChoice {
    fn tool<'a>(&self, row: &'a Node) -> Option<&'a Node> {
        if row.kind != "Toolbar" || row.flag("hidden") || row.flag("secret") || self.origin != (row.start, row.end) || row.menu_caption() != self.caption {
            return None;
        }
        row.children.iter().find(|n| n.key == self.key)
    }

    pub(super) fn invoke(&self, w: &Window, cx: &mut WindowCx) {
        if self.revision == w.revision_id()
            && let Some(row) = w.component_node(&self.parent)
            && let Some(n) = self.tool(row)
        {
            self.target.invoke(&w.controls.platform, n, cx);
        }
    }
}

impl Platform {
    pub(crate) fn opening(&mut self, host: Foundation, window: u64, snapshot: bool, restarted: bool) {
        // The hub gives window 1 to the initial launch if it has no snapshot.
        // A restart can lose that snapshot. Later launches in the same
        // process still count as explicit requests to open Screenshot.
        let resumed = snapshot || (window == 1 && restarted);
        self.capture_on_open = host == Foundation::Capture && !resumed;
    }

    fn take_capture_request(&mut self) -> bool {
        std::mem::take(&mut self.capture_on_open)
    }

    // These panes set the title on navigation. Folder names stay in
    // native code, outside the app’s state and callbacks.
    pub(crate) fn owns_title(&self) -> bool {
        matches!(self.session, Some(Session::Files(_) | Session::Disk(_) | Session::Workspace(_)))
    }

    pub(crate) fn new_folder(&mut self, state: String) {
        self.pending = Some(state);
    }

    pub(crate) fn database_binding(&self, binding: &Binding) -> Option<(String, std::sync::Weak<()>)> {
        match binding {
            Binding::Tab(id) if self.tabs()?.selected(id) => Some((self.primary.clone()?, id.clone())),
            Binding::Model(key, handle) => Some((key.clone(), Arc::downgrade(handle.upgrade()?.borrow().as_ref()?))),
            _ => None,
        }
    }

    pub(crate) fn tabs(&self) -> Option<&tabs::Tabs> {
        let Some(Session::Workspace(tabs)) = &self.session else { return None };
        Some(tabs)
    }

    pub(crate) fn tabs_mut(&mut self) -> Option<&mut tabs::Tabs> {
        let Some(Session::Workspace(tabs)) = &mut self.session else { return None };
        Some(tabs)
    }

    pub(crate) fn navigation_sent(&self, event: &str, serial: u64, cx: &mut WindowCx) {
        if matches!(event, "sessions" | "activity" | "focus")
            && let Some(Session::Terminal(c)) = &self.session
        {
            c.set_navigation_turn(serial, cx);
        }
    }

    pub(crate) fn open_files(&self, files: Vec<std::path::PathBuf>, cx: &mut WindowCx) {
        if let Some(p) = self.tabs() {
            p.active().open_files(files, cx);
        }
    }

    fn forward(w: &mut Window, binding: &Arc<()>, event: &str, cx: &mut Cx<Window>) {
        let p = &w.controls.platform;
        let direct = p.binding.as_ref().is_some_and(|id| Arc::ptr_eq(id, binding));
        let target = if direct { p.service_target.as_ref().map(|(k, t)| (k.as_str(), t.as_str())) } else { p.mixed.route(binding) };
        // The original RemoteDisplay control uses the installed app's native callback.
        if let Some((key, kind)) = target.filter(|(_, kind)| *kind != "RemoteDisplay") {
            if services::accepts(kind, event) {
                let (key, kind) = (key.to_owned(), kind.to_owned());
                w.model_event(&key, &kind, event, Arc::downgrade(binding), cx);
            }
        } else if direct {
            w.native_event(event, Arc::downgrade(binding), cx);
        }
    }

    pub(crate) fn access_changed(&self, cx: &mut WindowCx) {
        rex_tools::access_changed(cx);
        match &self.session {
            Some(Session::Activity(child)) => child.update(cx, |app, cx| app.access_changed(cx)),
            Some(Session::RemoteDisplay(child)) => child.update(cx, |display, cx| display.access_changed(cx)),
            Some(Session::Capture(parts)) => parts.session.update(cx, |capture, cx| capture.access_changed(cx)),
            _ => {}
        }
        self.mixed.access_changed(cx);
    }

    pub(crate) fn sync(&mut self, view: &View, frame: Presentation<'_>, cx: &mut Cx<Window>) {
        let root = slot(view, frame.host);
        // Safe mode supplies no launcher. Window::rex_tools checks the live
        // window and installation again before any button can use one.
        self.personal_rex_tools = self.sample.is_none() && !frame.options.private && frame.options.installation.is_some() && frame.options.rex_tools.is_some();
        self.primary = frame.models.primary_key(frame.host).map(str::to_owned);
        self.mixed.sync(view, frame, cx);
        self.sync_one(view, frame, root, cx);
    }

    fn sync_one(&mut self, view: &View, frame: Presentation<'_>, root: Option<&Node>, cx: &mut Cx<Window>) {
        let Presentation { host, serial, changed, saved, files, models, options, logins } = frame;
        self.models = models.clone();
        // Reattaching a preview after a live edit must not ask again.
        let request_capture = self.take_capture_request();
        self.layout_error = None;
        let Some(n) = root.filter(|n| !models.pending(&n.key)) else {
            if let Some(Session::Terminal(pane)) = &self.session {
                pane.retire_vault(cx);
            }
            self.service_target = None;
            self.remove_display(cx);
            if host == Foundation::RemoteDisplay {
                self.layout_error = Some(
                    if view.walk().any(|n| n.kind == "RemoteDisplay" && !otalk_lang::library::REMOTE_RESOLUTIONS.contains(&n.string("resolution"))) {
                        "Choose 1280x800, 1600x900 or 1920x1080 for Remote Desktop."
                    } else {
                        "Put one RemoteDisplay in a visible panel without click or drag handlers."
                    }
                    .into(),
                );
            }
            self.terminal_editor = false;
            self.binding = None;
            self.menu_choice = None;
            self.session = None;
            self.requested.clear();
            return;
        };
        let tree = models.get(&n.key);
        // A different display needs its own form, even if the app can use both.
        // Keep the current connection when the same display moves or changes scale.
        if host == Foundation::RemoteDisplay && self.service_target.as_ref().is_some_and(|(key, _)| key != &n.key) {
            self.remove_display(cx);
        }
        self.service_target = (n.kind == "RemoteDisplay" || tree.is_some_and(|t| t.kind != "DocumentModel")).then(|| (n.key.clone(), n.kind.clone()));
        // Validate the full description before changing the running surface.
        // A rejected edit must not replace a shell or trigger a command.
        let mut layout = None;
        if host == Foundation::Rex {
            match workspace::Description::read(n).and_then(workspace::Description::install) {
                Ok(value) => layout = Some(value),
                Err(problem) => {
                    self.layout_error = Some(problem);
                    return;
                }
            }
        }
        let mounting = self.session.is_none();
        if mounting {
            let id = Arc::new(());
            self.binding = Some(id.clone());
            self.session = Some(match host {
                Foundation::Rex => {
                    let workspace = olo_rex::TerminalSurface::new(cx, saved.and_then(|s| s.get("workspace")?.as_str()), self.workspace.take());
                    let owner = id.clone();
                    workspace.on_vault_review(cx, move |w, origin, _| {
                        if w.controls.platform.binding.as_ref().is_some_and(|id| Arc::ptr_eq(id, &owner)) {
                            w.review_rex_vault(origin);
                        }
                    });
                    workspace.subscribe(cx, move |w, e, cx| Self::forward(w, &id, e, cx));
                    Session::Terminal(workspace)
                }
                Foundation::Files => {
                    let prior = self.pending.take().or_else(|| saved?.get("folder")?.as_str().map(str::to_owned));
                    let pane = cx.new_view(move |cx| match prior {
                        Some(state) => olo_tracker::FolderPane::restored(&state, cx),
                        None => olo_tracker::FolderPane::embedded(cx),
                    });
                    let owner = id.clone();
                    cx.subscribe(&pane, move |w, e: &olo_tracker::NewFolderWindow, _| {
                        if w.controls.platform.binding.as_ref().is_some_and(|id| Arc::ptr_eq(id, &owner)) {
                            w.native_folder(HubEvent::OpenFolder(e.0.clone()));
                        }
                    });
                    cx.subscribe(&pane, move |w, e: &String, cx| Self::forward(w, &id, e, cx));
                    Session::Files(pane)
                }
                Foundation::Storage => {
                    let pane = cx.new_view(olo_disk_usage::UsagePane::embedded);
                    cx.subscribe(&pane, move |w, e: &String, cx| Self::forward(w, &id, e, cx));
                    if let Some(state) = saved.and_then(|s| s.get("disk")) {
                        pane.update(cx, |p, cx| p.otalk_restore(state, cx));
                    }
                    Session::Disk(pane)
                }
                Foundation::Activity => {
                    let sample = std::env::var_os("OLO_TEST_DESKTOP").is_some();
                    let access = options.remembered.clone();
                    let title = crate::bridge::model_access::requester(options);
                    let pane = cx.new_view(move |cx| if sample { olo_activity::Activity::example(cx) } else { olo_activity::Activity::embedded_with_access(cx, access, title) });
                    cx.subscribe(&pane, move |w, e: &String, cx| Self::forward(w, &id, e, cx));
                    Session::Activity(pane)
                }
                Foundation::RemoteDisplay => {
                    let access = options.remembered.clone();
                    let title = crate::bridge::model_access::requester(options);
                    let login = logins.get(&n.key).and_then(|entry| entry.display());
                    self.display_login = login.as_ref().map(|(token, _)| token.clone());
                    let pane = cx.new_view(move |cx| olo_remote_display::RemoteDisplay::with_login(cx, access, title, login.map(|(_, app)| app)));
                    cx.subscribe(&pane, move |w, phase: &String, cx| {
                        if matches!(phase.as_str(), "idle" | "connecting" | "certificate" | "authenticating" | "connected" | "failed") {
                            Self::forward(w, &id, phase, cx);
                        }
                    });
                    // Both shipped versions used "display" before the host saved its ID.
                    // Mixed windows already matched the provider and ID in native.models.
                    let same = saved.filter(|s| match s.get("modelKey") {
                        Some(key) => key.as_str() == Some(n.key.as_str()),
                        None => options.foundation != Foundation::RemoteDisplay || n.key == "display",
                    });
                    if let Some(state) = same.and_then(|s| s.get("display")) {
                        pane.update(cx, |p, cx| p.restore(state, cx));
                    }
                    Session::RemoteDisplay(pane)
                }
                Foundation::Capture => {
                    let parts = olo_screenshot::CaptureParts::with_access(cx, request_capture, options.remembered.clone(), crate::bridge::model_access::requester(options));
                    cx.subscribe(&parts.session, move |w, e: &olo_screenshot::CaptureChanged, cx| Self::forward(w, &id, &e.0, cx));
                    Session::Capture(parts)
                }
                host if host.workspace().is_some() => Session::Workspace(Box::new(tabs::Tabs::mount(host, n.string("mode"), mixed::tab_state(frame, n), files.layout().as_ref(), cx))),
                _ => unreachable!(),
            });
        }
        if !mounting && let Some(Session::RemoteDisplay(display)) = &self.session {
            let login = logins.get(&n.key).and_then(|entry| entry.display());
            let new = login.as_ref().map(|(token, _)| token);
            let changed = match (&self.display_login, new) {
                (Some(old), Some(new)) => !old.ptr_eq(new),
                (None, None) => false,
                _ => true,
            };
            if changed {
                self.display_login = new.cloned();
                display.update(cx, |d, cx| d.set_app_login(login.map(|(_, app)| app), cx));
            }
        }
        if let Some(Session::Workspace(c)) = &mut self.session {
            c.composition(models.get(&n.key), serial, cx);
            // A resize can finish while the child is reporting a new
            // mode. Replaying the old mode would clear Compare's files.
            let mode = n.string("mode");
            if mounting || self.requested != mode {
                mode.clone_into(&mut self.requested);
                c.configure(mode, serial, cx);
            }
            return;
        }
        match self.session.as_ref().unwrap() {
            Session::Terminal(c) => {
                let page = n.string("setup");
                let slot = n.children.iter().find(|c| c.kind == "PaneContent").map_or("", |c| c.string("slot"));
                if slot.is_empty() {
                    self.pane_scroll = None;
                } else if self.pane_scroll.as_ref().is_none_or(|(shown, _)| shown != page) {
                    self.pane_scroll = Some((page.to_owned(), ScrollHandle::new()));
                }
                if changed {
                    // The previous VM's queued events cannot change this revision.
                    c.set_navigation_turn(0, cx);
                }
                c.configure(n.string("navigation"), page, layout.expect("checked terminal layout"), serial, cx);
                c.session_color(&workspace::session_color(n), cx);
                // Changing the pane invalidates its native view. Do it when
                // the VM presents a new view, never during a repaint.
                c.pane_content(slot, Self::content, cx);
                c.confirm_tools(|sheet| terminal_body(view, Some(sheet)), cx);
                let open = terminal_editor(view);
                if std::mem::replace(&mut self.terminal_editor, open) && !open {
                    // The old editor can still own the keyboard until the
                    // frame removes it. Check the live binding after layout.
                    let binding = self.binding.clone().unwrap();
                    cx.after_flush(move |cx| {
                        cx.update_main_view(|w: &mut Window, cx| {
                            let platform = &w.controls.platform;
                            if !platform.terminal_editor
                                && platform.layout_error.is_none()
                                && platform.binding.as_ref().is_some_and(|live| Arc::ptr_eq(live, &binding))
                                && w.component_view().is_some()
                                && let Some(Session::Terminal(surface)) = &platform.session
                            {
                                surface.resume_if_unfocused(cx);
                            }
                        });
                    });
                }
            }
            Session::Files(c) => c.update(cx, |p, cx| {
                p.set_composition(tree.cloned(), cx);
                p.configure(n.string("mode"), n.flag("navigator"), cx)
            }),
            Session::Activity(c) => {
                let sections = n.props.get("sections").and_then(Value::as_array).into_iter().flatten().take(32).filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>();
                c.update(cx, |p, cx| {
                    p.set_composition(tree.cloned(), cx);
                    p.configure(n.string("section"), &sections, cx)
                });
            }
            Session::Workspace(_) => unreachable!(),
            Session::RemoteDisplay(c) => c.update(cx, |p, cx| {
                p.set_composition(tree.cloned(), cx);
                p.configure(n.string("resolution"), n.flag("fit"), cx);
                // A new VM may have restored a phase from before the upgrade.
                if mounting || changed {
                    cx.emit(p.phase().to_owned());
                }
            }),
            Session::Disk(c) => {
                c.update(cx, |p, cx| {
                    p.set_composition(tree.filter(|_| n.kind == "UsageModel").cloned(), cx);
                    p.configure(n.flag("collector"), cx)
                });
                let action = n.string("action");
                if self.requested != action {
                    self.requested = action.to_owned();
                    if matches!(action, "scan-folder" | "rescan" | "up" | "volumes" | "stop") {
                        c.update(cx, |p, cx| p.otalk_action(action, cx));
                        let id = self.binding.clone().unwrap();
                        let parent = cx.view_ref();
                        cx.on_next_frame(move |cx| parent.update(cx, move |w, cx| Self::forward(w, &id, "handled", cx)));
                    }
                }
            }
            Session::Capture(parts) => {
                let name = view.walk().find(|c| c.kind == "CaptureDestination").map_or("", |c| c.string("name"));
                parts.set_folder_name(name, cx);
                parts.set_caption_separate(view.walk().any(|c| c.kind == "CaptureCaption" && !c.flag("away")), cx);
                parts.session.update(cx, |p, cx| {
                    p.set_preview_name(n.string("name"), cx);
                    p.configure(
                        n.flag("window"),
                        n.flag("border"),
                        n.flag("pointer"),
                        n.props.get("delay").and_then(Value::as_i64).unwrap_or(0),
                        n.string("filename"),
                        n.props.get("format").and_then(Value::as_i64).unwrap_or(0),
                        cx,
                    )
                })
            }
        }
    }

    pub(crate) fn state(&self, cx: &WindowCx) -> Value {
        let mut state = match self.session.as_ref() {
            Some(Session::Terminal(c)) => serde_json::json!({"workspace":c.snapshot(cx)}),
            Some(Session::Files(pane)) => serde_json::json!({"folder":pane.read(cx).opaque_state()}),
            Some(Session::RemoteDisplay(pane)) => serde_json::json!({"modelKey":self.service_target.as_ref().map(|(key, _)| key),"display":pane.read(cx).snapshot(cx)}),
            Some(Session::Workspace(pane)) => pane.state(cx),
            Some(Session::Disk(pane)) => serde_json::json!({"disk":pane.read(cx).otalk_save()}),
            _ => Value::Null,
        };
        self.mixed.state(&mut state, cx);
        state
    }

    pub(super) fn terminal_target(&self, n: &Node) -> Option<TerminalTarget> {
        if self.layout_error.is_some() || !matches!(self.session, Some(Session::Terminal(_))) {
            return None;
        }
        TerminalTarget::new(n, self.binding.as_ref()?)
    }

    // The layer can offer a sheet, but only the native control opens it.
    pub(super) fn terminal_tool(&self, n: &Node, cx: &Cx<Window>) -> Element {
        let button = Button::new(terminal_title(n));
        let Some(target) = self.terminal_target(n) else {
            return button.enabled(false).into_element();
        };
        let key = n.key.clone();
        button
            .on_click(cx.listener(move |w, _, cx| {
                if let Some(node) = w.component_node(&key) {
                    target.invoke(&w.controls.platform, node, cx);
                }
            }))
            .into_element()
    }

    // The pane view lays itself out after the window. Draw the current
    // panel with the window’s own listeners, using the split’s bounds.
    fn content(slot: &str, (width, height): (f32, f32), cx: &mut WindowCx) -> Option<Element> {
        cx.update_main_view(|w: &mut Window, cx| {
            let platform = &w.controls.platform;
            if platform.layout_error.is_some() {
                return None;
            }
            let (_, scroll) = platform.pane_scroll.as_ref()?;
            let view = w.component_view()?;
            let layout = view.walk().find(|n| n.kind == "TerminalLayout")?;
            let pane = layout.children.iter().find(|n| n.kind == "PaneContent" && n.string("slot") == slot)?;
            let panel = pane.children.first()?;
            let scroller = ScrollView::new(scroll).border(false).auto_hide(true).background(theme::palette().panel_background);
            let width = (width - scroller.vertical_bar_space()).max(1.).min(panel.number("max_width").unwrap_or(f32::MAX));
            let flow = Flow::root((width, height), false);
            let page = w.controls.element(panel, false, false, &w.gestures, flow, cx);
            let column = div().w_full().min_h(px(height)).flex().flex_col().items_center().justify_center().child(page.w_full());
            Some(scroller.child(column).into_element())
        })
        .flatten()
    }

    pub(super) fn element(&self, n: &Node, flow: Flow<'_>, cx: &mut Cx<Window>) -> Element {
        if let Some(mode) = self.sample
            && let Some(illustration) = sample::model(n, mode, flow.shorten, cx)
        {
            return illustration;
        }
        if self.models.reserved(&n.key) {
            return olo_kit::widgets::inline_error("Save the open documents before replacing this editor.");
        }
        if self.models.pending(&n.key) {
            // In a short tile the capture options and wrapped actions can
            // leave only one control row above the first checkbox.
            let preview = n.kind == "CapturePreview";
            let question = Window::model_gate(n, preview && flow.short(), cx);
            if preview {
                // The preview and its neighbouring form lay out their rows independently.
                let well = canvas(|g, area| {
                    olo_kit::review::own_grid(g, area);
                    if area.size.height >= px(m::CONTROL_HEIGHT + 2. * m::TIGHT) {
                        style::sunken(g, area, &theme::palette(), false);
                    }
                });
                return div().relative().flex().flex_col().flex_1().min_h_0().min_w_0().child(well.absolute().inset_0()).child(question);
            }
            return question;
        }
        // Only the preview owns the grant. Its siblings have their own
        // component IDs but share the same capture session.
        if services::provider(&n.kind) == Some("screenshot")
            && self.models.service_pending("screenshot")
            && let Some(control) = olo_screenshot::CaptureParts::inactive(&n.kind, n.string("name"), "Unavailable", flow.shorten)
        {
            return control;
        }
        if self.primary.as_deref() != Some(n.key.as_str())
            && let Some(item) = self.mixed.element(n, &self.models, flow, cx)
        {
            return item;
        }
        if let Some(reason) = &self.layout_error {
            return olo_kit::widgets::inline_error(reason.to_owned());
        }
        let body = match (&self.session, n.kind.as_str()) {
            (Some(Session::Terminal(p)), "TerminalLayout") => p.element(),
            (Some(Session::Files(p)), "FolderView" | "FolderModel") => p.element(),
            (Some(Session::Activity(p)), "ActivityBrowser" | "MonitorModel") => p.element(),
            (Some(Session::RemoteDisplay(p)), "RemoteDisplay" | "DisplayModel") => p.element(),
            (Some(Session::Workspace(p)), kind) if p.active().kind() == kind || kind == "DocumentModel" && self.primary.as_deref() == Some(n.key.as_str()) && self.models.get(&n.key).is_some() => {
                p.active().element()
            }
            (Some(Session::Disk(p)), "VolumePicker" | "UsageMap" | "UsageModel") => p.element(),
            (Some(Session::Capture(p)), "CapturePreview") => p.preview(),
            (Some(Session::Capture(p)), "CaptureDestination") => return p.folder(),
            (Some(Session::Capture(p)), "CaptureActions") => return p.actions(cx),
            (Some(Session::Capture(p)), "CaptureCaption") => return p.caption(),
            (Some(Session::Capture(p)), "CopyScreenshot") => return p.copy_button(flow.shorten, cx),
            (Some(Session::Capture(p)), "ScreenRecording") => return p.recording_button(),
            (Some(Session::Capture(p)), "TakeScreenshot") => return p.take_button(),
            (Some(Session::Capture(p)), "SaveScreenshot") => return p.save_button(),
            _ => return div().flex().items_center().justify_center().child(StringView::new("Open this component in its installed desktop app.").lines(3)),
        };
        let frame = div().flex().flex_col().flex_1().min_h_0().min_w_0().overflow_hidden().child(body);
        if self.tabs().is_some() && self.mixed.guards_keys() { mixed::Mixed::track_editor(frame, cx) } else { frame }
    }

    pub(crate) fn has_vault(&self) -> bool {
        self.mixed.has_vault()
    }

    pub(crate) fn menus(&self, cx: &mut WindowCx, host: &mut dyn FnMut(&WindowCx) -> Vec<Menu>) -> Vec<Menu> {
        if self.mixed.owns_commands(self.tabs(), cx)
            && let Some(mut menus) = self.mixed.menus(cx, host)
        {
            if let Some(tabs) = self.tabs() {
                tabs.add_tab_commands(&mut menus, false);
            }
            return menus;
        }
        match &self.session {
            Some(Session::Terminal(p)) => p.menus(cx),
            Some(Session::Files(p)) => olo_kit::menu::with_command_profile(p.read(cx).otalk_menus(cx), "olo.tracker"),
            Some(Session::Activity(p)) => olo_kit::menu::with_command_profile(p.read(cx).otalk_menus(), "olo.activity"),
            Some(Session::RemoteDisplay(p)) => olo_kit::menu::with_command_profile(p.read(cx).otalk_menus(cx), "olo.remote-desktop"),
            Some(Session::Disk(p)) => olo_kit::menu::with_command_profile(p.read(cx).otalk_menus(), "olo.disk-usage"),
            Some(Session::Capture(p)) => {
                // Screenshot supplies one popup. Put the host menus first
                // before attaching the keyboard profile to the whole bar.
                let mut menus = host(cx);
                menus.extend(p.session.read(cx).otalk_menus());
                olo_kit::menu::with_command_profile(menus, "olo.screenshot")
            }
            Some(Session::Workspace(p)) => p.menus(cx),
            None => self.mixed.menus(cx, host).unwrap_or_default(),
        }
    }

    pub(crate) fn edit_menu(&self, cx: &WindowCx) -> Option<Menu> {
        let Session::RemoteDisplay(pane) = self.session.as_ref()? else { return None };
        pane.read(cx).edit_menu(cx)
    }

    pub(crate) fn accepts_key(&self, key: &olo_kit::Keystroke) -> bool {
        match self.session {
            Some(Session::Files(_) | Session::Capture(_) | Session::Terminal(_) | Session::RemoteDisplay(_) | Session::Workspace(_)) => false,
            Some(Session::Activity(_)) => key.modifiers.alt && matches!(key.key.as_str(), "left" | "right"),
            Some(Session::Disk(_)) => matches!(key.key.as_str(), "escape" | "backspace") || key.modifiers.control && key.key == "up",
            _ => !self.mixed.guards_keys(),
        }
    }

    pub(crate) fn command(&self, cmd: &str, cx: &mut WindowCx) -> bool {
        if self.mixed.owns_commands(self.tabs(), cx) {
            return self.mixed.command(cmd, cx);
        }
        match &self.session {
            Some(Session::Terminal(p)) => p.command(cmd, cx),
            Some(Session::Files(p)) => p.update(cx, |p, cx| p.otalk_command(cmd, cx)),
            Some(Session::Activity(p)) => p.update(cx, |p, cx| p.otalk_command(cmd, cx)),
            Some(Session::Disk(p)) => p.update(cx, |p, cx| p.otalk_command(cmd, cx)),
            Some(Session::Capture(p)) => p.session.update(cx, |p, cx| p.otalk_command(cmd, cx)),
            Some(Session::RemoteDisplay(p)) => p.update(cx, |p, cx| p.command(cmd, cx)),
            Some(Session::Workspace(p)) => p.active().command(cmd, cx),
            None => self.mixed.command(cmd, cx),
        }
    }

    // A popup delivers its command before it gives the keyboard back.
    // Let the original workspace publish its focus before opening a tool.
    pub(super) fn choose_tool(&mut self, choice: MenuTool, cx: &mut WindowCx) {
        self.menu_choice = Some(Box::new((Instant::now(), choice)));
        if cx.is_window_active() {
            self.finish_menu(true, cx);
        }
    }

    fn finish_menu(&mut self, active: bool, cx: &mut WindowCx) {
        let Some(pending) = self.menu_choice.take() else { return };
        if active {
            cx.after_flush(move |cx| {
                let (when, choice) = *pending;
                // A later visit to this window cannot approve a command.
                if when.elapsed() <= Duration::from_millis(500) && cx.is_window_active() {
                    cx.update_main_view(|w: &mut Window, cx| match choice {
                        MenuTool::Terminal(target) => target.invoke(w, cx),
                        MenuTool::Personal(request) => request.ask(w, cx),
                    });
                }
            });
        }
    }

    pub(crate) fn active(&mut self, active: bool, cx: &mut WindowCx) {
        self.mixed.active(active, cx);
        self.finish_menu(active, cx);
        if let Some(Session::Workspace(p)) = &mut self.session {
            if !active {
                p.remember_layout(cx);
            }
            p.active().active(active, cx);
        }
        if !active && let Some(Session::RemoteDisplay(p)) = &self.session {
            p.update(cx, olo_remote_display::RemoteDisplay::release_input);
        }
        if let Some(Session::Terminal(p)) = &self.session {
            p.active(active, cx);
        }
        if let Some(Session::Files(p)) = &self.session {
            p.update(cx, |p, cx| p.window_activated(active, cx))
        }
    }

    pub(crate) fn shown(&self, shown: bool, cx: &mut WindowCx) {
        self.mixed.shown(shown, cx);
        if let Some(Session::Workspace(p)) = &self.session {
            p.active().shown(shown, cx);
        }
        if let Some(Session::RemoteDisplay(p)) = &self.session {
            p.update(cx, |p, cx| p.window_shown(shown, cx));
        }
    }

    // Keep secondary documents with their own permissions and buffers
    // when the main tab group loses or regains access.
    pub(crate) fn swap_siblings(&mut self, other: &mut Self) {
        std::mem::swap(&mut self.mixed, &mut other.mixed);
    }

    pub(crate) fn suspend(&mut self, cx: &mut WindowCx) -> bool {
        let suspended = self.mixed.suspend(cx);
        if let Some(Session::Terminal(pane)) = &self.session {
            pane.retire_vault(cx);
        }
        if matches!(self.session, Some(Session::RemoteDisplay(_))) {
            self.remove_display(cx);
        }
        if matches!(self.session, Some(Session::Activity(_) | Session::Files(_) | Session::Disk(_) | Session::Capture(_))) {
            if let Some(Session::Files(p)) = &self.session {
                p.update(cx, |p, cx| p.window_closing(cx));
            }
            self.binding = None;
            self.session = None;
            self.service_target = None;
        }
        let Some(Session::Workspace(p)) = &self.session else { return suspended };
        olo_kit::menu::put_away(cx);
        p.active().suspend(cx);
        true
    }

    pub(crate) fn close_requested(&mut self, visible: bool, cx: &mut Cx<Window>) -> bool {
        // A pending Save or Discard for one tab requests close again
        // through the window. Other editors are staying open.
        if let Some(Session::Workspace(p)) = &mut self.session
            && p.closing_tab()
        {
            return p.close_requested(visible, cx);
        }
        if !self.mixed.close_requested(cx) {
            return false;
        }
        match &mut self.session {
            Some(Session::Workspace(p)) => p.close_requested(visible, cx),
            _ => true,
        }
    }

    pub(crate) fn session_blocked(&self, cx: &WindowCx) -> bool {
        self.mixed.blocked(cx) || matches!(&self.session, Some(Session::Workspace(p)) if p.session_blocked(cx))
    }

    pub(crate) fn remove_display(&mut self, cx: &mut WindowCx) {
        if let Some(Session::Workspace(p)) = &mut self.session {
            self.binding = None;
            p.close(cx);
            self.session = None;
        }
        if let Some(Session::RemoteDisplay(p)) = &self.session {
            p.update(cx, olo_remote_display::RemoteDisplay::release_input);
            self.binding = None;
            self.session = None;
            olo_kit::menu::chord_context(cx, Some(0), 0.);
        }
    }

    pub(crate) fn close(&mut self, cx: &mut WindowCx) {
        self.mixed.close(cx);
        self.remove_display(cx);
        if let Some(Session::Terminal(p)) = &self.session {
            p.close(cx);
        }
        if let Some(Session::Files(p)) = &self.session {
            p.update(cx, |p, cx| p.window_closing(cx))
        }
    }

    // A personal app hosts Screenshot alongside its other models.
    // Only scan the fields and queue when a capture session is mounted.
    pub(crate) fn pending_form(&self, pending: impl FnOnce() -> bool, cx: &mut WindowCx) {
        let capture = match &self.session {
            Some(Session::Capture(parts)) => Some(parts),
            _ => self.mixed.capture(),
        };
        if let Some(parts) = capture {
            let pending = pending();
            parts.session.update(cx, |s, cx| s.pending_form(pending, cx));
        }
    }

    pub(crate) fn prepare_upgrade(&self, cx: &mut WindowCx) {
        self.mixed.prepare_upgrade(cx);
        if let Some(Session::Workspace(p)) = &self.session {
            p.prepare_upgrade(cx);
        }
        if let Some(Session::Terminal(p)) = &self.session {
            p.prepare_upgrade(cx);
        }
    }

    pub(crate) fn takes_drops(&self) -> bool {
        matches!(self.session, Some(Session::Files(_) | Session::Terminal(_)))
    }

    pub(crate) fn drop_over(&self, offer: Option<&DropOffer>, at: Point<Pixels>, cx: &mut WindowCx) -> Option<DropAccept> {
        match &self.session {
            Some(Session::Files(p)) => p.update(cx, |p, cx| p.drop_over(offer, at, cx)),
            Some(Session::Terminal(p)) => p.drop_over(offer, at, cx),
            _ => None,
        }
    }
    pub(crate) fn dropped(&self, files: Dropped, cx: &mut WindowCx) {
        if let Some(Session::Terminal(p)) = &self.session {
            return p.dropped(files, cx);
        }
        if let Some(Session::Files(p)) = &self.session {
            p.update(cx, |p, cx| {
                if p.takes_drops() {
                    p.dropped(files, cx);
                }
            })
        }
    }
}

#[cfg(test)]
mod tests;
