//! Save All in Mail: Quit, Mail ▸ Close and Deskbar's Close All over the
//! composers with changes, asked once ([`olo_kit::save_all`]). Each is
//! saved as a draft, as Save Draft does; its row goes to “Drafts”. A
//! composer sending its message or saving its draft is never listed: the
//! act waits for it, and a failure there ends the act with the
//! composer's own words.
//!
//! Log Out, Restart and Shut Down ask through the same act, which closes
//! nothing ([`Act::start_session`]): Mail agrees once each composer is
//! saved, or the person said Don’t Save for it at the revision it is at.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use olo_kit::{
    Cx, WindowId,
    save_all::{Act, Count, Do, OneWord, ToWindow, Turn},
    widgets::{Goes, Kind, SaveAll, SaveAllEvent, UnsavedDoc, WordedSaveAll},
};

use crate::{Mail, Msg};

/// Something for one window's looper that isn't to be copied (a row's
/// report), carried in a message that is: taken once.
pub struct Carried<T>(Arc<Mutex<Option<T>>>);

impl<T> Clone for Carried<T> {
    fn clone(&self) -> Self {
        Carried(self.0.clone())
    }
}

impl<T> Carried<T> {
    pub fn new(value: T) -> Carried<T> {
        Carried(Arc::new(Mutex::new(Some(value))))
    }

    pub fn take(&self) -> Option<T> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

/// What a composer's row needs: its name, the subject or “New Message”.
#[derive(Clone)]
pub struct Row {
    pub name: String,
}

/// What the act asks of a composer: what it is at is its count of
/// changes.
pub type ToComposer = ToWindow<u64, ()>;

/// What a composer and the question tell Mail's window about the act.
pub enum Word {
    Counted(Turn, u64, Count<u64, Row>),
    One(Turn, u64, OneWord),
    Kept(Turn, u64, bool),
    /// What a composer was sending or saving when it was counted has
    /// ended: gone through, or not.
    Finished(u64, bool),
    Worded(Turn, Box<WordedSaveAll>),
    Question(Turn, SaveAllEvent),
    /// Composer `.0` changed after Mail agreed to end the session.
    Withdrew(u64),
    /// Composer `.1`'s answer to its watch of turn `.0`: still where its
    /// count found it, with nothing being sent or saved
    /// (`Act::watching`).
    Watching(Turn, u64, bool),
}

/// The act on Mail's window.
#[derive(Default)]
pub struct MailAct {
    act: Act<u64, Row, ()>,
}

impl MailAct {
    /// Whether an act is under way.
    pub(crate) fn act_on(&self) -> bool {
        self.act.is_on()
    }
}

impl Mail {
    /// One act over the composers: Quit (`others` None), Mail ▸ Close
    /// (none others), or Deskbar's Close All of `ids`.
    pub(crate) fn start_act(&mut self, ids: Option<Vec<WindowId>>, closing: bool, cx: &mut Cx<Self>) {
        self.composers.retain(|(_, c)| c.is_open());
        let (docs, others) = match ids {
            Some(ids) => {
                let ours = |w: &WindowId| self.composers.iter().find(|(_, c)| c.id() == *w).map(|(n, _)| *n);
                let docs = ids.iter().filter_map(ours).collect();
                (docs, Some(ids.iter().filter(|w| ours(w).is_none()).copied().collect()))
            }
            None => (self.composers.iter().map(|(n, _)| *n).collect(), closing.then(Vec::new)),
        };
        let said = self.save_all.act.start(docs, others);
        self.carry_out(said, cx);
    }

    pub(crate) fn act_word(&mut self, word: Word, cx: &mut Cx<Self>) {
        let act = &mut self.save_all.act;
        let said = match word {
            Word::Counted(turn, id, count) => act.counted(turn, id, count),
            Word::One(turn, id, word) => act.one(turn, id, word),
            Word::Kept(turn, id, halt) => act.kept(turn, id, halt),
            Word::Finished(id, ok) => act.finished(id, ok),
            Word::Worded(turn, worded) => {
                // Log Out can end while the worker prepares the question.
                if act.asking(turn) {
                    let app = cx.messenger().map(move |event| Msg::SaveAll(Carried::new(Word::Question(turn, event))));
                    let question = worded.open(app);
                    #[cfg(test)]
                    tests_seam::asked(question.clone());
                    act.asked(turn, question);
                }
                return;
            }
            Word::Question(turn, event) => act.event(turn, event),
            Word::Withdrew(id) => act.changed(id),
            Word::Watching(turn, id, still) => act.watching(turn, id, still),
        };
        self.carry_out(said, cx);
    }

    /// Log Out, Restart or Shut Down asks (an act over the composers that
    /// closes nothing), or its act stopped.
    pub(crate) fn session_event(&mut self, event: olo_kit::SessionEndEvent, cx: &mut Cx<Self>) {
        let said = match event {
            olo_kit::SessionEndEvent::Ending { serial, why } => {
                let ending = olo_kit::SessionEnding::new(serial, why);
                // (Asked again after a reply failed since Mail withdrew
                // its agreement: refused, its card saying why.)
                if self.withdrawn.take().is_some_and(|(e, failed)| failed && e.serial() == serial) {
                    return answer_session(ending, olo_kit::SessionEndAnswer::Refused);
                }
                self.composers.retain(|(_, c)| c.is_open());
                let docs = self.composers.iter().map(|(n, _)| *n).collect();
                self.save_all.act.start_session(docs, ending)
            }
            olo_kit::SessionEndEvent::Cancelled { serial } => {
                if self.session_agreed.is_some_and(|e| e.serial() == serial) {
                    self.session_agreed = None;
                }
                if self.withdrawn.is_some_and(|(e, _)| e.serial() == serial) {
                    self.withdrawn = None;
                }
                self.save_all.act.session_cancelled(serial)
            }
        };
        self.carry_out(said, cx);
    }

    /// The act given up, as a reply Mail was sending while it quit or
    /// closed failed: its question goes, and a later word of it is
    /// dropped.
    pub(crate) fn act_cancel(&mut self, cx: &mut Cx<Self>) {
        let said = self.save_all.act.cancel();
        self.carry_out(said, cx);
    }

    /// Composer `serial` opened: while Log Out asks, it joins the act, and
    /// after Mail agreed to it the agreement is withdrawn
    /// (`Act::opened`).
    pub(crate) fn act_opened(&mut self, serial: u64, cx: &mut Cx<Self>) {
        let said = self.save_all.act.opened(serial);
        self.carry_out(said, cx);
    }

    /// Work started with no composer to show it (a reply approved): an
    /// agreement Mail gave to end the session is withdrawn
    /// (`Act::withdraw`), and the session asks again.
    pub(crate) fn act_withdraw(&mut self, cx: &mut Cx<Self>) {
        let said = self.save_all.act.withdraw();
        self.carry_out(said, cx);
    }

    /// Whether the session's end is being counted or asked about.
    pub(crate) fn act_is_session(&self) -> bool {
        self.save_all.act.is_session()
    }

    /// Composer `serial` has gone.
    pub(crate) fn act_closed(&mut self, serial: u64, cx: &mut Cx<Self>) {
        let said = self.save_all.act.closed(serial);
        self.carry_out(said, cx);
    }

    fn carry_out(&mut self, said: Vec<Do<u64, Row, ()>>, cx: &mut Cx<Self>) {
        let mut todo = std::collections::VecDeque::from(said);
        while let Some(next) = todo.pop_front() {
            match next {
                // (Gone before it heard: out of the act.)
                Do::Tell(id, word) => {
                    let told = self.composers.iter().find(|(n, c)| *n == id && c.is_open()).is_some_and(|(_, c)| c.messenger().send(crate::composer::Said::Act(Carried::new(word))));
                    if !told {
                        todo.extend(self.save_all.act.closed(id));
                    }
                }
                Do::Ask { turn, leaving, rows } => {
                    let drafts: olo_kit::SharedString = olo_kit::words::tr("Drafts").into();
                    let docs = rows.iter().map(|(id, row)| UnsavedDoc { id: *id, name: row.name.clone().into(), goes: Goes::To(drafts.clone()), bytes: None }).collect();
                    self.save_all.act.planned(turn, rows.iter().map(|(id, _)| (*id, ())).collect::<BTreeMap<_, _>>());
                    let mail = cx.messenger();
                    std::thread::spawn(move || {
                        #[cfg(test)]
                        let posted = tests_seam::wording();
                        let worded = WordedSaveAll::new(SaveAll { app: "Mail", leaving, kind: Kind::Messages, docs, folder: None, note: None });
                        mail.send(Msg::SaveAll(Carried::new(Word::Worded(turn, Box::new(worded)))));
                        #[cfg(test)]
                        if let Some(posted) = posted {
                            let _ = posted.send(());
                        }
                    });
                }
                Do::Closed(others) => {
                    if let Some(others) = &others {
                        olo_kit::request_close_windows(others);
                    }
                    // (Every composer has gone: Mail quits or closes as it
                    // would have with none, once what is being sent has.)
                    if self.quitting.is_some() || self.closing {
                        if self.may_quit() {
                            self.released(cx);
                        } else if self.quitting.is_some() {
                            self.say(olo_kit::words::tr("Mail quits once the message being sent has gone."), cx);
                        } else {
                            self.say(olo_kit::words::tr("Mail closes its window once the message being sent has gone."), cx);
                        }
                    }
                }
                // (Cancelled, or a composer's save failed: Mail stays, as
                // a cancelled “save changes?” keeps it.)
                Do::Ended => {
                    for (_, c) in &self.composers {
                        c.messenger().send(crate::composer::Said::ActOver);
                    }
                    if self.quitting.is_some() || self.closing {
                        let quitting = self.quitting;
                        olo_kit::View::message(self, Msg::QuitCancelled(quitting), cx);
                    }
                }
                Do::NewFiles(..) => {}
                // (No composer holds it up, but a reply or a message is still
                // being sent or filed: Mail agrees once it has gone, as its
                // Quit waits for it.)
                Do::Answer(ending, olo_kit::SessionEndAnswer::Agreed) if !self.at_rest() => self.session_agreed = Some(ending),
                // (Changed while Mail held that agreement, which app_server
                // never had: the act counts again, a composer opened
                // since with the rest, as the session's asking would
                // start it.)
                Do::Answer(ending, olo_kit::SessionEndAnswer::Withdrew) if self.session_agreed == Some(ending) => {
                    self.session_agreed = None;
                    self.composers.retain(|(_, c)| c.is_open());
                    let docs = self.composers.iter().map(|(n, _)| *n).collect();
                    todo.extend(self.save_all.act.start_session(docs, ending));
                }
                Do::Answer(ending, answer) => {
                    self.session_agreed = None;
                    // (Withdrawn, whatever withdrew it: kept until Mail is
                    // asked again, so a reply that fails meanwhile refuses
                    // then. A failure already noted for the act stays.)
                    if answer == olo_kit::SessionEndAnswer::Withdrew && self.withdrawn.is_none_or(|(e, _)| e != ending) {
                        self.withdrawn = Some((ending, false));
                    }
                    answer_session(ending, answer);
                }
            }
        }
    }
}

/// What tests see of the question.
/// Mail's answer to the session's end, to app_server.
pub(crate) fn answer_session(ending: olo_kit::SessionEnding, answer: olo_kit::SessionEndAnswer) {
    #[cfg(test)]
    tests_seam::answered(answer);
    ending.answer(answer);
}

#[cfg(test)]
pub(crate) mod tests_seam {
    use std::sync::{Mutex, mpsc};

    use olo_kit::{SessionEndAnswer, WindowHandle, widgets::SaveAllQuestion};

    pub static ASKED: Mutex<Option<mpsc::Sender<WindowHandle<SaveAllQuestion>>>> = Mutex::new(None);
    pub static WORDING: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>, mpsc::Sender<()>)>> = Mutex::new(None);

    pub fn wording() -> Option<mpsc::Sender<()>> {
        let (ready, pause, posted) = WORDING.lock().unwrap().take()?;
        ready.send(()).unwrap();
        pause.recv_timeout(HANG_GUARD).unwrap();
        Some(posted)
    }
    /// What Mail answered the session's end, as app_server hears it.
    pub static ANSWERED: Mutex<Option<mpsc::Sender<SessionEndAnswer>>> = Mutex::new(None);

    pub fn answered(answer: SessionEndAnswer) {
        if let Some(to) = ANSWERED.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = to.send(answer);
        }
    }

    /// An assistant's reply as a test gives it, in place of the send to
    /// the mail server: its worker waits as it starts until the test
    /// gives the result, and again once it has told Mail, until the test
    /// lets it end ([`hold_reply`]).
    pub struct Reply {
        started: mpsc::Sender<()>,
        result: mpsc::Receiver<Result<String, String>>,
        told: mpsc::Sender<()>,
        end: mpsc::Receiver<()>,
    }

    /// The test's ends of a held reply.
    pub struct HeldReply {
        /// Hears that the worker has started.
        pub started: mpsc::Receiver<()>,
        /// Gives the worker its result.
        pub result: mpsc::Sender<Result<String, String>>,
        /// Hears that the worker has told Mail how the reply went.
        pub told: mpsc::Receiver<()>,
        /// Lets the worker end (dropped, too).
        pub end: mpsc::Sender<()>,
    }

    static REPLY: Mutex<Option<Reply>> = Mutex::new(None);
    static TOLD: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>> = Mutex::new(None);
    const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);

    /// The next reply approved is held ([`Reply`]).
    pub fn hold_reply() -> HeldReply {
        let (started, started_rx) = mpsc::channel();
        let (result_tx, result) = mpsc::channel();
        let (told, told_rx) = mpsc::channel();
        let (end_tx, end) = mpsc::channel();
        *REPLY.lock().unwrap_or_else(|e| e.into_inner()) = Some(Reply { started, result, told, end });
        HeldReply { started: started_rx, result: result_tx, told: told_rx, end: end_tx }
    }

    /// The reply's result: the test's, if it holds the reply, else `send`'s.
    pub fn reply(send: impl FnOnce() -> Result<String, String>) -> Result<String, String> {
        let Some(held) = REPLY.lock().unwrap_or_else(|e| e.into_inner()).take() else { return send() };
        let _ = held.started.send(());
        let result = held.result.recv_timeout(HANG_GUARD).unwrap_or_else(|_| Err("the test never gave the reply's result".into()));
        *TOLD.lock().unwrap_or_else(|e| e.into_inner()) = Some((held.told, held.end));
        result
    }

    /// The worker has told Mail: held there until the test lets it end.
    pub fn told() {
        let Some((told, end)) = TOLD.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
        let _ = told.send(());
        let _ = end.recv_timeout(HANG_GUARD);
    }

    pub fn hear_answers() -> mpsc::Receiver<SessionEndAnswer> {
        let (to, from) = mpsc::channel();
        *ANSWERED.lock().unwrap_or_else(|e| e.into_inner()) = Some(to);
        from
    }

    pub fn asked(question: WindowHandle<SaveAllQuestion>) {
        if let Some(to) = ASKED.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = to.send(question);
        }
    }

    pub fn hear() -> mpsc::Receiver<WindowHandle<SaveAllQuestion>> {
        let (to, from) = mpsc::channel();
        *ASKED.lock().unwrap_or_else(|e| e.into_inner()) = Some(to);
        from
    }
}
