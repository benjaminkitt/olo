//! Save All in Mail: Quit, Mail ▸ Close and Deskbar's Close All over the
//! composers with changes, asked once ([`olo_kit::save_all`]). Each is
//! saved as a draft, as Save Draft does; its row goes to “Drafts”. A
//! composer sending its message or saving its draft is never listed: the
//! act waits for it, and a failure there ends the act with the
//! composer's own words.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use olo_kit::{
    Cx, WindowId,
    save_all::{Act, Count, Do, OneWord, ToWindow, Turn},
    widgets::{Goes, Kind, SaveAll, SaveAllEvent, UnsavedDoc, ask_to_save_all},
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
    Asked(Turn, olo_kit::WindowHandle<olo_kit::widgets::SaveAllQuestion>),
    Question(Turn, SaveAllEvent),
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
            Word::Asked(turn, question) => return act.asked(turn, question),
            Word::Question(turn, event) => act.event(turn, event),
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
                // (Asked from a worker: wording the question reads the
                // usual folders' names from the disk.)
                Do::Ask { turn, leaving, rows } => {
                    let drafts: olo_kit::SharedString = olo_kit::words::tr("Drafts").into();
                    let docs = rows.iter().map(|(id, row)| UnsavedDoc { id: *id, name: row.name.clone().into(), goes: Goes::To(drafts.clone()), bytes: None }).collect();
                    self.save_all.act.planned(turn, rows.iter().map(|(id, _)| (*id, ())).collect::<BTreeMap<_, _>>());
                    let mail = cx.messenger();
                    std::thread::spawn(move || {
                        let app = mail.map(move |event| Msg::SaveAll(Carried::new(Word::Question(turn, event))));
                        let question = ask_to_save_all(SaveAll { app: "Mail", leaving, kind: Kind::Messages, docs, folder: None, note: None }, app);
                        #[cfg(test)]
                        tests_seam::asked(question.clone());
                        mail.send(Msg::SaveAll(Carried::new(Word::Asked(turn, question))));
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
                Do::NewFiles(_) => {}
            }
        }
    }
}

/// What tests see of the question.
#[cfg(test)]
pub(crate) mod tests_seam {
    use std::sync::{Mutex, mpsc};

    use olo_kit::{WindowHandle, widgets::SaveAllQuestion};

    pub static ASKED: Mutex<Option<mpsc::Sender<WindowHandle<SaveAllQuestion>>>> = Mutex::new(None);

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
