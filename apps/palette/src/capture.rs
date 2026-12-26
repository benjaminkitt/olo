//! The question whether an app may capture the keyboard, asked over the
//! window that asked. app_server starts `olo-palette --keyboard-capture`
//! for it, with a socket for its standard input: what to ask comes on it
//! (`olo_protocol::keyboard_capture::Question`, again when the keys it
//! shows change) and the answer goes back. This copy is only that
//! dialog. It ends with it, or with the socket (its window closed, the
//! window server was started again).
//!
//! Someone may be typing as it opens, so what they type can't allow
//! anything: Return is Don't Allow's, wherever the keyboard is, and a key
//! held since before the dialog had the keyboard does nothing in it.
//! Allow takes a click, or Tab and Space.

use std::{
    io::{BufRead, BufReader, Write},
    os::{fd::AsFd, unix::net::UnixStream},
};

use olo_kit::{
    Bounds, ClickEvent, Cx, Element, FocusHandle, FontWeight, InteractiveElement as _, IntoElement as _, KeyDownEvent, ParentElement as _, Styled as _, View, WindowOptions, agent, canvas, div,
    metrics as m, point, px, size,
    style::{self, Align},
    theme, tr,
    widgets::{AlertFrame, Button, StringView, button_row, paragraph},
    words,
};
use olo_protocol::keyboard_capture::{Answer, Question};

const WIDTH: f32 = 440.0;
/// The room over the buttons.
const ABOVE_BUTTONS: f32 = 18.0;

/// Puts the question on standard input's socket, until it is answered.
pub fn ask() {
    let Ok(socket) = std::io::stdin().as_fd().try_clone_to_owned().map(UnixStream::from) else { return };
    let Ok(reads) = socket.try_clone() else { return };
    let mut reads = BufReader::new(reads);
    let Some(question) = next(&mut reads) else { return };
    olo_kit::run(crate::APP_ID, move |_| {
        let options = WindowOptions::alert("Keyboard Capture", WIDTH, 0.0).foreign_parent(question.over.clone());
        let window = olo_kit::open_window(options, move |cx| {
            cx.activate_window();
            let refuse = FocusHandle::new();
            refuse.focus(cx);
            Dialog { question, socket: Some(socket), refuse }
        });
        let _ = std::thread::Builder::new().name("keyboard-capture".into()).spawn(move || {
            while let Some(question) = next(&mut reads) {
                window.update(move |dialog, cx| {
                    dialog.question = question;
                    cx.notify();
                });
            }
            window.close();
        });
    });
}

fn next(from: &mut impl BufRead) -> Option<Question> {
    let mut line = String::new();
    from.read_line(&mut line).ok()?;
    serde_json::from_str(&line).ok()
}

struct Dialog {
    question: Question,
    /// None once it is answered.
    socket: Option<UnixStream>,
    refuse: FocusHandle,
}

impl Dialog {
    fn answer(&mut self, answer: Answer) {
        let Some(mut socket) = self.socket.take() else { return };
        if let Err(e) = serde_json::to_string(&answer).map_err(std::io::Error::from).and_then(|said| writeln!(socket, "{said}")) {
            tracing::warn!("the answer about keyboard capture didn't go ({e})");
        }
    }

    fn choose(&mut self, answer: Answer, cx: &mut Cx<Self>) {
        self.answer(answer);
        cx.close_window();
    }

    fn title(&self) -> String {
        match self.question.app.as_str() {
            "" => words::tr("Let an app capture the keyboard?").to_owned(),
            app => tr!("Let “{}” capture the keyboard?", app),
        }
    }

    fn says(&self) -> String {
        match self.question.window.as_str() {
            "" => words::tr("While its window is in front, the keys you press go to it, so Olo’s shortcuts won’t switch apps or lock the screen. This lasts until you quit the app.").to_owned(),
            window => tr!("While “{}” is in front, the keys you press go to it, so Olo’s shortcuts won’t switch apps or lock the screen. This lasts until you quit the app.", window),
        }
    }
}

/// What still works and its keys, as the shortcuts sheet lists them.
fn keys(rows: [(&'static str, String); 2]) -> Element {
    let rows = rows.map(|(what, keys)| (words::tr(what), keys));
    let (look, n) = (style::key(&rows), rows.len());
    canvas(move |g, b| {
        let ink = style::c(theme::palette().panel_text);
        for (i, (what, keys)) in rows.iter().enumerate() {
            let row = Bounds { origin: point(b.left(), b.top() + px(i as f32 * m::LABEL_ROW)), size: size(b.size.width, px(m::LABEL_ROW)) };
            let room = b.size.width - px(style::key_combo_column_width(keys) + m::SPACING);
            style::label_fit(g, b.left(), row.center().y, Align::Left, *what, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink, room);
            style::key_combo_column(g, point(b.right(), row.center().y), keys, ink);
            agent::record(g, agent::Node::label(format!("{what}: {keys}"), row));
        }
    })
    .paint_key(look)
    .w_full()
    .h(px(n as f32 * m::LABEL_ROW))
    .flex_shrink_0()
}

impl View for Dialog {
    type Message = ();

    /// Closed from its tab: that is no.
    fn close_requested(&mut self, _: &mut Cx<Self>) -> bool {
        self.answer(Answer::Refuse);
        true
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let (title, says) = (self.title(), self.says());
        let choose = |answer| cx.listener(move |d: &mut Self, _: &ClickEvent, cx| d.choose(answer, cx));
        let refuse = Button::new("Don't Allow").default(true).on_click(choose(Answer::Refuse)).into_element().track_focus(&self.refuse);
        let allow = Button::new("Allow").on_click(choose(Answer::Allow));
        let below = |gap: f32, child: Element| div().w_full().mt(px(gap)).flex_shrink_0().child(child);
        div()
            .size_full()
            .agent("Alert", title.clone())
            .agent_value(says.clone())
            .on_window_key_down(cx.listener(|d: &mut Self, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() {
                    d.choose(Answer::Refuse, cx);
                }
            }))
            .child(
                AlertFrame::new("keyboard")
                    .child(StringView::new(title).bold(true).wrap(true))
                    .child(below(m::TIGHT, paragraph(says)))
                    .child(below(m::SPACING, paragraph("These still work, so you can always get the keyboard back:")))
                    .child(below(m::TIGHT, keys([("Release keyboard capture", self.question.release.clone()), ("Olo Rescue", self.question.rescue.clone())])))
                    .child(div().flex_1())
                    .child(below(ABOVE_BUTTONS, button_row().child(refuse).child(allow))),
            )
    }
}
