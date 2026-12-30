//! Keep the edit until the session actually ends. Another program can
//! still cancel after the person tells Passwords to discard it.
use std::cell::Cell;

use olo_kit::{SessionEnd, SessionEndAnswer, SessionEndEvent, SessionEnding};

use super::{Passwords, Question, store::DraftCheck};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Revision {
    store: u64,
    editor: Option<(u64, u64)>,
}

#[derive(Default)]
pub(super) struct Logout {
    checking: Option<SessionEnding>,
    question: Option<(SessionEnding, Question)>,
    agreed: Cell<Option<(SessionEnding, Revision)>>,
    #[cfg(test)]
    pub(super) replies: Option<std::sync::mpsc::Sender<(u32, SessionEndAnswer)>>,
}

impl Logout {
    fn answer(&self, end: SessionEnding, reply: SessionEndAnswer) {
        #[cfg(test)]
        if let Some(to) = &self.replies {
            let _ = to.send((end.serial(), reply));
        }
        end.answer(reply);
    }

    pub(super) fn pending(&self) -> bool {
        self.checking.is_some() || self.question.is_some()
    }

    /// A lock can put away all the questions while one of them is
    /// waiting for a reply. It gives no permission to discard an edit.
    pub(super) fn questions_closed(&mut self) {
        if let Some((end, _)) = self.question.take() {
            self.answer(end, SessionEndAnswer::Refused);
        }
    }
}

impl Passwords {
    fn revision_at_logout(&self) -> Revision {
        Revision { store: self.store.generation, editor: self.editor.as_ref().map(|e| (e.number, e.typed)) }
    }

    pub(super) fn check_logout_agreement(&self) {
        if let Some((end, revision)) = self.logout.agreed.get()
            && revision != self.revision_at_logout()
        {
            self.logout.agreed.set(None);
            self.logout.answer(end, SessionEndAnswer::Withdrew);
        }
    }

    pub(super) fn session_event(&mut self, event: SessionEndEvent) {
        let end = match event {
            SessionEndEvent::Cancelled { serial } => {
                self.logout.checking.take_if(|e| e.serial() == serial);
                if let Some((_, id)) = self.logout.question.take_if(|(e, _)| e.serial() == serial) {
                    self.questions.close(id);
                }
                if self.logout.agreed.get().is_some_and(|(e, _)| e.serial() == serial) {
                    self.logout.agreed.set(None);
                }
                return;
            }
            SessionEndEvent::Ending { serial, why } => SessionEnding::new(serial, why),
        };
        if let Some((asked, id)) = self.logout.question {
            if asked == end {
                return self.logout.answer(end, SessionEndAnswer::Asking);
            }
            self.questions.close(id);
            self.logout.question = None;
        }
        if self.logout.agreed.get() == Some((end, self.revision_at_logout())) {
            return self.logout.answer(end, SessionEndAnswer::Agreed);
        }
        self.logout.agreed.set(None);
        self.check_draft_before_logout(end);
    }

    fn check_draft_before_logout(&mut self, end: SessionEnding) {
        // Close saves pending writes before sealing the remaining draft.
        // Let the store finish that work without blocking the window.
        if self.store.check_draft(end.serial()) {
            self.logout.checking = Some(end);
        } else {
            self.logout.checking = None;
            self.logout.answer(end, SessionEndAnswer::Refused);
        }
    }

    fn agree_to_logout(&self, end: SessionEnding) {
        self.logout.agreed.set(Some((end, self.revision_at_logout())));
        self.logout.answer(end, SessionEndAnswer::Agreed);
    }

    pub(super) fn draft_checked(&mut self, checked: DraftCheck) {
        let Some(end) = self.logout.checking.take_if(|e| e.serial() == checked.serial) else { return };
        if checked.generation != self.store.generation {
            return self.check_draft_before_logout(end);
        }
        if !checked.sealed && !self.draft_unfinished() {
            return self.agree_to_logout(end);
        }
        if let Some(earlier) = self.discarding.take() {
            self.questions.close(earlier.question);
        }
        self.going = None;
        let revision = self.revision_at_logout();
        let message = match end.why() {
            SessionEnd::LogOut => olo_kit::words::tr("Discard your unsaved changes before logging out?"),
            SessionEnd::Restart => olo_kit::words::tr("Discard your unsaved changes before restarting?"),
            SessionEnd::ShutDown => olo_kit::words::tr("Discard your unsaved changes before shutting down?"),
        };
        let (id, _) = self.alert_escaping("Passwords", "warning", message.into(), &["Discard", "Keep Editing"], Some(1), move |app, choice| {
            app.logout.question = None;
            if choice == Some(0) && revision == app.revision_at_logout() {
                app.agree_to_logout(end);
            } else {
                app.logout.answer(end, SessionEndAnswer::Refused);
            }
        });
        self.logout.question = Some((end, id));
        self.logout.answer(end, SessionEndAnswer::Asking);
    }
}
