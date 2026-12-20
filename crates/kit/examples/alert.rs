//! A window that asks with an alert (to compare with a build from
//! before a change: `tools/dev/kit-compare … --window Erase`).
//!
//! `alert --at-start`: asked as the window opens, before it has shown,
//! as an app asks something as it starts: the alert goes over the
//! window once that shows, with the keyboard. `alert --three`: an alert
//! of three buttons and a question with what it means under it (the
//! kit's ask-to-save), its first button set apart.
//!
//! Each alert's tab says its app's name, as an app's alerts do. Erase
//! can't be undone, so Cancel is its default (last, Return), as a Mac's
//! alerts set a destructive one (Opus's look, 2026-11-28: Return erased).

use olo_kit::{
    Cx, Element, ParentElement as _, Styled as _, View, WindowOptions, div, metrics as m, px,
    widgets::{Button, Leaving, StringView, ask_to_save, open_alert},
};

struct Asks {
    said: String,
    three: bool,
}

#[derive(Clone)]
enum Msg {
    Ask,
    Answered(Option<usize>),
}

impl View for Asks {
    type Message = Msg;

    fn message(&mut self, message: Msg, cx: &mut Cx<Self>) {
        match message {
            Msg::Ask if self.three => {
                ask_to_save(cx, "StyledEdit", "Notes for the Week.txt", Leaving::Closing, |_, _| {});
            }
            Msg::Ask => {
                let answered = cx.msg_with(|choice: &Option<usize>| Msg::Answered(*choice));
                open_alert(cx, "DriveSetup", "warning", "Erase “Backup”?\n\nEverything on it will be lost, and this can’t be undone.", &["Erase", "Cancel"], answered);
            }
            Msg::Answered(choice) => {
                self.said = match choice {
                    Some(0) => "Erased.".into(),
                    Some(_) => "Cancelled.".into(),
                    None => "Closed.".into(),
                };
                cx.invalidate();
            }
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        div().size_full().flex().flex_col().gap(px(m::SPACING)).p(px(m::WINDOW_INSET)).child(Button::new("Ask").on_click(cx.msg(Msg::Ask))).child(StringView::new(self.said.clone()))
    }
}

fn main() {
    let at_start = std::env::args().any(|a| a == "--at-start");
    let three = std::env::args().any(|a| a == "--three");
    olo_kit::run("olo.alert-example", move |_| {
        let options = if at_start { WindowOptions::new("Asks First", 640.0, 360.0) } else { WindowOptions::new("Asks", 240.0, 100.0) };
        olo_kit::open_window(options, move |cx| {
            // (Once the window is up and has the keyboard: the alert
            // opens over it.)
            cx.after(std::time::Duration::from_millis(if at_start { 0 } else { 400 }), Msg::Ask);
            Asks { said: "Nothing asked yet.".into(), three }
        });
    });
}
