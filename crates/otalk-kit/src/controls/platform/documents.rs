//! The installed app owns one document view. OTalk can change its
//! toolbar and select a tool. Only the child handles document commands.

use super::Platform;
use crate::{Foundation, bridge::Window, controls::Props as _};
use olo_kit::{Child, Cx, Element, Menu, View as _, WindowCx};
use otalk_lang::{
    bindings::Control,
    library::{workspace_choice, workspace_mode},
};
use otalk_runtime::{Node, View};
use serde_json::Value;
use std::sync::Arc;

// Keep one registration for the host, the checked control and its view.
macro_rules! workspaces {
    ($($kind:ident => $app:ident),+ $(,)?) => {
        pub(super) enum Workspace {
            $($kind(Child<$app::Workspace>),)+
        }

        impl Foundation {
            pub(crate) fn workspace(self) -> Option<&'static str> {
                match self {
                    $(Self::$kind => Some(Control::$kind.name()),)+
                    _ => None,
                }
            }
        }

        pub(crate) fn component(kind: &str) -> bool {
            matches!(kind, $(stringify!($kind))|+)
        }

        impl Workspace {
            pub(super) fn kind(&self) -> &'static str {
                match self {
                    $(Self::$kind(_) => Control::$kind.name(),)+
                }
            }

            pub(super) fn mount(host: Foundation, binding: &Arc<()>, saved: Option<&Value>, cx: &mut Cx<Window>) -> Self {
                match host {
                    $(Foundation::$kind => Self::$kind(attach(
                        Control::$kind.name(), binding, saved, cx,
                        $app::Workspace::new, $app::Workspace::restore,
                    )),)+
                    _ => unreachable!(),
                }
            }
        }
    };
}

workspaces! {
    VectorCanvas => olo_draw,
    WaveEditor => olo_sound_recorder,
    SheetEditor => olo_tables,
    ComparisonView => olo_compare,
    DatabaseBrowser => olo_databases,
    FontBrowser => olo_font_book,
    PaintCanvas => olo_paint,
}

impl Foundation {
    pub(crate) fn native_keyboard(self) -> bool {
        self == Self::RemoteDisplay || self.workspace().is_some()
    }
}

// Neither a wrapping button nor a second slot may intercept a press.
// Keep the workspace in normal flow with its full share of the panel.
pub(super) fn slot<'a>(view: &'a View, kind: &str) -> Option<&'a Node> {
    let [root] = view.nodes.as_slice() else { return None };
    let plain = |n: &Node| {
        !n.flag("away") && !n.flag("hidden") && !n.flag("disabled") && n.props.keys().all(|k| matches!(k.as_str(), "mode" | "id" | "name" | "value" | "density" | "away" | "hidden" | "disabled"))
    };
    let slot = if root.kind == "Panel" {
        if !plain(root) || !root.callbacks.is_empty() {
            return None;
        }
        match root.children.as_slice() {
            [slot] => slot,
            [bar, slot] if bar.kind == "Toolbar" && plain(bar) && bar.callbacks.is_empty() && bar.children.iter().all(tool) => slot,
            _ => return None,
        }
    } else {
        root
    };
    (slot.kind == kind && plain(slot) && slot.children.is_empty() && slot.callbacks.len() == 1 && slot.callbacks.contains_key("change") && workspace_mode(kind, slot.string("mode"))).then_some(slot)
}

fn tool(n: &Node) -> bool {
    matches!(n.kind.as_str(), "Choices" | "Check" | "Switch" | "Button" | "Text" | "Space" | "Icon")
        && n.children.is_empty()
        && !n.props.keys().any(|k| k.ends_with("height") || k.ends_with("width") || k.starts_with("pad") || k.starts_with("margin") || matches!(k.as_str(), "drag" | "context" | "size" | "lines"))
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
    let mut bytes = match kind {
        "PaintCanvas" => 64 * 1024 * 1024,
        "SheetEditor" => 24 * 1024 * 1024,
        "VectorCanvas" => 8 * 1024 * 1024,
        _ => 1024 * 1024,
    };
    visit(state, &mut bytes, 32).is_some()
}

fn attach<V: olo_kit::View>(kind: &'static str, binding: &Arc<()>, saved: Option<&Value>, cx: &mut Cx<Window>, new: fn(&mut Cx<V>) -> V, restore: fn(&mut V, &Value, &mut Cx<V>)) -> Child<V> {
    let pane = cx.new_view(new);
    let lease = Arc::downgrade(binding);
    cx.subscribe(&pane, move |w, choice: &String, cx| {
        if workspace_choice(kind, choice)
            && let Some(binding) = lease.upgrade()
        {
            Platform::forward(w, &binding, choice, cx);
        }
    });
    if let Some(state) = saved.and_then(|s| s.get(kind)).filter(|s| bounded(kind, s)) {
        pane.update(cx, |v, cx| restore(v, state, cx));
    }
    // A restored text field or the sheet's grid can claim focus while the
    // first body is being laid out. Give that choice precedence over Tab order.
    let target = pane.downgrade();
    let live = Arc::downgrade(binding);
    cx.after_flush(move |cx| {
        if live.upgrade().is_some() && !target.is_focused(cx) {
            target.focus(cx);
        }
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
        match self {
            Self::ComparisonView(_) => false,
            Self::VectorCanvas(p) => p.read(cx).session_blocked(cx),
            Self::WaveEditor(p) => p.read(cx).session_blocked(cx),
            Self::SheetEditor(p) => p.read(cx).session_blocked(cx),
            Self::DatabaseBrowser(p) => p.read(cx).session_blocked(cx),
            Self::FontBrowser(p) => p.read(cx).session_blocked(cx),
            Self::PaintCanvas(p) => p.read(cx).session_blocked(cx),
        }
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
