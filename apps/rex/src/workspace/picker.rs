//! The dialog owns the selected IDs until it answers or closes.
use super::*;
use crate::workspace::Label;
use olo_kit::{Cx, SharedString};

enum Form {
    Rename { target: Label, before: String, caption: &'static str, hint: String },
    Move(Vec<(String, String, String)>),
}

impl Form {
    fn accepts(&self, name: &str) -> bool {
        match self {
            Self::Rename { target, .. } => target.accepts(name),
            Self::Move(_) => true,
        }
    }

    fn submit(&self, name: String, selected: usize) -> Option<Edit> {
        match self {
            Self::Rename { target, before, .. } if target.accepts(&name) => Some(Edit::Rename { target: target.clone(), before: before.clone(), name }),
            Self::Rename { .. } => None,
            Self::Move(choices) => {
                let (_, tab, anchor) = choices.get(selected)?;
                Some(Edit::MoveToTab { tab: tab.clone(), anchor: anchor.clone() })
            }
        }
    }
}

pub(super) fn rename(host: &str, view: &SessionView, target: Label, remote: Option<&crate::hub::client::Call>) -> ProviderRun {
    let Some(before) = target.current(view).map(str::to_owned) else { return ProviderRun::refused("The item closed.") };
    let (title, caption, hint) = match &target {
        Label::Session => ("Rename Session", "Name", String::new()),
        Label::Tab(tab) => {
            let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
            let names = crate::hub::session_tab_names(&state, host, view);
            let hint = view.windows.iter().zip(names).find(|(w, _)| &w.window_id == tab).map(|(_, name)| name).unwrap_or_default();
            ("Rename Tab", "Tab name", hint)
        }
        Label::Pane { .. } => ("Rename Pane", "Pane name", String::new()),
    };
    open(host, view, title, Form::Rename { target, before, caption, hint }, remote)
}

pub(super) fn pane(host: &str, view: &SessionView, edit_label: bool, remote: Option<&crate::hub::client::Call>) -> ProviderRun {
    let Some(active) = view.active_window().or_else(|| view.windows.first()) else { return ProviderRun::refused("Choose a tab.") };
    let Some(block) = workspace::focused(active) else { return ProviderRun::refused("Choose a pane.") };
    if edit_label {
        return rename(host, view, Label::Pane { tab: active.window_id.clone(), pane: block.to_owned() }, remote);
    }
    let names = {
        let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
        crate::hub::session_tab_names(&state, host, view)
    };
    let choices = view
        .windows
        .iter()
        .zip(names)
        .filter_map(|(w, name)| {
            if w.window_id == active.window_id {
                return None;
            }
            Some((name, w.window_id.clone(), workspace::focused(w)?.to_owned()))
        })
        .collect::<Vec<_>>();
    if choices.is_empty() {
        return ProviderRun::refused("Open another tab in this session first.");
    }
    open(host, view, "Move Pane to Tab", Form::Move(choices), remote)
}

fn open(host: &str, view: &SessionView, title: &'static str, form: Form, remote: Option<&crate::hub::client::Call>) -> ProviderRun {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let answer = the_hub().workspace_submit(host, view, Submission::Ask(rx), remote);
    let options = WindowOptions::new(title, 420., 1.).dialog().fits_content();
    let protected = remote.is_some();
    let permit = crate::ui::automation::Permit::current();
    let window = olo_kit::open_window(options, move |cx| {
        if protected {
            olo_kit::agent::protect(cx, true);
        }
        let field = if let Form::Rename { before, caption, hint, .. } = &form {
            let field = widgets::text_field(cx, |f| f.name(*caption).hint(hint.clone()).with_text(before));
            cx.subscribe(&field, |_: &mut Picker, event: &TextFieldEvent, cx| match event {
                TextFieldEvent::Entered => cx.send(true),
                TextFieldEvent::Changed => cx.invalidate(),
                _ => {}
            });
            field.focus(cx);
            Some(field)
        } else {
            None
        };
        Picker { field, form, selected: 0, answer: Some(tx) }
    });
    if let Some(permit) = permit
        && let Err(why) = permit.prompt(&window)
    {
        return ProviderRun::refused(why);
    }
    ProviderRun::pending(answer)
}

struct Picker {
    field: Option<Child<TextField>>,
    form: Form,
    selected: usize,
    answer: Option<tokio::sync::oneshot::Sender<Edit>>,
}

impl View for Picker {
    type Message = bool;

    fn message(&mut self, apply: bool, cx: &mut Cx<Self>) {
        if apply {
            let name = self.field.as_ref().map(|f| f.read(cx).text().trim().to_owned()).unwrap_or_default();
            let Some(edit) = self.form.submit(name, self.selected) else { return };
            if let Some(tx) = self.answer.take() {
                let _ = tx.send(edit);
            }
        }
        cx.request_close();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let (control, action, enabled) = match &self.form {
            Form::Rename { caption, .. } => {
                let field = self.field.as_ref().expect("a rename dialog has a name field");
                (TextControl::new(cx, field).label(*caption).into_element(), "Rename", self.form.accepts(field.read(cx).text()))
            }
            Form::Move(choices) => {
                let rows: Vec<SharedString> = choices.iter().map(|(name, _, _)| name.clone().into()).collect();
                let menu = widgets::MenuField::new("destination", rows, self.selected).label("Move to").on_change(cx.listener(|v: &mut Self, choice: &usize, cx| {
                    v.selected = *choice;
                    cx.invalidate();
                }));
                (menu.into_element(), "Move", self.selected < choices.len())
            }
        };
        div()
            .flex()
            .flex_col()
            .p(px(m::WINDOW_INSET))
            .gap(px(m::SECTION))
            .bg(style::c(theme::palette().panel_background))
            .on_window_key_down(cx.listener(|v: &mut Self, event: &KeyDownEvent, cx| {
                if event.keystroke.key == "escape" && !v.field.as_ref().is_some_and(|f| f.read(cx).is_composing()) {
                    cx.stop_propagation();
                    cx.send(false);
                }
            }))
            .child(control)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(m::SPACING))
                    .child(Button::new("Cancel").on_click(cx.msg(false)))
                    .child(Button::new(action).default(true).enabled(enabled).on_click(cx.msg(true))),
            )
    }
}
