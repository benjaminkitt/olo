//! A message being written, in a window of its own over Mail's (BeMail's:
//! its fields over the text): From (the account it goes from, a pop-up
//! where there are several), To (with Cc beside it, for Cc and Bcc),
//! Subject, the text, and the files it takes (Attach File…, or dropped
//! on the window; × takes one off). Save Draft keeps it on this computer
//! and in the account's Drafts; Send sends it on a worker (SMTP), then
//! files it: in Sent where the server doesn't put it there itself, its
//! draft let go of. If it can't be sent it says why and stays open with
//! nothing lost; sent but not filed, it's sent, and the filing is tried
//! again by the account's own connection. Closing it with changes, or
//! quitting, asks to save them, as every Olo window with a document does;
//! an upgrade in place keeps it (saved here, opened again after).
//!
//! What it was written against stays its own: a forward's attachments
//! come from the message's own account, and a draft's copy on a server
//! is replaced or let go of in the account it was saved from, each by
//! its mailbox's numbering then, whichever account From names now (by
//! the sending account's they took another's file, or deleted another's
//! draft: Astra's and Neon's reviews, 2026-11-28).
//!
//! A reply starts with who it goes to, "Re:", the conversation's ids and
//! the message quoted under it; a forward with the message under it and
//! its attachments sent along.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use olo_kit::{
    ClickEvent, Cx, Element, InteractiveElement as _, IntoElement as _, KeyDownEvent, LocalWindow, Messenger, ParentElement as _, ScrollHandle, SharedString, Styled as _, View, WindowHandle,
    WindowOptions, div, metrics as m, px,
    save_all::{Count, OneWord, ToWindow, Turn},
    style, theme,
    widgets::{Alert, Button, DEFAULT_RING, GlyphButton, Leaving, MenuField, Report, ScrollView, StringView, TextControl, TextField, TextFieldEvent, Unsaved, button_width, text_field},
    words::{tr, tr_keyed},
};
use olo_mail::{
    Account,
    compose::{self, Attached, Outgoing},
    mime::{Mail, Person},
    store::{Draft, DraftError, OnServer, Role, Store},
    sync::Replacing,
};
use serde::{Deserialize, Serialize};

use crate::{
    Msg,
    save_all::{Carried, Row, ToComposer, Word},
};

/// How many messages are being sent now (a composer's, an approved
/// reply's), and drafts being saved: an upgrade in place and Quit wait
/// for them (`main`'s `upgrade_waits_while`, `quit`).
pub static SENDING: AtomicUsize = AtomicUsize::new(0);
pub static SAVING: AtomicUsize = AtomicUsize::new(0);

/// What a test runs as the next send or draft save starts on its worker
/// (holding it there while it does something meanwhile), once.
#[cfg(test)]
static WORK_HOOK: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) fn set_work_hook(hook: impl FnOnce() + Send + 'static) {
    *WORK_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(hook));
}

impl Composer {
    /// Types `text` at the end of the message, as a person typing there.
    #[cfg(test)]
    pub(crate) fn type_in_message(&mut self, text: &str, cx: &mut Cx<Self>) {
        self.text.update(cx, |field, cx| {
            field.caret_to_end(cx);
            field.insert(text, cx);
        });
    }

    /// Its "save changes?", while it's up.
    #[cfg(test)]
    pub(crate) fn question_up(&self, cx: &Cx<Self>) -> Option<WindowHandle<Alert>> {
        self.question.map(|question| question.handle(cx))
    }
}

/// A test's hook for this worker, if one is set.
fn work_starts() {
    #[cfg(test)]
    if let Some(hook) = WORK_HOOK.lock().unwrap_or_else(|e| e.into_inner()).take() {
        hook();
    }
}

/// One of [`SENDING`] or [`SAVING`] counted while this is held, and let
/// go of as it's dropped, however the work it's held by ends: counted down
/// only by its window's answer, a window closed meanwhile (or a worker's
/// panic) left the count up for good, and Quit and every upgrade waited
/// for ever (Astra's and Neon's reviews).
pub struct Held(&'static AtomicUsize);

impl Held {
    pub fn new(count: &'static AtomicUsize) -> Held {
        count.fetch_add(1, Ordering::SeqCst);
        Held(count)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What a reply is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum How {
    Reply,
    ReplyAll,
    Forward,
}

/// What a composer opens with.
#[derive(Debug, Clone, Default)]
pub struct Opening {
    pub accounts: Vec<Account>,
    /// The account it goes from (its place in `accounts`). None: the one
    /// it was written from isn't set up any more: one is chosen in From
    /// before it can go.
    pub from: Option<usize>,
    pub saved_account: String,
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    pub text: String,
    pub in_reply_to: String,
    pub references: Vec<String>,
    /// The letter it answers (its key: marked answered, in its own
    /// account, once it's sent).
    pub answers: Option<OnServer>,
    pub local_rev: Option<u64>,
    pub(super) fresh_reply: bool,
    /// The message it forwards, whose attachments go with it.
    pub forwards: Option<OnServer>,
    pub forwarded: Vec<String>,
    pub attachments: Vec<PathBuf>,
    /// Its Message-ID (and its draft's name), and its draft's copy on a
    /// server.
    pub id: String,
    pub server: Option<OnServer>,
    pub uploaded: u64,
    pub left: Vec<OnServer>,
    /// Carried across an upgrade and not kept on this computer (why):
    /// opened as changed, to be saved again.
    pub unsaved: Option<String>,
}

/// People as typed in a field ("Ada <ada@x>, bob@y").
fn people_said(people: &[Person]) -> String {
    people.iter().map(compose::person_header).collect::<Vec<_>>().join(", ")
}

impl Opening {
    /// A new message from account `from`, to `to`.
    pub fn new(accounts: &[Account], from: usize, to: &str) -> Opening {
        let address = accounts.get(from).map(|a| a.address.clone()).unwrap_or_default();
        Opening { accounts: accounts.to_vec(), from: Some(from), to: to.to_owned(), id: compose::new_id(&address), ..Opening::default() }
    }

    /// A reply to `m` (or to all of it, or a forward), as letter
    /// `answers`, from account `from`; a forward's attachments from
    /// `forwards`, the message's own copy.
    #[allow(clippy::too_many_arguments)]
    pub fn reply(accounts: &[Account], from: usize, m: &Mail, how: How, answers: String, forwards: Option<OnServer>, now: i64, h24: bool) -> Opening {
        let me: Vec<String> = accounts.iter().map(|a| a.address.clone()).collect();
        let mut o = Opening::new(accounts, from, "");
        let when = m.date.map(|d| crate::words::written(d, h24)).unwrap_or_default();
        let _ = now;
        match how {
            How::Reply | How::ReplyAll => {
                let (to, cc) = compose::reply_to(m, &me, how == How::ReplyAll);
                o.to = people_said(&to);
                o.cc = people_said(&cc);
                o.subject = compose::reply_subject(&m.subject);
                o.in_reply_to = m.id.clone();
                o.references = compose::references_after(m);
                o.answers = forwards.filter(|original| original.key == answers);
                o.fresh_reply = true;
                let said = if when.is_empty() { olo_kit::tr!("{} wrote:", m.from.shown()) } else { olo_kit::tr!("On {}, {} wrote:", when, m.from.shown()) };
                o.text = compose::quoted(&m.text, &said);
            }
            How::Forward => {
                o.subject = compose::forward_subject(&m.subject);
                o.text = compose::forwarded(m, &when);
                o.forwards = forwards;
                o.forwarded = m.attachments.iter().filter(|a| !a.inline).map(|a| a.name.clone()).collect();
            }
        }
        o
    }

    /// A draft kept, opened again: from the account it was written from,
    /// or, that one gone, from none until one's chosen (it went from the
    /// first, silently).
    pub fn draft(accounts: &[Account], d: &Draft) -> Opening {
        Opening {
            accounts: accounts.to_vec(),
            from: d.account_index(accounts.iter()),
            saved_account: if d.account.is_empty() { d.server.as_ref().map(|s| s.account.clone()).unwrap_or_default() } else { d.account.clone() },
            to: d.to.clone(),
            cc: d.cc.clone(),
            bcc: d.bcc.clone(),
            subject: d.subject.clone(),
            text: d.text.clone(),
            in_reply_to: d.in_reply_to.clone(),
            references: d.references.clone(),
            answers: d.answers.clone(),
            local_rev: Some(d.rev),
            fresh_reply: false,
            forwards: d.forwards.clone(),
            forwarded: d.forwarded.clone(),
            attachments: d.attachments.clone(),
            id: d.id.clone(),
            server: d.server.clone(),
            uploaded: d.uploaded,
            left: d.left.clone(),
            unsaved: None,
        }
    }

    /// A restored draft that lost a race with another window needs its
    /// own Message-ID. Saving or sending it must leave every copy of the
    /// other window's draft in place, including those on servers.
    pub fn recovered(accounts: &[Account], d: &Draft, base: Option<u64>, error: &DraftError) -> Opening {
        let mut opening = Self::draft(accounts, d);
        if let DraftError::Io(e) = error {
            opening.local_rev = base;
            opening.unsaved = Some(e.to_string());
        } else {
            opening.id = compose::new_id(&opening.saved_account);
            opening.local_rev = None;
            opening.server = None;
            opening.uploaded = 0;
            opening.left.clear();
            opening.unsaved = Some(draft_error(DraftError::Changed, &d.subject).to_string());
        }
        opening
    }
}

pub fn draft_error(error: DraftError, subject: &str) -> std::io::Error {
    match error {
        DraftError::Changed => {
            let name = if subject.is_empty() { olo_kit::words::tr("New Message") } else { subject };
            std::io::Error::other(olo_kit::tr!("“{}” changed outside this window.", name))
        }
        DraftError::Io(e) => e,
    }
}

/// Addresses as typed, read: each with its name, where it has one.
pub fn addresses(typed: &str) -> Vec<Person> {
    let mut out = olo_mail::mime::addresses(typed);
    // (A bare word with an @ that the list reader passed over.)
    if out.is_empty() && typed.contains('@') {
        out = typed.split([',', ';', ' ']).map(str::trim).filter(|w| w.contains('@')).map(|w| Person::new("", w)).collect();
    }
    out
}

/// The sending worker and the window can have different languages by the time the answer arrives.
pub const SEND_INTERRUPTED: &str = "Mail stopped while sending. The message may have been sent.";

/// The server can accept a message and lose the connection before its
/// answer arrives. In that case a second send could deliver two copies.
pub fn uncertain_send(error: &str) -> Option<String> {
    if error.starts_with(olo_mail::smtp::MAYBE_SENT) {
        Some(olo_kit::words::of_said(&format!("It {}.", error.trim_start_matches("it "))))
    } else if error == SEND_INTERRUPTED {
        Some(tr(SEND_INTERRUPTED).to_owned())
    } else {
        None
    }
}

/// What filing a message sent still needs (it was sent; its filing went
/// wrong): its copy for Sent (where the server doesn't keep one itself),
/// and its draft's copy on a server to let go of. Done by the accounts'
/// own connections (`Msg::Sent`).
#[derive(Debug, Clone, Default)]
pub struct Filing {
    pub account: String,
    pub sent: Option<Vec<u8>>,
    pub draft: Option<OnServer>,
    /// Its copies in other accounts' Drafts (saved from one, then from
    /// another), to let go of too: left on their servers for good when it
    /// was sent (Astra's and Neon's reviews).
    pub left: Vec<OnServer>,
    /// Its draft here, to let go of (sent: kept, it would be sent again:
    /// Astra's review).
    pub local: Option<(String, u64)>,
    /// The saved version of the account it was sent through (its
    /// password's name in the keyring, [`olo_mail::Auth::Saved`]) and what
    /// that reached ([`olo_mail::servers::reach`]): it's put in Sent only
    /// on that version's server, never on one the account moved to since.
    pub secret: Option<String>,
    pub reach: Option<String>,
}

/// What the composer is told.
#[derive(Clone)]
pub enum Said {
    From(usize),
    /// Files to send with it. Their names are part of the draft at once.
    Attach(Vec<PathBuf>),
    /// Sizes arrive separately and never add files to the message.
    Sized(Vec<(PathBuf, Option<u64>)>),
    Remove(usize),
    /// Sent (and what filing it still needs, and why), or not (why).
    Sent(Result<Option<(Filing, String)>, String>),
    /// Saved, at the revision it was (the window's count, the draft's
    /// own): Err, not even here (what the system said); Ok, kept here,
    /// and on the server (its copy there, and the old copies elsewhere
    /// still to let go of) or not (why).
    Saved(u64, u64, Result<Result<Uploaded, String>, Arc<std::io::Error>>),
    /// The answer to "save changes?", asked at the revision given.
    Closing(Option<Unsaved>, u64),
    /// What Save All's act asks.
    Act(Carried<ToComposer>),
    /// The answer to Save All's question about this one composer, asked
    /// at this revision.
    ActAnswer(Turn, Option<Unsaved>, u64),
    /// Save All's act is over: a close it asked for is given up.
    ActOver,
}

/// What Save All asked of a composer and isn't done.
enum Here {
    /// Its question for the act is up, or its Save is under way.
    Asking(Turn),
    /// Its row being saved.
    Saving(Report),
    /// Asked to close once what it is sending or saving is done.
    CloseAfter(Turn),
}

/// What a composer is doing (one thing at a time: a save and a send at
/// once made a draft of what was already sent).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Busy {
    Sending,
    Saving,
}

pub struct Composer {
    accounts: Vec<Account>,
    from: Option<usize>,
    saved_account: String,
    to: olo_kit::Child<TextField>,
    cc: olo_kit::Child<TextField>,
    bcc: olo_kit::Child<TextField>,
    subject: olo_kit::Child<TextField>,
    text: olo_kit::Child<TextField>,
    text_scroll: ScrollHandle,
    copies: bool,
    /// Files to send with it, and their sizes (read when attached; a
    /// draft's, after it opens: None till then, or where it can't be
    /// read). Each there from the start: one filled in later was left
    /// out of a save or a send made before (Astra's and Neon's reviews).
    attachments: Vec<(PathBuf, Option<u64>)>,
    forwards: Option<OnServer>,
    forwarded: Vec<String>,
    in_reply_to: String,
    references: Vec<String>,
    answers: Option<OnServer>,
    local_rev: Option<u64>,
    id: String,
    server: Option<OnServer>,
    /// The revision of it the server has (`Draft::uploaded`), and copies
    /// in other accounts' Drafts still to let go of.
    uploaded: u64,
    left: Vec<OnServer>,
    sizing: usize,
    store: Store,
    main: Messenger<Msg>,
    busy: Option<Busy>,
    /// What went wrong; a quieter word (kept here, not yet on the server).
    wrong: Option<String>,
    note: Option<String>,
    /// Changes made (a count), and the one last kept: changed since, while
    /// they differ (a change typed while a save was under way stays one).
    revision: u64,
    kept: u64,
    /// To close once it's saved, or sent.
    close_after: bool,
    /// Its number among Mail's composers (what Save All's act calls it).
    serial: u64,
    /// Its "save changes?", while it's up.
    question: Option<LocalWindow<Alert>>,
    /// What Save All asked of it and isn't done.
    act: Option<Here>,
    /// The revision it was at when Mail agreed to end the session.
    watch: Option<u64>,
    /// Save All's act counted it sending or saving and waits for that:
    /// told how it went ([`Word::Finished`]).
    waited: bool,
    /// Its note says it closes once it's sent, as the act waits for the
    /// send: cleared when the act ends.
    waits_note: bool,
}

/// The labels' column, their words at its right edge, and the room
/// between them and the fields.
const DIVIDER: f32 = 64.0;
const LABEL_GAP: f32 = 8.0;

impl Composer {
    pub fn open(o: Opening, serial: u64, store: Store, main: Messenger<Msg>) -> WindowHandle<Composer> {
        let title = if o.subject.is_empty() { tr("New Message").to_owned() } else { o.subject.clone() };
        // (Over Mail's window, at its own size: a tab beside Mail's, it
        // took Mail's whole frame.)
        olo_kit::open_window(WindowOptions::new(title, 640.0, 560.0).min_size(400.0, 360.0).keep_size("composer").child(), move |cx| {
            // (Return in a field of the header goes on to the next one: it
            // was the window's, Send's, and sent a message half written:
            // Neon's review.)
            let field = |cx: &mut Cx<Composer>, name: &'static str, text: &str| text_field(cx, |f| f.name(SharedString::new(name)).with_text(text.to_owned()).keeps_enter());
            let to = field(cx, tr_keyed("Mail To", "To"), &o.to);
            let cc = field(cx, tr("Cc"), &o.cc);
            let bcc = field(cx, tr("Bcc"), &o.bcc);
            let subject = field(cx, tr("Subject"), &o.subject);
            let text_scroll = ScrollHandle::new();
            let text = text_field(cx, |f| f.name("Message").multiline(false).with_text(o.text.clone()).scrolled_by(&text_scroll));
            if o.fresh_reply {
                text.update(cx, |f, cx| f.set_selection(0..0, cx));
            }
            for f in [&to, &cc, &bcc, &subject, &text] {
                cx.subscribe(f, |v: &mut Composer, e: &TextFieldEvent, cx| {
                    if matches!(e, TextFieldEvent::Changed) {
                        v.revision += 1;
                        v.check_watch();
                        cx.invalidate();
                    }
                });
            }
            for (i, f) in [&to, &cc, &bcc, &subject].into_iter().enumerate() {
                cx.subscribe(f, move |v: &mut Composer, e: &TextFieldEvent, cx| {
                    if matches!(e, TextFieldEvent::Entered) {
                        v.next_field(i, cx);
                    }
                });
            }
            // The caret where the person starts: the text, for a reply
            // (above what it quotes); else whom it goes to.
            if o.to.is_empty() {
                to.focus(cx);
            } else {
                text.focus(cx);
            }
            let copies = !o.cc.is_empty() || !o.bcc.is_empty();
            let wrong = (o.from.is_none() && o.unsaved.is_none()).then(|| olo_kit::words::tr("The account this was written from isn’t set up any more: choose one in From.").to_owned());
            // (Carried across an upgrade, not kept here: its words opened
            // as they were, changed, to be saved: Astra's and Neon's
            // reviews.)
            let unsaved = o.unsaved.clone();
            // (The files' sizes, read off the window's thread.)
            let files = o.attachments.clone();
            let sizing = usize::from(!files.is_empty());
            if !files.is_empty() {
                cx.work(move || sizes(files), Said::Sized);
            }
            Composer {
                accounts: o.accounts,
                from: o.from,
                saved_account: o.saved_account,
                to,
                cc,
                bcc,
                subject,
                text,
                text_scroll,
                copies,
                attachments: o.attachments.into_iter().map(|p| (p, None)).collect(),
                forwards: o.forwards,
                forwarded: o.forwarded,
                in_reply_to: o.in_reply_to,
                references: o.references,
                answers: o.answers,
                local_rev: o.local_rev,
                id: o.id,
                server: o.server,
                uploaded: o.uploaded,
                left: o.left,
                sizing,
                store,
                main,
                busy: None,
                note: unsaved.as_ref().map(|e| olo_kit::tr!("It couldn’t be kept on this computer when Mail was upgraded ({}): save it again.", e)),
                wrong,
                revision: u64::from(unsaved.is_some()),
                kept: 0,
                close_after: false,
                serial,
                question: None,
                act: None,
                watch: None,
                waited: false,
                waits_note: false,
            }
        })
    }

    fn account(&self) -> Option<&Account> {
        self.from.and_then(|i| self.accounts.get(i))
    }

    fn changed(&self) -> bool {
        self.revision != self.kept
    }

    /// Return in header field `i` (To, Cc, Bcc, Subject): on to the next
    /// one, the text after Subject.
    fn next_field(&mut self, i: usize, cx: &mut Cx<Self>) {
        match i {
            0 if self.copies => self.cc.focus(cx),
            1 => self.bcc.focus(cx),
            3 => self.text.focus(cx),
            _ => self.subject.focus(cx),
        }
        cx.invalidate();
    }

    /// Its fields kept as they are (being sent: what's typed meanwhile
    /// wasn't sent, and was lost as the window closed: Astra's review),
    /// or open again.
    fn freeze(&mut self, on: bool, cx: &mut Cx<Self>) {
        for f in [&self.to, &self.cc, &self.bcc, &self.subject, &self.text] {
            f.update(cx, |f, cx| f.set_enabled(!on, cx));
        }
    }

    /// The draft as it stands now.
    fn draft(&self, cx: &Cx<Self>) -> Draft {
        Draft {
            id: self.id.clone(),
            account: self.account().map(Account::id).unwrap_or_else(|| self.saved_account.clone()),
            to: self.to.read(cx).text().to_owned(),
            cc: self.cc.read(cx).text().to_owned(),
            bcc: self.bcc.read(cx).text().to_owned(),
            subject: self.subject.read(cx).text().to_owned(),
            text: self.text.read(cx).text().to_owned(),
            attachments: self.attachments.iter().map(|(p, _)| p.clone()).collect(),
            in_reply_to: self.in_reply_to.clone(),
            references: self.references.clone(),
            answers: self.answers.clone(),
            forwards: self.forwards.clone(),
            forwarded: self.forwarded.clone(),
            saved: crate::now(),
            rev: olo_mail::store::new_rev(),
            uploaded: self.uploaded,
            server: self.server.clone(),
            left: self.left.clone(),
        }
    }

    /// The message as it would be sent now: its files read, and a
    /// forward's attachments from its own message (blocking, a worker's;
    /// `whole`: Err where those can't be had, else they're left out).
    fn outgoing(d: &Draft, account: &Account, store: &Store, whole: bool) -> Result<Outgoing, String> {
        let mut attachments = Vec::new();
        for path in &d.attachments {
            use std::io::Read as _;
            // Read the selected file even if its size is still pending.
            // A pipe or folder in its place must not stall or lose the send.
            let open = || {
                let entry = olo_kit::files::entry::Entry::open_to_read(path)?.ok_or(std::io::ErrorKind::NotFound)?;
                let mut bytes = Vec::new();
                entry.read_file()?.read_to_end(&mut bytes)?;
                Ok::<_, std::io::Error>(bytes)
            };
            let bytes = open().map_err(|e| olo_kit::tr!("{} couldn’t be read ({})", path.display(), e))?;
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "Attachment".into());
            attachments.push(Attached { kind: compose::kind_of(&name).to_owned(), name, bytes });
        }
        if let Some(src) = &d.forwards {
            match forwarded(src, store) {
                Ok(raw) => {
                    let m = olo_mail::mime::read(&raw);
                    for a in m.attachments.iter().filter(|a| !a.inline) {
                        if let Some((kind, bytes)) = olo_mail::mime::part(&raw, &a.part) {
                            attachments.push(Attached { name: a.name.clone(), kind, bytes });
                        }
                    }
                }
                Err(e) if whole => return Err(e),
                Err(_) => {}
            }
        }
        let zone = jiff::Zoned::now().offset().seconds() / 60;
        Ok(Outgoing {
            from: Person::new(display_name(), account.address.clone()),
            to: addresses(&d.to),
            cc: addresses(&d.cc),
            bcc: addresses(&d.bcc),
            subject: d.subject.trim().to_owned(),
            text: d.text.clone(),
            in_reply_to: d.in_reply_to.clone(),
            references: d.references.clone(),
            attachments,
            id: d.id.clone(),
            date: crate::now(),
            zone,
        })
    }

    fn send(&mut self, cx: &mut Cx<Self>) {
        if self.busy.is_some() {
            return;
        }
        let d = self.draft(cx);
        // (Each address typed an address: one that isn't was left out,
        // and the message sent to the rest as if all were there: Astra's
        // review.)
        for (field, typed) in [(tr_keyed("Mail To", "To"), &d.to), (tr("Cc"), &d.cc), (tr("Bcc"), &d.bcc)] {
            if let Err(e) = olo_mail::mime::typed_addresses(typed) {
                self.wrong = Some(olo_kit::tr!("{} in {}: correct it, or take it out.", e, field));
                cx.invalidate();
                return;
            }
        }
        if addresses(&d.to).is_empty() && addresses(&d.cc).is_empty() && addresses(&d.bcc).is_empty() {
            self.wrong = Some(olo_kit::words::tr("Who is it to? Type an address in To.").into());
            self.to.focus(cx);
            cx.invalidate();
            return;
        }
        let Some(account) = self.account().cloned() else {
            self.wrong = Some(olo_kit::words::tr("Choose who it’s from in From.").into());
            cx.invalidate();
            return;
        };
        self.busy = Some(Busy::Sending);
        self.check_watch();
        let held = Held::new(&SENDING);
        self.wrong = None;
        self.freeze(true, cx);
        let store = self.store.clone();
        let local_rev = self.local_rev;
        cx.work(
            move || -> Result<Option<(Filing, String)>, String> {
                let _held = held;
                work_starts();
                // (Still set up for mail: one let go of since this opened
                // sends nothing, its sign-in kept for another use or not.)
                if !crate::accounts().contains(&account) {
                    return Err(olo_kit::words::tr("this account isn’t set up for mail any more: choose another in From").into());
                }
                let o = Composer::outgoing(&d, &account, &store, true)?;
                let auth = olo_mail::auth_of(&account)?;
                // (The version it goes through, and where that reaches,
                // kept for filing it: smtp::send refuses it too where the
                // account was saved again meanwhile.)
                let secret = if let olo_mail::Auth::Saved(key, _) = &auth { Some(key.clone()) } else { None };
                let reach = olo_mail::servers::version_for(&account, &auth).ok().and_then(|(_, r)| r);
                let raw = compose::message(&o);
                olo_mail::smtp::send(&account, &auth, &account.address, &o.recipients(), &raw)?;
                // Sent: the draft let go of here at once (it can't be sent
                // twice), then filed. That going wrong doesn't make it
                // unsent: what's left of it (only what's left: a copy in
                // Sent made, then a draft's not let go of, made a second
                // copy in Sent: Astra's and Neon's reviews) is done by the
                // accounts' connections after.
                let mut filing = Filing { account: account.id(), sent: (!account.provider.keeps_sent()).then_some(raw), draft: d.server.clone(), left: d.left.clone(), local: None, secret, reach };
                if let Some(rev) = local_rev
                    && let Err(e) = store.remove_sent_draft(&d.id, rev)
                {
                    filing.local = Some((d.id.clone(), rev));
                    return Ok(Some((filing, olo_kit::tr!("its draft here couldn’t be let go of ({})", e))));
                }
                Ok(file(&mut filing, &store).err().map(|e| (filing, e)))
            },
            Said::Sent,
        );
        cx.invalidate();
    }

    /// The draft kept, here and in the account's Drafts.
    fn save_draft(&mut self, cx: &mut Cx<Self>) {
        if self.busy.is_some() {
            return;
        }
        self.busy = Some(Busy::Saving);
        self.check_watch();
        let held = Held::new(&SAVING);
        let d = self.draft(cx);
        let revision = self.revision;
        let local_rev = self.local_rev;
        let name = self.name(cx);
        let rev = d.rev;
        let account = self.account().cloned();
        let store = self.store.clone();
        cx.work(
            move || -> Result<Result<Uploaded, String>, Arc<std::io::Error>> {
                let _held = held;
                work_starts();
                // Here first: without it, nothing's kept (the window stays
                // open, its changes unsaved: it closed on the copy that
                // wasn't made).
                store.save_draft_at(&d, local_rev).map_err(|e| Arc::new(draft_error(e, &name)))?;
                Ok(upload(&d, account.as_ref(), &store))
            },
            move |r| Said::Saved(revision, rev, r),
        );
        cx.invalidate();
    }

    fn attach(&mut self, cx: &mut Cx<Self>) {
        if self.busy == Some(Busy::Sending) {
            return;
        }
        let send = cx.messenger();
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        olo_kit::file_panel::show("Attach Files", olo_kit::file_panel::FilePanel::open(home).multiple(), move |answer| match answer.result {
            olo_kit::file_panel::PanelResult::Chosen(p) => {
                send.send(Said::Attach(vec![p]));
            }
            olo_kit::file_panel::PanelResult::Several(ps) => {
                send.send(Said::Attach(ps));
            }
            olo_kit::file_panel::PanelResult::Cancelled => {}
        });
    }

    /// Closing: asked to save changes first, if there are any; while it's
    /// being sent, once it's sent (what went wrong, if anything, still
    /// shown here).
    fn close(&mut self, cx: &mut Cx<Self>) {
        if self.busy == Some(Busy::Sending) {
            self.close_after = true;
            self.note = Some(olo_kit::words::tr("It closes once it’s sent.").into());
            cx.invalidate();
            return;
        }
        // (A save under way: it closes once that's done, the changes
        // typed since saved after it. Asked again, Save did nothing, and
        // the window stayed open with Quit stuck: Neon's review.)
        if self.busy == Some(Busy::Saving) {
            self.close_after = true;
            cx.invalidate();
            return;
        }
        if self.changed() {
            // (Asked once: a second Close brings the question forward.)
            if let Some(question) = self.question {
                question.with(cx, |cx| cx.activate_window());
                return;
            }
            let (name, send, asked) = (self.name(cx), cx.messenger(), self.revision);
            self.question = olo_kit::widgets::ask_to_save(cx, "Mail", &name, Leaving::Closing, move |answer, _| {
                send.send(Said::Closing(*answer, asked));
            });
            return;
        }
        self.closed(cx);
    }

    /// What it is called: its subject, or “New Message”.
    fn name(&self, cx: &Cx<Self>) -> String {
        let name = self.subject.read(cx).text().trim().to_owned();
        if name.is_empty() { olo_kit::words::tr("New Message").to_owned() } else { name }
    }

    /// Gone: Mail told (it's quitting, or keeping count of what's open).
    fn closed(&mut self, cx: &mut Cx<Self>) {
        self.main.send(Msg::ComposerClosed(self.id.clone(), self.serial));
        cx.close_window();
    }

    /// Tells Mail's window about the act.
    fn tell(&self, word: Word) {
        self.main.send(Msg::SaveAll(Carried::new(word)));
    }

    /// The act's word for its question about this one composer.
    fn act_one(&mut self, turn: Turn, word: OneWord) {
        if matches!(self.act, Some(Here::Asking(t)) if t == turn) {
            self.act = None;
        }
        self.tell(Word::One(turn, self.serial, word));
    }

    /// What Save All's act asks of it.
    fn act_message(&mut self, word: ToComposer, cx: &mut Cx<Self>) {
        match word {
            // (A message being sent or a draft being saved is never
            // listed: the act waits for it as it closes the rest.)
            ToWindow::Count(turn) => {
                self.waited |= self.busy.is_some();
                let count = Count { token: self.revision, unsaved: self.changed(), asking: self.question.is_some(), finishing: self.busy.is_some(), row: Row { name: self.name(cx) } };
                self.tell(Word::Counted(turn, self.serial, count));
            }
            ToWindow::AskOne(turn, leaving) => self.ask_for_act(turn, leaving, cx),
            ToWindow::PutAway => {
                if matches!(self.act, Some(Here::Asking(_))) {
                    self.act = None;
                }
                if let Some(question) = self.question.take() {
                    question.close(cx);
                }
            }
            ToWindow::Forward => {
                cx.activate_window();
                if let Some(question) = self.question {
                    question.with(cx, |cx| cx.activate_window());
                }
            }
            // (Saved as Save Draft saves it; left when there's nothing to
            // save, or it's busy.)
            ToWindow::Save(_, report, ()) => {
                if self.busy.is_some() || !self.changed() || self.act.is_some() {
                    return report.left();
                }
                self.act = Some(Here::Saving(report));
                self.save_draft(cx);
            }
            // (The act holds its closing round for this one's send: said
            // under the message until it closes or the act ends. A draft
            // being saved says nothing.)
            ToWindow::Waits(_) => {
                if self.busy == Some(Busy::Sending) {
                    self.note = Some(olo_kit::words::tr("It closes once it’s sent.").into());
                    self.waits_note = true;
                }
            }
            // (Still where its count found it, with nothing being sent or
            // saved: watched from there.)
            ToWindow::Watch(Some((turn, at))) => {
                let still = at == self.revision && self.busy.is_none();
                self.watch = still.then_some(at);
                self.tell(Word::Watching(turn, self.serial, still));
            }
            ToWindow::Watch(None) => self.watch = None,
            ToWindow::CloseIf { turn, token, discard } => {
                if token != self.revision {
                    return self.tell(Word::Kept(turn, self.serial, false));
                }
                // (Sending or saving: closed once that's done, what's
                // typed meanwhile saved without a question.)
                if let Some(busy) = self.busy {
                    self.close_after = true;
                    if busy == Busy::Sending {
                        self.note = Some(olo_kit::words::tr("It closes once it’s sent.").into());
                    }
                    self.act = Some(Here::CloseAfter(turn));
                    return;
                }
                if self.changed() && !discard {
                    return self.tell(Word::Kept(turn, self.serial, false));
                }
                if let Some(question) = self.question.take() {
                    question.close(cx);
                }
                self.kept = self.revision;
                self.closed(cx);
            }
        }
    }

    /// Changed with unsaved changes since Mail agreed to end the session
    /// ([`ToWindow::Watch`]), or sending or saving since (Send or Save
    /// Draft pressed after Don’t Save, at the same revision): Mail's
    /// window withdraws the agreement. (Looked at as it changes or starts
    /// sending or saving, before a send that fails at once is over, and as
    /// the composer is drawn.)
    fn check_watch(&mut self) {
        if self.watch.is_some_and(|at| (at != self.revision && self.changed()) || self.busy.is_some()) {
            self.watch = None;
            self.tell(Word::Withdrew(self.serial));
        }
    }

    /// The act's one composer with changes: its own "save changes?", in
    /// the act's words, its window brought forward.
    fn ask_for_act(&mut self, turn: Turn, leaving: Leaving, cx: &mut Cx<Self>) {
        if let Some(question) = self.question.take() {
            question.close(cx);
        }
        self.act = None;
        if self.busy.is_some() || !self.changed() {
            return self.act_one(turn, OneWord::Saved);
        }
        cx.activate_window();
        self.act = Some(Here::Asking(turn));
        let (name, send, asked) = (self.name(cx), cx.messenger(), self.revision);
        self.question = olo_kit::widgets::ask_to_save(cx, "Mail", &name, leaving, move |answer, _| {
            send.send(Said::ActAnswer(turn, *answer, asked));
        });
        if self.question.is_none() {
            self.act_one(turn, OneWord::Ended);
        }
    }

    /// What it was sending or saving when the act counted it has ended:
    /// the act hears, if it waits for it.
    fn finished(&mut self, ok: bool) {
        if std::mem::take(&mut self.waited) {
            self.tell(Word::Finished(self.serial, ok));
        }
    }

    /// What Save Draft came to, for the act: a row's report ended, the
    /// act's question answered, or a close it waited for given up.
    fn act_saved(&mut self, saved: Result<(), &Arc<std::io::Error>>) {
        match (self.act.take(), saved) {
            (Some(Here::Saving(report)), Ok(())) => report.saved(PathBuf::new()),
            // (Its words name the composer, never Mail's own files.)
            (Some(Here::Saving(report)), Err(error)) => report.failed(Path::new(""), error),
            (Some(Here::Asking(turn)), Ok(())) => self.act_one(turn, OneWord::Saved),
            (Some(Here::Asking(turn)), Err(_)) => self.act_one(turn, OneWord::Ended),
            // (Saved and closed, or changed again and saving: still Mail's
            // to close.)
            (Some(Here::CloseAfter(turn)), Ok(())) => self.act = Some(Here::CloseAfter(turn)),
            // (It stays open, saying why; the act ends.)
            (Some(Here::CloseAfter(turn)), Err(_)) => self.tell(Word::Kept(turn, self.serial, true)),
            (None, _) => {}
        }
    }
}

/// Each file's size, every one kept (one that can't be read: None).
/// Blocking.
fn sizes(paths: Vec<PathBuf>) -> Vec<(PathBuf, Option<u64>)> {
    paths.into_iter().map(|p| (p.clone(), std::fs::metadata(&p).ok().filter(|md| md.is_file()).map(|md| md.len()))).collect()
}

/// The account of `id`, as set up for mail now (one let go of: none).
/// Blocking.
fn account_of(id: &str) -> Option<Account> {
    crate::accounts().into_iter().find(|a| a.is(id))
}

/// A draft put in the Drafts of the account it's from (its Bcc and a
/// forward's attachments kept in it, so it's taken up as it was), its
/// last copy replaced there, or, saved before from another account, let
/// go of there. Err: not put there (why: kept here only). Blocking.
fn upload(d: &Draft, account: Option<&Account>, store: &Store) -> Result<Uploaded, String> {
    let account = account.ok_or_else(|| olo_kit::words::tr("it isn’t from an account yet").to_owned())?;
    if !crate::accounts().contains(account) {
        return Err(olo_kit::words::tr("this account isn’t set up for mail any more").into());
    }
    // (Whole, a forward's attachments with it, or not put there: put
    // without them, it was said saved, and another device had its words
    // alone: Astra's review.)
    let raw = compose::draft(&Composer::outgoing(d, account, store, true)?);
    let auth = olo_mail::auth_of(account)?;
    let mut s = olo_mail::Session::open(account, &auth)?;
    // (In its own mailbox, the Drafts it was put in: another may be
    // Drafts now: Astra's review.)
    let replacing = d.server.as_ref().filter(|old| account.is(&old.account)).map(|old| Replacing {
        folder: old.folder.clone(),
        uid: old.uid,
        validity: old.validity,
        key: old.key.clone(),
        reach: old.reach.clone(),
    });
    let put = olo_mail::sync::append_in(&mut s, account, store, Role::Drafts, &raw, &["\\Draft", "\\Seen"], replacing.as_ref());
    s.close();
    let put = put?;
    // (Copies in other accounts' Drafts to let go of: those that can't be
    // yet kept on its record, tried again at the next save, not lost.)
    let mut left: Vec<OnServer> = d.left.clone();
    if let Some(old) = d.server.as_ref().filter(|old| !account.is(&old.account)) {
        left.push(old.clone());
    }
    left.retain(|old| let_go(old, store).is_err());
    let rev = d.rev;
    // (Put there: what it's put as is the window's whatever its record
    // here says, which may not take it (a full disk): said beside.)
    let unkept = store.save_draft_at(&Draft { server: put.clone(), uploaded: rev, left: left.clone(), ..d.clone() }, Some(d.rev)).err().map(|e| draft_error(e, &d.subject).to_string());
    Ok((put, left, unkept))
}

/// A draft put on its server: its copy there (if it's known), the copies
/// in other accounts' Drafts still to let go of, and why its record here
/// couldn't be kept with them (if it couldn't).
type Uploaded = (Option<OnServer>, Vec<OnServer>, Option<String>);

/// A draft's copy on a server let go of, in its own account, where its
/// mailbox is numbered as it was (else it's left: the UID may be
/// another's draft). Blocking.
fn let_go(old: &OnServer, store: &Store) -> Result<(), String> {
    let account = account_of(&old.account).ok_or_else(|| olo_kit::words::tr("the account it was saved in isn’t set up any more").to_owned())?;
    let auth = olo_mail::auth_of(&account)?;
    let mut s = olo_mail::Session::open(&account, &auth)?;
    // (Put on a server the account was moved from: left there, its
    // numbers maybe another's draft here; nothing more to do.)
    if old.reach.as_deref() != s.reach() {
        s.close();
        return Ok(());
    }
    let r = olo_mail::sync::act_in(&mut s, &account, store, &olo_mail::sync::Act::Delete { folder: old.folder.clone(), validity: old.validity, uids: vec![old.uid] });
    s.close();
    r?;
    // (Its body here let go of only once it's gone there, and under the
    // account's lock while what's kept is that server's: a cleanup late
    // never drops a newer body of the same key.)
    if let Ok(_held) = store.lock_at(&old.account, old.reach.as_deref()) {
        store.forget_body(&old.account, &old.key);
    }
    Ok(())
}

/// A message sent, filed: in Sent where its server doesn't keep a copy
/// itself, its draft's copy let go of in its own account, and its draft
/// here. Each step done taken off `f`: what's left of it is what's still
/// to do. Blocking.
pub fn file(f: &mut Filing, store: &Store) -> Result<(), String> {
    if let Some(raw) = &f.sent {
        let account = account_of(&f.account).ok_or_else(|| olo_kit::words::tr("the account isn’t set up any more").to_owned())?;
        let auth = olo_mail::auth_of(&account)?;
        // (Only through the version it was sent through: Session::open
        // reaches that version's servers alone.)
        if let (Some(want), olo_mail::Auth::Saved(key, _)) = (&f.secret, &auth)
            && want != key
        {
            return Err(olo_kit::words::tr("the account was moved to another server since it was sent").to_owned());
        }
        let mut s = olo_mail::Session::open(&account, &auth)?;
        let r = olo_mail::sync::append_in(&mut s, &account, store, Role::Sent, raw, &["\\Seen"], None);
        s.close();
        r?;
        f.sent = None;
    }
    if let Some(old) = &f.draft {
        let_go(old, store)?;
        f.draft = None;
    }
    // (Its copies in other accounts' Drafts: each let go of, those that
    // can't be yet kept on, to be tried again.)
    let mut wrong = None;
    for old in std::mem::take(&mut f.left) {
        if let Err(e) = let_go(&old, store) {
            f.left.push(old);
            wrong = Some(e);
        }
    }
    if let Some(e) = wrong {
        return Err(e);
    }
    if let Some((id, rev)) = &f.local {
        store.remove_sent_draft(id, *rev).map_err(|e| e.to_string())?;
        f.local = None;
    }
    Ok(())
}

/// A forwarded message's bytes: kept (by its own key), else read from
/// its own account's server, by its mailbox's numbering then (a UID of
/// another account's mailbox named another message: Astra's and Neon's
/// reviews). Blocking.
fn forwarded(src: &OnServer, store: &Store) -> Result<Vec<u8>, String> {
    let account = account_of(&src.account).ok_or_else(|| olo_kit::words::tr("the message forwarded is in an account that isn’t set up any more: its attachments can’t go with it").to_owned())?;
    // (Only from the saved version of the account it was read in: on
    // another, its key and numbers may be another message's.)
    let moved = || olo_kit::words::tr("the account of the message forwarded was saved again since: its attachments can’t go with it").to_owned();
    if olo_mail::servers::reach(&account) != src.reach {
        return Err(moved());
    }
    if !src.key.is_empty() {
        let kept = store.lock_at(&src.account, src.reach.as_deref()).map_err(|_| moved())?;
        if let Some(raw) = store.body(&src.account, &src.key) {
            return Ok(raw);
        }
        drop(kept);
    }
    let auth = olo_mail::auth_of(&account)?;
    let mut s = olo_mail::Session::open(&account, &auth)?;
    if s.reach() != src.reach.as_deref() {
        s.close();
        return Err(moved());
    }
    let key = if src.key.is_empty() { olo_mail::store::key_of(&src.account, "", &src.folder, src.validity, src.uid) } else { src.key.clone() };
    // (Fresh: what's kept was looked at above, under the lock.)
    let r = olo_mail::sync::whole_in(&mut s, &account, store, &src.folder, src.validity, src.uid, &key, true);
    s.close();
    r
}

/// The name mail goes from, beside its address (`OLO_MAIL_NAME`; the
/// demo's Ada); else the address alone, as the server knows it.
fn display_name() -> String {
    std::env::var("OLO_MAIL_NAME").ok().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| if crate::demo() { "Ada Lovelace".into() } else { String::new() })
}

impl View for Composer {
    type Message = Said;

    fn message(&mut self, said: Said, cx: &mut Cx<Self>) {
        match said {
            // (While it's being sent, nothing of it changes.)
            Said::From(_) | Said::Attach(_) | Said::Remove(_) if self.busy == Some(Busy::Sending) => {}
            Said::From(i) => {
                if self.from != Some(i) {
                    self.from = Some(i.min(self.accounts.len().saturating_sub(1)));
                    self.revision += 1;
                    self.wrong = None;
                    self.check_watch();
                }
            }
            Said::Attach(paths) => {
                let mut added = Vec::new();
                for path in paths {
                    if !self.attachments.iter().any(|(p, _)| *p == path) {
                        self.attachments.push((path.clone(), None));
                        added.push(path);
                    }
                }
                if !added.is_empty() {
                    self.revision += 1;
                    self.check_watch();
                    self.sizing += 1;
                    cx.work(move || sizes(added), Said::Sized);
                }
            }
            Said::Sized(files) => {
                for (p, size) in files {
                    if let Some(a) = self.attachments.iter_mut().find(|(x, _)| *x == p) {
                        a.1 = size;
                    }
                }
                self.sizing = self.sizing.saturating_sub(1);
            }
            Said::Remove(i) => {
                if i < self.attachments.len() {
                    self.attachments.remove(i);
                    self.revision += 1;
                    self.check_watch();
                }
            }
            Said::Sent(r) => {
                self.busy = None;
                self.freeze(false, cx);
                match r {
                    Ok(outstanding) => {
                        self.main.send(Msg::Sent(self.answers.clone(), outstanding));
                        self.kept = self.revision;
                        self.closed(cx);
                        return;
                    }
                    Err(e) => {
                        // (It may have gone: said so, not "it wasn't sent",
                        // and the Message-ID kept for a send again, so
                        // that one's seen as the same.)
                        self.wrong = Some(uncertain_send(&e).unwrap_or_else(|| olo_kit::tr!("It wasn’t sent: {}", e)));
                        self.note = None;
                        self.waits_note = false;
                        self.close_after = false;
                        // (A close the act waited for is given up: it ends.)
                        if let Some(Here::CloseAfter(turn)) = self.act.take() {
                            self.tell(Word::Kept(turn, self.serial, true));
                        }
                        self.finished(false);
                    }
                }
            }
            Said::Saved(revision, rev, r) => {
                self.busy = None;
                match r {
                    Ok(on_server) => {
                        // (Kept as it was when saving began: a change made
                        // since is still a change.)
                        self.kept = revision;
                        self.local_rev = Some(rev);
                        self.wrong = None;
                        self.note = match on_server {
                            Ok((server, left, unkept)) => {
                                // (What the server has now, or nothing known
                                // there: an old copy kept, saved again, was
                                // put there again beside it: Astra's review.
                                // Old copies not let go of yet stay to be:
                                // cleared here, the next save's record had
                                // them no more. Its record here not kept
                                // with them: still the window's, kept at the
                                // next save, never the old copy's again:
                                // Neon's review.)
                                self.server = server;
                                self.uploaded = rev;
                                self.left = left;
                                unkept.map(|e| olo_kit::tr!("It’s in Drafts on the server, but its record on this computer couldn’t be updated ({}): save it again.", e))
                            }
                            Err(e) => Some(olo_kit::tr!("Saved on this computer only ({}): it’s put in Drafts on the server when it’s saved again and can be.", e)),
                        };
                        self.main.send(Msg::Drafted);
                        self.act_saved(Ok(()));
                        if self.close_after {
                            // (Changes typed while it was saved: saved too,
                            // then it closes.)
                            if self.changed() {
                                self.save_draft(cx);
                            } else {
                                self.closed(cx);
                                return;
                            }
                        } else if self.waited {
                            // (The act waits for it: what was typed
                            // meanwhile is saved too, without a question.)
                            if self.changed() {
                                self.save_draft(cx);
                            } else {
                                self.finished(true);
                            }
                        }
                    }
                    Err(e) => {
                        self.wrong = Some(olo_kit::tr!("It couldn’t be saved: {}", e));
                        self.close_after = false;
                        self.act_saved(Err(&e));
                        self.finished(false);
                    }
                }
            }
            Said::Closing(answer, asked) => {
                self.question = None;
                match answer {
                    Some(Unsaved::Save) => {
                        self.close_after = true;
                        self.save_draft(cx);
                    }
                    // (Changed since it was asked, an attachment read
                    // meanwhile: asked again, about the message as it is.)
                    Some(Unsaved::DontSave) if asked != self.revision => self.close(cx),
                    Some(Unsaved::DontSave) => {
                        self.kept = self.revision;
                        self.closed(cx);
                        return;
                    }
                    None => {}
                }
            }
            Said::Act(word) => {
                if let Some(word) = word.take() {
                    self.act_message(word, cx);
                }
            }
            Said::ActOver => {
                self.waited = false;
                if std::mem::take(&mut self.waits_note) {
                    self.note = None;
                }
                if matches!(self.act, Some(Here::CloseAfter(_))) {
                    self.act = None;
                    self.close_after = false;
                    self.note = None;
                }
            }
            Said::ActAnswer(turn, answer, asked) => {
                self.question = None;
                match answer {
                    // (Saved as Save Draft saves it; the act counts again
                    // once it's done, or ends if it couldn't be.)
                    Some(Unsaved::Save) if self.busy.is_some() => self.act_one(turn, OneWord::Saved),
                    Some(Unsaved::Save) => self.save_draft(cx),
                    Some(Unsaved::DontSave) if asked == self.revision => self.act_one(turn, OneWord::DontSave),
                    Some(Unsaved::DontSave) => self.act_one(turn, OneWord::Changed),
                    None => self.act_one(turn, OneWord::Ended),
                }
            }
        }
        cx.invalidate();
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        match command {
            "send" => self.send(cx),
            "save-draft" => self.save_draft(cx),
            "attach" => self.attach(cx),
            "close" => self.close(cx),
            // (Mail's every window asked to close, each as closing does.)
            "quit" => drop(self.main.send(Msg::Quit)),
            _ => return false,
        }
        true
    }

    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        // (Busy, saving as much as sending: it closes once that's done, as
        // closing does. Let close while saving, its save's answer came to
        // no window: Astra's and Neon's reviews.)
        if self.changed() || self.busy.is_some() {
            self.close(cx);
            return false;
        }
        self.main.send(Msg::ComposerClosed(self.id.clone(), self.serial));
        true
    }

    /// Kept for an upgrade in place: the draft as it is, saved here, to be
    /// opened again by Mail after (its id).
    fn save_state(&mut self, cx: &mut Cx<Self>) -> Option<String> {
        if !self.changed() {
            return self.local_rev.map(|_| serde_json::json!({ "composer": self.id }).to_string());
        }
        // (The draft as it is, whole, in what's kept for the new process:
        // written here, a full disk lost it and a slow one ran past the
        // upgrade's wait: Astra's review. The new process keeps it.)
        serde_json::to_string(&serde_json::json!({ "composer": self.id, "draft": self.draft(cx), "base": self.local_rev })).ok()
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.check_watch();
        let p = theme::palette();
        let sending = self.busy == Some(Busy::Sending);
        let menus = vec![
            olo_kit::Menu::new("Message")
                .app_items(Some("mail"))
                .item("Send", "send")
                .shift_key("d")
                .enabled(self.busy.is_none())
                .item("Save Draft", "save-draft")
                .keyed_as("save")
                .key("s")
                .enabled(self.busy.is_none())
                .separator()
                .item("Attach File…", "attach")
                .shift_key("a")
                .enabled(!sending)
                .close_quit(),
            olo_kit::Menu::new("Edit")
                .item("Undo", "undo")
                .key("z")
                .enabled(!sending)
                .item("Redo", "redo")
                .shift_key("z")
                .enabled(!sending)
                .separator()
                .item("Cut", "cut")
                .key("x")
                .enabled(!sending)
                .item("Copy", "copy")
                .key("c")
                .item("Paste", "paste")
                .key("v")
                .enabled(!sending),
        ];
        let bar = olo_kit::MenuBar::fixed(cx, menus);
        let row = || div().w_full().flex().flex_row().items_center().gap(px(LABEL_GAP));
        // These are people. The shared From and To labels describe the ends of a range.
        let labels = [tr_keyed("Mail From:", "From:"), tr_keyed("Mail To:", "To:"), tr("Cc:"), tr("Bcc:"), tr("Subject:")];
        let divider = labels.into_iter().map(TextControl::label_room).fold(DIVIDER + m::LABEL_GAP, f32::max) - m::LABEL_GAP;
        let [sender, recipient, cc, bcc, subject] = labels;
        let label = |text: &'static str| div().w(px(divider)).flex_shrink_0().flex().flex_row().justify_end().child(StringView::new(SharedString::new(text)));
        let mut col = div().flex_1().min_h_0().flex().flex_col().gap(px(m::STACK)).p(px(m::WINDOW_INSET));
        // From: the account it goes from.
        if self.accounts.len() > 1 || self.from.is_none() {
            // (None chosen: "Choose an Account…" first, chosen; the first
            // account was shown chosen, and choosing it did nothing: Send
            // stayed off for good: Astra's and Neon's reviews. Two of one
            // address, each with its provider.)
            let mut names: Vec<SharedString> = self.accounts.iter().map(|a| SharedString::from(crate::account_named(&self.accounts, a))).collect();
            let none = self.from.is_none();
            if none {
                names.insert(0, olo_kit::words::tr("Choose an Account…").into());
            }
            let chosen = self.from.unwrap_or(0);
            col = col.child(
                row().child(label(sender)).child(
                    MenuField::new("from", names, chosen)
                        .name(SharedString::new(tr_keyed("Mail From", "From")))
                        .enabled(!sending && !self.accounts.is_empty())
                        .on_change(cx.msg_with(move |i: &usize| if none { Said::From(i.saturating_sub(1)) } else { Said::From(*i) })),
                ),
            );
        } else if let Some(a) = self.account() {
            col = col.child(row().h(px(m::CONTROL_HEIGHT)).child(label(sender)).child(StringView::new(a.address.clone()).cut(true)));
        }
        // To, and Cc beside it (Cc and Bcc, once wanted).
        let mut to = row().child(label(recipient)).child(div().flex_1().min_w_0().child(TextControl::new(cx, &self.to)));
        if !self.copies {
            to = to.child(Button::new("Cc").min_width(0.0).id("copies").enabled(!sending).on_click(cx.listener(|v: &mut Composer, _: &ClickEvent, cx| {
                v.copies = true;
                v.cc.focus(cx);
                cx.invalidate();
            })));
        }
        col = col.child(to);
        if self.copies {
            col = col
                .child(row().child(label(cc)).child(div().flex_1().min_w_0().child(TextControl::new(cx, &self.cc))))
                .child(row().child(label(bcc)).child(div().flex_1().min_w_0().child(TextControl::new(cx, &self.bcc))));
        }
        col = col.child(row().child(label(subject)).child(div().flex_1().min_w_0().child(TextControl::new(cx, &self.subject))));
        // The text: as tall as the window lets it be, scrolling past that. (The room above
        // and below its lines is the well's, not in what scrolls: a line scrolled up past
        // the top left its feet showing in it.)
        let wide = button_width("Save Draft", false).max(button_width("Send", false));
        // The Send ring uses one margin on each side and the row has a trailing inset.
        let actions = button_width("Attach File…", false) + 2.0 * wide + 3.0 * (m::SPACING + DEFAULT_RING);
        let separate = f32::from(cx.viewport_size().width).floor() <= actions + 2.0 * m::WINDOW_INSET;
        let focused = self.text.read(cx).is_focused();
        // Only the well knows how much space is left below the text.
        // The field and scroll bar take their own clicks first.
        col = col.child(
            div()
                .flex_1()
                .min_h(px(if separate && self.copies { 2.0 * m::CONTROL_HEIGHT } else { 80.0 }))
                .on_mouse_down(
                    olo_kit::MouseButton::Left,
                    cx.listener(|v: &mut Composer, _: &olo_kit::MouseDownEvent, cx| {
                        if v.busy != Some(Busy::Sending) {
                            v.text.focus(cx);
                            v.text.update(cx, |f, cx| f.caret_to_end(cx));
                        }
                    }),
                )
                .child(
                    ScrollView::new(&self.text_scroll)
                        .auto_hide(true)
                        .focused(focused)
                        .background(p.document_background)
                        .margin(m::TIGHT / 2.0, m::TIGHT / 2.0)
                        .child(div().w_full().px(px(m::TIGHT)).child(&self.text)),
                ),
        );
        // Its files (their sizes read when they were attached).
        if !self.attachments.is_empty() || !self.forwarded.is_empty() {
            let mut files = div().w_full().flex().flex_row().flex_wrap().gap(px(m::TIGHT)).items_center();
            for name in &self.forwarded {
                files = files.child(StringView::new(olo_kit::tr!("{} (forwarded)", name)).dim(true));
            }
            for (i, (path, size)) in self.attachments.iter().enumerate() {
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let size = match size {
                    Some(n) => crate::words::size(*n as usize),
                    None if self.sizing == 0 => olo_kit::words::tr("can’t be read").to_owned(),
                    None => "…".to_owned(),
                };
                files = files.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .child(StringView::new(format!("{name} ({size})")))
                        .child(GlyphButton::new(olo_kit::tr!("Remove {}", name), olo_kit::widgets::Glyph::Close).id(format!("remove-{i}")).enabled(!sending).on_click(cx.msg(Said::Remove(i)))),
                );
            }
            col = col.child(files);
        }
        if let Some(wrong) = &self.wrong {
            col = col.child(StringView::new(wrong.clone()).wrap(true).color(style::failure_ink(&p, p.panel_background)));
        } else if let Some(note) = &self.note {
            col = col.child(StringView::new(note.clone()).wrap(true).dim(true));
        }
        let status = match self.busy {
            Some(Busy::Sending) => olo_kit::words::tr("Sending…").to_owned(),
            Some(Busy::Saving) => olo_kit::words::tr("Saving…").to_owned(),
            None => String::new(),
        };
        let free = self.busy.is_none() && self.from.is_some();
        // (Inset by the default ring's width: its outer edge on the
        // content's edge, where the fields end.)
        let attach = Button::new("Attach File…").id("attach").enabled(!sending).on_click(cx.listener(|v: &mut Composer, _: &ClickEvent, cx| v.attach(cx)));
        let status = div().flex_1().min_w_0().child(StringView::new(status).dim(true).cut(true));
        let mut buttons = div().w_full().pr(px(DEFAULT_RING)).flex().flex_row().items_center().gap(px(m::SPACING));
        if separate {
            col = col.child(div().w_full().flex().flex_row().items_center().gap(px(m::SPACING)).child(attach).child(status));
            buttons = buttons.justify_end();
        } else {
            buttons = buttons.child(attach).child(status);
        }
        let buttons = buttons
            .child(Button::new("Save Draft").id("save-draft").min_width(wide).enabled(self.busy.is_none()).on_click(cx.listener(|v: &mut Composer, _: &ClickEvent, cx| v.save_draft(cx))))
            .child({
                // (Its face the status bar's well while it's being sent.)
                let send = Button::new("Send").id("send").default(true).min_width(wide).enabled(free).on_click(cx.listener(|v: &mut Composer, _: &ClickEvent, cx| v.send(cx)));
                if sending { send.working(None) } else { send }
            });
        col = col.child(buttons);
        let keys = cx.listener(|v: &mut Composer, e: &KeyDownEvent, cx| {
            if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() {
                v.close(cx);
                cx.stop_propagation();
            }
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(style::c(p.panel_background))
            .on_window_key_down(keys)
            .on_drop(cx.listener(|_: &mut Composer, paths: &olo_kit::ExternalPaths, cx| cx.send(Said::Attach(paths.paths().to_vec()))))
            .child(bar)
            .child(col)
            .into_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filing_a_sent_message_leaves_a_replacement_draft_alone() {
        let dir = crate::test_dir::new("mail-sent-copy-");
        let store = Store::at(dir.path());
        let sent = olo_mail::store::new_rev();
        let newer = Draft { id: "trip@example.org".into(), text: "Take the later ferry.".into(), rev: olo_mail::store::new_rev(), ..Default::default() };
        let mut filing = Filing { local: Some((newer.id.clone(), sent)), ..Default::default() };
        // An existing file where Mail needs the lock directory is an I/O
        // failure. The record of the cleanup must survive the failed try.
        let locks = dir.path().join("locks");
        std::fs::write(&locks, b"occupied").unwrap();
        assert!(file(&mut filing, &store).is_err());
        std::fs::remove_file(locks).unwrap();
        store.save_draft(&newer).unwrap();
        file(&mut filing, &store).expect("the revision we sent is already gone");
        assert!(filing.local.is_none());
        assert_eq!(store.drafts(), [newer]);
    }

    /// A reply starts as it should: to whom, "Re:", the conversation's
    /// ids, the message quoted; a forward with its subject and the
    /// message under it, its attachments from the message's own copy.
    #[test]
    fn replies_and_forwards_start_right() {
        let accounts = olo_mail::demo::accounts();
        let m = olo_mail::mime::read(
            b"From: Charles Babbage <charles@engine.example>\r\nTo: ada@example.com, Mary <mary@somerville.example>\r\nSubject: Design review\r\nMessage-ID: <r3@engine.example>\r\nReferences: <r1@engine.example>\r\nDate: Wed, 18 Nov 2026 09:41:00 +0000\r\n\r\nCould you send the diagrams?\r\n",
        );
        let o = Opening::reply(&accounts, 0, &m, How::Reply, "k".into(), None, 1_795_516_200, false);
        assert_eq!((o.to.as_str(), o.cc.as_str(), o.subject.as_str()), ("Charles Babbage <charles@engine.example>", "", "Re: Design review"));
        assert_eq!((o.in_reply_to.as_str(), o.references.clone()), ("r3@engine.example", vec!["r1@engine.example".to_owned(), "r3@engine.example".to_owned()]));
        assert!(o.text.contains("wrote:\n> Could you send the diagrams?"), "{}", o.text);
        let all = Opening::reply(&accounts, 0, &m, How::ReplyAll, "k".into(), None, 1_795_516_200, false);
        assert_eq!(all.cc, "Mary <mary@somerville.example>");
        let src = OnServer { account: accounts[0].id(), folder: "INBOX".into(), uid: 1, validity: 7, key: "k".into(), reach: None };
        let f = Opening::reply(&accounts, 1, &m, How::Forward, "k".into(), Some(src.clone()), 1_795_516_200, false);
        assert!(f.subject == "Fwd: Design review" && f.to.is_empty() && f.text.contains("Forwarded message") && f.answers.is_none());
        assert_eq!((f.from, f.forwards), (Some(1), Some(src)), "from the other account, its attachments still the message's own account's");
        assert_eq!(addresses("Ada <ada@x.example>, bob@y.example").iter().map(|p| p.address.as_str()).collect::<Vec<_>>(), ["ada@x.example", "bob@y.example"]);
        // (A draft of an account set up no more: from none until chosen.)
        let d = Draft { id: "d@x".into(), account: "fastmail:gone@example.net".into(), ..Draft::default() };
        assert_eq!(Opening::draft(&accounts, &d).from, None);
        let d = Draft { account: accounts[1].id(), ..d };
        assert_eq!(Opening::draft(&accounts, &d).from, Some(1));
    }
}
