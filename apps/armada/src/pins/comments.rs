//! The Comments pane (#186): one thread a pin, each a card, in the board's order. One card
//! is open at a time, with every comment and a field to write in; the rest say their pin, how
//! many comments are new and the latest, cut to two lines. Resolved threads are under one
//! heading at the end, folded. The host keeps the threads and gives each comment to the
//! agents it goes to; what became of it is a quiet line under the person's own comment.

use std::collections::BTreeMap;

use olo_armada_proto::pin_board::{COMMENT_CHANGED, LEFT, PinComment, PinCommentAsk, PinCommentsWhich, PinReceipt, PinThreadFull, PinThreads, Reader, ReceiptState, TAKES_NO_WORDS, page_order};
use olo_kit::widgets::{Button, TextField, TextFieldEvent, Tone, group_heading};
use olo_theme::Hue;
use serde::{Deserialize, Serialize};

use super::*;

/// The pane's width, and its gap from the board.
pub(crate) const PANE_W: f32 = 300.0;
pub(crate) const PANE_GAP: f32 = GUTTER;
/// The least the board keeps beside the pane: narrower, the pane takes its place.
pub(crate) const BOARD_LEAST: f32 = 440.0;
/// Inside the pane's well.
const WELL_INSET: f32 = 8.0;
/// Inside a card, between two, and from a card's name to its comments.
const CARD_INSET: f32 = 10.0;
const CARD_GAP: f32 = 8.0;
/// A comment's mark, where its name and words start (from the card's inset), its head line's
/// height and the room between two comments.
const MARK: f32 = olo_kit::person::MARK_ROW;
const NAME_AT: f32 = 22.0;
const HEAD_ROW: f32 = 18.0;
const BETWEEN: f32 = 10.0;
/// What stands at the right end of a comment's head line: the menu mark's room, and a new
/// comment's dot with its gap from the time.
const MENU_MARK: f32 = 16.0;
const NEW_DOT: f32 = 6.0;
const NEW_ROOM: f32 = NEW_DOT + 5.0;
/// How far in the words of a line that begins with a small mark are (a receipt, who resolved
/// a thread), and the middle of that mark.
const MARKED_WORDS: f32 = 15.0;
const MARK_MIDDLE: f32 = 5.0;
/// The least height of the text view a comment is written in, and of the one it is edited in,
/// how many lines either grows to before it scrolls, and how far in its words are.
const WRITE_LEAST: f32 = 52.0;
const EDIT_LEAST: f32 = 58.0;
const WRITE_LINES: usize = 5;
const WRITE_INSET: (f32, f32) = (8.0, 5.0);
/// The width of the card's small buttons: Resolve and Reopen, and the least of the rest.
const RESOLVE_W: f32 = 62.0;
const BUTTON_LEAST: f32 = 58.0;
/// How many lines of receipts a comment shows, each a state.
const MOST_RECEIPT_LINES: usize = 3;

/// What the pane keeps between two drawings of it.
#[derive(Default)]
pub(crate) struct Comments {
    pub(crate) shown: bool,
    /// The pin whose card is open.
    pub(crate) card: Option<String>,
    /// The project's threads, by pin, as the host last said them.
    pub(crate) threads: BTreeMap<String, Rc<PinThreadFull>>,
    /// When it last said each (`PinThreads::said`), of those said since it last gave the
    /// whole list: a pin that is gone too. What was read before and is heard after changes
    /// nothing.
    said: BTreeMap<String, u64>,
    /// And when it last gave the whole list, on this connection: none till it has.
    listed: Option<u64>,
    /// The project they are of, once they came.
    pub(crate) fetched: Option<String>,
    /// The project they were last asked for. A failure (`failed`) isn't asked again by itself,
    /// only on another connection or as the person shows the pane or a card: a draw that asked
    /// again at each failure would never end.
    asked: Option<String>,
    failed: bool,
    /// The ask of the whole list made last: `failed` is of that one.
    list: Option<u64>,
    /// What is written in the open card, and its pin.
    field: Option<(PinOf, Writing)>,
    /// The foot of the open card, its text view and buttons, as something the keyboard is in.
    foot: olo_kit::FocusHandle,
    /// The pin whose foot is drawn open, to write in.
    foot_open: Option<String>,
    /// A mouse button is held down, anywhere in the window.
    pressed: bool,
    /// The open card's comments being edited, each in a text view of its own.
    editing: BTreeMap<u64, Editing>,
    /// Unsent comments belong to a particular pin ([`PinOf::comment_key`]).
    drafts: BTreeMap<String, String>,
    /// An edit belongs to a comment ID on that host and project.
    edits: BTreeMap<String, Edit>,
    /// The comment whose deletion is being asked about.
    deleting: Option<u64>,
    /// The comment whose menu is open from its mark.
    menu: Option<u64>,
    resolved_open: bool,
    pub(crate) scroll: ScrollHandle,
    /// How many times the host was asked something of a thread, and the ask that takes a
    /// comment, or an edit, to it now ([`AskedAt::ask`]).
    asks: u64,
    sending: Option<u64>,
    saving: Option<u64>,
    /// The connection and request still waiting for an answer for each pin.
    sent: BTreeMap<String, (u64, u64)>,
    /// The edits sent whose comments' words may be the old ones here. The host's answer settles
    /// one, or, where that never came or was that the comment had changed, a whole list asked for
    /// after it: each by itself, so one refused says nothing of those sent before it.
    unsettled: Vec<SentEdit>,
    /// The last comment the person had seen of the open card's thread as it opened: those
    /// after it keep their dot while it stays open. None till the thread has come.
    seen_then: Option<u64>,
    /// The last comment drawn on the open card: the thread is read as far as that.
    drawn: Option<u64>,
    /// The card to bring into view, once laid out, and how many times one was: the key of the
    /// node over it that says where it is, laid out anew at each.
    reveal: Option<String>,
    reveals: u64,
    /// The pane has the board's place: the page is too narrow for both.
    pub(super) alone: bool,
}

impl Comments {
    /// How many times the host was asked something of a thread.
    #[cfg(test)]
    pub(crate) fn lists_asked(&self) -> u64 {
        self.asks
    }

    /// Pin `pin`'s thread (none: gone with it) as the host had it at `said`. False where the
    /// pane has a later word of it.
    fn heard(&mut self, said: u64, pin: &str, thread: Option<PinThreadFull>) -> bool {
        if self.said.get(pin).copied().or(self.listed).is_some_and(|last| said < last) {
            return false;
        }
        self.said.insert(pin.to_owned(), said);
        match thread {
            Some(thread) => self.threads.insert(pin.to_owned(), Rc::new(thread)),
            None => self.threads.remove(pin),
        };
        true
    }

    /// The project's threads, all of them, as the host had them at `said`: what it said of
    /// one since stands.
    fn heard_all(&mut self, said: u64, threads: Vec<PinThreadFull>) {
        if self.listed.is_some_and(|last| said < last) {
            return;
        }
        self.listed = Some(said);
        self.said.retain(|_, at| *at > said);
        let mut now: BTreeMap<String, Rc<PinThreadFull>> = threads.into_iter().map(|t| (t.pin.clone(), Rc::new(t))).collect();
        for pin in self.said.keys() {
            match self.threads.remove(pin) {
                Some(thread) => now.insert(pin.clone(), thread),
                None => now.remove(pin),
            };
        }
        self.threads = now;
    }

    /// Of the edits of one comment made from the same revision that no answer settles, the last
    /// alone is kept, however often the person saved it again: that is the one the words written
    /// there now went with, and it says as well as all of them that one may be done yet.
    fn last_unsettled(&mut self) {
        let last: BTreeMap<(String, Option<u64>), u64> = self.unsettled.iter().filter(|sent| sent.stands != Stands::Going).map(|sent| ((sent.of.clone(), sent.rev), sent.ask)).collect();
        self.unsettled.retain(|sent| sent.stands == Stands::Going || last[&(sent.of.clone(), sent.rev)] == sent.ask);
    }
}

/// The pane as the window was left, for it to come back as it was.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Saved {
    shown: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    card: Option<String>,
    /// Once checked, an older draft with no known owner stays under its
    /// original key. A visit in a later window cannot claim its words.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    drafts_checked: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    drafts: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    edits: BTreeMap<String, Edit>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unsettled: Vec<SentEdit>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    resolved_open: bool,
}

impl Saved {
    pub(crate) fn is_empty(&self) -> bool {
        *self == Saved::default()
    }
}

#[cfg(test)]
#[test]
fn replacing_a_pin_keeps_its_comment_draft_and_late_answer_off_the_new_card() {
    use crate::pins::tests::{board_host, conn_to, host_dir, pin, pins_host_saying};
    use crate::projects::test_host::{WAIT, ask};
    use std::sync::{Arc, Mutex, mpsc};

    let _lint = olo_kit::lint::Lint::new();
    let dir = host_dir("comment-owner");
    let socket = dir.join("d.sock");
    let (sent, asked) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let resume = Arc::new(Mutex::new(resume));
    let (_host, _) = pins_host_saying(&socket, Vec::new(), 0, move |req| {
        if let Request::PinComment { ask: PinCommentAsk::Add { text }, .. } = req {
            sent.send(text.clone()).unwrap();
            resume.lock().unwrap().recv_timeout(WAIT).unwrap();
        }
        matches!(req, Request::PinComments { .. } | Request::PinComment { .. }).then(|| Ok(ResponseData::PinComments(PinThreads::default())))
    });
    let plan = pin("plan", "Plan", false, serde_json::json!({"type":"text","text":"Friday"}), serde_json::Value::Null, 1);
    let new = PinInfo { created_at: 2, updated_at: 2, ..plan.clone() };
    let conn = conn_to(&socket);
    let original = plan.clone();
    let window = olo_kit::open_window(olo_kit::WindowOptions::new("Armada", 1280., 800.), move |cx| board_host(cx, vec![original], Vec::new(), conn));
    let write = |pin, words: &'static str| ask(&window, move |app, cx| {
        app.pins_came(vec![pin], cx);
        app.show_comments(Some("plan".into()), true, cx);
        let field = &app.pins_pane.comments.field.as_ref().unwrap().1.field;
        let previous = field.read(cx).text().to_owned();
        field.update(cx, |f, cx| f.set_text(words, cx));
        previous
    });
    assert_eq!(write(plan.clone(), " Keep the first draft "), "");
    let on_new = write(new.clone(), "The other draft");
    let on_return = write(plan, "Same words");
    ask(&window, |app, cx| app.thread_message(ThreadMsg::Send, cx));
    assert_eq!(asked.recv_timeout(WAIT).unwrap(), "Same words");
    let while_sending = write(new, "Same words");
    release.send(()).unwrap();
    olo_kit::lint::until_drawn(&window, "the old comment's answer", |app, _| app.pins_pane.comments.sent.is_empty());
    let after = ask(&window, |app, cx| app.pins_pane.comments.field.as_ref().unwrap().1.field.read(cx).text().to_owned());
    window.close();
    assert_eq!([on_new, on_return, while_sending, after], ["", " Keep the first draft ", "The other draft", "Same words"]);
}

/// A text view words are written in, and what scrolls it.
struct Writing {
    field: Child<TextField>,
    scroll: ScrollHandle,
}

impl Writing {
    fn new(cx: &mut Cx<ArmadaApp>, name: &'static str, hint: &'static str, text: String) -> Writing {
        let scroll = ScrollHandle::default();
        // (Return is a new line: ⌘Return sends.)
        let field = cx.new_view(|_| TextField::new().name(name).multiline(false).scrolled_by(&scroll).hint(hint).with_text(text));
        cx.subscribe(&field, |_, event: &TextFieldEvent, cx| {
            if matches!(event, TextFieldEvent::Changed) {
                cx.invalidate();
            }
        });
        Writing { field, scroll }
    }

    /// What is written in it, less the space round it.
    fn text(&self, cx: &olo_kit::WindowCx) -> String {
        self.field.read(cx).text().trim().to_owned()
    }
}

/// An open comment's words being edited, and the comment's revision they are made from
/// ([`PinComment::rev`]): saved, they take the place of those alone.
struct Editing {
    writing: Writing,
    rev: Option<u64>,
    /// The ask that took them to the host last: none for words opened since, though others of
    /// the same comment are on their way.
    sent: Option<u64>,
}

impl Editing {
    fn new(cx: &mut Cx<ArmadaApp>, Edit { text, rev, sent }: Edit) -> Editing {
        Editing { writing: Writing::new(cx, "Edit Comment", "", text), rev, sent }
    }

    fn left(&self, cx: &olo_kit::WindowCx) -> Edit {
        Edit { text: self.writing.field.read(cx).text().to_owned(), rev: self.rev, sent: self.sent }
    }
}

/// [`Editing`], its card closed.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Edit {
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    rev: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sent: Option<u64>,
}

/// An edit sent to the host: of which comment, by host, project and comment ([`draft_key`]), on
/// which connection, by which ask, its words, and the revision they were made from. (As the
/// window is opened anew, on none of its connections, its answer lost.)
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct SentEdit {
    of: String,
    #[serde(skip)]
    link: u64,
    ask: u64,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    rev: Option<u64>,
    #[serde(skip)]
    stands: Stands,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Stands {
    /// On its way.
    Going,
    /// Its answer never came: done, or not, or still to be.
    #[default]
    Unknown,
    /// Its answer never came, and a list asked for since has the revision it was made from: not
    /// done, or still to be. No more is known of it till the comment has another, which it
    /// can't take the place of.
    Adrift,
    /// Refused, the person told: the comment had other words than those it was made from.
    Refused,
}

/// Why something asked of a thread wasn't done.
#[derive(Clone, Debug)]
pub enum NotDone {
    /// No answer came: it may have been.
    Unanswered,
    /// The host's words for what failed there, or on the way to its daemon: it may have been done
    /// before that.
    Unsure(String),
    /// The comment has other words than those its edit was made from.
    Changed,
    /// The host's words for it.
    Refused(String),
}

/// What a text view of the pane is for.
#[derive(Clone, Copy, PartialEq)]
enum WrittenIn {
    /// A comment on the open card's pin.
    Card,
    /// This comment, edited.
    Edit(u64),
}

/// What was asked of a thread, for its answer.
#[derive(Clone, Debug, PartialEq)]
pub enum Asked {
    /// Pin `0`'s thread was given the comment `1`.
    Added(PinOf, String),
    /// Comment `0`'s words were changed to `1`, from those of its revision `2`.
    Edited(u64, String, Option<u64>),
    /// The thread was read: nothing is said of its failure, and it is asked again as the card
    /// is next left.
    Read,
    Other,
}

/// Where a thread was asked about: the connection ([`PinsPane::link`]), the host's key, the
/// project, and which of the window's asks it was. Its answer, heard with another project or
/// connection in front, is no news of what the pane shows.
#[derive(Clone, Debug, PartialEq)]
pub struct AskedAt {
    link: u64,
    host: String,
    tree: String,
    ask: u64,
}

#[derive(Clone)]
pub enum ThreadMsg {
    /// The project's threads, from the host.
    Fetched(AskedAt, Result<PinThreads, String>),
    /// A card opened or closed.
    Open(String),
    /// What the open card has written in it sent.
    Send,
    /// The host's answer to what was asked of a thread.
    Answered(AskedAt, Asked, Result<PinThreads, NotDone>),
    /// A comment edited, its text view opened or given the keyboard; its words saved; its text
    /// view put away.
    Edit(u64),
    SaveEdit(u64),
    CancelEdit(u64),
    Delete(u64),
    DeleteAnswered(bool),
    /// A thread resolved (`true`) or reopened.
    Resolve(String, bool),
    ShowResolved(bool),
    /// The board brought to a pin.
    Go(String),
    /// What the open card has written in it put away, and the card with it where its pin has
    /// no comments.
    CancelWriting,
    /// Escape in the text view a comment is edited in (none: the card's own): what was being
    /// written is put away where there is nothing in it to lose; else the keyboard leaves it
    /// and the words stay.
    Escape(Option<u64>),
    /// A comment's menu: under its mark, or at a place (one with no size).
    Menu(u64, Bounds<Pixels>),
    MenuClosed,
}

/// Edits use the comment ID. Older windows used the same format for new
/// comments with the pin name in place of the ID.
fn draft_key(host: &str, tree: &str, pin: &str) -> String {
    format!("{host}\0{tree}\0{pin}")
}

impl PinOf {
    fn comment_key(&self) -> String {
        format!("{}\0{}\0{}\0{}", self.host, self.tree, self.name, self.made)
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// When a comment was written (or deleted), as the pane says it: the time today, else the
/// day.
pub(crate) fn when_said(at_ms: i64) -> String {
    olo_kit::when::short(at_ms.div_euclid(1000), olo_kit::when::now(), olo_kit::when::twenty_four_hour())
}

/// A comment's receipts, as its quiet lines say them: a line for each state (for each reason,
/// of those not delivered), those that went least far first, at most [`MOST_RECEIPT_LINES`].
fn receipt_lines(receipts: &[PinReceipt]) -> Vec<(ReceiptState, String)> {
    let mut lines: Vec<(ReceiptState, Option<&str>)> = receipts.iter().map(|r| (r.state, r.why.as_deref())).collect();
    lines.sort_by_key(|(state, why)| (state.rank(), *why));
    lines.dedup();
    lines.truncate(MOST_RECEIPT_LINES);
    lines
        .into_iter()
        .map(|(state, why)| {
            let of: Vec<&PinReceipt> = receipts.iter().filter(|r| r.state == state && r.why.as_deref() == why).collect();
            let names = of.iter().map(|r| r.to.as_str()).collect::<Vec<_>>();
            let names = match names.as_slice() {
                [rest @ .., last] if !rest.is_empty() => olo_kit::tr!("{} and {}", rest.join(", "), last),
                names => names.concat(),
            };
            let said = match state {
                ReceiptState::Delivered => {
                    let at = of.iter().filter_map(|r| r.at).max();
                    match at {
                        Some(at) => olo_kit::tr!("Delivered to {} · {}", names, when_said(at)),
                        None => olo_kit::tr!("Delivered to {}", names),
                    }
                }
                // (Several names are a plural subject in every language, whatever their count.)
                ReceiptState::Waiting if of.len() == 1 => olo_kit::tr!("{} is in the middle of a step. It reads this when the step ends.", names),
                ReceiptState::Waiting => olo_kit::tr!("{} are in the middle of a step. Each reads this when its step ends.", names),
                ReceiptState::Kept if of.len() == 1 => olo_kit::tr!("Kept for {} until it runs again", names),
                ReceiptState::Kept => olo_kit::tr!("Kept for {} until they run again", names),
                ReceiptState::NotDelivered => match why {
                    Some(LEFT) if of.len() == 1 => olo_kit::tr!("Not delivered: {} has left the project", names),
                    Some(LEFT) => olo_kit::tr!("Not delivered: {} have left the project", names),
                    Some(TAKES_NO_WORDS) if of.len() == 1 => olo_kit::tr!("Not delivered: {} is a command and takes no messages", names),
                    Some(TAKES_NO_WORDS) => olo_kit::tr!("Not delivered: {} are commands and take no messages", names),
                    Some(why) => olo_kit::tr!("Not delivered to {}: {}", names, why),
                    None => olo_kit::tr!("Not delivered to {}", names),
                },
            };
            (state, said)
        })
        .collect()
}

impl ArmadaApp {
    /// The pane shown at pin `pin`'s card (its field focused, to `write`), or shown or put
    /// away.
    pub(super) fn show_comments(&mut self, pin: Option<String>, write: bool, cx: &mut Cx<Self>) {
        if !self.pins_comments_kept() {
            return;
        }
        if pin.is_none() && self.pins_pane.comments.shown {
            self.leave_card(cx);
            self.pins_pane.comments.shown = false;
            return cx.invalidate();
        }
        self.threads_wanted();
        match pin {
            None => self.pins_pane.comments.shown = true,
            Some(pin) => {
                self.pins_pane.comments.shown = true;
                if self.pins_pane.comments.card.as_deref() != Some(pin.as_str()) {
                    self.open_card(pin.clone(), cx);
                }
                // (A resolved thread is under Resolved.)
                if self.pins.iter().find(|p| p.name == pin).and_then(|p| p.thread.as_ref()).is_some_and(|t| t.resolved.is_some()) {
                    self.pins_pane.comments.resolved_open = true;
                }
                self.card_asked_for(pin.clone());
                if write {
                    self.card_field(&pin, cx);
                    if let Some((_, writing)) = &self.pins_pane.comments.field {
                        writing.field.focus(cx);
                    }
                }
            }
        }
        self.fetch_threads(cx);
        cx.invalidate();
    }

    /// Card `pin` to be brought into view as it is next laid out.
    fn card_asked_for(&mut self, pin: String) {
        self.pins_pane.comments.reveal = Some(pin);
        self.pins_pane.comments.reveals += 1;
    }

    /// The board where the pane has its place: the pane put away, for what is on the board.
    pub(super) fn board_back(&mut self, cx: &mut Cx<Self>) {
        if self.pins_pane.comments.shown && self.pins_pane.comments.alone {
            self.leave_card(cx);
            self.pins_pane.comments.shown = false;
        }
    }

    /// The threads asked for by the person: where asking failed, it is tried again.
    fn threads_wanted(&mut self) {
        let comments = &mut self.pins_pane.comments;
        if std::mem::take(&mut comments.failed) {
            comments.asked = None;
        }
    }

    /// The project's threads asked of the host, once a project and connection, as the pane is
    /// first shown.
    fn fetch_threads(&mut self, cx: &mut Cx<Self>) {
        let comments = &mut self.pins_pane.comments;
        let Some(tree_id) = self.active_tree.clone() else { return };
        if comments.asked.as_deref() == Some(tree_id.as_str()) {
            return;
        }
        let Some(conn) = self.conn.clone() else { return };
        comments.asked = Some(tree_id.clone());
        let at = self.asked_at(&tree_id);
        self.pins_pane.comments.list = Some(at.ask);
        let (messenger, from) = (cx.messenger(), Arc::downgrade(&conn));
        cx.work(
            move || match conn.call_reply(Request::PinComments { tree_id, name: None, which: PinCommentsWhich::All }) {
                Ok(reply) if reply.ok => Ok(match reply.data {
                    Some(ResponseData::PinComments(threads)) => threads,
                    _ => PinThreads::default(),
                }),
                Ok(reply) => Err(reply.error.unwrap_or_else(|| olo_kit::words::tr("daemon error").into())),
                Err(trouble) => {
                    messenger.send(Msg::CallTrouble(from, trouble));
                    Err(String::new())
                }
            },
            move |answer| Msg::Pins(PinsMsg::Thread(ThreadMsg::Fetched(at, answer))),
        );
    }

    /// The project's threads asked for again, for what became of an edit that isn't told by its
    /// own answer.
    fn fetch_threads_again(&mut self, cx: &mut Cx<Self>) {
        (self.pins_pane.comments.asked, self.pins_pane.comments.failed) = (None, false);
        self.fetch_threads(cx);
    }

    /// The next ask of a thread of project `tree`, for its answer to say which it is of.
    fn asked_at(&mut self, tree: &str) -> AskedAt {
        self.pins_pane.comments.asks += 1;
        AskedAt { link: self.pins_pane.link, host: self.host_key(), tree: tree.to_owned(), ask: self.pins_pane.comments.asks }
    }

    /// Whether an ask was of the project in front, on whichever connection to its host.
    fn asked_of_this(&self, at: &AskedAt) -> bool {
        self.active_tree.as_deref() == Some(at.tree.as_str()) && self.host_key() == at.host
    }

    /// A thread as the host had it at `said` (none: gone with its pin), from its push. Before
    /// the threads were asked for there is nothing to keep it beside: the answer has it.
    pub(crate) fn thread_came(&mut self, tree_id: &str, name: &str, thread: Option<PinThreadFull>, said: u64, cx: &mut Cx<Self>) {
        let comments = &mut self.pins_pane.comments;
        if self.active_tree.as_deref() == Some(tree_id) && comments.asked.as_deref() == Some(tree_id) && comments.heard(said, name, thread) {
            self.edits_heard();
            self.threads_changed();
            cx.invalidate();
        }
    }

    /// What the threads' change means for the open card and the comments being edited.
    fn threads_changed(&mut self) {
        self.seen_as_opened();
        self.edits_kept();
    }

    /// An edit is put away where its comment is no longer there to edit: known once the host
    /// has given the project's whole list, never by what came of other pins before it.
    fn edits_kept(&mut self) {
        let Some(tree) = &self.active_tree else { return };
        let here = draft_key(&self.host_key(), tree, "");
        let Comments { listed: Some(_), threads, editing, edits, .. } = &mut self.pins_pane.comments else { return };
        let there = |id: u64| threads.values().any(|t| t.comments.iter().any(|c| c.id == id && c.deleted.is_none()));
        editing.retain(|id, _| there(*id));
        edits.retain(|key, _| key.strip_prefix(&here).is_none_or(|id| id.parse().is_ok_and(there)));
    }

    /// The edits that would change nothing put away. (One whose thread hasn't come may.)
    fn edits_settled(&mut self, cx: &Cx<Self>) {
        let same: Vec<u64> = self.pins_pane.comments.editing.iter().filter(|(id, edit)| self.nothing_written(**id, edit, cx)).map(|(id, _)| *id).collect();
        self.pins_pane.comments.editing.retain(|id, _| !same.contains(id));
    }

    /// Whether comment `id` saved as `text` would be as it is. Not known while other words of
    /// it may be on their way, made from the revision shown: what is shown of it is what it was
    /// before them, and saved again it is what they can't take the place of.
    fn changes_nothing(&self, id: u64, text: &str) -> bool {
        let Some(comment) = self.comment(id).filter(|c| c.text.trim() == text) else { return false };
        self.unsettled(id).all(|sent| sent.rev.zip(comment.rev).is_some_and(|(from, now)| from != now))
    }

    /// Whether nothing is lost with `edit`, in place of comment `id`: it is the comment as it
    /// was opened, or it would change nothing.
    fn nothing_written(&self, id: u64, edit: &Editing, cx: &Cx<Self>) -> bool {
        let text = edit.writing.text(cx);
        self.changes_nothing(id, &text) || (edit.sent.is_none() && self.comment(id).is_some_and(|c| c.text.trim() == text))
    }

    /// The edits of comment `id` sent to the host and not settled yet, saved before the person
    /// went to another project and came back or since.
    fn unsettled(&self, id: u64) -> impl Iterator<Item = &SentEdit> {
        let of = self.active_tree.as_deref().map(|tree| draft_key(&self.host_key(), tree, &id.to_string()));
        self.pins_pane.comments.unsettled.iter().filter(move |sent| of.as_ref() == Some(&sent.of))
    }

    /// Whether what is written in place of comment `id` can't be saved yet: a save is on its
    /// way, or the list that says what became of one is. (Where that didn't come either, or
    /// couldn't say, it can: the host puts it only in place of the words it was made from.)
    fn saves(&self, id: u64) -> bool {
        let comments = &self.pins_pane.comments;
        let waits = |sent: &SentEdit| match sent.stands {
            Stands::Adrift => false,
            Stands::Going if sent.link == self.pins_pane.link => true,
            _ => !comments.failed,
        };
        comments.saving.is_some() || self.unsettled(id).any(waits)
    }

    /// The edits of project `at` whose answer won't settle them, settled by the list asked for
    /// as `at`: those an earlier connection took, and those asked before it that weren't
    /// answered, or were refused. The words that were sent, where they are written there still,
    /// changed since or not, are made from those the list has where those are the ones sent, or
    /// the person was told of them; else from the ones they were, for the host to say that they
    /// changed. (Words opened since are made from what was shown then.) One made from the
    /// revision the list still has may be done yet ([`Stands::Adrift`]).
    fn edits_listed(&mut self, at: &AskedAt) {
        self.edits_told(at, |sent, _| sent.link < at.link || (sent.stands != Stands::Going && sent.ask < at.ask));
    }

    /// The edits of the project in front whose comment has a later revision by now than the one
    /// they were made from, told by whatever the host said of its thread last: each is done, or
    /// can't be any more. One on its way here is left to its answer, and one refused to the list
    /// asked for then.
    fn edits_heard(&mut self) {
        let Some(tree) = self.active_tree.clone().filter(|_| !self.pins_pane.comments.unsettled.is_empty()) else { return };
        let at = AskedAt { link: self.pins_pane.link, host: self.host_key(), tree, ask: self.pins_pane.comments.asks };
        self.edits_told(&at, |sent, comment| {
            let left = sent.stands == Stands::Refused || (sent.stands == Stands::Going && sent.link == at.link);
            !left && comment.and_then(|c| c.rev).zip(sent.rev).is_some_and(|(now, from)| now > from)
        });
    }

    /// The edits of project `at` that `are` told of by their comments as they are here, settled so
    /// ([`Self::edits_listed`]).
    fn edits_told(&mut self, at: &AskedAt, are: impl Fn(&SentEdit, Option<&PinComment>) -> bool) {
        let here = draft_key(&at.host, &at.tree, "");
        for sent in std::mem::take(&mut self.pins_pane.comments.unsettled) {
            let id = sent.of.strip_prefix(&here).and_then(|id| id.parse().ok());
            let comment = id.and_then(|id| self.comment(id));
            if id.is_none() || !are(&sent, comment) {
                self.pins_pane.comments.unsettled.push(sent);
                continue;
            }
            let (Some(id), Some(comment)) = (id, comment) else { continue };
            let (rev, told) = (comment.rev, sent.stands == Stands::Refused || comment.text.trim() == sent.text);
            if sent.stands != Stands::Refused && rev.is_some() && rev == sent.rev {
                self.pins_pane.comments.unsettled.push(SentEdit { stands: Stands::Adrift, ..sent });
            } else if told && let Some(made_from) = self.made_from(at, id, sent.ask) {
                *made_from = rev;
            }
        }
        self.pins_pane.comments.last_unsettled();
    }

    /// The revision that what is written in place of comment `id` of project `at` is made from,
    /// where it is what `ask` took to the host.
    fn made_from(&mut self, at: &AskedAt, id: u64, ask: u64) -> Option<&mut Option<u64>> {
        let of_this = self.asked_of_this(at);
        let Comments { editing, edits, .. } = &mut self.pins_pane.comments;
        let (rev, sent) = match editing.get_mut(&id).filter(|_| of_this) {
            Some(edit) => (&mut edit.rev, edit.sent),
            None => edits.get_mut(&draft_key(&at.host, &at.tree, &id.to_string())).map(|edit| (&mut edit.rev, edit.sent))?,
        };
        (sent == Some(ask)).then_some(rev)
    }

    /// Whether what is written on card `pin` can't be sent yet: a comment is on its way, or it is
    /// this card's own, sent before the person went to another project and came back.
    fn sends(&self, pin: &str) -> bool {
        let Comments { sending, sent, field, .. } = &self.pins_pane.comments;
        let own = || field.as_ref().filter(|(of, _)| of.name == pin).and_then(|(of, _)| sent.get(&of.comment_key()));
        sending.is_some() || own().is_some_and(|(link, _)| *link == self.pins_pane.link)
    }

    /// The text view comment `id` is edited in, there again with the words left in it unsaved,
    /// where there are any.
    fn edit_left(&mut self, id: u64, cx: &mut Cx<Self>) {
        if self.pins_pane.comments.edits.is_empty() || self.pins_pane.comments.editing.contains_key(&id) {
            return;
        }
        let Some(tree) = &self.active_tree else { return };
        let key = draft_key(&self.host_key(), tree, &id.to_string());
        if let Some(edit) = self.pins_pane.comments.edits.remove(&key) {
            self.pins_pane.comments.editing.insert(id, Editing::new(cx, edit));
        }
    }

    /// Another project chosen: what the pane showed of this one goes with it, its open card
    /// left. What was written and not sent, or not saved, is kept.
    pub(crate) fn comments_left(&mut self, cx: &mut Cx<Self>) {
        self.leave_card(cx);
        let left = std::mem::take(&mut self.pins_pane.comments);
        self.pins_pane.comments = Comments { shown: left.shown, drafts: left.drafts, edits: left.edits, sent: left.sent, unsettled: left.unsettled, asks: left.asks, ..Default::default() };
    }

    /// Another connection: the threads are asked for again, for what this window wasn't told
    /// of while it had none. The host may be another run of its daemon, which counts what it
    /// says from its own start.
    pub(crate) fn comments_reconnected(&mut self) {
        let comments = &mut self.pins_pane.comments;
        (comments.asked, comments.failed, comments.sending, comments.saving) = (None, false, None, None);
        comments.said.clear();
        comments.listed = None;
    }

    /// The pane as the window is left.
    pub(crate) fn comments_saved(&self, cx: &Cx<Self>) -> Saved {
        let comments = &self.pins_pane.comments;
        let (mut drafts, mut edits) = (comments.drafts.clone(), comments.edits.clone());
        if let Some((pin, writing)) = &comments.field
            && !writing.field.read(cx).text().is_empty()
        {
            drafts.insert(pin.comment_key(), writing.field.read(cx).text().to_owned());
        }
        if let Some(tree) = &self.active_tree {
            let key = |of: &str| draft_key(&self.host_key(), tree, of);
            edits.extend(comments.editing.iter().map(|(id, edit)| (key(&id.to_string()), edit.left(cx))));
        }
        Saved { shown: comments.shown, card: comments.card.clone(), drafts_checked: !drafts.is_empty(), drafts, edits, unsettled: comments.unsettled.clone(), resolved_open: comments.resolved_open }
    }

    /// The pane as the window was left. (Its asks go on from those there were, so that the first
    /// list is one asked for after them.)
    pub(crate) fn comments_restored(&mut self, saved: Saved) {
        let Saved { shown, card, drafts_checked, mut drafts, edits, unsettled, resolved_open } = saved;
        if !drafts_checked {
            let identified: Vec<_> = drafts.keys().filter_map(|key| {
                let (host, rest) = key.split_once('\0')?;
                let (tree, name) = rest.split_once('\0')?;
                let made = self.navigation.pin_creation(host, tree, name)?;
                Some((key.clone(), format!("{key}\0{made}")))
            }).collect();
            for (old, current) in identified {
                if !drafts.contains_key(&current) && let Some(words) = drafts.remove(&old) {
                    drafts.insert(current, words);
                }
            }
        }
        let asks = unsettled.iter().map(|sent| sent.ask).chain(edits.values().filter_map(|edit| edit.sent)).max().unwrap_or_default();
        self.pins_pane.comments = Comments { shown, card, drafts, edits, unsettled, resolved_open, asks, ..Default::default() };
    }

    /// The person here, as a thread knows who writes and reads it.
    pub(crate) fn reader_here(&self) -> Reader {
        Reader::Person(self.config.user.handle.clone())
    }

    /// Card `pin` opened: the one open before closed, its comments read.
    fn open_card(&mut self, pin: String, cx: &mut Cx<Self>) {
        self.threads_wanted();
        self.leave_card(cx);
        self.pins_pane.comments.card = Some(pin.clone());
        self.seen_as_opened();
        self.card_asked_for(pin);
    }

    /// The last comment of the open card's thread that the person had seen as it opened, once
    /// the thread is here to say.
    fn seen_as_opened(&mut self) {
        let me = self.reader_here();
        let comments = &mut self.pins_pane.comments;
        if comments.seen_then.is_none()
            && let Some(thread) = comments.card.as_ref().and_then(|pin| comments.threads.get(pin))
        {
            comments.seen_then = Some(thread.summary().seen_by(&me));
        }
    }

    /// The open card closed: what it showed counts as read, by its own thread (the board's word
    /// of a new comment may still be on its way; a comment that came after the card was last
    /// drawn isn't read), and what was written in it and not sent, or not saved, is kept for
    /// when it is opened again.
    fn leave_card(&mut self, cx: &mut Cx<Self>) {
        self.edits_settled(cx);
        let host = self.host_key();
        let editing = std::mem::take(&mut self.pins_pane.comments.editing);
        if let Some(tree) = &self.active_tree {
            self.pins_pane.comments.edits.extend(editing.iter().map(|(id, edit)| (draft_key(&host, tree, &id.to_string()), edit.left(cx))));
        }
        let Some(pin) = self.pins_pane.comments.card.take() else { return };
        let me = self.reader_here();
        if let Some(to) = self.pins_pane.comments.drawn.take()
            && self.conn.is_some()
            && self.pins_pane.comments.threads.get(&pin).map(|t| t.summary()).is_some_and(|t| t.unseen_by(&me) > 0 && t.seen_by(&me) < to)
        {
            self.ask_thread(pin, PinCommentAsk::Read { to: Some(to) }, Asked::Read, cx);
        }
        let comments = &mut self.pins_pane.comments;
        (comments.seen_then, comments.deleting, comments.menu) = (None, None, None);
        if let Some((pin, writing)) = comments.field.take()
            && !writing.field.read(cx).text().is_empty()
        {
            comments.drafts.insert(pin.comment_key(), writing.field.read(cx).text().to_owned());
        }
    }

    pub(super) fn check_comment_pin(&mut self, cx: &mut Cx<Self>) {
        if self.pins_pane.comments.field.as_ref().is_some_and(|(pin, _)| self.pin_here(pin).is_none()) {
            // The old card can no longer mark this pin's comments as read.
            self.pins_pane.comments.drawn = None;
            self.pins_pane.comments.sending = None;
            self.leave_card(cx);
        }
    }

    /// What is written in card `pin` (`comments.field`): made the first time it is asked for,
    /// with what was left in it unsent.
    fn card_field(&mut self, pin: &str, cx: &mut Cx<Self>) {
        let Some(pin) = self.pins.iter().find(|p| p.name == pin) else { return };
        if self.pins_pane.comments.field.as_ref().is_some_and(|(of, _)| self.pins_pane.is_of(of, pin)) {
            return;
        }
        let of = self.pins_pane.of(pin);
        let text = self.pins_pane.comments.drafts.remove(&of.comment_key()).unwrap_or_default();
        self.pins_pane.comments.field = Some((of, Writing::new(cx, "Write a comment", "Write a comment…", text)));
    }

    /// `ask` of pin `pin`'s thread, on a worker: the host's answer comes as
    /// [`ThreadMsg::Answered`]. None where it can't be asked; else which ask it is.
    fn ask_thread(&mut self, pin: String, ask: PinCommentAsk, asked: Asked, cx: &mut Cx<Self>) -> Option<u64> {
        if !self.pins_confirmed() {
            return None;
        }
        let tree_id = self.active_tree.clone()?;
        let Some(conn) = self.conn.clone() else {
            self.say(olo_kit::words::tr("Not connected to olo-armadad.").to_owned(), true, cx);
            return None;
        };
        let at = self.asked_at(&tree_id);
        let nth = at.ask;
        let (messenger, from) = (cx.messenger(), Arc::downgrade(&conn));
        let watch = self.call_watch();
        cx.work(
            move || {
                let _watch = watch;
                match conn.call_reply(Request::PinComment { tree_id, name: pin, ask }) {
                Ok(reply) if reply.ok => Ok(match reply.data {
                    Some(ResponseData::PinComments(threads)) => threads,
                    _ => PinThreads::default(),
                }),
                Ok(reply) if reply.error_code.as_deref() == Some(COMMENT_CHANGED) => Err(NotDone::Changed),
                Ok(reply) => {
                    let why = reply.error.unwrap_or_else(|| olo_kit::words::tr("daemon error").into());
                    // (Its database's, which says so too of a comment kept and not read back; and a
                    // bridge's, whose daemon didn't answer it.)
                    let unsure = matches!(reply.error_code.as_deref(), Some("db_error" | "busy" | "daemon_unreachable"));
                    Err(if unsure { NotDone::Unsure(why) } else { NotDone::Refused(why) })
                }
                Err(trouble) => {
                    messenger.send(Msg::CallTrouble(from, trouble));
                    Err(NotDone::Unanswered)
                }
                }
            },
            move |answer| Msg::Pins(PinsMsg::Thread(ThreadMsg::Answered(at, asked, answer))),
        );
        Some(nth)
    }

    pub(super) fn thread_message(&mut self, msg: ThreadMsg, cx: &mut Cx<Self>) {
        match msg {
            ThreadMsg::Fetched(at, answer) => {
                if !self.asked_of_this(&at) || at.link != self.pins_pane.link {
                    return;
                }
                match answer {
                    Ok(PinThreads { said, threads, .. }) => {
                        self.pins_pane.comments.heard_all(said, threads);
                        self.edits_listed(&at);
                        self.edits_heard();
                        self.pins_pane.comments.fetched = Some(at.tree);
                        self.threads_changed();
                    }
                    // (Another was asked for since: that one says.)
                    Err(_) if self.pins_pane.comments.list != Some(at.ask) => {}
                    Err(why) => {
                        self.pins_pane.comments.failed = true;
                        if !why.is_empty() {
                            self.say(why, true, cx);
                        }
                    }
                }
            }
            ThreadMsg::Open(pin) => {
                if self.pins_pane.comments.card.as_deref() == Some(pin.as_str()) {
                    self.leave_card(cx);
                } else {
                    self.open_card(pin, cx);
                }
            }
            ThreadMsg::Send => {
                let comments = &self.pins_pane.comments;
                let Some((pin, writing)) = &comments.field else { return };
                let (pin, text) = (pin.clone(), writing.text(cx));
                if text.is_empty() || comments.deleting.is_some() || self.pin_here(&pin).is_none() || self.sends(&pin.name) {
                    return;
                }
                let key = pin.comment_key();
                if let Some(nth) = self.ask_thread(pin.name.clone(), PinCommentAsk::Add { text: text.clone() }, Asked::Added(pin, text), cx) {
                    self.pins_pane.comments.sending = Some(nth);
                    self.pins_pane.comments.sent.insert(key, (self.pins_pane.link, nth));
                }
            }
            ThreadMsg::Answered(at, asked, answer) => {
                let of_this = self.asked_of_this(&at);
                let here = of_this && at.link == self.pins_pane.link && !matches!(&asked, Asked::Added(pin, _) if self.pin_here(pin).is_none());
                let comments = &mut self.pins_pane.comments;
                if comments.sending == Some(at.ask) {
                    // (Sent, its foot is one line again, unless the text view has the keyboard.)
                    (comments.sending, comments.foot_open) = (None, None);
                }
                if comments.saving == Some(at.ask) {
                    comments.saving = None;
                }
                // (Words sent again since, before this was heard, are the later ask's to answer
                // for: the same ones there now were written after it.)
                let edit = comments.unsettled.iter_mut().find(|sent| sent.ask == at.ask);
                let last = edit.is_some() || comments.sent.values().any(|(_, ask)| *ask == at.ask);
                comments.sent.retain(|_, (_, ask)| *ask != at.ask);
                // (Taken by a connection since gone, the thread shown may be from before it: the
                // next list settles it. One refused with nobody told is refused, and said, as it
                // is saved again.)
                let settled = match (&answer, edit) {
                    (Ok(_), _) => here || !of_this,
                    (Err(NotDone::Unanswered | NotDone::Unsure(_)), Some(sent)) => {
                        if sent.stands == Stands::Going {
                            sent.stands = Stands::Unknown;
                        }
                        false
                    }
                    (Err(NotDone::Changed), Some(sent)) if here => {
                        sent.stands = Stands::Refused;
                        false
                    }
                    _ => true,
                };
                if settled {
                    comments.unsettled.retain(|sent| sent.ask != at.ask);
                }
                comments.last_unsettled();
                match answer {
                    Ok(PinThreads { said, threads, .. }) => {
                        self.answered(&at, asked, last, cx);
                        if here {
                            for thread in threads {
                                let pin = thread.pin.clone();
                                self.pins_pane.comments.heard(said, &pin, Some(thread));
                            }
                            self.threads_changed();
                        }
                    }
                    Err(why) if here && asked != Asked::Read => {
                        // (The words written stay, and the comment is shown as it is by now.)
                        let again = matches!(asked, Asked::Edited(..)) && !matches!(why, NotDone::Refused(_));
                        match why {
                            NotDone::Refused(why) | NotDone::Unsure(why) => self.say(why, true, cx),
                            NotDone::Changed => self.say(olo_kit::tr!("Changed elsewhere: Cancel to see it.").to_owned(), true, cx),
                            NotDone::Unanswered => {}
                        }
                        if again {
                            self.fetch_threads_again(cx);
                        }
                    }
                    Err(_) => {}
                }
                self.edits_heard();
            }
            ThreadMsg::Edit(id) => {
                self.edit_left(id, cx);
                if !self.pins_pane.comments.editing.contains_key(&id) {
                    let Some(edit) = self.comment(id).map(|c| Edit { text: c.text.clone(), rev: c.rev, sent: None }) else { return };
                    self.edits_settled(cx);
                    self.pins_pane.comments.editing.insert(id, Editing::new(cx, edit));
                }
                self.pins_pane.comments.editing[&id].writing.field.focus(cx);
            }
            ThreadMsg::SaveEdit(id) => {
                let Some((text, rev)) = self.pins_pane.comments.editing.get(&id).map(|edit| (edit.writing.text(cx), edit.rev)) else { return };
                let Some(pin) = self.pin_of_comment(id) else { return };
                if text.is_empty() || self.saves(id) {
                    return;
                }
                // (Saved as it was: nothing for the agents to read again.)
                if self.changes_nothing(id, &text) {
                    self.pins_pane.comments.editing.remove(&id);
                } else if let Some(nth) = self.ask_thread(pin, PinCommentAsk::Edit { id, text: text.clone(), rev }, Asked::Edited(id, text.clone(), rev), cx) {
                    let of = draft_key(&self.host_key(), self.active_tree.as_deref().unwrap_or_default(), &id.to_string());
                    let link = self.pins_pane.link;
                    let comments = &mut self.pins_pane.comments;
                    comments.saving = Some(nth);
                    comments.unsettled.push(SentEdit { of, link, ask: nth, text, rev, stands: Stands::Going });
                    if let Some(edit) = comments.editing.get_mut(&id) {
                        edit.sent = Some(nth);
                    }
                }
            }
            ThreadMsg::CancelEdit(id) => _ = self.pins_pane.comments.editing.remove(&id),
            ThreadMsg::Delete(id) => self.pins_pane.comments.deleting = Some(id),
            ThreadMsg::DeleteAnswered(delete) => {
                let Some(id) = self.pins_pane.comments.deleting.take() else { return };
                if delete && let Some(pin) = self.pin_of_comment(id) {
                    self.ask_thread(pin, PinCommentAsk::Remove { id }, Asked::Other, cx);
                }
            }
            ThreadMsg::Resolve(pin, resolve) => {
                self.ask_thread(pin, if resolve { PinCommentAsk::Resolve } else { PinCommentAsk::Reopen }, Asked::Other, cx);
            }
            ThreadMsg::ShowResolved(open) => self.pins_pane.comments.resolved_open = open,
            ThreadMsg::Go(pin) => self.pin_reveal(pin, cx),
            ThreadMsg::CancelWriting => {
                let Some((pin, _)) = self.pins_pane.comments.field.take() else { return };
                if self.live_comments(&pin.name) == 0 {
                    self.pins_pane.comments.card = None;
                }
                cx.blur();
            }
            ThreadMsg::Escape(edit) => {
                let comments = &self.pins_pane.comments;
                let (nothing_to_lose, away) = match edit {
                    Some(id) => {
                        let Some(edit) = comments.editing.get(&id) else { return };
                        (self.comment(id).is_none() || self.nothing_written(id, edit, cx), ThreadMsg::CancelEdit(id))
                    }
                    None => {
                        let Some((_, writing)) = &comments.field else { return };
                        (writing.text(cx).is_empty(), ThreadMsg::CancelWriting)
                    }
                };
                if nothing_to_lose {
                    self.thread_message(away, cx);
                } else {
                    cx.blur();
                }
            }
            ThreadMsg::Menu(id, at) => {
                let view = cx.view_ref();
                let menu = Menu::new("Comment").item("Edit", "edit").item("Delete…", "delete").enabled(self.pins_confirmed());
                let chosen = move |command: &str, wcx: &mut olo_kit::WindowCx| {
                    let msg = if command == "edit" { ThreadMsg::Edit(id) } else { ThreadMsg::Delete(id) };
                    view.send(wcx, Msg::Pins(PinsMsg::Thread(msg)));
                };
                if at.size.width > px(0.0) {
                    self.pins_pane.comments.menu = Some(id);
                    olo_kit::menu::popup_then(cx, menu, at, olo_kit::Corner::BottomLeft, chosen, move |wcx| view.send(wcx, Msg::Pins(PinsMsg::Thread(ThreadMsg::MenuClosed))));
                } else {
                    olo_kit::menu::context_menu(cx, menu, at.origin, chosen);
                }
            }
            ThreadMsg::MenuClosed => self.pins_pane.comments.menu = None,
        }
        cx.invalidate();
    }

    /// What the host did as it was asked `at`: what was sent leaves its text view, or what is
    /// kept of it where another card or project is in front, and what was saved is no longer
    /// edited, unless more was written there since: that is made from what was saved. (Not the
    /// `last` ask of them, only that: the words there now were sent, or left, after it. Nor are
    /// words of an edit opened since what it saved, the same as they may be.)
    fn answered(&mut self, at: &AskedAt, asked: Asked, last: bool, cx: &mut Cx<Self>) {
        let of_this = self.asked_of_this(at);
        if let Asked::Edited(id, _, Some(rev)) = asked
            && let Some(made_from) = self.made_from(at, id, at.ask).filter(|made_from| **made_from == Some(rev))
        {
            *made_from = Some(rev + 1);
        }
        if !last {
            return;
        }
        let comments = &mut self.pins_pane.comments;
        match asked {
            Asked::Added(pin, sent) => match &comments.field {
                Some((of, writing)) if of_this && *of == pin => {
                    if writing.text(cx) == sent {
                        writing.field.update(cx, |f, cx| f.set_text("", cx));
                    }
                }
                _ => {
                    let key = pin.comment_key();
                    if comments.drafts.get(&key).is_some_and(|text| text.trim() == sent) {
                        comments.drafts.remove(&key);
                    }
                }
            },
            Asked::Edited(id, saved, _) => match comments.editing.get(&id).filter(|_| of_this) {
                Some(edit) => {
                    if edit.sent == Some(at.ask) && edit.writing.text(cx) == saved {
                        comments.editing.remove(&id);
                    }
                }
                None => {
                    let key = draft_key(&at.host, &at.tree, &id.to_string());
                    if comments.edits.get(&key).is_some_and(|edit| edit.sent == Some(at.ask) && edit.text.trim() == saved) {
                        comments.edits.remove(&key);
                    }
                }
            },
            Asked::Read | Asked::Other => {}
        }
    }

    fn comment(&self, id: u64) -> Option<&PinComment> {
        self.pins_pane.comments.threads.values().flat_map(|t| t.comments.iter()).find(|c| c.id == id)
    }

    fn pin_of_comment(&self, id: u64) -> Option<String> {
        self.pins_pane.comments.threads.values().find(|t| t.comments.iter().any(|c| c.id == id)).map(|t| t.pin.clone())
    }

    /// How many comments pin `pin`'s thread has, less those deleted: as the thread says, or,
    /// before it has come, as the pin does.
    fn live_comments(&self, pin: &str) -> usize {
        match self.pins_pane.comments.threads.get(pin) {
            Some(thread) => thread.comments.iter().filter(|c| c.deleted.is_none()).count(),
            None => self.pins.iter().find(|p| p.name == pin).and_then(|p| p.thread.as_ref()).map_or(0, |t| t.size()),
        }
    }

    /// The pane's text views, for the Edit menu.
    pub(crate) fn comment_fields(&self) -> impl Iterator<Item = &Child<TextField>> {
        let comments = &self.pins_pane.comments;
        comments.field.iter().map(|(_, w)| &w.field).chain(comments.editing.values().map(|edit| &edit.writing.field)).filter(|_| comments.shown)
    }

    /// Whether the keyboard is in one of them, or the pane asks before it deletes a comment:
    /// its default button is then the window's.
    pub(super) fn comment_written(&self, cx: &Cx<Self>) -> bool {
        let comments = &self.pins_pane.comments;
        (comments.shown && comments.deleting.is_some()) || self.comment_fields().any(|field| field.is_focused(cx))
    }

    /// The threads: open ones in the board's order, a resolved pin's after the rest, then
    /// (newest first) those resolved.
    fn ordered_threads(&self) -> (Vec<Rc<PinThreadFull>>, Vec<Rc<PinThreadFull>>) {
        let threads = &self.pins_pane.comments.threads;
        let mut open = Vec::new();
        for group in page_order(&self.pins, &self.pin_bands) {
            for pin in group.pins() {
                if let Some(thread) = threads.get(&pin.name).filter(|t| t.resolved.is_none() && t.comments.iter().any(|c| c.deleted.is_none())) {
                    open.push(thread.clone());
                }
            }
        }
        let mut resolved: Vec<Rc<PinThreadFull>> = threads.values().filter(|t| t.resolved.is_some() && t.comments.iter().any(|c| c.deleted.is_none())).cloned().collect();
        resolved.sort_by_key(|t| std::cmp::Reverse(t.resolved.as_ref().map_or(0, |r| r.at)));
        (open, resolved)
    }

    /// The pane, `width` across and `height` tall: its cards in their well, or the empty
    /// state.
    pub(super) fn comments_pane(&mut self, cx: &mut Cx<Self>, width: f32, height: f32) -> Element {
        // (Shown as the window came back, or after another project: its threads asked once.)
        self.fetch_threads(cx);
        let me = self.reader_here();
        let (open, resolved) = self.ordered_threads();
        // (The open cards, and a new one for a pin with no comments yet, in its place in the
        // board's order.)
        let mut cards: Vec<(String, Option<Rc<PinThreadFull>>)> = open.into_iter().map(|t| (t.pin.clone(), Some(t))).collect();
        if let Some(new) = self.pins_pane.comments.card.clone().filter(|pin| self.live_comments(pin) == 0) {
            let order: Vec<String> = page_order(&self.pins, &self.pin_bands).iter().flat_map(|g| g.pins().iter().map(|p| p.name.clone()).collect::<Vec<_>>()).collect();
            let place = |name: &str| order.iter().position(|n| n == name);
            if let Some(at) = place(&new) {
                let before = cards.iter().position(|(pin, _)| place(pin).is_none_or(|p| p > at)).unwrap_or(cards.len());
                cards.insert(before, (new, None));
            }
        }
        let framed = |pane: Element| div().w(px(width)).h_full().flex_shrink_0().child(pane).into_element();
        if cards.is_empty() && resolved.is_empty() && self.pins_pane.comments.fetched.is_some() {
            return framed(armada_empty_pane("comments", "No Comments Yet", "To comment on a pin, choose Comment… from the pin’s menu.", height < 330.0));
        }
        let inner = width - 2.0 * WELL_INSET - olo_kit::widgets::SCROLL_BAR - 4.0;
        let mut column = div().flex().flex_col().gap(px(CARD_GAP)).w_full().p(px(WELL_INSET));
        for (pin, thread) in &cards {
            column = column.child(self.thread_card(cx, pin, thread.as_deref(), inner, &me));
        }
        if !resolved.is_empty() {
            let shown = self.pins_pane.comments.resolved_open;
            let heading = group_heading("comments resolved", olo_kit::words::tr("Resolved").to_owned(), style::thousands(resolved.len()), shown, cx.msg_with(|open: &bool| Msg::Pins(PinsMsg::Thread(ThreadMsg::ShowResolved(*open)))));
            let mut done = div().flex().flex_col().w_full().child(heading);
            if shown {
                for (i, thread) in resolved.iter().enumerate() {
                    done = done.child(div().w_full().pt(px(if i == 0 { 2.0 } else { CARD_GAP })).child(self.thread_card(cx, &thread.pin, Some(thread.as_ref()), inner, &me)));
                }
            }
            column = column.child(done);
        }
        framed(ScrollView::new(&self.pins_pane.comments.scroll).child(column).into_element())
    }

    /// Pin `pin`'s card. Closed: its name, its count and its latest comment in two lines, all of
    /// it pressed to open it. Open: every comment of its `thread` (none yet: a new card), then
    /// what is written in it and Resolve; resolved, who resolved it and Reopen.
    fn thread_card(&mut self, cx: &mut Cx<Self>, pin: &str, thread: Option<&PinThreadFull>, width: f32, me: &Reader) -> Element {
        let across = width - 2.0 * CARD_INSET;
        let open = self.pins_pane.comments.card.as_deref() == Some(pin);
        let shown = self.pins.iter().find(|p| p.name == pin);
        let title = clean(shown.map_or_else(|| thread.map_or(pin, |t| t.title.as_str()), |p| p.title.as_str()), MOST_LABEL);
        let hue = shown.and_then(|p| super::board::hue_of(p.hue.as_deref()));
        let resolved = thread.and_then(|t| t.resolved.as_ref()).map(|r| olo_kit::tr!("Resolved by {} · {}", clean(&r.by, olo_armada_proto::presence::HANDLE_MOST), when_said(r.at)));
        let size = self.live_comments(pin);
        // (As the button's own count has it, from the pin.)
        let new = shown.and_then(|p| p.thread.as_ref()).map_or(0, |t| t.new_for(me));
        // (As agents read it: the pin it is of, whether it is open, and what it holds.)
        let mut holds = olo_kit::words::count(size as u64, "1 comment", "{n} comments");
        if new > 0 {
            holds = olo_kit::tr!("{}, {}", holds, olo_kit::words::count(new as u64, "1 new", "{n} new"));
        }
        let of = CardOf { pin: pin.to_owned(), title, hue, holds, open };
        let mut body = div().flex().flex_col().w_full();
        if !open {
            let count = if new > 0 { (new, true) } else { (size, false) };
            body = body.child(self.card_name(cx, &of, Some(count), resolved.is_some()));
            if let Some(latest) = thread.and_then(|t| t.comments.iter().rev().find(|c| c.deleted.is_none())) {
                body = body.child(div().w_full().pt(px(CARD_GAP)).child(self.comment_view(cx, latest, across, me, true)));
            }
            if let Some(said) = resolved {
                body = body.child(div().w_full().pt(px(5.0)).child(resolved_line(said, NAME_AT + MARK_MIDDLE - 1.0, NAME_AT + MARKED_WORDS - 2.0, 14.0)));
            }
            return self.card_frame(cx, body, &of);
        }
        body = body.child(div().w_full().pb(px(CARD_GAP)).child(self.card_name(cx, &of, None, false)));
        let deleting = self.pins_pane.comments.deleting;
        let comments = thread.map_or(&[][..], |t| &t.comments);
        self.pins_pane.comments.drawn = comments.last().map(|c| c.id);
        for (i, comment) in comments.iter().enumerate() {
            body = body.child(div().id(format!("comment {}", comment.id)).w_full().pt(px(if i == 0 { 0.0 } else { BETWEEN })).child(self.comment_view(cx, comment, across, me, false)));
            if deleting == Some(comment.id) {
                let answer = |delete: bool| Msg::Pins(PinsMsg::Thread(ThreadMsg::DeleteAnswered(delete)));
                let delete = Button::new("Delete").small().min_width(BUTTON_LEAST).enabled(self.pins_confirmed()).on_click(cx.msg(answer(true)));
                let actions = crate::keep_or_go_sized(cx, delete, "Cancel", answer(false), true);
                let kept = StringView::new("The thread keeps a line that says you deleted one.").small(true).wrap(true).into_element();
                let question = crate::beos_alert_card("comment-delete", "warning", crate::WARNING_AMBER, olo_kit::words::tr("Delete this comment?").to_owned(), vec![kept], actions);
                body = body.child(div().id("comment delete").w_full().pt(px(CARD_GAP)).child(question));
            }
        }
        let after = if comments.is_empty() { 0.0 } else { BETWEEN };
        let mut writes = true;
        if let Some(said) = resolved {
            let reopen = Button::new("Reopen").small().min_width(RESOLVE_W).enabled(deleting.is_none() && self.pins_confirmed()).on_click(cx.msg(Msg::Pins(PinsMsg::Thread(ThreadMsg::Resolve(pin.to_owned(), false)))));
            let row = div().flex().flex_row().items_center().w_full().h(px(m::SMALL_BUTTON_HEIGHT)).gap(px(m::TIGHT)).child(div().flex_1().min_w_0().child(resolved_line(said, MARK_MIDDLE, MARKED_WORDS, m::LABEL_ROW))).child(reopen);
            body = body.child(div().id("comments resolved by").w_full().flex().flex_col().gap(px(m::SPACING - 3.0)).pt(px(after)).child(card_rule()).child(row));
            // (Commented on again from its pin's menu, it is open again: written in under this.)
            writes = self.pins_pane.comments.field.as_ref().is_some_and(|(of, _)| of.name == pin);
        }
        if writes {
            let foot = self.write_foot(cx, &of, size > 0 && thread.is_some_and(|t| t.resolved.is_none()), across);
            body = body.child(div().id("comments foot").w_full().pt(px(after)).child(foot));
        }
        self.card_frame(cx, body, &of)
    }

    /// The name at a card's top, its pin's hue before it: pressed, it brings the board to the
    /// pin. At its right, `count`: how many comments are new (`true`), on a slate disc; else how
    /// many there are.
    fn card_name(&self, cx: &mut Cx<Self>, of: &CardOf, count: Option<(usize, bool)>, quiet: bool) -> Element {
        let mut row = div().flex().flex_row().items_center().w_full().h(px(m::LABEL_ROW)).gap(px(CARD_GAP));
        let (words, hue, go) = (of.title.clone(), of.hue, of.pin.clone());
        let view = cx.view_ref();
        let name = olo_kit::widgets::control(format!("comments name {}", of.pin), 0.0, m::LABEL_ROW, move |g, b, state| {
            let p = theme::palette();
            let mut x = b.left();
            if let Some(hue) = hue {
                let chip = style::snap_centred(g, point(x + px(CHIP / 2.0), b.center().y), CHIP, CHIP);
                style::paint_swatch(g, chip, style::c(p.hue(hue)), &p);
                x += px(CHIP + m::MARK_GAP);
            }
            let ink = match (state.hovered || state.focused, quiet) {
                (true, _) => style::c(p.keyboard_navigation),
                (false, true) => style::secondary_text(&p),
                (false, false) => style::c(p.panel_text),
            };
            style::label_fit(g, x, b.center().y, style::Align::Left, words.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD), ink, b.right() - x);
        })
        .look((hue.map(|h| h as u8), quiet, &of.title))
        .fills()
        .pointing()
        .focusable()
        .agent("Button", of.title.clone(), None)
        .tip(olo_kit::words::tr("Show the pin").to_owned())
        .on_click(move |_, wcx| {
            // (Its card, closed, is pressed to open under it.)
            wcx.stop_propagation();
            view.send(wcx, Msg::Pins(PinsMsg::Thread(ThreadMsg::Go(go.clone()))));
        });
        // (As wide as its words: beside them, a closed card is pressed to open.)
        let words_w = style::text_width_app(&of.title, style::PLAIN_SIZE, &style::ui_font(FontWeight::BOLD)).ceil() + 1.0;
        let natural = words_w + if hue.is_some() { CHIP + m::MARK_GAP } else { 0.0 };
        row = row.child(div().flex_1().min_w_0().h(px(m::LABEL_ROW)).child(div().relative().w(px(natural)).max_w_full().h(px(m::LABEL_ROW)).child(name)));
        match count {
            Some((n, true)) => row = row.child(count_disc(style::thousands(n), olo_kit::words::count(n as u64, "1 new comment", "{n} new comments"))),
            Some((n, false)) => row = row.child(StringView::new(style::thousands(n)).small(true).dim(true).beside(style::PLAIN_SIZE).height(m::LABEL_ROW)),
            None => {}
        }
        row.into_element()
    }

    /// The text view `writing` is written in, `width` across and at least `least` tall, growing
    /// to [`WRITE_LINES`] lines, then scrolling. Where `least` is a control's height it is a
    /// field of one line, its words on the line of the button beside it.
    fn writing_view(&self, cx: &mut Cx<Self>, writing: &Writing, what: WrittenIn, width: f32, least: f32) -> Element {
        let scale = cx.scale_factor();
        let side = 2.0 * style::line_pixels(scale) / scale;
        let line_h = f32::from(TextField::line_height_for(scale, style::PLAIN_SIZE));
        let field = writing.field.read(cx);
        let (on, rows) = (field.enabled(), field.rows_at(px(width - 2.0 * WRITE_INSET.0)).max(1));
        let lines = rows.min(WRITE_LINES);
        let high = (lines as f32 * line_h + 2.0 * WRITE_INSET.1).max(least);
        let above = if least == m::CONTROL_HEIGHT { crate::message_row::line_in_control(scale).0 } else { ((WRITE_INSET.1 - side) * scale).round() / scale };
        let high = if least == m::CONTROL_HEIGHT { least } else { high };
        let below = (high - 2.0 * side - above - lines as f32 * line_h).max(0.0);
        let p = theme::palette();
        let send = olo_kit_base::keys::command_here(olo_kit::keys::evdev("enter"));
        let edit = match what {
            WrittenIn::Card => None,
            WrittenIn::Edit(id) => Some(id),
        };
        let pressed = writing.field.downgrade();
        let words = div().px(px(WRITE_INSET.0 - side)).on_focus_changed(cx.listener(|_: &mut Self, _: &bool, cx| cx.invalidate())).child(&writing.field);
        let well = ScrollView::new(&writing.scroll)
            .vertical(rows > WRITE_LINES && least != m::CONTROL_HEIGHT)
            .auto_hide(true)
            .focused(writing.field.is_focused(cx))
            .background(if on { p.document_background } else { p.panel_background })
            .margin(above, below)
            .child(words);
        let mut view = div()
            .id(edit.map_or_else(|| "comment written".to_owned(), |id| format!("comment {id} edited")))
            .w(px(width))
            .h(px(high))
            .flex_shrink_0()
            // (Pressed beside its lines, it has the keyboard as if on them.)
            .on_mouse_down(MouseButton::Left, move |_, wcx| {
                if on {
                    pressed.focus(wcx);
                }
            })
            .on_key_down(cx.listener(move |this: &mut Self, e: &olo_kit::KeyDownEvent, cx| {
                let msg = if olo_kit::keys::pressed(&send, &e.keystroke) {
                    edit.map_or(ThreadMsg::Send, ThreadMsg::SaveEdit)
                } else if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() {
                    ThreadMsg::Escape(edit)
                } else {
                    return;
                };
                this.message(Msg::Pins(PinsMsg::Thread(msg)), cx);
                cx.stop_propagation();
            }))
            .child(well);
        if !on {
            view = view.opacity(olo_kit::widgets::DISABLED_OPACITY);
        }
        view.into_element()
    }

    /// The foot of an open card, `width` across. At rest, one line: the field, and Resolve where
    /// it `resolves`. While it is written in (it has the keyboard, or words, or its pin has no
    /// comments yet): the text view across it, Resolve, Cancel and Comment under it. Opened, it
    /// stays open while the keyboard is on one of its buttons or the mouse is held down: folded
    /// under a press, it moved Resolve and the cards below, and the press was lost.
    fn write_foot(&mut self, cx: &mut Cx<Self>, of: &CardOf, resolves: bool, width: f32) -> Element {
        self.card_field(&of.pin, cx);
        let comments = &mut self.pins_pane.comments;
        let Some((_, writing)) = &comments.field else { return div().into_element() };
        let asking = comments.deleting.is_some();
        writing.field.update(cx, |f, cx| f.set_enabled(!asking, cx));
        let (typed, focused) = (!writing.text(cx).is_empty(), writing.field.is_focused(cx));
        let stays = comments.foot_open.as_deref() == Some(of.pin.as_str()) && (comments.pressed || comments.foot.contains_focused(cx));
        let rests = resolves && !typed && !focused && !stays;
        comments.foot_open = (!rests).then(|| of.pin.clone());
        let Some((_, writing)) = &self.pins_pane.comments.field else { return div().into_element() };
        let resolve = resolves.then(|| Button::new("Resolve").small().min_width(RESOLVE_W).enabled(!asking && self.pins_confirmed()).on_click(cx.msg(Msg::Pins(PinsMsg::Thread(ThreadMsg::Resolve(of.pin.clone(), true))))));
        let well = if rests { self.writing_view(cx, writing, WrittenIn::Card, width - RESOLVE_W - m::TIGHT, m::CONTROL_HEIGHT) } else { self.writing_view(cx, writing, WrittenIn::Card, width, WRITE_LEAST) };
        // (The text view in the same place in both, so it keeps the keyboard from one to the
        // other.)
        let line = div().flex().flex_row().items_center().w_full().gap(px(m::TIGHT)).child(well);
        let foot = div()
            .flex()
            .flex_col()
            .w_full()
            .with_focus_handle(&self.pins_pane.comments.foot)
            .on_focus_changed(cx.listener(|_: &mut Self, _: &bool, cx| cx.invalidate()))
            .on_window_mouse_down(cx.listener(|this: &mut Self, _: &MouseDownEvent, _| this.pins_pane.comments.pressed = true))
            .on_window_mouse_up(cx.listener(|this: &mut Self, _: &olo_kit::MouseUpEvent, cx| {
                this.pins_pane.comments.pressed = false;
                if this.pins_pane.comments.foot_open.is_some() {
                    cx.invalidate();
                }
            }));
        if rests {
            // (Its word on the line of the field's beside it.)
            return foot.child(line.children(resolve.map(|resolve| resolve.beside(style::PLAIN_SIZE)))).into_element();
        }
        let send = Button::new(olo_kit::words::tr_keyed("Send Comment", "Comment")).enabled(typed && !asking && self.pins_confirmed() && !self.sends(&of.pin)).on_click(cx.msg(Msg::Pins(PinsMsg::Thread(ThreadMsg::Send))));
        let cancel = Button::new("Cancel").enabled(!asking).on_click(cx.msg(Msg::Pins(PinsMsg::Thread(ThreadMsg::CancelWriting))));
        foot.child(line).child(written_buttons(resolve, cancel, send, focused)).into_element()
    }

    /// One comment, `width` across: its mark, its writer's name and role, its time, its words
    /// (or the text view they are edited in), and under the person's own its receipts. `latest`:
    /// as a closed card has it, its words in two lines at most and nothing under them.
    fn comment_view(&mut self, cx: &mut Cx<Self>, comment: &PinComment, width: f32, me: &Reader, latest: bool) -> Element {
        let when = when_said(comment.deleted.unwrap_or(comment.at));
        let by = clean(&comment.by, olo_armada_proto::presence::HANDLE_MOST);
        if comment.deleted.is_some() {
            let dash = canvas(|g, b| {
                let r = Bounds::new(point(b.left() + px(MARK_MIDDLE), b.center().y - px(0.5)), size(px(6.0), px(1.2)));
                let r = style::snap(g, r);
                style::fill_rect(g, r, style::secondary_text(&theme::palette()));
            })
            .paint_key(style::key("comment-deleted"))
            .w(px(NAME_AT))
            .h(px(m::LABEL_ROW))
            .flex_shrink_0();
            return div().flex().flex_row().w_full().child(dash).child(div().flex_1().min_w_0().child(StringView::new(olo_kit::tr!("{} deleted a comment · {}", by, when)).small(true).dim(true).height(m::LABEL_ROW).cut(true))).into_element();
        }
        let id = comment.id;
        let mine = comment.author() == *me;
        let new = !mine && !latest && self.pins_pane.comments.seen_then.is_some_and(|seen| id > seen);
        let agent = comment.role != "person";
        let role = match comment.role.as_str() {
            "person" => olo_kit::words::tr_keyed("Comment Role Person", "person").to_owned(),
            "lead" => olo_kit::words::tr_keyed("Comment Role Lead", "lead").to_owned(),
            "agent" => olo_kit::words::tr_keyed("Comment Role Agent", "agent").to_owned(),
            other => clean(other, MOST_LABEL),
        };
        let time = if comment.edited.is_some() { olo_kit::tr!("{} · edited", when) } else { when };
        if mine && !latest {
            self.edit_left(id, cx);
        }
        let editing = !latest && self.pins_pane.comments.editing.contains_key(&id);
        let menu = mine && !latest && !editing;
        let receipts = if mine && !latest { receipt_lines(&comment.receipts) } else { Vec::new() };
        let unread = new.then(|| olo_kit::words::tr("New since you last looked").to_owned());
        let said = [by.clone(), role.clone(), time.clone()].into_iter().chain(unread).chain(receipts.iter().map(|(_, said)| said.clone())).collect::<Vec<_>>().join(", ");
        let head = comment_head(Head { handle: comment.by.clone(), by, role, time, agent, new, menu });
        let mut row = div().relative().w_full().h(px(HEAD_ROW)).child(head);
        if menu {
            row = row.child(self.menu_mark(cx, id));
        }
        let mut view = div().flex().flex_col().w_full().child(row);
        if menu {
            // (Its menu by a second-button press anywhere on it, too.)
            view = view.on_mouse_down(MouseButton::Right, cx.listener(move |this: &mut Self, e: &MouseDownEvent, cx| {
                this.message(Msg::Pins(PinsMsg::Thread(ThreadMsg::Menu(id, Bounds::new(e.position, size(px(0.0), px(0.0)))))), cx);
                cx.stop_propagation();
            }));
        }
        if let Some(Editing { writing, .. }) = self.pins_pane.comments.editing.get(&id).filter(|_| editing) {
            // (While a question is open, Return is its Cancel's.)
            let (typed, focused) = (!writing.text(cx).is_empty(), writing.field.is_focused(cx) && self.pins_pane.comments.deleting.is_none());
            let well = self.writing_view(cx, writing, WrittenIn::Edit(id), width - NAME_AT, EDIT_LEAST);
            let save = Button::new("Save").id(format!("comment {id} save")).enabled(typed && self.pins_confirmed() && !self.saves(id)).on_click(cx.msg(Msg::Pins(PinsMsg::Thread(ThreadMsg::SaveEdit(id)))));
            let cancel = Button::new("Cancel").id(format!("comment {id} cancel")).on_click(cx.msg(Msg::Pins(PinsMsg::Thread(ThreadMsg::CancelEdit(id)))));
            return view.child(div().flex().flex_col().w_full().pl(px(NAME_AT)).pt(px(2.0)).child(well).child(written_buttons(None, cancel, save, focused))).into_element();
        }
        // (Agents read its words once, with who wrote them, when, and where they went.)
        let words = if latest { one_line(&comment.text) } else { comment.text.clone() };
        let (name, value): (SharedString, SharedString) = (words.clone().into(), said.into());
        let read = canvas(move |g, b| g.agent(olo_kit::agent::Node { value: Some(value.clone()), ..olo_kit::agent::Node::label(name.clone(), b) })).absolute().inset_0();
        let words = if latest { StringView::new(words).lines(2) } else { StringView::new(words).wrap(true) };
        let gap = if menu { m::TIGHT } else { 2.0 };
        view = view.child(div().w_full().pl(px(NAME_AT)).pt(px(gap)).child(div().relative().w_full().child(read).child(words.unlabelled())));
        if !receipts.is_empty() {
            let mut lines = div().flex().flex_col().w_full().pl(px(NAME_AT)).pt(px(3.0));
            for (state, said) in receipts {
                lines = lines.child(receipt_line(state, said));
            }
            view = view.child(lines);
        }
        view.into_element()
    }

    /// The mark at the end of the person's own comment's head, which opens its menu.
    fn menu_mark(&self, cx: &mut Cx<Self>, id: u64) -> Element {
        let open = self.pins_pane.comments.menu == Some(id);
        let view = cx.view_ref();
        let mark = olo_kit::widgets::control(format!("comment {id} menu"), MENU_MARK, MENU_MARK, move |g, b, state| {
            let p = theme::palette();
            let on = open || state.pressed;
            if on {
                style::fill_rect(g, style::snap(g, b), style::c(p.menu_selected_background));
            }
            let ink = match (on, state.hovered || state.focused) {
                (true, _) => style::c(p.menu_selected_item_text),
                (false, true) => style::c(p.panel_text),
                (false, false) => style::secondary_text(&p),
            };
            let at = style::snap_centred(g, b.center(), 8.0, 8.0).center();
            let mut path = PathBuilder::fill();
            path.move_to(point(at.x - px(3.5), at.y - px(1.5)));
            path.line_to(point(at.x + px(3.5), at.y - px(1.5)));
            path.line_to(point(at.x, at.y + px(2.5)));
            path.close();
            if let Ok(path) = path.build() {
                g.paint_path(path, ink);
            }
            if state.focused {
                style::frame_rect(g, style::snap(g, b), style::c(p.keyboard_navigation));
            }
        })
        .look(open)
        .focusable()
        .agent("Button", olo_kit::words::tr("Comment Menu").to_owned(), None)
        .tip(olo_kit::words::tr("Comment Menu").to_owned())
        .on_click(move |_, wcx| {
            let at = wcx.listener_bounds();
            view.send(wcx, Msg::Pins(PinsMsg::Thread(ThreadMsg::Menu(id, at))));
        });
        // (A point past the words' right, so its ground, pressed, stands clear of the time.)
        div().absolute().right(px(-1.0)).top(px((HEAD_ROW - MENU_MARK) / 2.0)).child(mark).into_element()
    }

    /// A card's paper, its edge in the navigation colour while it is open; `body` inset in it.
    /// Closed, all of it is pressed to open it, but what of it has a press of its own.
    fn card_frame(&self, cx: &mut Cx<Self>, body: Element, of: &CardOf) -> Element {
        let open = of.open;
        let paper = move |g: &mut Painter, b: Bounds<Pixels>, lit: bool| {
            let p = theme::palette();
            let dark = p.mode == ThemeMode::Dark;
            let r = style::snap(g, b);
            let radius = px(m::CARD_RADIUS);
            let shadow = olo_kit::BoxShadow { color: olo_kit::black().opacity(if dark { 0.3 } else { 0.1 }), offset: point(px(0.0), px(1.0)), blur_radius: px(1.25), spread_radius: px(0.0) };
            g.paint_shadows(r, olo_kit::Corners::all(radius), &[shadow]);
            let edge = if lit {
                p.keyboard_navigation
            } else if dark {
                olo_theme::mix(p.panel_background, p.panel_text, 0.2)
            } else {
                p.shade(p.panel_background, 1.28)
            };
            g.paint_quad(olo_kit::fill(r, style::c(Tone::Note.fill(&p))).corner_radii(radius).border_widths(style::hairline(g)).border_color(style::c(edge)));
        };
        let mut card = div().id(format!("comments card {}", of.pin)).relative().w_full();
        if open {
            let (name, value): (SharedString, SharedString) = (of.title.clone().into(), of.holds.clone().into());
            let back = canvas(move |g, b| {
                paper(g, b, true);
                g.agent(olo_kit::agent::Node { role: "Group", name: Some(name.clone()), value: Some(value.clone()), bounds: b, enabled: true, checked: Some(true), ..Default::default() });
            })
            .paint_key(style::key(("comments-card", &of.title, &of.holds)));
            card = card.child(back.absolute().inset_0());
        } else {
            let pin = of.pin.clone();
            let back = olo_kit::widgets::control(format!("comments open {}", of.pin), 0.0, 0.0, move |g, b, state| paper(g, b, state.focused))
                .look(())
                .fills()
                .focusable()
                .agent_value("Group", of.title.clone(), of.holds.clone())
                .agent_checked(false)
                .on_click(cx.msg(Msg::Pins(PinsMsg::Thread(ThreadMsg::Open(pin)))));
            card = card.child(back);
        }
        card = card.child(div().relative().w_full().p(px(CARD_INSET)).child(body));
        // (Asked to be brought into view: over it, in a node of its own keyed anew at each time
        // asked, which is laid out anew and so says where it is. And as it grows while it is
        // written in, kept in view.)
        let comments = &self.pins_pane.comments;
        if open {
            let pin = of.pin.clone();
            let asked = if comments.reveal.as_deref() == Some(of.pin.as_str()) { comments.reveals } else { 0 };
            card = card.child(div().id(format!("comments card held {asked}")).absolute().inset_0().on_bounds_changed(cx.listener(move |this: &mut Self, b: &Bounds<Pixels>, cx| this.card_laid_out(&pin, b, cx))));
        }
        card.into_element()
    }

    /// Where open card `pin` was laid out (in the window): brought into view where it was asked
    /// for, or as it grows while the person writes in it, its foot first.
    fn card_laid_out(&mut self, pin: &str, b: &Bounds<Pixels>, cx: &mut Cx<Self>) {
        let asked = self.pins_pane.comments.reveal.as_deref() == Some(pin);
        if asked || self.comment_written(cx) {
            let comments = &mut self.pins_pane.comments;
            if asked {
                comments.reveal = None;
            }
            let (view, offset) = (comments.scroll.bounds(), comments.scroll.offset().y);
            let top = b.origin.y - view.origin.y - offset;
            let bottom = top + b.size.height + px(WELL_INSET);
            // (Taller than the pane: its foot, where it is written in and its latest is.)
            let top = top.max(bottom - view.size.height);
            comments.scroll.reveal(cx, top, bottom);
        }
    }
}

/// The hue chip before a card's name, as wide as the one before its pin's title.
const CHIP: f32 = 10.0;

/// The pin a card is of, as the card shows it.
struct CardOf {
    pin: String,
    title: String,
    hue: Option<Hue>,
    /// How many comments it holds, and how many are new, in words.
    holds: String,
    open: bool,
}

/// The buttons under a text view, `resolve` at the left: Cancel, then what sends it, the
/// default while the keyboard is in the text view (`focused`).
fn written_buttons(resolve: Option<Button>, cancel: Button, send: Button, focused: bool) -> Element {
    let ring = olo_kit::widgets::DEFAULT_RING;
    let send = send.small().min_width(BUTTON_LEAST).default(focused).into_element();
    // (Its ring's room beside it whether it has the ring or not: nothing moves as the keyboard
    // comes and goes. In one place in the tree both ways: a press takes the keyboard from the
    // text view, and a button made anew under it lost that press.)
    let send = div().mx(px(if focused { 0.0 } else { ring })).child(send);
    div()
        .flex()
        .flex_row()
        .items_center()
        .w_full()
        .pt(px(m::STACK))
        .pb(px(ring))
        .gap(px(m::STACK - ring))
        .children(resolve)
        .child(div().flex_1())
        .child(cancel.small().min_width(BUTTON_LEAST))
        .child(send)
        .into_element()
}

/// A comment's head line, as [`comment_head`] draws it.
struct Head {
    /// Its author's handle, which their mark is made of.
    handle: String,
    by: String,
    role: String,
    time: String,
    agent: bool,
    /// New to the person since the card was opened.
    new: bool,
    /// The menu mark's room is kept at its right.
    menu: bool,
}

/// Who wrote a comment: their mark (a person's as the sidebar has it, `olo_kit::person::mark`;
/// an agent's a square slate plate, the name's first letter on it), their name and role, and
/// at the right when, a dot after it where the comment is new.
fn comment_head(head: Head) -> Element {
    let key = style::key(("pin-comment-head", &head.handle, &head.by, &head.role, &head.time, head.agent, head.new, head.menu));
    canvas(move |g, b| {
        let p = theme::palette();
        let y = b.center().y;
        let slate = crate::badges::slate();
        author_mark(g, point(b.left(), y), head.agent, &head.handle, &head.by, Tone::Note.fill(&p));
        // (All on the name's baseline.)
        let baseline = style::baseline_at(g, y, style::PLAIN_SIZE);
        let quiet = style::secondary_text(&p);
        let small = style::ui_font(FontWeight::NORMAL);
        let mut right = b.right() - px(if head.menu { MENU_MARK + m::TIGHT } else { 0.0 });
        if head.new {
            style::dot(g, point(right - px(NEW_DOT / 2.0), y), NEW_DOT, style::c(slate));
            right -= px(NEW_ROOM);
        }
        let time = style::label_on_baseline(g, right, baseline, style::Align::Right, head.time.clone(), style::SMALL_SIZE, small.clone(), quiet);
        let from = b.left() + px(NAME_AT);
        let end = time.left() - px(CARD_GAP);
        let name = style::label_on_baseline_fit(g, from, baseline, style::Align::Left, head.by.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD), style::c(p.panel_text), end - from);
        let at = name.right() + px(m::MARK_GAP);
        // (The role whole or not at all.)
        if at + style::text_width(SharedString::from(head.role.clone()), style::SMALL_SIZE, small.clone()) <= end {
            style::label_on_baseline(g, at, baseline, style::Align::Left, head.role.clone(), style::SMALL_SIZE, small, quiet);
        }
    })
    .paint_key(key)
    .w_full()
    .h(px(HEAD_ROW))
    .into_element()
}

/// The mark of who wrote something, [`MARK`] across, its left side's middle at `at`, on
/// `ground`: a person's as the sidebar has it, an agent's a square slate plate with its name's
/// first letter.
pub(crate) fn author_mark(g: &mut Painter, at: Point<Pixels>, agent: bool, handle: &str, name: &str, ground: olo_theme::Rgba) {
    if !agent {
        // (No tip of its own: their name is beside it.)
        let someone = olo_kit::person::Someone { handle: handle.to_owned().into(), name: name.to_owned().into(), tip: Default::default() };
        olo_kit::person::mark(g, point(at.x + px(MARK / 2.0), at.y), MARK, &someone, ground);
        return;
    }
    let p = theme::palette();
    let mark = style::snap(g, Bounds::new(point(at.x, at.y - px(MARK / 2.0)), size(px(MARK), px(MARK))));
    let fill = olo_theme::mix(p.panel_background, crate::badges::slate(), if p.mode == ThemeMode::Dark { 0.45 } else { 0.55 });
    olo_kit::review::own_grid(g, mark);
    g.paint_quad(olo_kit::fill(mark, style::c(fill)).corner_radii(px(3.0)));
    let initial: String = name.chars().next().map(|c| c.to_uppercase().collect()).unwrap_or_default();
    style::label(g, mark.center().x, mark.center().y, style::Align::Center, initial, MARK * 0.6, style::ui_font(FontWeight::BOLD), style::c(ink_over(fill)));
}

/// The ink of a letter on a mark filled with `fill`: near black or white, whichever reads
/// better on it.
pub(crate) fn ink_over(fill: olo_theme::Rgba) -> olo_theme::Rgba {
    const INK: olo_theme::Rgba = [0x14, 0x14, 0x14, 0xFF];
    if olo_theme::contrast(INK, fill) >= olo_theme::contrast(olo_theme::WHITE, fill) { INK } else { olo_theme::WHITE }
}

/// How many comments are new, `figure` on a slate disc, said to agents as `said`.
pub(crate) fn count_disc(figure: String, said: String) -> Element {
    let key = style::key(("pin-count-disc", &figure));
    let w = style::count_width(&figure);
    let (shown, value): (SharedString, SharedString) = (figure.into(), said.into());
    canvas(move |g, b| {
        let fill = crate::badges::slate();
        let r = style::count(g, b.left(), b.center().y, &shown, style::c(fill), style::c(ink_over(fill)), (b.top(), b.bottom()));
        g.agent(olo_kit::agent::Node { role: "Status", name: Some(value.clone()), value: Some(shown.clone()), bounds: r, enabled: true, ..Default::default() });
    })
    .paint_key(key)
    .w(px(w))
    .h(px(m::LABEL_ROW))
    .flex_shrink_0()
    .into_element()
}

/// The line over who resolved an open card's thread.
fn card_rule() -> Element {
    canvas(|g, b| {
        let p = theme::palette();
        style::hline(g, b.left(), b.right(), b.top(), style::c(p.shade(p.panel_background, 1.12)));
    })
    .paint_key(style::key("comments-card-rule"))
    .w_full()
    .h(px(1.0))
    .flex_shrink_0()
    .into_element()
}

/// Who resolved a thread, and when: a check centred `mark_at` in, the words from `words_at`, in
/// a line `high` tall.
fn resolved_line(said: String, mark_at: f32, words_at: f32, high: f32) -> Element {
    let check = canvas(move |g, b| {
        let r = Bounds::centered_at(point(b.left() + px(mark_at), b.center().y), size(px(7.0), px(5.5)));
        style::check_mark(g, r, style::secondary_text(&theme::palette()));
    })
    .paint_key(style::key(("thread-resolved", mark_at.to_bits())))
    .w(px(words_at))
    .h(px(high))
    .flex_shrink_0();
    div().flex().flex_row().w_full().child(check).child(div().flex_1().min_w_0().child(StringView::new(said).small(true).dim(true).cut(true).height(high))).into_element()
}

/// A receipt's quiet line: its mark (a check, the neutral ring, a tray, a cross in the error
/// ink), then its words, wrapped. (Agents read them with the comment.)
fn receipt_line(state: ReceiptState, said: String) -> Element {
    let row = 15.0;
    let mark = canvas(move |g, b| {
        let p = theme::palette();
        receipt_mark(g, point(b.left() + px(MARK_MIDDLE), b.top() + px(row / 2.0)), state, style::secondary_text(&p), failed_ink(&p));
    })
    .paint_key(style::key(("pin-receipt-mark", state as u8)))
    .w(px(MARKED_WORDS))
    .h(px(row))
    .flex_shrink_0();
    let words = StringView::new(said).small(true).wrap(true).unlabelled();
    let words = if state == ReceiptState::NotDelivered { words.color(failed_ink(&theme::palette())) } else { words.dim(true) };
    div().flex().flex_row().w_full().child(mark).child(div().flex_1().min_w_0().pb(px(1.0)).child(words)).into_element()
}

/// How far a message went, in a mark centred on `at`, in `ink`, or in `failed` where it wasn't
/// delivered.
pub(crate) fn receipt_mark(g: &mut Painter, at: Point<Pixels>, state: ReceiptState, ink: Hsla, failed: Hsla) {
    match state {
        ReceiptState::Delivered => style::check_mark(g, Bounds::centered_at(at, size(px(7.0), px(5.5))), ink),
        ReceiptState::Waiting => olo_kit::widgets::paint_busy(g, at, 9.0),
        ReceiptState::NotDelivered => style::cross_mark(g, Bounds::centered_at(at, size(px(6.0), px(6.0))), failed),
        ReceiptState::Kept => {
            // (A tray, two lines in it: what is kept there.)
            let r = style::snap(g, Bounds::centered_at(at, size(px(8.0), px(7.0))));
            let line = style::hairline(g);
            style::fill_rect(g, Bounds::new(point(r.left(), r.bottom() - line), size(r.size.width, line)), ink);
            for x in [r.left(), r.right() - line] {
                style::fill_rect(g, Bounds::new(point(x, r.top() + px(3.0)), size(line, r.size.height - px(3.0))), ink);
            }
            for y in [r.top(), r.top() + px(2.5)] {
                let bar = style::snap(g, Bounds::new(point(r.left() + px(2.0), y), size(r.size.width - px(4.0), line)));
                style::fill_rect(g, bar, ink);
            }
        }
    }
}

/// The error ink on a card's paper.
fn failed_ink(p: &olo_theme::Palette) -> Hsla {
    style::c(olo_theme::readable(p.failure, Tone::Note.fill(p), 4.5))
}
