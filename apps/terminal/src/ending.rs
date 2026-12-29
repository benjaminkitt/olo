//! Log Out, Restart and Shut Down end the shells in olo-termd.
//! Agreeing here keeps the tabs open in case another app cancels.

use olo_kit::{SessionEndAnswer, SessionEndEvent, SessionEnding};

use crate::{
    Terminal, Win,
    ui::{Cx, WindowId, WindowOptions},
};

pub(super) fn warning() -> String {
    olo_kit::words::tr("Ending the session will stop the shells in your Terminal tabs and the programs running in them. You may lose unsaved work.").to_string()
}

pub(super) trait Prompt {
    fn ask(&mut self) -> WindowId;
    fn dismiss(&mut self, id: WindowId);
    fn answer(&mut self, ending: SessionEnding, answer: SessionEndAnswer);
}

impl Prompt for Cx {
    fn ask(&mut self) -> WindowId {
        self.open_window(WindowOptions::alert("Terminal", &warning()))
    }

    fn dismiss(&mut self, id: WindowId) {
        self.close_window(id);
    }

    fn answer(&mut self, ending: SessionEnding, answer: SessionEndAnswer) {
        ending.answer(answer);
    }
}

impl Terminal {
    pub(super) fn session_question(&self) -> Option<(WindowId, SessionEnding)> {
        self.windows.iter().find_map(|(&id, window)| match window {
            Win::EndSession(ending) => Some((id, *ending)),
            _ => None,
        })
    }

    pub(super) fn session_event(&mut self, cx: &mut impl Prompt, event: SessionEndEvent) {
        let ending = match event {
            SessionEndEvent::Cancelled { serial } => {
                if self.session_agreed.is_some_and(|e| e.serial() == serial) {
                    self.session_agreed = None;
                }
                if let Some((id, _)) = self.session_question().filter(|(_, e)| e.serial() == serial) {
                    self.windows.remove(&id);
                    cx.dismiss(id);
                }
                return;
            }
            SessionEndEvent::Ending { serial, why } => SessionEnding::new(serial, why),
        };
        if let Some((id, previous)) = self.session_question() {
            if previous == ending {
                return cx.answer(ending, SessionEndAnswer::Asking);
            }
            self.windows.remove(&id);
            cx.dismiss(id);
        }
        let live = self.windows.values().any(|w| matches!(w, Win::Term(t) if t.tabs.iter().any(|tab| tab.session.exited.is_none())));
        if self.session_agreed.take() == Some(ending) || !live {
            self.session_agreed = Some(ending);
            return cx.answer(ending, SessionEndAnswer::Agreed);
        }
        self.windows.insert(cx.ask(), Win::EndSession(ending));
        cx.answer(ending, SessionEndAnswer::Asking);
    }

    pub(super) fn answer_session(&mut self, cx: &mut impl Prompt, id: WindowId, agree: bool) {
        let Some(&Win::EndSession(ending)) = self.windows.get(&id) else { return };
        self.windows.remove(&id);
        cx.dismiss(id);
        self.session_agreed = agree.then_some(ending);
        cx.answer(ending, if agree { SessionEndAnswer::Agreed } else { SessionEndAnswer::Refused });
    }

    pub(super) fn shell_started(&mut self, cx: &mut impl Prompt) {
        if let Some(ending) = self.session_agreed.take() {
            cx.answer(ending, SessionEndAnswer::Withdrew);
        }
    }
}
