//! The panel keeps the choices from the toast the person clicked.
//! Inspecting keys neither executes a command nor extends the prefix.
use super::*;
use crate::keymap::SequenceHint;
use olo_kit::{
    Cx,
    widgets::{Column, ColumnListView, ListModel},
};

#[derive(Default)]
pub(super) struct Open(pub(super) Option<WindowHandle<Keys>>);

pub(super) struct Keys {
    pub(super) prefix: String,
    pub(super) choices: Vec<SequenceHint>,
    list: ListModel,
}

pub(super) fn show_keys(until: Instant, cx: &mut Cx<RexWindow>) -> Element {
    widgets::control("rex-show-keys", 0., 0., |_, _, _| {})
        .fills()
        .pointing()
        .agent("Button", "Show Keys", None)
        .on_click(cx.listener(move |workspace: &mut RexWindow, _, cx| {
            let content = {
                let state = app();
                if state.keymap.pending_until() != Some(until) {
                    return;
                }
                state.keymap.pending_hints()
            };
            let Some((prefix, choices)) = content else { return };
            workspace.cancel_keys(cx);
            cx.invalidate();
            let open = &mut cx.window_state::<Open>().0;
            if let Some(panel) = open.as_ref().filter(|w| w.is_open()) {
                panel.update(move |v, cx| {
                    *v = Keys::new(prefix, choices);
                    cx.activate_window();
                    cx.invalidate();
                });
            } else {
                let options = WindowOptions::new("Show Keys", 460., 324.).min_size(290., 170.).floating();
                *open = Some(crate::ui::open_tool_window(options, move |_| Keys::new(prefix, choices)));
            }
        }))
        .into_element()
}

impl Keys {
    fn new(prefix: String, choices: Vec<SequenceHint>) -> Self {
        Self { prefix, choices, list: ListModel::new(false) }
    }
}

impl View for Keys {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let width = f32::from(cx.viewport_size().width) - 2. * m::WINDOW_INSET - 24.;
        let key_width = (width * 0.32).clamp(72., 160.);
        let columns = vec![Column::new("Keys", key_width).no_sort(), Column::new("Command", width - key_width).no_sort()];
        let list = ColumnListView::new(cx, "rex-next-keys", &self.list, columns, self.choices.len(), |v: &Self, cell, g| {
            let Some(choice) = v.choices.get(cell.row) else { return };
            cell.text(g, if cell.column == 0 { choice.next_key.clone().into() } else { olo_kit::words::of(choice.label.clone()) });
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .p(px(m::WINDOW_INSET))
            .capture_key_down(|e, cx| {
                if e.keystroke.key == "escape" {
                    cx.capture_press(e);
                    cx.request_close();
                }
            })
            .child(StringView::new(self.prefix.clone()).bold(true).cut(true))
            .child(div().flex_1().min_h_0().child(list))
            .child(div().flex().justify_end().child(Button::new("Close").on_click(|_, cx| cx.request_close())))
    }
}
