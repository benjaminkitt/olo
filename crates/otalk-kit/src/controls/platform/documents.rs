//! The installed app owns each document view. OTalk can change its
//! toolbar and select a tool. Only the child handles document commands.

use crate::{Foundation, bridge::Window, controls::Props as _};
use olo_kit::{Child, Cx, Element, Menu, View as _, WindowCx};
use otalk_lang::{
    bindings::Control,
    library::{MAX_CONTEXT_ITEMS, valid_context_label, workspace_choice, workspace_mode},
};
use otalk_runtime::{Node, View};
use serde_json::Value;
use std::sync::Arc;

// Keep one registration for the host, the checked control and its view.
macro_rules! workspaces {
    ($($kind:ident => $app:ident, $owner:literal),+ $(,)?) => {
        pub(super) enum Workspace {
            $($kind(Child<$app::Workspace>),)+
        }

        impl Foundation {
            pub(crate) fn workspace_profile(self) -> Option<&'static str> {
                match self {
                    $(Self::$kind => Some($owner),)+
                    _ => None,
                }
            }

            pub(crate) fn workspace(self) -> Option<&'static str> {
                match self {
                    $(Self::$kind => Some(Control::$kind.name()),)+
                    _ => None,
                }
            }
        }

        pub(crate) fn component(kind: &str) -> bool {
            matches!(kind, "DocumentModel" | $(stringify!($kind))|+)
        }

        impl Workspace {
            pub(super) fn profile(&self) -> &'static str {
                match self {
                    $(Self::$kind(_) => $owner,)+
                }
            }

            pub(super) fn kind(&self) -> &'static str {
                match self {
                    $(Self::$kind(_) => Control::$kind.name(),)+
                }
            }

            pub(super) fn mount(host: Foundation, binding: Binding, saved: Option<&Value>, cx: &mut Cx<Window>) -> Self {
                let request = binding.clone();
                let workspace = match host {
                    $(Foundation::$kind => Self::$kind(attach(
                        Control::$kind.name(), binding, saved, cx,
                        $app::Workspace::new, $app::Workspace::restore,
                    )),)+
                    _ => unreachable!(),
                };
                if let Self::DatabaseBrowser(pane) = &workspace {
                    pane.update(cx, |db, _| db.set_app_login(move |cx| {
                        cx.update_main_view(|window: &mut Window, _| window.database_login(&request)).flatten()
                    }));
                }
                workspace
            }
        }
    };
}

workspaces! {
    VectorCanvas => olo_draw, "olo.draw",
    WaveEditor => olo_sound_recorder, "olo.sound-recorder",
    SheetEditor => olo_tables, "olo.tables",
    ComparisonView => olo_compare, "olo.compare",
    DatabaseBrowser => olo_databases, "olo.databases",
    FontBrowser => olo_font_book, "olo.font-book",
    PaintCanvas => olo_paint, "olo.paint",
}

impl Foundation {
    pub(crate) fn native_keyboard(self) -> bool {
        self == Self::RemoteDisplay || self.workspace().is_some()
    }
}

// Commands and WindowStyle have no box. Only a plain, visible container
// can own the editor. Neither a wrapper nor a sibling may cover it.
pub(super) fn slot<'a>(view: &'a View, kind: &str) -> Option<&'a Node> {
    let (mut root, mut style, mut commands) = (None, false, false);
    for n in &view.nodes {
        match n.kind.as_str() {
            "WindowStyle"
                if !style && n.children.is_empty() && n.callbacks.is_empty() && n.props.keys().all(|p| matches!(p.as_str(), "accent" | "menu_highlight" | "active_border" | "focus_ring")) =>
            {
                style = true
            }
            "Commands" if !commands && safe_menu(n) => commands = true,
            "Commands" | "WindowStyle" => return None,
            _ if root.is_none() => root = Some(n),
            _ => return None,
        }
    }
    let root = root?;
    // A personal layer may put another model beside the installed one.
    // The primary retains its stable id, file queue and tab selection.
    // The worker validates every model and all ancestors before publish.
    if let Some(id) = super::models::primary_id(kind)
        && let Some(slot) = view.walk().find(|n| n.key == id && n.kind == "DocumentModel" && !n.flag("away"))
    {
        return (otalk_lang::library::document_kind(slot.string("provider")) == Some(kind)
            && slot.callbacks.len() == 1
            && slot.callbacks.contains_key("change")
            && workspace_mode(kind, slot.string("mode")))
        .then_some(slot);
    }
    let slot = match root.kind.as_str() {
        "Panel" if container(root, &[]) => {
            let [slot] = below_toolbar(root)? else { return None };
            slot
        }
        "Workspace" if container(root, &["balance"]) => {
            let document = match below_toolbar(root)? {
                [document] => document,
                [document, side] if inspector(side) => document,
                _ => return None,
            };
            if document.kind != "Pane" || document.string("kind") != "document" || !container(document, &["kind", "active"]) {
                return None;
            }
            let [slot] = document.children.as_slice() else { return None };
            slot
        }
        _ => root,
    };
    let same = if slot.kind == "DocumentModel" {
        otalk_lang::library::document_kind(slot.string("provider")) == Some(kind) && plain(slot, &["mode", "provider", "grow", "gap"])
    } else {
        slot.kind == kind && plain(slot, &["mode"]) && slot.children.is_empty()
    };
    (same && slot.callbacks.len() == 1 && slot.callbacks.contains_key("change") && workspace_mode(kind, slot.string("mode"))).then_some(slot)
}

fn plain(n: &Node, extra: &[&str]) -> bool {
    !n.flag("away")
        && !n.flag("hidden")
        && !n.flag("disabled")
        && n.props.keys().all(|k| matches!(k.as_str(), "id" | "name" | "value" | "density" | "away" | "hidden" | "disabled") || extra.contains(&k.as_str()))
}

fn container(n: &Node, extra: &[&str]) -> bool {
    plain(n, extra) && n.callbacks.is_empty()
}

fn below_toolbar(root: &Node) -> Option<&[Node]> {
    match root.children.as_slice() {
        [bar, rest @ ..] if bar.kind == "Toolbar" => (container(bar, &[]) && bar.children.iter().all(tool)).then_some(rest),
        rest => Some(rest),
    }
}

fn safe_menu(n: &Node) -> bool {
    if !container(n, &["label"]) || !valid_context_label(n.menu_caption()) || !(1..=MAX_CONTEXT_ITEMS).contains(&n.children.len()) {
        return false;
    }
    let mut separator = true;
    for item in &n.children {
        if !item.children.is_empty() {
            return false;
        }
        match item.kind.as_str() {
            "Line" if !separator && container(item, &[]) => separator = true,
            "Button"
                if valid_context_label(item.menu_caption()) && !item.flag("hidden") && !item.flag("away")
                && item.props.keys().all(|p|matches!(p.as_str(),"id"|"label"|"name"|"kind"|"short"|"selected"|"disabled"|"tip"|"hidden"|"away"))
                // The runtime removes every callback from a disabled
                // item. A mode-specific command may stay on the menu.
                && (if item.flag("disabled") { item.callbacks.is_empty() }
                    else { item.callbacks.len()==1 && item.callbacks.contains_key("press") }) =>
            {
                separator = false
            }
            _ => return false,
        }
    }
    !separator
}

fn inspector(n: &Node) -> bool {
    // The runtime marks the inspector and all its controls away in a
    // narrow window. Its callbacks return with the next wide view.
    n.kind == "Pane"
        && n.string("kind") == "inspector"
        && valid_context_label(n.string("name"))
        && n.callbacks.is_empty()
        && !n.flag("hidden")
        && !n.flag("disabled")
        && n.props.keys().all(|p| matches!(p.as_str(), "id" | "name" | "kind" | "active" | "away" | "hidden" | "disabled"))
        && n.children.iter().all(|child| tool(child) || (matches!(child.kind.as_str(), "Slider" | "Line" | "Help") && ordinary(child)))
}

fn tool(n: &Node) -> bool {
    matches!(n.kind.as_str(), "Choices" | "Check" | "Switch" | "Button" | "Text" | "Space" | "Icon") && ordinary(n)
}

fn ordinary(n: &Node) -> bool {
    n.children.is_empty()
        && !n.props.keys().any(|k| {
            k.ends_with("height") || k.ends_with("width") || k.starts_with("pad") || k.starts_with("margin") || matches!(k.as_str(), "drag" | "context" | "size" | "lines" | "grow" | "shrink")
        })
        && n.callbacks.keys().all(|name| matches!(name.as_str(), "change" | "press" | "double_press"))
}

// The largest handoff is a layered bitmap. Count string storage and
// container entries without encoding another copy on the window looper.
fn bounded(kind: &str, state: &Value) -> bool {
    fn visit(value: &Value, left: &mut usize, depth: usize) -> Option<()> {
        *left = left.checked_sub(24)?;
        let next = depth.checked_sub(1)?;
        match value {
            Value::String(text) => *left = left.checked_sub(text.len())?,
            Value::Array(items) => {
                for item in items {
                    visit(item, left, next)?;
                }
            }
            Value::Object(items) => {
                for (key, item) in items {
                    *left = left.checked_sub(key.len())?;
                    visit(item, left, next)?;
                }
            }
            _ => {}
        }
        Some(())
    }
    let mut bytes = if kind == "FontBrowser" { 8 * 1024 * 1024 } else { 64 * 1024 * 1024 };
    visit(state, &mut bytes, 32).is_some()
}

#[derive(Clone)]
pub(crate) enum Binding {
    Tab(std::sync::Weak<()>),
    Model(String, std::rc::Weak<std::cell::RefCell<Option<Arc<()>>>>),
}

fn attach<V: olo_kit::View>(kind: &'static str, binding: Binding, saved: Option<&Value>, cx: &mut Cx<Window>, new: fn(&mut Cx<V>) -> V, restore: fn(&mut V, &Value, &mut Cx<V>)) -> Child<V> {
    let pane = cx.new_view(new);
    let live = match &binding {
        Binding::Tab(token) => Some(token.clone()),
        _ => None,
    };
    cx.subscribe(&pane, move |w, choice: &String, cx| {
        if !workspace_choice(kind, choice) {
            return;
        }
        match &binding {
            Binding::Tab(token) => {
                if let Some(binding) = token.upgrade()
                    && let Some(active) = w.controls.platform.tabs_mut().and_then(|tabs| tabs.choice(&binding, choice))
                {
                    w.native_event(choice, active, cx);
                }
            }
            Binding::Model(key, lease) => {
                if let Some(lease) = lease.upgrade()
                    && let Some(token) = lease.borrow().as_ref().map(Arc::downgrade)
                {
                    w.model_event(key, kind, choice, token, cx);
                }
            }
        }
    });
    if let Some(state) = saved.and_then(|s| s.get(kind)).filter(|s| bounded(kind, s)) {
        pane.update(cx, |v, cx| restore(v, state, cx));
    }
    // A restored text field or the sheet's grid can claim focus while the
    // first body is being laid out. Give that choice precedence over Tab order.
    let target = pane.downgrade();
    let Some(live) = live else { return pane };
    cx.after_flush(move |cx| {
        cx.update_main_view(|w: &mut Window, cx| {
            if w.controls.platform.tabs().is_some_and(|tabs| tabs.selected(&live)) && !target.is_focused(cx) {
                target.focus(cx);
            }
        });
    });
    pane
}

// Child<V> keeps the typed message and event channels of each kit view.
macro_rules! with_child {
    ($workspace:expr, $pane:ident => $op:expr) => {
        match $workspace {
            Workspace::VectorCanvas($pane) => $op,
            Workspace::WaveEditor($pane) => $op,
            Workspace::SheetEditor($pane) => $op,
            Workspace::ComparisonView($pane) => $op,
            Workspace::DatabaseBrowser($pane) => $op,
            Workspace::FontBrowser($pane) => $op,
            Workspace::PaintCanvas($pane) => $op,
        }
    };
}

impl Workspace {
    pub(super) fn is_focused(&self, cx: &WindowCx) -> bool {
        with_child!(self,pane=>pane.is_focused(cx))
    }

    pub(super) fn set_composition(&self, part: Option<Arc<olo_kit::parts::Part>>, cx: &mut WindowCx) {
        with_child!(self, pane=>pane.update(cx,|v,cx|v.set_composition(part,cx)));
    }

    pub(super) fn focus(&self, cx: &mut WindowCx) {
        // The first focusable item in a sheet is the address field. Its
        // private Undo must not replace the grid's Undo on every tab switch.
        if let Self::SheetEditor(pane) = self {
            pane.update(cx, olo_tables::Workspace::focus_document);
            return;
        }
        if let Self::PaintCanvas(pane) = self {
            pane.update(cx, olo_paint::Workspace::focus_document);
            return;
        }
        with_child!(self, pane => if !pane.is_focused(cx) {pane.focus(cx)})
    }

    pub(super) fn layout_preferences(&self, cx: &WindowCx) -> Value {
        with_child!(self,pane=>pane.read(cx).layout_preferences())
    }

    pub(super) fn restore_layout_preferences(&self, state: &Value, cx: &mut WindowCx) {
        with_child!(self,pane=>pane.update(cx,|v,cx|v.restore_layout_preferences(state,cx)))
    }

    pub(super) fn document_paths(&self, cx: &WindowCx) -> Vec<std::path::PathBuf> {
        with_child!(self,pane=>pane.read(cx).document_paths())
    }

    pub(super) fn recovery_revision(&self, cx: &WindowCx) -> Option<u64> {
        with_child!(self,pane=>pane.read(cx).recovery_revision(cx))
    }

    pub(super) fn agent_revision(&self, cx: &WindowCx) -> u64 {
        // A changed selection can redirect an edit without dirtying
        // the document. Every editor identifies its current target.
        with_child!(self,pane=>pane.read(cx).agent_revision(cx))
    }

    pub(super) fn distraction_free(&self, enabled: bool, cx: &mut WindowCx) {
        with_child!(self,pane=>pane.update(cx,|v,cx|v.distraction_free(enabled,cx)))
    }

    pub(super) fn agent_document(&self, request: &Value, cx: &mut WindowCx) -> Result<Value, String> {
        with_child!(self,pane=>pane.update(cx,|v,cx|v.agent_document(request,cx)))
    }

    pub(super) fn recovery(&self, cx: &WindowCx) -> crate::native::Capture {
        // Recordings stream their audio into a private binary file.
        let capture = match self {
            Self::WaveEditor(p) => return p.read(cx).recovery(cx),
            Self::VectorCanvas(p) => p.read(cx).recovery(cx),
            Self::SheetEditor(p) => p.read(cx).recovery(cx),
            Self::ComparisonView(p) => p.read(cx).recovery(cx),
            Self::DatabaseBrowser(p) => p.read(cx).recovery(cx),
            Self::FontBrowser(p) => p.read(cx).recovery(cx),
            Self::PaintCanvas(p) => p.read(cx).recovery(cx),
        };
        Box::new(move |_, _| capture())
    }

    pub(super) fn recover(&self, state: &Value, folder: &std::path::Path, cx: &mut WindowCx) -> bool {
        match self {
            Self::WaveEditor(p) => p.update(cx, |v, cx| v.recover(state, folder, cx)),
            Self::VectorCanvas(p) => p.update(cx, |v, cx| v.recover(state, cx)),
            Self::SheetEditor(p) => p.update(cx, |v, cx| v.recover(state, cx)),
            Self::ComparisonView(p) => p.update(cx, |v, cx| v.recover(state, cx)),
            Self::DatabaseBrowser(p) => p.update(cx, |v, cx| v.recover(state, cx)),
            Self::FontBrowser(p) => p.update(cx, |v, cx| v.recover(state, cx)),
            Self::PaintCanvas(p) => p.update(cx, |v, cx| v.recover(state, cx)),
        }
    }

    pub(super) fn element(&self) -> Element {
        with_child!(self, pane => pane.element())
    }

    pub(super) fn configure(&self, mode: &str, cx: &mut WindowCx) {
        with_child!(self, pane => pane.update(cx, |v, cx| v.configure(mode, cx)))
    }

    pub(super) fn open_files(&self, files: Vec<std::path::PathBuf>, cx: &mut WindowCx) {
        with_child!(self, pane => pane.update(cx, |v, cx| v.open_files(files, cx)))
    }

    pub(super) fn menus(&self, cx: &WindowCx) -> Vec<Menu> {
        with_child!(self, pane => pane.read(cx).menus(cx))
    }

    pub(super) fn command(&self, cmd: &str, cx: &mut WindowCx) -> bool {
        with_child!(self, pane => pane.update(cx, |v, cx| v.command(cmd, cx)))
    }

    pub(super) fn active(&self, active: bool, cx: &mut WindowCx) {
        with_child!(self, pane => pane.update(cx, |v, cx| v.window_activated(active, cx)))
    }

    pub(super) fn shown(&self, shown: bool, cx: &mut WindowCx) {
        with_child!(self, pane => pane.update(cx, |v, cx| v.window_shown(shown, cx)))
    }

    pub(super) fn suspend(&self, cx: &mut WindowCx) {
        if let Self::WaveEditor(pane) = self {
            pane.update(cx, olo_sound_recorder::Workspace::suspend);
        }
        self.active(false, cx);
        self.shown(false, cx);
    }

    pub(super) fn close_requested(&self, cx: &mut WindowCx) -> bool {
        with_child!(self, pane => pane.update(cx, |v, cx| v.close_requested(cx)))
    }

    pub(super) fn session_blocked(&self, cx: &WindowCx) -> bool {
        with_child!(self,pane=>pane.read(cx).session_blocked(cx))
    }

    pub(super) fn close(&self, cx: &mut WindowCx) {
        with_child!(self, pane => pane.update(cx, |v, cx| v.window_closing(cx)))
    }

    pub(super) fn prepare_upgrade(&self, cx: &mut WindowCx) {
        if let Self::WaveEditor(pane) = self {
            pane.update(cx, olo_sound_recorder::Workspace::prepare_upgrade);
        }
    }

    pub(super) fn state(&self, cx: &WindowCx) -> Value {
        let state = with_child!(self, pane => pane.read(cx).snapshot(cx));
        if !bounded(self.kind(), &state) {
            return Value::Null;
        }
        Value::Object([(self.kind().to_owned(), state)].into_iter().collect())
    }
}
