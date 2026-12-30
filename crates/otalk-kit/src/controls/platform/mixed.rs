//! Keep a live model with its OTalk id as panes move, collapse or
//! return. A hidden document can still need a save decision. Its old
//! callbacks and keyboard focus must stop at the visibility change.

use super::{DocumentModels, DocumentSurface, Foundation, Node, Platform, Presentation, Session, View, Window, services};
use crate::controls::Props as _;
use olo_kit::{Cx, Element, InteractiveElement as _, Menu, ParentElement as _, Styled as _, WindowCx};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
    sync::Arc,
};

#[derive(Default)]
pub(super) struct Mixed {
    documents: BTreeMap<String, Page>,
    services: BTreeMap<String, Box<Platform>>,
    vault: Option<(String, olo_rex::vault_controls::Surface)>,
    approved: BTreeMap<String, Option<u64>>,
    closing: Rc<Cell<bool>>,
    last: RefCell<Option<Owner>>,
}

enum Owner {
    Document(String),
    Service(String),
}

enum Target<'a> {
    Document(&'a DocumentSurface),
    Service(&'a Platform),
}

struct Page {
    provider: String,
    visible: bool,
    surface: DocumentSurface,
}

fn restore<'a>(saved: Option<&'a Value>, key: &str, provider: &str) -> Option<&'a Value> {
    let data = saved?.get("models")?.get(key)?;
    (data.get("provider")?.as_str()? == provider).then(|| data.get("state")).flatten()
}

// A running app that gains its first document hosts it in its existing
// window. On the next launch that same layout may qualify for tabs.
// A different model, even of the same type, starts with an empty tab.
pub(super) fn tab_state<'a>(frame: Presentation<'a>, node: &Node) -> Option<&'a Value> {
    let saved = frame.saved?;
    if saved.get(frame.host.workspace()?).is_some() {
        return Some(saved);
    }
    let provider = node.string("provider");
    if node.kind != "DocumentModel" || frame.models.primary_key(frame.host) != Some(node.key.as_str()) || !frame.models.resumed.contains(&(provider.into(), node.key.clone())) {
        return None;
    }
    restore(Some(saved), &node.key, provider)
}

impl Mixed {
    fn resume_hidden(&mut self, frame: Presentation<'_>, cx: &mut Cx<Window>) {
        let Some(saved) = frame.saved else { return };
        let models = frame.models;
        for (id, key) in &models.resumed {
            if self.documents.len() >= 16 {
                break;
            }
            if key.is_empty()
                || self.documents.contains_key(key)
                || models.primary_key(frame.host) == Some(key.as_str())
                || models.get(key).is_some_and(|p| p.kind == "DocumentModel" && p.string("provider") == id)
            {
                continue;
            }
            if let Some(state) = restore(Some(saved), key, id)
                && let Some(surface) = DocumentSurface::resume_hidden(key, id, state, cx)
            {
                self.documents.insert(key.clone(), Page { provider: id.clone(), visible: false, surface });
            }
        }
    }

    fn close_vault(&mut self, cx: &mut WindowCx) {
        if let Some((_, vault)) = self.vault.take() {
            vault.dismiss(cx);
        }
    }

    pub(super) fn has_vault(&self) -> bool {
        self.vault.is_some()
    }

    fn sync_vault(&mut self, frame: Presentation<'_>, cx: &mut Cx<Window>) {
        let options = frame.options;
        let target = frame.models.all().find(|(key, tree)| tree.kind == "VaultModel" && frame.models.get(key).is_some());
        let Some(((key, tree), (profile, id))) = target
            .zip(options.authoring.as_ref())
            .filter(|(_, (_, id))| !options.private && !options.preview && !options.embedded && options.installation.as_ref().is_some_and(|(_, owner)| owner == id))
        else {
            self.close_vault(cx);
            return;
        };
        let Ok(layout) = olo_rex::vault_controls::Layout::read(tree) else {
            self.close_vault(cx);
            return;
        };
        if let Some((active, vault)) = &self.vault
            && active == key
            && !frame.changed
        {
            vault.configure(&layout, cx);
            return;
        }
        self.close_vault(cx);
        let path = profile.join(id).join("secrets-vault");
        self.vault = olo_rex::vault_controls::Surface::local(layout, path, id.clone(), options.remembered.clone(), cx).map(|surface| {
            surface.on_review(cx, Window::review_vault);
            (key.to_owned(), surface)
        });
    }

    pub(super) fn sync(&mut self, view: &View, frame: Presentation<'_>, cx: &mut Cx<Window>) {
        let Presentation { host, models, saved, .. } = frame;
        self.resume_hidden(frame, cx);
        self.sync_vault(frame, cx);
        // Keep clean models too while switching between pages. Reclaim
        // an unused slot when an app cycles through many different ids.
        for (key, page) in &mut self.documents {
            if page.visible && !models.get(key).is_some_and(|tree| tree.kind == "DocumentModel" && tree.string("provider") == page.provider) {
                page.surface.suspend(cx);
                page.visible = false;
                if matches!(self.last.get_mut(),Some(Owner::Document(id)) if id==key) {
                    *self.last.get_mut() = None;
                }
                self.approved.remove(key);
                olo_kit::menu::put_away(cx);
            }
        }
        self.services.retain(|id, platform| {
            let keep = (id != "screenshot" || services::capture_layout(view)) && models.all().any(|(key, tree)| tree.string("provider") == id && models.get(key).is_some());
            if !keep {
                platform.close(cx);
                if matches!(self.last.get_mut(),Some(Owner::Service(name)) if name==id) {
                    *self.last.get_mut() = None;
                }
                olo_kit::menu::put_away(cx);
            }
            keep
        });
        if models.is_empty() {
            return;
        }
        for node in view.walk() {
            let Some(tree) = models.get(&node.key).filter(|part| part.kind == node.kind) else { continue };
            let id = tree.string("provider");
            if models.primary_key(host) == Some(node.key.as_str()) {
                continue;
            }
            if let Some(page) = self.documents.get_mut(&node.key) {
                if page.surface.matches(node) {
                    page.surface.sync(node, tree, cx);
                    if !page.visible {
                        page.visible = true;
                        page.surface.shown(cx.is_window_shown(), cx);
                        page.surface.active(cx.is_window_active(), cx);
                    }
                    continue;
                }
                // A changed provider must never inherit an unrelated buffer.
                if page.surface.session_blocked(cx) {
                    continue;
                }
                page.surface.close(cx);
                self.documents.remove(&node.key);
                self.approved.remove(&node.key);
            }
            if let Some(service) = services::foundation(id) {
                if host == service || service == Foundation::Capture && !services::capture_layout(view) {
                    continue;
                }
                let platform = self.services.entry(id.into()).or_default();
                let child = Presentation { host: service, saved: restore(saved, &node.key, id), ..frame };
                platform.sync_one(view, child, Some(node), cx);
                continue;
            }
            if node.kind != "DocumentModel" {
                continue;
            }
            if self.documents.len() >= 16 {
                let Some(key) = self.documents.iter().find(|(_, v)| !v.visible && !v.surface.session_blocked(cx)).map(|(k, _)| k.clone()) else { continue };
                self.documents.remove(&key).unwrap().surface.close(cx);
                self.approved.remove(&key);
            }
            let surface = DocumentSurface::mount(node, tree, restore(saved, &node.key, id), cx);
            surface.shown(cx.is_window_shown(), cx);
            surface.active(cx.is_window_active(), cx);
            self.documents.insert(node.key.clone(), Page { provider: id.to_owned(), visible: true, surface });
        }
    }

    pub(super) fn route(&self, id: &Arc<()>) -> Option<(&str, &str)> {
        self.services.values().find_map(|s| s.binding.as_ref().filter(|b| Arc::ptr_eq(b, id)).and(s.service_target.as_ref()).map(|(k, t)| (k.as_str(), t.as_str())))
    }

    pub(super) fn element(&self, node: &Node, models: &DocumentModels, flow: super::Flow<'_>, cx: &mut Cx<Window>) -> Option<Element> {
        if node.kind == "DocumentModel" && models.get(&node.key).is_some() {
            let Some(page) = self.documents.get(&node.key).filter(|p| p.visible && p.surface.matches(node)) else {
                return Some(olo_kit::widgets::inline_error("Save the open documents before replacing this editor.".to_owned()));
            };
            let frame = olo_kit::div().flex().flex_col().flex_1().min_h_0().min_w_0().overflow_hidden().child(page.surface.element());
            return Some(Self::track_editor(frame, cx));
        }
        if node.kind == "VaultModel" {
            let (_, vault) = self.vault.as_ref().filter(|(key, _)| key == &node.key)?;
            return Some(olo_kit::div().flex().flex_col().flex_1().min_h_0().min_w_0().overflow_hidden().child(vault.element()));
        }
        let id = services::provider(&node.kind)?;
        let platform = self.services.get(id)?;
        Some(platform.element(node, flow, cx))
    }

    // The person can move from one editor to another and then to the
    // toolbar without opening a menu. Remember where focus entered.
    pub(super) fn track_editor(frame: Element, cx: &Cx<Window>) -> Element {
        frame.on_focus_changed(cx.listener(|w: &mut Window, entered: &bool, cx| {
            if *entered {
                let platform = &w.controls.platform;
                if platform.tabs().is_some_and(|tabs| tabs.active().is_focused(cx)) {
                    *platform.mixed.last.borrow_mut() = None;
                } else {
                    platform.mixed.focused_target(cx);
                }
            }
        }))
    }

    fn focused_target(&self, cx: &WindowCx) -> Option<Target<'_>> {
        let mut last = self.last.borrow_mut();
        if let Some((id, service)) = self.service(cx) {
            if !matches!(last.as_ref(),Some(Owner::Service(name)) if name==id) {
                *last = Some(Owner::Service(id.clone()));
            }
            return Some(Target::Service(service));
        }
        if let Some((key, page)) = self.documents.iter().find(|(_, p)| p.visible && p.surface.is_focused(cx)) {
            if !matches!(last.as_ref(),Some(Owner::Document(name)) if name==key) {
                *last = Some(Owner::Document(key.clone()));
            }
            return Some(Target::Document(&page.surface));
        }
        None
    }

    fn target(&self, cx: &WindowCx) -> Option<Target<'_>> {
        if let Some(focused) = self.focused_target(cx) {
            return Some(focused);
        }
        let last = self.last.borrow();
        let selected = match last.as_ref() {
            Some(Owner::Document(key)) => self.documents.get(key).filter(|p| p.visible).map(|p| Target::Document(&p.surface)),
            Some(Owner::Service(id)) => self.services.get(id).map(|p| Target::Service(p.as_ref())),
            None => None,
        };
        selected.or_else(|| self.documents.values().find(|p| p.visible).map(|p| Target::Document(&p.surface))).or_else(|| self.services.values().next().map(|p| Target::Service(p.as_ref())))
    }

    fn service(&self, cx: &WindowCx) -> Option<(&String, &Platform)> {
        self.services.iter().map(|(id, p)| (id, p.as_ref())).find(|(_, p)| match p.session.as_ref() {
            Some(Session::Activity(c)) => c.is_focused(cx),
            Some(Session::Files(c)) => c.is_focused(cx),
            Some(Session::Disk(c)) => c.is_focused(cx),
            Some(Session::RemoteDisplay(c)) => c.is_focused(cx),
            Some(Session::Capture(c)) => c.session.is_focused(cx),
            _ => false,
        })
    }

    pub(super) fn menus(&self, cx: &mut WindowCx, host: &mut dyn FnMut(&WindowCx) -> Vec<Menu>) -> Option<Vec<Menu>> {
        Some(match self.target(cx)? {
            Target::Service(s) => s.menus(cx, host),
            Target::Document(d) => d.menus(cx),
        })
    }

    pub(super) fn command(&self, cmd: &str, cx: &mut WindowCx) -> bool {
        match self.target(cx) {
            Some(Target::Service(s)) => s.command(cmd, cx),
            Some(Target::Document(d)) => d.command(cmd, cx),
            None => false,
        }
    }

    pub(super) fn active(&mut self, active: bool, cx: &mut WindowCx) {
        for page in self.documents.values().filter(|p| p.visible) {
            page.surface.active(active, cx)
        }
        for p in self.services.values_mut() {
            p.active(active, cx)
        }
    }

    pub(super) fn shown(&self, shown: bool, cx: &mut WindowCx) {
        for page in self.documents.values().filter(|p| p.visible) {
            page.surface.shown(shown, cx)
        }
        for p in self.services.values() {
            p.shown(shown, cx)
        }
    }

    pub(super) fn suspend(&mut self, cx: &mut WindowCx) -> bool {
        self.close_vault(cx);
        *self.last.get_mut() = None;
        if !self.documents.is_empty() || !self.services.is_empty() {
            olo_kit::menu::put_away(cx);
        }
        self.approved.clear();
        for (_, mut service) in std::mem::take(&mut self.services) {
            service.close(cx);
        }
        for page in self.documents.values_mut().filter(|p| p.visible) {
            page.surface.suspend(cx);
            page.visible = false;
        }
        !self.documents.is_empty()
    }

    pub(super) fn close_requested(&mut self, cx: &mut Cx<Window>) -> bool {
        if self.documents.is_empty() {
            return true;
        }
        if !self.closing.replace(true) {
            self.approved.clear();
            crate::bridge::model_access::follow_close(Rc::downgrade(&self.closing), cx);
        }
        for (key, page) in &self.documents {
            if self.approved.get(key).is_some_and(|rev| *rev == page.surface.revision(cx)) {
                continue;
            }
            if !page.surface.close_requested(cx) {
                if !cx.close_deferred() {
                    self.approved.clear()
                }
                return false;
            }
            self.approved.insert(key.clone(), page.surface.revision(cx));
        }
        true
    }

    pub(super) fn blocked(&self, cx: &WindowCx) -> bool {
        self.documents.values().any(|p| p.surface.session_blocked(cx))
    }

    pub(super) fn close(&mut self, cx: &mut WindowCx) {
        self.close_vault(cx);
        *self.last.get_mut() = None;
        for (_, p) in std::mem::take(&mut self.documents) {
            p.surface.close(cx)
        }
        for (_, mut s) in std::mem::take(&mut self.services) {
            s.close(cx)
        }
        self.approved.clear();
    }

    pub(super) fn capture(&self) -> Option<&olo_screenshot::CaptureParts> {
        let Session::Capture(parts) = self.services.get("screenshot")?.session.as_ref()? else { return None };
        Some(parts)
    }

    pub(super) fn access_changed(&self, cx: &mut WindowCx) {
        if let Some((_, vault)) = &self.vault {
            vault.access_changed(cx);
        }
        for service in self.services.values() {
            service.access_changed(cx);
        }
    }

    pub(super) fn prepare_upgrade(&self, cx: &mut WindowCx) {
        for page in self.documents.values() {
            page.surface.prepare_upgrade(cx)
        }
        for s in self.services.values() {
            s.prepare_upgrade(cx)
        }
    }

    pub(super) fn state(&self, state: &mut Value, cx: &WindowCx) {
        if self.documents.is_empty() && self.services.is_empty() {
            return;
        }
        let mut models = serde_json::Map::new();
        for (key, page) in &self.documents {
            models.insert(key.clone(), json!({"provider":page.provider,"state":page.surface.state(cx),"unsaved":page.surface.session_blocked(cx)}));
        }
        for (id, service) in &self.services {
            if let Some((key, _)) = &service.service_target {
                models.insert(key.clone(), json!({"provider":id,"state":service.state(cx)}));
            }
        }
        state["models"] = Value::Object(models);
    }

    pub(super) fn owns_commands(&self, primary: Option<&super::tabs::Tabs>, cx: &WindowCx) -> bool {
        let mut last = self.last.borrow_mut();
        // Distraction-Free Mode shows only the selected tab. The
        // sibling editors keep their documents but lose their commands.
        if primary.is_some_and(|tabs| tabs.focused()) {
            *last = None;
            return false;
        }
        if let Some(tabs) = primary
            && last.is_some()
        {
            // Moving to an OTalk control leaves the last editor in charge.
            // Focus in the tab group gives ownership back to the primary.
            if !tabs.active().is_focused(cx) {
                return true;
            }
            *last = None;
        }
        self.documents.values().any(|p| p.visible && p.surface.is_focused(cx)) || self.service(cx).is_some()
    }

    pub(super) fn guards_keys(&self) -> bool {
        self.vault.is_some() || self.documents.values().any(|p| p.visible) || !self.services.is_empty()
    }
}
