//! A session can end only while every native document can be left as it
//! is. The editor owns the decisions to save, discard or stop a recording.

use super::{Hub, HubEvent, Window};
use olo_kit::{
    Proxy, SessionEndAnswer, SessionEndEvent, SessionEnding, WindowCx,
    save_all::{Count, Do, ToWindow, Turn},
};

pub(super) fn serve(app: &mut olo_kit::AppCx, to: Proxy) {
    // A file panel or alert has no Quit of its own. Its shortcut must
    // still ask the documents to close, as their File menus do.
    olo_kit::menu::on_quit_shortcut(olo_kit::close_all_and_quit);
    olo_kit::on_session_ending(app, move |_, event| to.send(HubEvent::Session(Check::Session(event))));
}

pub(super) enum Check {
    Session(SessionEndEvent),
    Opened(u64),
    Closed(u64),
    Counted(Turn, u64, bool),
    Watching(Turn, u64, bool),
    Changed(u64),
}

#[derive(Default)]
struct Watch(Option<Turn>);

// A change after agreement withdraws it. Read the editor only when its
// own looper flushes. Registering another check schedules no drawing.
fn watch(cx: &mut WindowCx, turn: Turn, id: u64, to: Proxy) {
    cx.after_flush(move |cx| {
        if cx.window_state::<Watch>().0 != Some(turn) {
            return;
        }
        if cx.update_main_view(|w: &mut Window, cx| w.session_blocked(cx)) == Some(false) {
            watch(cx, turn, id, to);
        } else {
            cx.window_state::<Watch>().0 = None;
            to.send(HubEvent::Session(Check::Changed(id)));
        }
    });
}

impl Hub {
    pub(super) fn answer_session(&mut self, check: Check) {
        if let Some((ending, answer)) = self.check_session(check) {
            ending.answer(answer);
        }
    }

    pub(super) fn check_session(&mut self, check: Check) -> Option<(SessionEnding, SessionEndAnswer)> {
        let act = self.session.get_or_insert_default();
        let actions = match check {
            Check::Session(SessionEndEvent::Ending { serial, why }) => {
                let ids = self.windows.iter().filter(|(_, w)| w.is_open()).map(|(&id, _)| id).collect();
                act.start_session(ids, SessionEnding::new(serial, why))
            }
            Check::Session(SessionEndEvent::Cancelled { serial }) => act.session_cancelled(serial),
            Check::Opened(id) => act.opened(id),
            Check::Closed(id) => act.closed(id),
            Check::Counted(turn, id, blocked) => act.counted(turn, id, Count { token: blocked, unsaved: blocked, asking: false, finishing: false, row: () }),
            Check::Watching(turn, id, still) => act.watching(turn, id, still),
            Check::Changed(id) => act.changed(id),
        };
        let mut answer = None;
        let mut blocked = None;
        for action in actions {
            match action {
                Do::Tell(id, ToWindow::Count(turn)) => {
                    if let Some(window) = self.windows.get(&id) {
                        let to = self.proxy.clone();
                        window.update(move |w, cx| {
                            if w.session_notice.take().is_some() {
                                cx.invalidate();
                            }
                            to.send(HubEvent::Session(Check::Counted(turn, id, w.session_blocked(cx))));
                        });
                    }
                }
                Do::Tell(id, ToWindow::Watch(from)) => {
                    if let Some(window) = self.windows.get(&id) {
                        let to = self.proxy.clone();
                        window.update(move |w, cx| {
                            cx.window_state::<Watch>().0 = from.map(|(turn, _)| turn);
                            if let Some((turn, _)) = from {
                                let still = !w.session_blocked(cx);
                                to.send(HubEvent::Session(Check::Watching(turn, id, still)));
                                if still {
                                    watch(cx, turn, id, to);
                                }
                            }
                        });
                    }
                }
                Do::Tell(id, ToWindow::AskOne(..)) => blocked = Some(id),
                Do::Ask { rows, .. } => blocked = rows.first().map(|&(id, ())| id),
                Do::Answer(ending, reply) => answer = Some((ending, reply)),
                _ => {}
            }
        }
        if let Some(id) = blocked {
            // Save All cannot decide what to do with an active microphone,
            // a database transaction or a pending file panel. Keep every
            // window open and bring the first one that needs attention forward.
            for action in act.cancel() {
                if let Do::Answer(ending, reply) = action {
                    answer = Some((ending, reply));
                    if let Some(window) = self.windows.get(&id) {
                        window.update(move |w, cx| {
                            w.session_notice = Some(ending.why());
                            cx.activate_window();
                            cx.invalidate();
                        });
                    }
                }
            }
        }
        answer
    }
}
