//! The access window talks to the desktop even when a script has stopped.
//! It sends the operation supplied by the host to a protected review.

use crate::{Permission, TrustedHost};
use olo_kit::{
    Cx, Element, ParentElement as _, SharedString, Styled as _, View, WindowHandle, WindowOptions, div, metrics as m, px,
    widgets::{Button, MenuField, StringView},
};
use std::sync::Arc;

pub(crate) struct Access {
    host: Arc<dyn TrustedHost>,
    options: Vec<Permission>,
    selected: usize,
    busy: bool,
    message: String,
}

pub(crate) enum Msg {
    Loaded(Result<Vec<Permission>, String>),
    Selected(usize),
    Confirm(bool),
    Reviewed(Result<String, String>),
    Reload,
}

pub(crate) fn open(title: &str, host: Arc<dyn TrustedHost>) -> WindowHandle<Access> {
    let spec = WindowOptions { fixed: true, ..WindowOptions::new(format!("{title} · Access"), 480., 1.).dialog().fits_content() };
    olo_kit::open_window(spec, move |cx| {
        let mut access = Access { host, options: Vec::new(), selected: 0, busy: false, message: String::new() };
        access.load(cx);
        access
    })
}

impl Access {
    pub(crate) fn available(&self) -> bool {
        !self.busy && !self.options.is_empty()
    }

    fn load(&mut self, cx: &mut Cx<Self>) {
        self.busy = true;
        self.message = "Loading permissions…".into();
        let host = self.host.clone();
        cx.work(move || host.permissions().map_err(|e| e.to_string()), Msg::Loaded);
        cx.invalidate();
    }

    fn confirm(&mut self, revoke: bool, cx: &mut Cx<Self>) {
        let Some(permission) = self.options.get(self.selected) else { return };
        if self.busy {
            return;
        }
        self.busy = true;
        let operation = permission.operation.clone();
        let host = self.host.clone();
        self.message = "Waiting for confirmation…".into();
        cx.work(
            move || {
                host.review(&operation, revoke).map_err(|e| e.to_string())?;
                Ok(if revoke { "Access revoked." } else { "Access updated." }.into())
            },
            Msg::Reviewed,
        );
        cx.invalidate();
    }
}

impl View for Access {
    type Message = Msg;

    fn message(&mut self, message: Msg, cx: &mut Cx<Self>) {
        match message {
            Msg::Loaded(result) => {
                self.busy = false;
                self.options.clear();
                self.selected = 0;
                match result {
                    Ok(options) => {
                        self.options = options;
                        self.message = if self.options.is_empty() { "This app requests no permissions." } else { "Review or revoke a permission in a separate confirmation window." }.into();
                    }
                    Err(error) => self.message = error,
                }
            }
            Msg::Selected(which) if !self.busy && which < self.options.len() => {
                self.selected = which;
                self.message = "Review or revoke a permission in a separate confirmation window.".into();
            }
            Msg::Confirm(revoke) => self.confirm(revoke, cx),
            Msg::Reviewed(result) => {
                self.busy = false;
                self.message = result.unwrap_or_else(|message| message);
            }
            Msg::Reload if !self.busy => self.load(cx),
            _ => return,
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let enabled = self.available();
        let labels = self.options.iter().map(|item| SharedString::from(item.label.clone())).collect();
        let field = MenuField::new("access", labels, self.selected).name("Permission").empty("None").enabled(enabled).on_change(cx.msg_with(|n: &usize| Msg::Selected(*n)));
        let footer = div()
            .flex()
            .items_center()
            .gap(px(m::SPACING))
            .child(Button::new("Reload").enabled(!self.busy).on_click(cx.msg_with(|_| Msg::Reload)))
            .child(div().flex_1())
            .child(Button::new("Revoke…").enabled(enabled).on_click(cx.msg_with(|_| Msg::Confirm(true))))
            .child(Button::new("Review…").enabled(enabled).on_click(cx.msg_with(|_| Msg::Confirm(false))))
            .child(Button::new("Done").on_click(cx.listener(|_: &mut Access, _, cx| cx.request_close())));
        div().flex().flex_col().p(px(m::WINDOW_INSET)).gap(px(m::SPACING)).child(field).child(StringView::new(self.message.clone()).wrap(true)).child(footer)
    }
}
