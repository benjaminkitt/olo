//! A picker has its own search field, key focus and list. Its parent
//! keeps the entry selection in view and follows changes by entry ID.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(test)]
#[path = "tasks_tests.rs"]
mod tests;

pub(super) struct Dialog {
    pub(super) page: Page,
    active: Arc<AtomicBool>,
    window: WindowHandle<Vault>,
}

impl Dialog {
    pub(super) fn configure(&self, layout: &Layout, removed_search: bool) {
        let layout = layout.clone();
        self.window.update(move |v, cx| {
            if !v.permitted() {
                return;
            }
            let accounts_changed = v.layout.accounts != layout.accounts;
            v.layout = layout;
            if removed_search {
                let focused = v.query.is_focused(cx);
                v.query.update(cx, |q, cx| q.clear_secret(cx));
                if focused {
                    v.list.focus(cx);
                }
            }
            if removed_search || accounts_changed {
                v.rebuild(cx);
            }
            cx.invalidate();
        });
    }

    pub(super) fn raise(&self) {
        self.window.update(|v, cx| {
            if v.permitted() {
                if let Some(question) = &v.question {
                    windows::raise_panel(&question.window);
                } else {
                    windows::raise_panel(&cx.view_handle());
                }
            }
        });
    }
}

impl Drop for Dialog {
    fn drop(&mut self) {
        if self.active.swap(false, Ordering::AcqRel) {
            self.window.close();
        }
    }
}

pub(super) struct Parent {
    active: Arc<AtomicBool>,
    notify: Option<Box<dyn FnOnce(Option<Failure>)>>,
    error: Option<Failure>,
}

impl Parent {
    pub(super) fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
}

impl Drop for Parent {
    fn drop(&mut self) {
        if self.active.swap(false, Ordering::AcqRel)
            && let Some(notify) = self.notify.take()
        {
            notify(self.error.take());
        }
    }
}

impl Vault {
    pub(super) fn open_dialog(&mut self, page: Page, cx: &mut Cx<Self>) {
        if !self.can_navigate() || self.page != Page::Entries || !matches!(page, Page::Target | Page::Passwords) {
            return;
        }
        menu::put_away(cx);
        let (client, layout, approval) = (self.client.clone(), self.layout.clone(), self.approval.clone());
        let status = self.status.clone();
        let entries = if page == Page::Target { self.item_ids() } else { vec![] };
        let active = Arc::new(AtomicBool::new(true));
        let current = active.clone();
        self.token = self.token.wrapping_add(1);
        let token = self.token;
        let send = cx.messenger();
        let options = WindowOptions::alert(page.title(), 610., 1.).closes_with_parent();
        let window = olo_kit::open_window_over(cx.window_id(), options, move |cx| {
            agent::protect(cx, true);
            let mut form = Vault::new(layout, client, approval, cx);
            form.parent = Some(Parent {
                active: current,
                notify: Some(Box::new(move |error| {
                    send.send(Event::DialogClosed(token, error));
                })),
                error: None,
            });
            form.status = status;
            form.page = page;
            form.entries = entries;
            form.search_label(cx);
            if !form.permitted() {
                cx.request_close();
                return form;
            }
            if page == Page::Passwords {
                let id = vault::PickerId::default();
                form.picker = Some(id.clone());
                form.submit(form.status.revision, Action::LoadPasswords(id), cx);
            } else {
                form.list = ListModel::new(false);
                let list = form.list.clone();
                cx.after_flush(move |cx| list.focus(cx));
                form.rebuild(cx);
            }
            cx.activate_window();
            form
        });
        self.dialog = Some(Dialog { active, window, page });
    }

    pub(super) fn finish_dialog(&mut self, error: Option<Failure>, cx: &mut Cx<Self>) {
        let Some(parent) = &mut self.parent else { return };
        parent.error = error;
        self.dismiss(cx);
        cx.request_close();
    }
}
