//! Rex workspaces share one protected vault per running profile. Only a
//! direct click or keyboard activation can create or raise this window.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

struct Slot {
    owner: WinId,
    current: Arc<AtomicBool>,
    window: WindowHandle<Panel>,
}

static OPEN: std::sync::Mutex<Option<Slot>> = std::sync::Mutex::new(None);

/// The host checks this again on its app thread before opening Review
/// Access. A request queued by a former window has no parent.
#[derive(Clone)]
pub struct ReviewOrigin {
    panel: WindowHandle<Panel>,
    current: Arc<AtomicBool>,
}

impl ReviewOrigin {
    pub fn parent(&self) -> Option<olo_kit::WindowId> {
        self.current.load(Ordering::Acquire).then_some(self.panel.id())
    }

    /// A second click in another workspace brings the open review
    /// forward, including when it has been minimized.
    pub fn attach<V: View>(&self, window: WindowHandle<V>) {
        self.panel.update(move |panel, _| {
            panel.raise_review = Some(Box::new(move || {
                if !window.is_open() {
                    return false;
                }
                windows::raise_panel(&window);
                true
            }));
        });
    }
}

pub(in crate::ui) fn configure(owner: WinId, layout: Option<&Layout>) {
    let mut slot = OPEN.lock().unwrap_or_else(|e| e.into_inner());
    let Some(open) = slot.as_ref().filter(|s| s.owner == owner) else { return };
    if let Some(layout) = layout {
        let layout = layout.clone();
        open.window.update(move |panel, cx| panel.surface.configure(&layout, cx));
    } else {
        // A detached terminal can outlive its OTalk installation. Revoke
        // pending actions before the other looper handles Close.
        open.current.store(false, Ordering::Release);
        let window = slot.take().unwrap().window;
        drop(slot);
        window.close();
    }
}

impl RexWindow {
    pub(in crate::ui) fn open_vault(&mut self, cx: &mut Cx<Self>) {
        if !permitted() || self.overlay.is_some() || self.presentation.pinned.is_some() || agent::invoking() || !cx.is_window_active() {
            return;
        }
        let Some(layout) = self.presentation.navigator.as_ref().and_then(|n| n.vault.clone()) else { return };
        olo_kit::tip::cancel(cx);
        let mut slot = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(open) = slot.as_ref().filter(|s| s.window.is_open() && s.current.load(Ordering::Acquire)) {
            let window = open.window.clone();
            drop(slot);
            window.update(|panel, cx| panel.raise(cx));
            return;
        }
        let owner = cx.view_handle();
        let current = Arc::new(AtomicBool::new(true));
        let token = current.clone();
        // The vault is independent of the tools that Rex can raise remotely.
        let options = WindowOptions::new("Secrets Vault", 820., 514.).min_size(350., 220.).floating().keep_frame("rex-secrets-vault");
        let window = olo_kit::open_window(options, move |cx| Panel::new(layout, owner, token, cx));
        *slot = Some(Slot { owner: self.id, current, window });
        drop(slot);
        cx.emit("vault:open".to_owned());
    }
}

struct Panel {
    surface: Surface,
    owner: WindowHandle<RexWindow>,
    current: Arc<AtomicBool>,
    raise_review: Option<Box<dyn Fn() -> bool>>,
}

impl Panel {
    fn new(layout: Layout, owner: WindowHandle<RexWindow>, current: Arc<AtomicBool>, cx: &mut Cx<Self>) -> Self {
        agent::protect(cx, true);
        let approval = Approval::Rex(current.clone());
        let pane = cx.new_view(move |cx| Vault::new(layout, vault::open(the_hub()), Some(approval), cx));
        cx.subscribe(&pane, |_: &mut Self, _: &Return, cx| cx.request_close());
        let surface = Surface { pane };
        surface.on_review(cx, |panel: &mut Self, cx| {
            if agent::invoking() || !cx.is_window_active() || !panel.current.load(Ordering::Acquire) {
                return;
            }
            let request = ReviewOrigin { panel: cx.view_handle(), current: panel.current.clone() };
            panel.owner.update(move |_, cx| {
                if request.parent().is_some() {
                    cx.emit(request);
                }
            });
        });
        if current.load(Ordering::Acquire) {
            cx.activate_window();
        } else {
            cx.request_close();
        }
        Self { surface, owner, current, raise_review: None }
    }

    fn raise(&self, cx: &mut Cx<Self>) {
        if !self.current.load(Ordering::Acquire) {
            return;
        }
        let vault = self.surface.pane.read(cx);
        if let Some(info) = vault.info.as_ref().filter(|window| window.is_open()) {
            windows::raise_panel(info);
        } else if let Some(dialog) = &vault.dialog {
            dialog.raise();
        } else if let Some(editing) = &vault.editing {
            editing.raise();
        } else if let Some(question) = &vault.question {
            windows::raise_panel(&question.window);
        } else if !self.raise_review.as_ref().is_some_and(|raise| raise()) {
            windows::raise_panel(&cx.view_handle());
        }
    }

    fn retire(&self) {
        self.current.store(false, Ordering::Release);
        let mut slot = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|s| Arc::ptr_eq(&s.current, &self.current)) {
            *slot = None;
        }
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.retire();
        // Closing and reopening can cross on different loopers. Do not
        // tell the workspace its new vault closed with the former one.
        self.owner.update(|owner, cx| {
            if !OPEN.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.owner == owner.id) {
                cx.emit("vault:close".to_owned());
            }
        });
    }
}

impl View for Panel {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        if !self.current.load(Ordering::Acquire) {
            return div();
        }
        let menus = vec![self.surface.menu(cx)];
        let bar = MenuBar::said(cx, menus, |panel: &mut Self, cx| vec![panel.surface.menu(cx)], menu::on_command, false);
        div().size_full().flex().flex_col().child(bar).child(div().flex_1().min_h_0().min_w_0().child(self.surface.element()))
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if agent::invoking() || !self.current.load(Ordering::Acquire) {
            return false;
        }
        if command == "close" {
            cx.request_close();
            true
        } else {
            self.surface.command(command, cx)
        }
    }

    fn window_closing(&mut self, cx: &mut Cx<Self>) {
        self.retire();
        self.surface.dismiss(cx);
    }
}
