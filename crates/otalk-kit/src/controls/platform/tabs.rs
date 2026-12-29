//! Each tab owns a live editor. Only the selected one appears in the
//! checked slot, handles commands or supplies a choice to its toolbar.

use super::documents::{Binding, Workspace};
use crate::{Foundation, bridge::Window};
use olo_kit::{
    Cx, Element, Menu, MenuItem, ParentElement as _, Styled as _, WindowCx, div,
    files::display_basename,
    menu, px, tr,
    widgets::{STRIP_HEIGHT, StripAction, StripTab, TabStrip},
};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

mod backup;
pub(crate) use backup::Reply;

const MAX_TABS: usize = 32;

fn identity() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

struct Tab {
    id: u64,
    binding: Arc<()>,
    editor: Workspace,
    layout: Value,
    mode: String,
    paths: Vec<PathBuf>,
    recovered: Option<String>,
    changed: Option<u64>,
    copy: backup::Copy,
}

impl Tab {
    fn new(host: Foundation, mode: &str, saved: Option<&Value>, layout: Option<&Value>, cx: &mut Cx<Window>) -> Self {
        let binding = Arc::new(());
        let editor = Workspace::mount(host, Binding::Tab(Arc::downgrade(&binding)), saved, cx);
        if saved.is_none_or(|s| s.get(editor.kind()).is_none())
            && let Some(layout) = layout
        {
            editor.restore_layout_preferences(layout, cx);
        }
        editor.configure(mode, cx);
        let layout = editor.layout_preferences(cx);
        let recovered = saved.and_then(|s| s.get("recovered")?.as_str()).filter(|s| s.len() <= 1024 && !s.contains(char::is_control)).map(str::to_owned);
        Self { id: identity(), binding, editor, layout, mode: mode.into(), paths: Vec::new(), recovered, changed: None, copy: backup::Copy::new(saved) }
    }

    fn basename(&self) -> String {
        if self.paths.is_empty() {
            self.recovered.clone().unwrap_or_else(|| tr!("Untitled").to_owned())
        } else {
            self.paths.iter().map(|p| display_basename(p.file_name().unwrap_or(p.as_os_str()))).collect::<Vec<_>>().join(" · ")
        }
    }

    fn label(&self) -> String {
        let name = if let Some(source) = &self.recovered { tr!("Recovered copy of “{}”", source) } else { self.basename() };
        if self.changed.is_some() { format!("• {name}") } else { name }
    }

    fn state(&self, cx: &WindowCx) -> Value {
        let mut state = self.editor.state(cx);
        state["mode"] = Value::String(self.mode.clone());
        state["copy"] = Value::String(self.copy.key().to_owned());
        if let Some(name) = &self.recovered {
            state["recovered"] = Value::String(name.clone());
        }
        state
    }
}

// Remember a tab's answer only while closing this window and only for
// the edit it covered. A cancelled question forgets every answer.
enum Closing {
    Tab { return_to: Option<u64> },
    Window { pending: usize, approved: Vec<(u64, Option<u64>)> },
}

pub(crate) struct Tabs {
    host: Foundation,
    pages: Vec<Tab>,
    selected: usize,
    focus_mode: bool,
    closing: Option<Closing>,
    current: Arc<()>,
    selection_turn: u64,
    composition: Option<Arc<olo_kit::parts::Part>>,
    backup: backup::Backup,
}

impl Tabs {
    pub(super) fn mount(host: Foundation, mode: &str, saved: Option<&Value>, layout: Option<&Value>, cx: &mut Cx<Window>) -> Self {
        let extra = saved.and_then(|s| s.get("tabs")).and_then(Value::as_array).filter(|v| v.len() < MAX_TABS);
        let selected = saved.and_then(|s| s.get("selected")?.as_u64()).unwrap_or(0).min(extra.map_or(0, Vec::len) as u64) as usize;
        let focus_mode = saved.is_some_and(|s| s.get("focusMode").and_then(Value::as_bool) == Some(true));
        let kind = host.workspace().expect("a native editor");
        let mut pages = Vec::new();
        for state in extra.into_iter().flatten() {
            let tab_mode = state.get("mode").and_then(Value::as_str).filter(|m| otalk_lang::library::workspace_mode(kind, m)).unwrap_or(mode);
            let tab = Tab::new(host, tab_mode, Some(state), layout, cx);
            tab.editor.shown(false, cx);
            tab.editor.active(false, cx);
            pages.push(tab);
        }
        let current = Tab::new(host, mode, saved, layout, cx);
        if focus_mode {
            current.editor.distraction_free(true, cx);
        }
        pages.insert(selected, current);
        Self { host, pages, selected, focus_mode, closing: None, current: Arc::new(()), selection_turn: 0, composition: None, backup: Default::default() }
    }

    pub(super) fn state(&self, cx: &WindowCx) -> Value {
        let mut state = self.pages[self.selected].state(cx);
        state["selected"] = json!(self.selected);
        state["focusMode"] = json!(self.focus_mode);
        state["tabs"] = Value::Array(self.pages.iter().enumerate().filter(|(i, _)| *i != self.selected).map(|(_, tab)| tab.state(cx)).collect());
        state
    }

    pub(super) fn prepare_upgrade(&self, cx: &mut WindowCx) {
        for tab in &self.pages {
            tab.editor.prepare_upgrade(cx);
        }
    }

    pub(super) fn close(&mut self, cx: &mut WindowCx) {
        for tab in &mut self.pages {
            tab.editor.close(cx);
            // Window::close retires copies after a successful close vote
            // and toolbar write. A lost surface alone gives no consent.
            tab.copy.release();
        }
    }

    pub(crate) fn session_blocked(&self, cx: &WindowCx) -> bool {
        self.closing.is_some() || self.pages.iter().any(|p| p.editor.session_blocked(cx))
    }

    pub(super) fn active(&self) -> &Workspace {
        &self.pages[self.selected].editor
    }

    pub(super) fn selected(&self, lease: &Weak<()>) -> bool {
        lease.ptr_eq(&Arc::downgrade(&self.pages[self.selected].binding))
    }

    pub(crate) fn identity(&self) -> Option<u64> {
        self.closing.is_none().then(|| self.pages[self.selected].id)
    }

    pub(crate) fn target(&self, cx: &WindowCx) -> Option<(usize, u64, Weak<()>)> {
        let page = &self.pages[self.selected];
        if self.closing.is_some() || self.backup.reviewing || page.paths != page.editor.document_paths(cx) {
            return None;
        }
        Some((self.selected + 1, page.editor.agent_revision(cx), Arc::downgrade(&self.current)))
    }

    pub(crate) fn focused(&self) -> bool {
        self.focus_mode
    }

    pub(crate) fn element(&self) -> Element {
        self.active().element()
    }

    pub(crate) fn agent_document(&self, request: &Value, cx: &mut WindowCx) -> Result<Value, String> {
        self.active().agent_document(request, cx)
    }

    pub(crate) fn sent_choice(&mut self, serial: u64) {
        self.selection_turn = serial;
    }

    pub(super) fn composition(&mut self, tree: Option<&Arc<olo_kit::parts::Part>>, serial: u64, cx: &mut WindowCx) {
        if serial < self.selection_turn || self.composition.as_ref() == tree {
            return;
        }
        self.composition = tree.cloned();
        self.active().set_composition(self.composition.clone(), cx);
    }

    pub(super) fn configure(&mut self, mode: &str, serial: u64, cx: &mut WindowCx) {
        // A toolbar turn already running for the last tab can still finish.
        // Its choice must never clear the selected comparison or change tools.
        if serial < self.selection_turn {
            return;
        }
        let page = &mut self.pages[self.selected];
        if page.mode != mode {
            mode.clone_into(&mut page.mode);
            page.editor.configure(mode, cx);
        }
    }

    pub(super) fn choice(&mut self, binding: &Arc<()>, choice: &str) -> Option<Weak<()>> {
        let i = self.pages.iter().position(|p| Arc::ptr_eq(&p.binding, binding))?;
        let tab = &mut self.pages[i];
        let suffix = tab.mode.find([':', '/']).map_or("", |n| &tab.mode[n..]);
        let mode = format!("{choice}{suffix}");
        if otalk_lang::library::workspace_mode(tab.editor.kind(), &mode) {
            tab.mode = mode;
        } else if self.host == Foundation::WaveEditor {
            let scale = tab.mode.split(':').next().unwrap_or("linear");
            let mode = format!("{scale}:{choice}");
            if otalk_lang::library::workspace_mode(tab.editor.kind(), &mode) {
                tab.mode = mode;
            }
        }
        (i == self.selected).then(|| Arc::downgrade(&self.current))
    }

    // Invalidate a queued callback each time the selected document changes,
    // even when another switch puts the original tab back in front.
    fn show(&mut self, cx: &mut Cx<Window>) {
        self.current = Arc::new(());
        self.selection_turn = u64::MAX;
        let token = Arc::downgrade(&self.current);
        let page = &self.pages[self.selected];
        page.editor.set_composition(self.composition.clone(), cx);
        page.editor.distraction_free(self.focus_mode, cx);
        page.editor.shown(cx.is_window_shown(), cx);
        page.editor.active(cx.is_window_active(), cx);
        let binding = Arc::downgrade(&page.binding);
        cx.after_flush(move |cx| {
            if token.upgrade().is_none() {
                return;
            }
            cx.update_main_view(|w: &mut Window, cx| {
                let Some(tabs) = w.controls.platform.tabs() else { return };
                let page = &tabs.pages[tabs.selected];
                if !binding.ptr_eq(&Arc::downgrade(&page.binding)) {
                    return;
                }
                page.editor.focus(cx);
                let kind = page.editor.kind();
                let mode = page.mode.clone();
                for choice in mode.split([':', '/']).filter(|s| otalk_lang::library::workspace_choice(kind, s)) {
                    w.native_event(choice, token.clone(), cx);
                }
            });
        });
        cx.invalidate();
    }

    fn select(&mut self, index: usize, cx: &mut Cx<Window>) {
        if index < self.pages.len() && self.selected != index {
            self.remember_layout(cx);
            self.active().suspend(cx);
            self.selected = index;
            self.show(cx);
        }
    }

    fn add(&mut self, paths: Vec<PathBuf>, cx: &mut Cx<Window>) -> bool {
        if self.pages.len() >= MAX_TABS || self.closing.is_some() {
            return false;
        }
        self.remember_layout(cx);
        self.active().suspend(cx);
        let current = &self.pages[self.selected];
        let tab = Tab::new(self.host, &current.mode, None, Some(&current.layout), cx);
        if !paths.is_empty() {
            tab.editor.open_files(paths, cx);
        }
        self.selected = self.pages.len();
        self.pages.push(tab);
        self.show(cx);
        true
    }

    pub(crate) fn dropped(&mut self, paths: &[PathBuf], count: usize, cx: &mut Cx<Window>) -> bool {
        if self.pages.len() + paths.len().div_ceil(count) > MAX_TABS || self.closing.is_some() {
            return false;
        }
        for batch in paths.chunks(count) {
            self.add(batch.to_vec(), cx);
        }
        true
    }

    fn close_tab(&mut self, index: usize, cx: &mut Cx<Window>) {
        if self.closing.is_some() || index >= self.pages.len() {
            return;
        }
        if self.pages.len() == 1 {
            cx.request_close();
            return;
        }
        let return_to = (index != self.selected).then(|| self.pages[self.selected].id);
        self.select(index, cx);
        self.closing = Some(Closing::Tab { return_to });
        self.close_requested(true, cx);
    }

    pub(super) fn closing_tab(&self) -> bool {
        matches!(self.closing, Some(Closing::Tab { .. }))
    }

    pub(super) fn close_requested(&mut self, visible: bool, cx: &mut Cx<Window>) -> bool {
        self.remember_layout(cx);
        let mut closing = self.closing.take().unwrap_or_else(|| Closing::Window { pending: self.selected, approved: Vec::new() });
        loop {
            let index = match &closing {
                Closing::Tab { .. } => self.selected,
                Closing::Window { pending, .. } => *pending,
            };
            if !self.pages[index].editor.close_requested(cx) {
                if cx.close_deferred() {
                    self.closing = Some(closing);
                }
                return false;
            }
            match &mut closing {
                Closing::Tab { return_to } => {
                    let mut tab = self.pages.remove(self.selected);
                    tab.editor.close(cx);
                    tab.copy.close();
                    self.selected = return_to.as_ref().and_then(|id| self.pages.iter().position(|p| p.id == *id)).unwrap_or_else(|| self.selected.min(self.pages.len() - 1));
                    self.show(cx);
                    return false;
                }
                Closing::Window { pending, approved } => {
                    let tab = &self.pages[index];
                    approved.push((tab.id, tab.editor.recovery_revision(cx)));
                    let Some(next) = self.pages.iter().position(|p| !approved.contains(&(p.id, p.editor.recovery_revision(cx)))) else { return true };
                    // A hidden editor can answer its own save question.
                    // Keep the visible tab and toolbar together until
                    // the person grants access again.
                    *pending = next;
                    if visible {
                        self.select(next, cx);
                    }
                }
            }
        }
    }

    fn action(&mut self, action: StripAction, cx: &mut Cx<Window>) {
        if self.closing.is_some() {
            return;
        }
        match action {
            StripAction::Select(index) => self.select(index, cx),
            StripAction::Close(index) => self.close_tab(index, cx),
            StripAction::New => {
                self.add(Vec::new(), cx);
            }
            StripAction::Move { from, to, .. } if from != to && from < self.pages.len() && to < self.pages.len() => {
                let id = self.pages[self.selected].id;
                let page = self.pages.remove(from);
                self.pages.insert(to, page);
                self.selected = self.pages.iter().position(|p| p.id == id).unwrap();
                cx.invalidate();
            }
            StripAction::Menu(index, at) if index < self.pages.len() => {
                let id = self.pages[index].id;
                let menu = Menu::new("Tab")
                    .item("New Tab", "new-tab")
                    .enabled(self.pages.len() < MAX_TABS)
                    .item("Close Tab", format!("document-close:{id}"))
                    .keyed_as("close")
                    .separator()
                    .item("Distraction-Free Mode", "distraction-free")
                    .keyed_as("distraction-free")
                    .checked(self.focus_mode);
                menu::context_menu(cx, menu, at, menu::on_command);
            }
            _ => {}
        }
    }

    pub(crate) fn strip(&self, cx: &Cx<Window>) -> Option<Element> {
        if self.focus_mode || self.pages.len() < 2 {
            return None;
        }
        let tabs = self.pages.iter().map(|t| StripTab { label: t.label().into(), status: t.changed.map(|_| tr!("Unsaved changes").into()), ..Default::default() }).collect();
        let mut strip = TabStrip::new("document-tabs", tabs, self.selected).with_overflow();
        if self.pages.len() == MAX_TABS {
            strip = strip.no_new_tab();
        }
        let strip = strip.on_action(cx.listener(|w: &mut Window, action, cx| {
            if w.component_view().is_some()
                && let Some(tabs) = w.controls.platform.tabs_mut()
            {
                tabs.action(*action, cx);
            }
        }));
        Some(div().flex_shrink_0().min_w_0().h(px(STRIP_HEIGHT)).child(strip))
    }

    pub(super) fn menus(&self, cx: &WindowCx) -> Vec<Menu> {
        let mut menus = self.active().menus(cx);
        if let Some(file) = menus.first_mut() {
            let insert = file.items.iter().position(|i| matches!(i, MenuItem::Action(a) if matches!(a.command.as_str(),"new"|"new-window"|"open"|"close"|"quit"))).unwrap_or(file.items.len());
            let mut items = Menu::new("").item("New Tab", "new-tab").key("t").enabled(self.pages.len() < MAX_TABS && self.closing.is_none());
            if file.find_action("new-window").is_none() {
                items = items.item("New Window", "new-window");
            }
            file.items.splice(insert..insert, items.items);
            self.backup.file_menu(file);
        }
        self.add_tab_commands(&mut menus, true);
        menus
    }

    // Close and tab navigation act on the window even when another
    // editor owns Save and Undo. Its own File items stay in place.
    pub(super) fn add_tab_commands(&self, menus: &mut Vec<Menu>, primary: bool) {
        let several = self.pages.len() > 1;
        if !primary && !several {
            return;
        }
        if several
            && let Some(file) = menus.iter_mut().find(|menu| menu.find_action("close").is_some())
            && let Some(index) = file.items.iter().position(|i| matches!(i,MenuItem::Action(a) if a.command=="close"))
        {
            let close = Menu::new("").item("Close Tab", "close").key("w").item("Close Window", "close-window").shift_key("w");
            file.items.splice(index..=index, close.items);
        }
        let mut window = Menu::new("Window").item("Previous Tab", "previous-tab").shift_key("tab").enabled(several).item("Next Tab", "next-tab").key("tab").enabled(several);
        if primary {
            window = window.separator().item("Distraction-Free Mode", "distraction-free").keyed_as("distraction-free").checked(self.focus_mode);
        }
        if several {
            window = window.separator();
            for (i, tab) in self.pages.iter().enumerate() {
                window = window.item(tab.label(), format!("document-select:{}", tab.id)).checked(i == self.selected);
            }
        }
        menus.push(window);
    }

    pub(crate) fn command(&mut self, command: &str, cx: &mut Cx<Window>) -> Option<bool> {
        match command {
            "new-tab" => return Some(self.add(Vec::new(), cx)),
            "close" | "close-tab" => self.close_tab(self.selected, cx),
            "close-window" => cx.request_close(),
            _ if self.closing.is_some() => return Some(false),
            "next-tab" => self.select((self.selected + 1) % self.pages.len(), cx),
            "previous-tab" => self.select((self.selected + self.pages.len() - 1) % self.pages.len(), cx),
            "distraction-free" => {
                self.focus_mode = !self.focus_mode;
                self.active().distraction_free(self.focus_mode, cx);
                cx.invalidate();
            }
            _ => {
                for (prefix, close) in [("document-select:", false), ("document-close:", true)] {
                    if let Some(id) = command.strip_prefix(prefix).and_then(|n| n.parse::<u64>().ok()) {
                        let i = self.pages.iter().position(|p| p.id == id)?;
                        if close {
                            self.close_tab(i, cx);
                        } else {
                            self.select(i, cx);
                        }
                        return Some(true);
                    }
                }
                return self.backup_command(command, cx);
            }
        }
        Some(true)
    }
}
