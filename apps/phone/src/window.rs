//! Phone, the app: the phone's conversations and contacts in a window
//! (Ben, 2026-11-16: "did you already build an app for working with the
//! messages, contacts etc? if not we need that too", and "make sure the
//! messages/contacts/etc app is really nicely styled, the weather and
//! telegram apps are good examples of well styled apps"). As Telegram's:
//! a list down the left (the conversations, each with who it's with,
//! their latest words, when, and how many are unread; or the contacts),
//! and beside it the conversation as balloons (ours on the right in a
//! tint of the keyboard's blue, theirs on the left on the card colour,
//! runs of one side's joined, a heading for each day), with the field to
//! write in under it. Group messages show who wrote them and where to
//! reply. A one-time code in a message has Copy under it.
//!
//! It holds nothing of its own: the service has the phone
//! (`olo-phoned`, service.rs), and this asks it on its socket,
//! off the UI thread, whenever the state it publishes says something
//! changed (`PhoneState::changes`; the file followed, not polled). What
//! a person can do here an agent can by command (`open:KEY`, `send:TEXT`,
//! `to:ADDRESS`, `tab:messages`), and reads as the window's tree: each
//! row and balloon is recorded as it's painted.
//!
//! `OLO_PHONE_DEMO=1`: made-up people and messages and no service, for
//! the layout lint, the benchmark and pictures.

use std::{cell::RefCell, rc::Rc, time::Duration};

use olo_kit::{
    BorderStyle, Bounds, Child, ClickEvent, ClipboardItem, Corners, CursorStyle, Cx, Element, FontWeight, Hsla, InteractiveElement as _, IntoElement as _, Menu, MenuBar, MouseButton, MouseDownEvent,
    MouseMoveEvent, Painter, ParentElement as _, Pixels, ScrollHandle, SharedString, Styled as _, View, WindowOptions, agent, canvas, div, hsla, metrics as m,
    para::{self, Para},
    person, point, px, quad,
    search::{SearchEvent, SearchField, search_field},
    size,
    style::{self, Align, c},
    theme, transparent_black, when, white,
    widgets::{ArrowButton, Button, EmptyState, Panes, ScrollView, Segment, SegmentedControl, SidePane, StringView, TextField, TextFieldEvent, side_divider, text_field},
};
use olo_protocol::phone::{self, Conversation, Kind, Link, Message, Person, PhoneState, Request};
use olo_system::phone::pbap;
use serde::{Deserialize, Serialize};

use olo_phone::codes;

mod archive;

pub const APP_ID: &str = "olo.phone";

/// A conversation's row, and a contact's.
const ROW: f32 = 64.0;
const PERSON_ROW: f32 = 48.0;
const PICTURE: f32 = 40.0;
const LIST: f32 = 300.0;
/// The New button's least width.
const NEW_LEAST: f32 = 64.0;
// (No narrower than its Messages and Contacts control needs, both names
// whole with a two-figure count, beside New: at 230 "Messages" was cut.)
const LIST_MIN: f32 = 260.0;
/// What a conversation keeps beside the list: less, they show one at a
/// time (the kit's SidePane; a third of a screen is 407 points).
const TALK_LEAST: f32 = 360.0;
/// The music box under the list, about: in a window too short for it and
/// two of the list's rows (a third of a screen's height), it gives way
/// (Music ▸ Play, Next, Previous are there all the same).
const PLAYING_H: f32 = 104.0;
/// The conversation's header.
const HEADER: f32 = 60.0;
/// The archive's band back to the conversations.
const ARCHIVE_BACK: f32 = 28.0;

/// A message's text, and the small print (its time).
const TEXT: f32 = 13.0;
const META: f32 = 10.5;
/// Inside a balloon; its corners, and one where it joins the next of the
/// same side's.
const PAD: (f32, f32) = (11.0, 7.0);
const RADIUS: f32 = 13.0;
const JOINED: f32 = 4.0;
/// The widest a balloon gets, and the most of the pane's width.
const WIDEST: f32 = 460.0;
const SHARE: f32 = 0.74;
/// Messages of one side closer together than this are a run.
const RUN: i64 = 120;
/// The send button, across.
const SEND: f32 = 34.0;
/// How long the service has to answer (it waits on the phone to send).
const ASK: Duration = Duration::from_secs(45);

pub fn options() -> WindowOptions {
    WindowOptions::new("Phone", 920.0, 640.0).min_size(400.0, 220.0).keep_size("main")
}

/// `OLO_PHONE_DEMO`: made-up people and no service; a number: that many
/// more conversations and contacts (the benchmark's).
fn demo() -> Option<usize> {
    let v = std::env::var("OLO_PHONE_DEMO").ok().filter(|v| !v.is_empty())?;
    Some(v.parse::<usize>().ok().filter(|n| *n > 1).unwrap_or(0))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Tab {
    #[default]
    Messages,
    Contacts,
}

/// What the right of the window shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
enum Shown {
    #[default]
    Nothing,
    /// A conversation, by its key.
    Thread(String),
    /// A message to an address there's no conversation with yet.
    New(String),
    /// A contact's card (their name).
    Person(String),
    /// Two contacts with the same name can have different numbers.
    Contact { name: String, address: String },
    /// A number no contact has, to call or write to: a `tel:` link
    /// opened (a number in an event's notes).
    Number(String),
}

/// A draft belongs to a phone and an address. A conversation key can
/// name someone else when a different phone connects.
type Recipient = (String, String);

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    tab: Tab,
    shown: Shown,
    draft: String,
    #[serde(default)]
    draft_for: Option<Recipient>,
    #[serde(default)]
    drafts: Vec<(Recipient, String)>,
    #[serde(default)]
    show_members: bool,
    list_width: Option<f32>,
    list_hidden: bool,
    /// The archive shown in the list.
    #[serde(default)]
    in_archive: bool,
}

fn archive_menu() -> Menu {
    Menu::new(SharedString::new(olo_kit::words::tr_keyed("Conversation Archive", "Archive")))
}

/// Whether `t` is archived in `archived`: archived, and nothing has come
/// since (a new message brings a conversation back, as Telegram's do).
fn archived_in(archived: &std::collections::HashMap<String, i64>, t: &Conversation) -> bool {
    archived.get(&t.key).is_some_and(|&at| t.latest() <= at)
}

/// What a row of the conversations' list is.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ListRow {
    /// The archive's row, at the top of the conversations (as Telegram's).
    Archive,
    /// A conversation, by its index.
    Thread(usize),
}

/// What the layout lint draws the window as.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub enum LintState {
    Conversation,
    Contacts,
    Card,
    Nothing,
    NewMessage,
}

pub enum Msg {
    /// Read once, before accepting any conversation updates.
    Archive(Box<archive::Book>),
    /// The service's state, as it publishes it.
    State(PhoneState),
    /// Asking `n`'s answer: the conversations (or why not), the contacts.
    Loaded(u64, Result<Box<phone::Reply>, String>, Vec<Person>),
    /// A message sent, or why it wasn't (with what it was, to put back).
    Sent(Result<(), String>, String, Recipient),
    /// An emoji picked to react with (React ▸ Other…), for message
    /// `index` of conversation `key`.
    Reacted { phone: String, key: String, index: usize, handle: String, emoji: String },
    /// The clock's style changed: 24 hours or 12.
    Clock(bool),
    /// Started again while running, with these arguments.
    Launch(Vec<String>),
    /// Something told to the service, with nothing to hear back.
    Told,
    /// The request to retry could not reach the service.
    RetryFailed(String),
    /// The latest one-time code, asked for to copy.
    Code(Option<String>),
}

/// A balloon laid out: where it is from the conversation's top, and
/// what's in it. Its left is settled as it's painted (ours keep to the
/// right of however wide the pane is).
struct Balloon {
    y: f32,
    w: f32,
    h: f32,
    ours: bool,
    /// Its text, shaped; None: not yet (its size is a guess meanwhile).
    text: Option<Rc<Para>>,
    sender: Option<SharedString>,
    time: SharedString,
    /// The time beside the text's last line, or on a line of its own.
    time_under: bool,
    joins_above: bool,
    joins_below: bool,
    /// A one-time code it has: copied by the button under it.
    code: Option<String>,
    /// Which message of the conversation.
    index: usize,
}

enum Item {
    Day(f32, SharedString),
    Balloon(Balloon),
}

/// A message's text shaped for the width and look in force, the code it
/// has, and its time as it's written (and how wide).
#[derive(Clone)]
struct Wrapped {
    text: Rc<Para>,
    sender: Option<(SharedString, f32)>,
    code: Option<String>,
    time: SharedString,
    time_w: f32,
}

/// Messages shaped: kept while the conversation, its width, the look and
/// the clock's style stay. Shaping is the cost (some 70 µs a message),
/// so it's never all done in a frame: what's in view at once, the rest
/// a few milliseconds a frame (`shape_more`), a message not yet shaped
/// taking its size as it was before, or a guess by its length.
#[derive(Default)]
struct Shaped {
    of: (String, u32, u64, bool),
    /// By the message's place in the conversation: which message it is
    /// (its handle and length: a conversation asked for again is the
    /// same messages, or isn't), its text shaped, and the day it's of.
    ids: Vec<(String, usize, Option<String>)>,
    text: Vec<Option<Wrapped>>,
    days: Vec<i32>,
    /// How many are shaped.
    count: usize,
    /// Sizes as last shaped (another width, another look): to guess by.
    was: Vec<Option<(f32, f32)>>,
}

impl Shaped {
    /// Made to hold conversation `t` as it is now: what's shaped of the
    /// messages it still has is kept, the rest made room for.
    fn hold(&mut self, t: &Conversation) {
        let n = t.messages.len();
        // A later read can supply the sender without changing the message.
        let same_message = |m: &Message, id: &(String, usize, Option<String>)| m.handle == id.0 && m.text.len() == id.1 && m.sender_label() == id.2.as_deref();
        let same = self.ids.len() == n && t.messages.iter().zip(&self.ids).all(|(m, id)| same_message(m, id));
        if same {
            return;
        }
        for (i, m) in t.messages.iter().enumerate() {
            let kept = self.ids.get(i).is_some_and(|id| same_message(m, id));
            if !kept {
                let id = (m.handle.clone(), m.text.len(), m.sender_label().map(str::to_owned));
                let day = when::day_number(m.at);
                if i < self.ids.len() {
                    (self.ids[i], self.text[i], self.days[i]) = (id, None, day);
                    if let Some(was) = self.was.get_mut(i) {
                        *was = None;
                    }
                } else {
                    self.ids.push(id);
                    self.text.push(None);
                    self.days.push(day);
                }
            }
        }
        self.ids.truncate(n);
        self.text.truncate(n);
        self.days.truncate(n);
        self.was.resize(n, None);
        self.count = self.text.iter().filter(|t| t.is_some()).count();
    }
}

/// What a conversation was laid out for: itself and how much of it, how
/// many of its messages are shaped, the width, the look, the clock's
/// style and the day.
type LaidFor = (String, usize, Option<(String, bool)>, usize, u32, u64, bool, i32);

/// The most of a frame given to shaping messages not in view.
const SHAPING: Duration = Duration::from_micros(2500);

pub struct Phone {
    state: PhoneState,
    threads: Vec<Conversation>,
    contacts: Vec<Person>,
    /// The service couldn't be asked (it isn't running, or says no).
    failed: Option<String>,
    retry_error: Option<String>,
    tab: Tab,
    shown: Shown,
    /// The number a `tel:` link opened the card at: in bold there, among
    /// the contact's others (Codex's look: which Call was the link's?).
    linked: Option<String>,
    pending_open: Option<String>,
    search: Child<SearchField>,
    draft: Child<TextField>,
    draft_for: Option<Recipient>,
    drafts: Vec<(Recipient, String)>,
    show_members: bool,
    side: SidePane,
    /// What was shown when the panes were last laid out: something new
    /// shown (a conversation chosen, a notification's, an agent's) comes
    /// in front of the list where they show one at a time.
    front_for: Shown,
    list_scroll: ScrollHandle,
    people_scroll: ScrollHandle,
    address_scroll: ScrollHandle,
    talk_scroll: ScrollHandle,
    /// The row under the pointer: which list, which row.
    hot: Option<(&'static str, usize)>,
    /// A message on its way (the field waits), and why the last wasn't
    /// sent.
    sending: bool,
    trouble: Option<String>,
    /// Askings made, and the state's count of changes when last asked.
    asked: u64,
    seen_changes: Option<u64>,
    /// The conversation shown is to be at its end once laid out (opened,
    /// or a message came while it was there).
    to_end: bool,
    /// The window's height when the conversation was last laid out: a
    /// conversation at its end stays there as the window changes height
    /// (tiled into a third of a screen's height, it showed its first
    /// message, cut, the newest out of sight; Codex, 2026-11-19).
    talk_h: f32,
    h24: bool,
    demo: bool,
    shaped: RefCell<Shaped>,
    /// Where the conversation's balloons and their Copy buttons are, from
    /// its top left, as last laid out (for clicks), what that was laid
    /// out for (laid out again only when it changes) and how tall.
    laid: Rc<RefCell<Vec<Item>>>,
    laid_for: RefCell<Option<(LaidFor, f32)>>,
    /// What the search finds in each list, for the words and the data it
    /// was found in (`data` counts the data's changes).
    found: RefCell<[Option<(String, u64, Rc<Vec<usize>>)>; 2]>,
    data: u64,
    /// The conversation's pane as last laid out (its width), and whether
    /// more shaping is due next frame.
    talk_width: f32,
    shaping: bool,
    archive_book: archive::Book,
    /// The archived keys in this response only.
    archived: std::collections::HashMap<String, i64>,
    /// The list shows the archive.
    in_archive: bool,
    /// How many were unread when last loaded (its tab's red dot when more
    /// come).
    unread_was: usize,
    /// Conversations chosen together (⌘-click, ⇧-click, Select All), by
    /// key, and the one a ⇧-click goes from.
    chosen: Vec<String>,
    chosen_from: Option<String>,
    _watch: Option<olo_kit::watch::Watch>,
}

fn key_of(address: &str) -> String {
    pbap::key(address)
}

/// The number a `tel:` link (RFC 3966) dials, less its parameters
/// (`;ext=…`), what's escaped decoded, written as a phone's contacts
/// write it: a North American one as `+1 (650) 555-0100` (the demo's,
/// and Ben's), any other with its groups a space apart (E.123:
/// `tel:+44-20-7946-0018` is `+44 20 7946 0018`). None for anything
/// else.
pub(crate) fn tel_number(arg: &str) -> Option<String> {
    let rest = arg.get(..4).filter(|t| t.eq_ignore_ascii_case("tel:")).map(|_| &arg[4..])?;
    let number = rest.split(';').next().unwrap_or("").replace("%20", " ").replace("%2B", "+").replace("%2b", "+");
    if number.chars().filter(char::is_ascii_digit).count() < 3 || !number.chars().all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | ' ' | '(' | ')')) {
        return None;
    }
    let digits: String = number.chars().filter(char::is_ascii_digit).collect();
    let american = |d: &str| format!("({}) {}-{}", &d[..3], &d[3..6], &d[6..]);
    Some(match (number.trim_start().starts_with('+'), digits.len()) {
        (true, 11) if digits.starts_with('1') => format!("+1 {}", american(&digits[1..])),
        (false, 10) => american(&digits),
        (false, 11) if digits.starts_with('1') => format!("1 {}", american(&digits[1..])),
        _ => number.split([' ', '-', '.']).filter(|g| !g.is_empty()).collect::<Vec<_>>().join(" "),
    })
}

/// A name with letters in it (a person's), not a number or an address.
fn named(name: &str) -> bool {
    name.chars().any(char::is_alphabetic) && !name.contains('@')
}

/// Someone's picture: their initials on their colour, or a head and
/// shoulders where only a number is known.
fn picture(g: &mut Painter, r: Bounds<Pixels>, name: &str, address: &str, dark: bool) {
    let id = person::id_of(&key_of(if address.is_empty() { name } else { address }));
    if named(name) {
        person::picture(g, r, id, name, None, dark)
    } else {
        person::nobody(g, r, id, dark)
    }
    olo_kit::review::own_grid(g, r);
}

fn thread_picture(g: &mut Painter, r: Bounds<Pixels>, name: &str, address: &str, dark: bool, group: bool) {
    if group {
        olo_kit::icons::paint(g, r, "people");
        olo_kit::review::own_grid(g, r);
    } else {
        picture(g, r, name, address, dark);
    }
}

fn thread_title(t: &Conversation) -> String {
    if !t.is_group() {
        t.name.clone()
    } else if t.name.trim().is_empty() {
        olo_kit::words::tr("Group conversation").to_owned()
    } else {
        olo_kit::tr!("Group: {}", t.name)
    }
}

/// Never infer a missing sender from the other members of a group.
fn speaker<'a>(t: &'a Conversation, m: &'a Message) -> &'a str {
    if m.outgoing {
        olo_kit::words::tr("Me")
    } else if t.is_group() {
        m.sender_label().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| olo_kit::words::tr("Unknown sender"))
    } else {
        &t.name
    }
}

/// What a message says, on one line.
fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(160));
    for ch in text.chars().take(160) {
        out.push(if ch.is_whitespace() { ' ' } else { ch });
    }
    out
}

/// Whether `text` could be a number or an address to write to.
fn writable(text: &str) -> bool {
    let t = text.trim();
    let digits = t.chars().filter(char::is_ascii_digit).count();
    (digits >= 3 && t.chars().all(|ch| ch.is_ascii_digit() || " +-().".contains(ch))) || (t.contains('@') && t.contains('.') && !t.contains(' '))
}

/// A service reply as the window shows it. Keep paths and diagnostic details
/// as received. Only change the fixed words of an untranslated English reply.
fn service_error(text: &str) -> String {
    let shown = olo_kit::words::of_said(text);
    if shown != text || !text.contains('\'') {
        return shown;
    }
    if matches!(text, "That isn't a telephone number or an address.") {
        return text.replace('\'', "’");
    }
    if let Some(value) = text.strip_prefix("the phone didn't take it: ") {
        return format!("the phone didn’t take it: {value}");
    }
    shown
}

impl Phone {
    pub fn new(cx: &mut Cx<Phone>) -> Phone {
        let saved: Saved = olo_kit::restored_state().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        Phone::with(cx, saved, demo())
    }

    fn with(cx: &mut Cx<Phone>, saved: Saved, demo: Option<usize>) -> Phone {
        let search = search_field(cx, "Search");
        cx.subscribe(&search, |v: &mut Phone, e: &SearchEvent, cx| {
            if matches!(e, SearchEvent::Changed) {
                v.hot = None;
                cx.invalidate();
            }
            // Return on a number or an address typed: a message to it.
            if matches!(e, SearchEvent::Entered) {
                let q = v.search.read(cx).text(cx).trim().to_owned();
                if writable(&q) {
                    v.write_to(&q, cx);
                }
            }
        });
        let draft = text_field(cx, |f| f.multiline(true).font_size(TEXT).name("Message").hint("Text Message").with_text(saved.draft.clone()));
        cx.subscribe(&draft, |v: &mut Phone, e: &TextFieldEvent, cx| match e {
            TextFieldEvent::Entered => v.send_typed(cx),
            // (Its height follows its lines; Send follows whether there's
            // anything.)
            TextFieldEvent::Changed => cx.invalidate(),
            TextFieldEvent::Typed(_) => {}
        });
        let mut phone = Phone {
            state: PhoneState::default(),
            threads: Vec::new(),
            contacts: Vec::new(),
            failed: None,
            retry_error: None,
            tab: saved.tab,
            shown: saved.shown,
            linked: None,
            pending_open: None,
            search,
            draft,
            draft_for: saved.draft_for,
            drafts: saved.drafts,
            show_members: saved.show_members,
            side: SidePane::new(LIST, LIST_MIN).restored(saved.list_width, saved.list_hidden),
            front_for: Shown::Nothing,
            list_scroll: ScrollHandle::new(),
            people_scroll: ScrollHandle::new(),
            address_scroll: ScrollHandle::new(),
            talk_scroll: ScrollHandle::new(),
            hot: None,
            sending: false,
            trouble: None,
            asked: 0,
            seen_changes: None,
            to_end: true,
            talk_h: 0.0,
            h24: false,
            demo: demo.is_some(),
            shaped: RefCell::default(),
            laid: Rc::default(),
            laid_for: RefCell::default(),
            found: RefCell::default(),
            data: 0,
            talk_width: 0.0,
            shaping: false,
            archive_book: archive::Book::default(),
            archived: Default::default(),
            in_archive: saved.in_archive,
            unread_was: usize::MAX,
            chosen: Vec::new(),
            chosen_from: None,
            _watch: None,
        };
        if let Some(many) = demo {
            let (state, threads, contacts) = crate::demo::sample(when::now(), many);
            (phone.state, phone.threads, phone.contacts) = (state, threads, contacts);
            // (`OLO_PHONE_DEMO=away`, `=connecting`: the made-up phone
            // out of reach after Try Again, or being looked for, so
            // the notice over the window can be pictured with nobody's
            // own messages under it.)
            match std::env::var("OLO_PHONE_DEMO").as_deref() {
                Ok("away") => {
                    phone.state.link = Link::Away;
                    phone.state.trouble = olo_kit::en!("“{}” isn’t in reach. Is it nearby, unlocked, with Bluetooth on?", phone.state.name);
                }
                // (`=refused`: there, and not taking the connection.)
                Ok("refused") => {
                    phone.state.link = Link::Away;
                    phone.state.trouble = olo_kit::en!(
                        "“{}” isn’t taking this computer’s connection. On the phone, open its Bluetooth settings and tap this computer’s name there; if it isn’t listed, pair the two again.",
                        phone.state.name
                    );
                }
                Ok("connecting") => phone.state.link = Link::Connecting,
                _ => {}
            }
            if phone.shown == Shown::Nothing {
                phone.shown = phone.threads.first().map(|t| Shown::Thread(t.key.clone())).unwrap_or_default();
            }
            phone.select_draft(cx);
            return phone;
        }
        // Read the archive off the window thread. Wait for
        // this first read so it cannot overwrite a newer decision.
        cx.work(|| Box::new(archive::Book::load(&olo_xdg::state_dir().join("phone"))), Msg::Archive);
        let clock = cx.messenger();
        olo_kit::settings::watch(move |s| {
            clock.send(Msg::Clock(s.clock.twenty_four_hour));
        });
        phone
    }

    /// As the layout lint draws it: the demo's people, in `state`.
    #[cfg(test)]
    pub fn for_lint(cx: &mut Cx<Phone>, state: LintState) -> Phone {
        let mut phone = Phone::with(cx, Saved::default(), Some(0));
        match state {
            LintState::Conversation => {}
            LintState::Contacts => phone.tab = Tab::Contacts,
            LintState::Card => (phone.tab, phone.shown) = (Tab::Contacts, Shown::Person("Mira Kovač".into())),
            LintState::Nothing => phone.shown = Shown::Nothing,
            LintState::NewMessage => phone.shown = Shown::New("+1 (510) 555-0100".into()),
        }
        phone.select_draft(cx);
        phone
    }

    /// Ask the service for the conversations and the contacts.
    fn load(&mut self, cx: &mut Cx<Self>) {
        if self.demo {
            return;
        }
        self.asked += 1;
        let n = self.asked;
        cx.work(
            || {
                let threads = match phone::ask(&Request::Conversations, ASK) {
                    Ok(r) if r.ok => Ok(Box::new(r)),
                    // (The service's words, in English: in the person's language here.)
                    Ok(r) => Err(r.error.map(|e| service_error(&e)).unwrap_or_else(|| olo_kit::words::tr("The phone service wouldn’t say.").into())),
                    Err(_) => Err(olo_kit::words::tr("The phone service isn’t running.").into()),
                };
                let contacts = phone::ask(&Request::Contacts { query: String::new() }, ASK).ok().and_then(|r| r.contacts).unwrap_or_default();
                (threads, contacts)
            },
            move |(threads, contacts)| Msg::Loaded(n, threads, contacts),
        );
    }

    fn thread(&self) -> Option<&Conversation> {
        match &self.shown {
            Shown::Thread(key) => self.threads.iter().find(|t| &t.key == key),
            _ => None,
        }
    }

    /// The address the field writes to, and the name over it.
    fn writing_to(&self) -> Option<(String, String)> {
        match &self.shown {
            Shown::Thread(_) => self.thread().filter(|t| !t.is_group() && !t.address.trim().is_empty()).map(|t| (t.address.clone(), t.name.clone())),
            Shown::New(address) if !address.is_empty() && !olo_phone::group_target(&self.threads, address) => Some((address.clone(), self.name_of(address).unwrap_or_else(|| address.clone()))),
            _ => None,
        }
    }

    fn recipient(&self, address: &str) -> Recipient {
        (self.state.path.clone(), pbap::number(address).unwrap_or_else(|| address.trim().to_lowercase()))
    }

    /// Keep the previous recipient's words while a group or a different
    /// person is open. Undo and a pending paste also belong to the old field.
    fn select_draft(&mut self, cx: &mut Cx<Self>) {
        let next = self.writing_to().map(|(address, _)| self.recipient(&address));
        if next.is_none() && !self.thread().is_some_and(Conversation::is_group) {
            // An empty initial list can precede the saved conversation.
            return;
        }
        let enabled = next.is_some();
        if next != self.draft_for || (!enabled && !self.draft.read(cx).text().is_empty()) {
            let previous = self.draft_for.take();
            let text = self.draft.read(cx).text();
            if let Some(owner) = previous.as_ref()
                && !text.is_empty()
            {
                self.drafts.push((owner.clone(), text.to_owned()));
            }
            // A draft saved by a version without owners stays in its original field.
            if previous.is_some() || text.is_empty() || !enabled {
                let restored = self.drafts.iter().position(|(owner, _)| Some(owner) == next.as_ref()).map(|i| self.drafts.swap_remove(i).1);
                self.draft.update(cx, |field, cx| {
                    field.clear_secret(cx);
                    if let Some(text) = restored {
                        field.set_text(text, cx);
                    }
                });
            }
            self.draft_for = next;
            self.trouble = None;
        }
        self.draft.update(cx, |field, cx| field.set_enabled(enabled, cx));
    }

    fn name_of(&self, address: &str) -> Option<String> {
        if self.ambiguous_local(address) {
            return None;
        }
        let key = key_of(address);
        self.contacts.iter().find(|p| p.phones.iter().chain(&p.emails).any(|a| key_of(a) == key)).map(|p| p.name.clone())
    }

    /// What the search finds in list `which` (0: the conversations, 1:
    /// the contacts), found again only when the words or the data change.
    fn found(&self, which: usize, cx: &Cx<Self>, find: impl FnOnce(&str) -> Vec<usize>) -> Rc<Vec<usize>> {
        let q = self.search.read(cx).text(cx).trim().to_lowercase();
        let mut kept = self.found.borrow_mut();
        if let Some((words, data, found)) = &kept[which]
            && *words == q
            && *data == self.data
        {
            return found.clone();
        }
        let found = Rc::new(find(&q));
        kept[which] = Some((q, self.data, found.clone()));
        found
    }

    /// The conversations the list shows: all, or those the search finds
    /// (in a name, a number or what was said).
    fn listed(&self, cx: &Cx<Self>) -> Rc<Vec<usize>> {
        self.found(0, cx, |q| {
            (0..self.threads.len())
                .filter(|&i| {
                    let t = &self.threads[i];
                    // (The archive's, or the rest; a search finds both.)
                    if q.is_empty() {
                        return archived_in(&self.archived, t) == self.in_archive;
                    }
                    t.name.to_lowercase().contains(q)
                        || t.address.to_lowercase().contains(q)
                        || t.messages.iter().any(|m| m.text.to_lowercase().contains(q) || m.sender_label().is_some_and(|s| s.to_lowercase().contains(q)))
                })
                .collect()
        })
    }

    fn people(&self, cx: &Cx<Self>) -> Rc<Vec<usize>> {
        self.found(1, cx, |q| {
            let digits: String = q.chars().filter(char::is_ascii_digit).collect();
            (0..self.contacts.len())
                .filter(|&i| {
                    let p = &self.contacts[i];
                    q.is_empty()
                        || p.name.to_lowercase().contains(q)
                        || p.emails.iter().any(|e| e.to_lowercase().contains(q))
                        || (digits.len() >= 2 && p.phones.iter().any(|n| n.chars().filter(char::is_ascii_digit).collect::<String>().contains(&digits)))
                })
                .collect()
        })
    }

    fn open_thread(&mut self, key: &str, cx: &mut Cx<Self>) {
        self.pending_open = None;
        self.show_members = false;
        self.shown = Shown::Thread(key.to_owned());
        // In a narrow window Back leaves the selection in the list.
        // Choosing the same row still brings its messages forward.
        self.side.show_rest();
        self.tab = Tab::Messages;
        (self.to_end, self.trouble) = (true, None);
        self.mark_read(cx);
        self.select_draft(cx);
        if self.draft_for.is_some() {
            self.draft.focus(cx);
        }
        cx.invalidate();
    }

    fn contact_numbers(&self) -> impl Iterator<Item = &str> + Clone {
        self.contacts.iter().flat_map(|p| p.phones.iter().map(String::as_str))
    }

    fn ambiguous_local(&self, address: &str) -> bool {
        olo_phone::needs_country_code(&self.threads, address, self.contact_numbers())
    }

    fn contact_with(&self, number: &str) -> Option<Shown> {
        if self.ambiguous_local(number) {
            return None;
        }
        let key = key_of(number);
        let mut people = self.contacts.iter().filter(|p| p.phones.iter().any(|n| key_of(n) == key));
        let person = people.next()?;
        people.next().is_none().then(|| Shown::Contact { name: person.name.clone(), address: number.to_owned() })
    }

    fn shown_contact(&self) -> Option<&Person> {
        let (name, address) = match &self.shown {
            Shown::Person(name) => (name, None),
            Shown::Contact { name, address } => (name, Some(key_of(address))),
            _ => return None,
        };
        let mut people = self.contacts.iter().filter(|p| p.name == *name && address.as_ref().is_none_or(|id| p.phones.iter().chain(&p.emails).any(|a| key_of(a) == *id)));
        let first = people.next()?;
        people.next().is_none().then_some(first)
    }

    /// A message to an address: its own conversation, or a new one.
    fn write_to(&mut self, address: &str, cx: &mut Cx<Self>) {
        if address.trim().is_empty() || olo_phone::group_target(&self.threads, address) {
            return;
        }
        let key = olo_phone::conversation_key(&self.threads, address, self.contact_numbers());
        match self.threads.iter().find(|t| !t.is_group() && t.key == key).map(|t| t.key.clone()) {
            Some(key) => self.open_thread(&key, cx),
            None => {
                self.pending_open = None;
                self.show_members = false;
                self.shown = Shown::New(address.trim().to_owned());
                self.select_draft(cx);
                self.trouble = None;
                self.draft.focus(cx);
                cx.invalidate();
            }
        }
    }

    /// What's shown and unread is read: said to the service (and so to
    /// the phone), with the window in front.
    fn mark_read(&mut self, cx: &mut Cx<Self>) {
        let Some(t) = self.thread() else { return };
        if t.unread() == 0 || !cx.is_window_active() {
            return;
        }
        let key = t.key.clone();
        if let Some(t) = self.threads.iter_mut().find(|t| t.key == key) {
            t.messages.iter_mut().for_each(|m| m.read = true);
        }
        if !self.demo {
            cx.work(move || drop(phone::ask(&Request::MarkRead { key }, ASK)), |()| Msg::Told);
        }
    }

    /// `key`'s conversation read (chosen in the list, not shown): said to
    /// the service, as for the one shown.
    fn mark_read_key(&mut self, key: &str, cx: &mut Cx<Self>) {
        let Some(t) = self.threads.iter_mut().find(|t| t.key == key) else { return };
        if t.unread() == 0 {
            return;
        }
        t.messages.iter_mut().for_each(|m| m.read = true);
        self.data += 1;
        if !self.demo {
            let key = key.to_owned();
            cx.work(move || drop(phone::ask(&Request::MarkRead { key }, ASK)), |()| Msg::Told);
        }
    }

    fn send_typed(&mut self, cx: &mut Cx<Self>) {
        let text = self.draft.read(cx).text().trim().to_owned();
        if !text.is_empty() {
            self.send(text, cx);
        }
    }

    fn send(&mut self, text: String, cx: &mut Cx<Self>) {
        self.send_text(text, true, cx);
    }

    /// `text` sent to the conversation shown; `from_draft`: it's what was
    /// typed (the field emptied, and what wasn't sent put back), else
    /// something sent beside it (a reaction: the field left as it is).
    fn send_text(&mut self, text: String, from_draft: bool, cx: &mut Cx<Self>) {
        let Some((to, _)) = self.writing_to() else { return };
        let recipient = self.recipient(&to);
        if self.sending || self.draft_for.as_ref() != Some(&recipient) || olo_phone::group_target(&self.threads, &to) {
            return;
        }
        if self.ambiguous_local(&to) {
            self.trouble = Some(olo_kit::tr!("Use the full phone number, including the country code.").to_string());
            cx.invalidate();
            return;
        }
        if from_draft {
            self.draft.update(cx, |f, cx| f.set_text("", cx));
        }
        (self.trouble, self.to_end) = (None, true);
        if self.demo {
            let key = olo_phone::conversation_key(&self.threads, &to, self.contact_numbers());
            let message = Message { handle: format!("demo-{}", when::now()), text, at: when::now(), outgoing: true, read: true, ..Default::default() };
            match self.threads.iter_mut().find(|t| !t.is_group() && t.key == key) {
                Some(t) => t.messages.push(message),
                None => self.threads.insert(0, Conversation { key: key.clone(), name: self.name_of(&to).unwrap_or_else(|| to.clone()), address: to, messages: vec![message] }),
            }
            self.shown = Shown::Thread(key);
            self.data += 1;
            return cx.invalidate();
        }
        self.sending = true;
        let said = text.clone();
        cx.work(
            move || match phone::ask(&Request::Send { to, text }, Duration::from_secs(90)) {
                Ok(r) if r.ok => Ok(()),
                Ok(r) => Err(r.error.map(|e| service_error(&e)).unwrap_or_else(|| olo_kit::words::tr("The phone didn’t take it.").into())),
                Err(_) => Err(olo_kit::words::tr("The phone service isn’t running.").into()),
            },
            move |done| Msg::Sent(done, if from_draft { said } else { String::new() }, recipient),
        );
        cx.invalidate();
    }

    /// A reaction to message `index` of the conversation shown, as a
    /// phone sends one by text (an iPhone's to a number off iMessage:
    /// Google's Messages shows it as a reaction, an iPhone as its words):
    /// "Loved “…”", "Reacted 🥳 to “…”". (MAP sends text; a phone's own
    /// reactions aren't reachable through it.)
    fn react(&mut self, index: usize, emoji: &str, cx: &mut Cx<Self>) {
        let Some(m) = self.thread().filter(|t| !t.is_group()).and_then(|t| t.messages.get(index)) else { return };
        let quoted = format!("\u{201c}{}\u{201d}", m.text.trim());
        let text = match emoji {
            "❤️" => format!("Loved {quoted}"),
            "👍" => format!("Liked {quoted}"),
            "👎" => format!("Disliked {quoted}"),
            "😂" => format!("Laughed at {quoted}"),
            "‼️" => format!("Emphasized {quoted}"),
            "❓" => format!("Questioned {quoted}"),
            other => format!("Reacted {other} to {quoted}"),
        };
        self.send_text(text, false, cx);
    }

    /// The conversation as text (Edit ▸ Copy Conversation).
    fn as_text(&self) -> String {
        let Some(t) = self.thread() else { return String::new() };
        let mut out = vec![if t.is_group() { thread_title(t) } else { format!("{} ({})", t.name, t.address) }];
        let now = when::now();
        for m in &t.messages {
            let who = speaker(t, m);
            out.push(format!("{} {}  {}", when::day(m.at, now), when::time(m.at, self.h24), olo_kit::tr!("{}: {}", who, &m.text)));
        }
        out.join("\n")
    }

    fn menus(&self) -> Vec<Menu> {
        let open = self.thread().is_some();
        let paired = self.state.paired() || self.demo;
        vec![
            Menu::new("File").app_items(Some("phone")).item("New Message", "new-message").key("n").enabled(paired).close_quit(),
            Menu::new("Edit")
                .item("Find…", "find")
                .key("f")
                .item("Copy Conversation", "copy-conversation")
                .enabled(open)
                .separator()
                .item("Select All Conversations", "select-all-conversations")
                .enabled(self.tab == Tab::Messages && !self.threads.is_empty())
                .item("Deselect All Conversations", "deselect-conversations")
                .enabled(!self.chosen.is_empty()),
            Menu::new("View")
                .item("Messages", "tab:messages")
                .key("1")
                .checked(self.tab == Tab::Messages)
                .item("Contacts", "tab:contacts")
                .key("2")
                .checked(self.tab == Tab::Contacts)
                .item("Archived Conversations", "archive:toggle")
                .checked(self.in_archive && self.tab == Tab::Messages)
                .enabled(self.in_archive || self.threads.iter().any(|t| archived_in(&self.archived, t)))
                .separator()
                .item(if self.side.showing() { "Hide List" } else { olo_kit::words::en("Show List") }, "sidebar")
                .key("s"),
            self.archive_items(Menu::new("Conversation"), &self.acted_on())
                .separator()
                .item("Copy Latest Code", "copy-code")
                .enabled(self.state.code_at.is_some())
                .separator()
                .item("Try the Phone Again", "reconnect")
                .enabled(paired && !self.demo),
            Menu::new("Music")
                .item(if self.state.music.as_ref().is_some_and(|m| m.playing) { "Pause" } else { "Play" }, "music:toggle")
                .key("p")
                .enabled(self.state.music.is_some())
                .item("Next", "music:next")
                .enabled(self.state.music.is_some())
                .item("Previous", "music:previous")
                .enabled(self.state.music.is_some()),
        ]
    }
}

impl View for Phone {
    type Message = Msg;

    fn message(&mut self, message: Msg, cx: &mut Cx<Self>) {
        match message {
            Msg::Archive(archive) => {
                self.archive_book = *archive;
                let to = cx.messenger();
                self._watch = olo_kit::watch::watch([PhoneState::path()], move |_| {
                    to.send(Msg::State(PhoneState::load()));
                });
                cx.work(PhoneState::load, Msg::State);
                return;
            }
            Msg::State(state) => {
                self.retry_error = None;
                if state.music != self.state.music {
                    cx.invalidate();
                }
                let switched = !self.state.path.is_empty() && state.path != self.state.path;
                if switched {
                    // A saved key may name someone else on the next
                    // phone. Leave the draft for an explicit choice.
                    self.shown = Shown::Nothing;
                    self.show_members = false;
                    self.pending_open = None;
                    self.linked = None;
                    self.chosen.clear();
                    self.chosen_from = None;
                    self.threads.clear();
                    self.contacts.clear();
                    self.archive_book.disconnect();
                    self.archived.clear();
                    self.in_archive = false;
                    self.data += 1;
                    if self.side.alone() && !self.side.collapsed() {
                        self.side.show_pane();
                    }
                }
                let changed = switched || self.seen_changes != Some(state.changes) || state.link != self.state.link || state.contacts != self.state.contacts || state.pid != self.state.pid;
                self.state = state;
                if changed {
                    self.seen_changes = Some(self.state.changes);
                    self.load(cx);
                }
            }
            Msg::Loaded(n, threads, contacts) => {
                // (An earlier asking's: old news.)
                if n != self.asked {
                    return;
                }
                // This request may have reached the service after
                // it had already selected the next phone.
                if let Ok(reply) = &threads
                    && reply.owner.as_ref().is_some_and(|owner| owner.path != self.state.path || owner.path.is_empty() || owner.address.trim().is_empty())
                {
                    return;
                }
                // The new contacts can make a local number ambiguous.
                // Use them before matching an open draft to a conversation.
                self.contacts = contacts;
                match threads {
                    Ok(reply) => {
                        let mut threads = reply.conversations.unwrap_or_default();
                        threads.sort_by_key(|t| std::cmp::Reverse(t.latest()));
                        self.archive_book.show(reply.owner.as_ref(), &threads, &mut self.archived);
                        // More in the conversation shown: to its end.
                        let had = self.thread().map(|t| t.messages.len());
                        self.threads = threads;
                        self.data += 1;
                        if had.is_some_and(|n| self.thread().is_some_and(|t| t.messages.len() > n)) {
                            self.to_end = true;
                        }
                        // A message just sent to someone new: theirs now.
                        if let Some(who) = self.pending_open.take()
                            && matches!(&self.shown, Shown::Thread(key) if key == &who)
                        {
                            match crate::find(&self.threads, &who) {
                                Ok(Some(t)) => self.shown = Shown::Thread(t.key.clone()),
                                Ok(None) if self.threads.is_empty() => self.pending_open = Some(who),
                                // A cached list may predate the notification.
                                // Keep the exact key until the selection changes.
                                Ok(None) => {}
                                Err(_) => self.shown = Shown::Nothing,
                            }
                        }
                        if let Shown::New(address) = &self.shown
                            && !olo_phone::group_target(&self.threads, address)
                        {
                            let key = olo_phone::conversation_key(&self.threads, address, self.contact_numbers());
                            if self.threads.iter().any(|t| !t.is_group() && t.key == key) {
                                self.shown = Shown::Thread(key);
                            }
                        }
                        self.failed = None;
                    }
                    Err(why) => self.failed = Some(why),
                }
                self.select_draft(cx);
                self.data += 1;
                // A number shown before the contacts came (a `tel:` link
                // that started Phone): its contact's card, if it has one.
                if let Shown::Number(number) = &self.shown
                    && let Some(person) = self.contact_with(number)
                {
                    self.shown = person;
                }
                // More unread while the window isn't in front: its tab's
                // red dot, until it's looked at (as Deskbar's is the app's).
                let unread: usize = self.threads.iter().map(Conversation::unread).sum();
                if unread > self.unread_was && !cx.is_window_active() && !self.demo {
                    olo_kit::unread::mark(cx, true, true);
                }
                self.unread_was = unread;
                self.mark_read(cx);
            }
            Msg::Reacted { phone, key, index, handle, emoji } => {
                if self.state.path == phone && self.thread().is_some_and(|t| t.key == key && !t.is_group() && t.messages.get(index).is_some_and(|m| m.handle == handle)) {
                    self.react(index, &emoji, cx);
                }
            }
            Msg::Sent(done, text, recipient) => {
                self.sending = false;
                if let Err(why) = done {
                    if self.draft_for.as_ref() == Some(&recipient) {
                        self.trouble = Some(why);
                        if self.draft.read(cx).text().is_empty() {
                            self.draft.update(cx, |f, cx| f.set_text(text, cx));
                        }
                    } else if !text.is_empty() && !self.drafts.iter().any(|(who, _)| *who == recipient) {
                        // A late failure belongs to the original recipient.
                        self.drafts.push((recipient, text));
                    }
                }
            }
            Msg::Clock(h24) => self.h24 = h24,
            Msg::Told => return,
            Msg::RetryFailed(why) => self.retry_error = Some(why),
            Msg::Code(code) => {
                if let Some(code) = code {
                    olo_kit::clipboard::write(ClipboardItem::new_string(code));
                }
                return;
            }
            Msg::Launch(args) => {
                self.show_members = false;
                // A `tel:` link: its number's card (its contact's), where
                // Call calls it: a click on a link calls nobody by itself.
                if let Some(number) = args.iter().find_map(|a| tel_number(a)) {
                    self.linked = Some(key_of(&number));
                    self.tab = Tab::Contacts;
                    self.shown = match self.contact_with(&number) {
                        Some(person) => person,
                        None => Shown::Number(number),
                    };
                }
                if let Some(key) = args.iter().position(|a| a == "--open").and_then(|i| args.get(i + 1)).cloned() {
                    self.pending_open = None;
                    match crate::find(&self.threads, &key) {
                        Ok(Some(t)) => self.open_thread(&t.key.clone(), cx),
                        Ok(None) if !self.demo => {
                            self.pending_open = Some(key.clone());
                            self.shown = Shown::Thread(key);
                        }
                        _ => self.shown = Shown::Nothing,
                    }
                }
            }
        }
        cx.invalidate();
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        match command {
            "new-message" => {
                self.tab = Tab::Contacts;
                self.search.update(cx, |s, cx| s.focus(cx));
            }
            "find" => self.search.update(cx, |s, cx| s.focus(cx)),
            "copy-conversation" => olo_kit::clipboard::write(ClipboardItem::new_string(self.as_text())),
            "tab:messages" => self.tab = Tab::Messages,
            "tab:contacts" => self.tab = Tab::Contacts,
            "sidebar" => self.side.toggle(),
            "mark-read" => {
                // Those chosen together, or the one open.
                if self.chosen.is_empty() {
                    self.mark_read(cx);
                } else {
                    for key in self.acted_on() {
                        self.mark_read_key(&key, cx);
                    }
                }
            }
            "archive" => {
                let keys = self.acted_on();
                self.archive(&keys, true, cx);
            }
            "unarchive" => {
                let keys = self.acted_on();
                self.archive(&keys, false, cx);
            }
            "archive:show" => self.show_archive(true, cx),
            "archive:hide" => self.show_archive(false, cx),
            "archive:toggle" => self.show_archive(!(self.in_archive && self.tab == Tab::Messages), cx),
            "archive:unarchive-all" => {
                let keys: Vec<String> = self.threads.iter().filter(|t| archived_in(&self.archived, t)).map(|t| t.key.clone()).collect();
                self.archive(&keys, false, cx);
            }
            "select-all-conversations" => {
                self.tab = Tab::Messages;
                self.chosen = self.list_rows(cx).iter().filter_map(|r| if let ListRow::Thread(k) = r { self.threads.get(*k).map(|t| t.key.clone()) } else { None }).collect();
                self.chosen_from = self.chosen.first().cloned();
            }
            "deselect-conversations" => self.chosen.clear(),
            // (An agent's: these conversations, by key or name, archived
            // or not.)
            c if c.starts_with("archive:") || c.starts_with("unarchive:") => {
                let (on, which) = c.split_once(':').map(|(a, w)| (a == "archive", w)).unwrap_or((true, ""));
                // A group title can look like a comma-separated list of
                // direct names. Only its exact key selects the group.
                if which.contains(',') && !Conversation::is_group_key(which) && olo_phone::group_target(&self.threads, which) {
                    return false;
                }
                let mut keys = Vec::new();
                for who in which.split(',') {
                    let Ok(Some(t)) = crate::find(&self.threads, who) else { return false };
                    keys.push(t.key.clone());
                }
                self.archive(&keys, on, cx);
            }
            "copy-code" => {
                if !self.demo {
                    cx.work(|| phone::ask(&Request::Code, ASK).ok().and_then(|r| r.code), Msg::Code);
                }
            }
            "reconnect" => {
                self.retry_error = None;
                cx.work(
                    || phone::ask(&Request::Reconnect, ASK),
                    |reply| match reply {
                        Ok(reply) if reply.ok => Msg::Told,
                        Ok(reply) => Msg::RetryFailed(reply.error.unwrap_or_else(|| olo_kit::words::en("The phone service wouldn’t say.").into())),
                        Err(e) => Msg::RetryFailed(e.to_string()),
                    },
                );
            }
            // A call through the phone to a number (its sound here);
            // the call ringing answered here; the call ended.
            c if c.starts_with("call:") || c == "answer" || c == "hang-up" => {
                let request = match c {
                    "answer" => Request::Answer,
                    "hang-up" => Request::HangUp,
                    _ => Request::Call { number: c[5..].trim().to_owned() },
                };
                if !self.demo {
                    // (What can't be done, the service says itself.)
                    cx.work(move || drop(phone::ask(&request, ASK)), |()| Msg::Told);
                }
            }
            // The phone's music: play or pause, the next, the one before.
            c if c.starts_with("music:") => {
                let Some(action) = phone::MusicAction::parse(&c[6..]) else { return false };
                if self.state.music.is_none() {
                    return false;
                }
                if self.demo {
                    // (Nothing to play: shown as it would be.)
                    if let (Some(m), phone::MusicAction::Toggle) = (&mut self.state.music, action) {
                        m.playing = !m.playing;
                    }
                } else {
                    cx.work(move || drop(phone::ask(&Request::Music { action }, ASK)), |()| Msg::Told);
                }
            }
            "members" if self.thread().is_some_and(Conversation::is_group) => {
                self.side.show_rest();
                self.show_members = !self.show_members;
                self.address_scroll.set_offset(cx, point(px(0.), px(0.)));
            }
            "send" if self.writing_to().is_some() => self.send_typed(cx),
            "close" | "quit" => olo_kit::quit(),
            // (An agent's: a conversation by its key or name; a message to
            // an address; what to send in the one shown.)
            c if c.starts_with("open:") => {
                let which = &c[5..];
                let Ok(Some(t)) = crate::find(&self.threads, which) else { return false };
                self.open_thread(&t.key.clone(), cx);
            }
            c if c.starts_with("to:") && !c[3..].trim().is_empty() && !olo_phone::group_target(&self.threads, &c[3..]) => self.write_to(&c[3..], cx),
            c if c.starts_with("send:") && self.writing_to().is_some() => self.send(c[5..].trim().to_owned(), cx),
            _ => return false,
        }
        cx.invalidate();
        true
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let vs = cx.viewport_size();
        let total = f32::from(vs.width);
        // Something new shown comes in front of the list where they show
        // one at a time.
        if self.shown != self.front_for {
            self.front_for = self.shown.clone();
            if matches!(&self.shown, Shown::Person(_) | Shown::Contact { .. } | Shown::Number(_)) {
                self.address_scroll.set_offset(cx, point(px(0.), px(0.)));
            }
            if self.shown != Shown::Nothing {
                self.side.show_rest();
            }
        }
        // The list and the conversation side by side while both fit; in
        // a window too narrow for both (a third of a screen), one at a
        // time, never both squeezed: the list until a conversation is
        // chosen, then it, with a way back (the kit's SidePane;
        // CLAUDE.md, "Every tiling layout").
        let panes = self.side.panes(total, TALK_LEAST);
        let lw = (panes.width() / 2.0).round() * 2.0;
        let shadow = c(p.shadow);
        let mut row = div().flex_1().min_h_0().flex().flex_row().relative();
        match panes {
            Panes::Pane => row = row.child(div().size_full().child(self.left(total, cx))),
            Panes::Rest => row = row.child(div().size_full().child(self.right(total, cx))),
            Panes::Both(_) => {
                let left = self.left(lw, cx);
                let right = self.right(total - lw, cx);
                row = row.child(div().w(px(lw)).h_full().flex_shrink_0().child(left)).child(div().flex_1().min_w_0().h_full().child(right));
                // (The line between them, over both: on device pixels,
                // with no room of its own for a seam at 1.5×.)
                row = row.child(canvas(move |g, b: Bounds<Pixels>| style::vline(g, b.left() + px(lw), b.top(), b.bottom(), shadow)).absolute().inset_0());
            }
        }
        // (The menus after what shows is settled: View ▸ Hide List says
        // what shows now.)
        let bar = MenuBar::of(self, cx, |v, _| v.menus());
        let mut window = div().size_full().flex().flex_col().bg(c(p.panel_background)).child(bar).child(row);
        // The divider, side by side: dragged to size the list, or to put
        // it away (and, put away, a grip at the window's edge).
        if !self.side.alone() {
            let top = olo_kit::menu::BAR_HEIGHT;
            window = window.child(side_divider(&self.side, lw, top, f32::from(vs.height) - top, olo_kit::words::tr("Conversations"), cx.listener(|_: &mut Phone, _: &(), cx| cx.invalidate())));
        }
        window.into_element()
    }

    fn save_state(&mut self, cx: &mut Cx<Self>) -> Option<String> {
        let in_archive = self.in_archive;
        let saved = Saved {
            tab: self.tab,
            shown: self.shown.clone(),
            draft: self.draft.read(cx).text().to_owned(),
            draft_for: self.draft_for.clone(),
            drafts: self.drafts.clone(),
            show_members: self.show_members,
            list_width: Some(self.side.width()),
            list_hidden: self.side.collapsed(),
            in_archive,
        };
        serde_json::to_string(&saved).ok()
    }
}

/// What of a scroller's content shows: from where to where, down from
/// its top (a row's worth more either side: a scroll draws again). By
/// where it's scrolled to, not by what a drawing is clipped to, which
/// isn't narrowed to the scroller: painted by that, every row of 2,000
/// was drawn each frame (6 ms of the benchmark's 8.3).
fn in_view(scroll: &ScrollHandle, margin: f32) -> (f32, f32) {
    let from = -f32::from(scroll.offset().y);
    (from - margin, from + f32::from(scroll.bounds().size.height) + margin)
}

/// A list painted in one drawing, only its rows in view: `n` rows of
/// `row` points in the scroller `scroll`, painted by `paint` (the row,
/// whether the pointer is on it), chosen by `pick` (with the keys held)
/// and right-clicked for `menu` (where, in the window).
#[allow(clippy::too_many_arguments)]
fn rows(
    cx: &mut Cx<Phone>,
    id: &'static str,
    scroll: &ScrollHandle,
    n: usize,
    row: f32,
    paint: impl Fn(&Phone, &mut Painter, Bounds<Pixels>, usize, bool) + 'static,
    pick: impl Fn(&mut Phone, usize, olo_kit::Modifiers, &mut Cx<Phone>) + 'static,
    menu: impl Fn(&mut Phone, usize, olo_kit::Point<Pixels>, &mut Cx<Phone>) + 'static,
) -> Element {
    let scroll = scroll.clone();
    let drawn = cx.canvas(move |v: &Phone, g, b| {
        let (top, (from, to)) = (f32::from(b.origin.y), in_view(&scroll, row));
        let first = (from / row).floor().max(0.0) as usize;
        let last = ((to / row).ceil().max(0.0) as usize).min(n);
        for i in first..last {
            let r = Bounds { origin: point(b.origin.x, px(top + i as f32 * row)), size: size(b.size.width, px(row)) };
            paint(v, g, r, i, v.hot == Some((id, i)));
        }
    });
    let at = move |y: Pixels, top: Pixels| {
        let i = (f32::from(y - top) / row).floor();
        (i >= 0.0 && (i as usize) < n).then_some(i as usize)
    };
    div()
        .id(id)
        .w_full()
        .h(px(n as f32 * row))
        .flex_shrink_0()
        .on_click(cx.listener(move |v: &mut Phone, e: &ClickEvent, cx| {
            if e.standard_click()
                && let Some(i) = at(e.position().y, cx.listener_bounds().origin.y)
            {
                pick(v, i, e.modifiers(), cx);
            }
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |v: &mut Phone, e: &MouseDownEvent, cx| {
                if let Some(i) = at(e.position.y, cx.listener_bounds().origin.y) {
                    menu(v, i, e.position, cx);
                }
            }),
        )
        .on_mouse_move(cx.listener(move |v: &mut Phone, e: &MouseMoveEvent, cx| {
            let now = at(e.position.y, cx.listener_bounds().origin.y).map(|i| (id, i));
            if v.hot != now {
                v.hot = now;
                cx.invalidate();
            }
        }))
        .on_hover(cx.listener(move |v: &mut Phone, on: &bool, cx| {
            if !*on && v.hot.is_some_and(|(list, _)| list == id) {
                v.hot = None;
                cx.invalidate();
            }
        }))
        .child(drawn.size_full())
}

/// A list row's colours: its text, its quieter text, and its ground
/// painted (chosen, or under the pointer).
fn row_ground(g: &mut Painter, r: Bounds<Pixels>, selected: bool, hot: bool) -> (Hsla, Hsla) {
    let p = theme::palette();
    if selected {
        style::fill_rect(g, r, c(p.list_selected_background));
        let t = c(p.list_selected_item_text);
        return (t, t.opacity(0.62));
    }
    let ink = c(p.list_item_text);
    if hot {
        style::fill_rect(g, r, ink.opacity(0.05));
    }
    (ink, c(olo_kit::palette::mix(p.list_item_text, p.list_background, 0.45)))
}

impl Phone {
    /// One at a time (a window too narrow for the list beside what it
    /// shows): the arrow back to the list.
    fn back(&self, cx: &mut Cx<Self>) -> Option<Element> {
        self.side.alone().then(|| {
            ArrowButton::back("Back to Conversations")
                .on_click(cx.listener(|v: &mut Phone, _: &ClickEvent, cx| {
                    v.side.show_pane();
                    cx.invalidate();
                }))
                .into_element()
        })
    }

    /// The list's side: Messages or Contacts, a search, and the rows.
    fn left(&mut self, width: f32, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let unread: usize = self.threads.iter().map(Conversation::unread).sum();
        // Leave both tab labels whole in a narrow pane. If New
        // cannot sit beside them, it shares the search row.
        let new = Button::new("New").id("new-message").min_width(NEW_LEAST).enabled(self.state.paired() || self.demo).on_click(cx.listener(|v: &mut Phone, _: &ClickEvent, cx| {
            v.command("new-message", cx);
        }));
        let segments = [Segment::new("Messages").count(unread), Segment::new("Contacts")];
        let across = ((width - 2. * m::SPACING) / 2.).floor() * 2.;
        let next = across - new.natural_width() - 8.;
        let below = next < olo_kit::widgets::segmented_width(&segments);
        let which = SegmentedControl::new("phone-list", segments, if self.tab == Tab::Contacts { 1 } else { 0 }).width(if below { across } else { next }).on_choose(cx.listener(
            |v: &mut Phone, i: &usize, cx| {
                v.tab = if *i == 1 { Tab::Contacts } else { Tab::Messages };
                cx.invalidate();
            },
        ));
        let tabs = div().flex().flex_row().items_center().child(which);
        let search = div().h(px(m::CONTROL_HEIGHT));
        let (tabs, search) = if below {
            (tabs, search.flex().flex_row().gap(px(m::SPACING)).child(div().flex_1().min_w_0().h_full().child(&self.search)).child(new))
        } else {
            (tabs.child(div().flex_1()).child(new), search.child(&self.search))
        };
        let top = div().flex().flex_col().px(px(m::SPACING)).pb(px(m::SPACING)).child(div().h(px(HEADER)).flex().flex_col().justify_center().child(tabs)).child(search);
        let (handle, content) = match self.tab {
            Tab::Messages => (self.list_scroll.clone(), self.thread_rows(cx)),
            Tab::Contacts => (self.people_scroll.clone(), self.people_rows(cx)),
        };
        // In the archive: a band back to the conversations over the list
        // (as Telegram's "Archived Chats"), its menu Unarchive All.
        let back = (self.tab == Tab::Messages && self.in_archive && self.search.read(cx).text(cx).trim().is_empty()).then(|| {
            let drawn = canvas(|g, b| {
                let p = theme::palette();
                let ink = c(p.panel_text);
                let cc = point(b.origin.x + px(m::SPACING + 4.0), b.center().y);
                g.paint_segment(point(cc.x + px(4.0), cc.y - px(5.0)), point(cc.x - px(1.0), cc.y), px(1.6), true, ink);
                g.paint_segment(point(cc.x - px(1.0), cc.y), point(cc.x + px(4.0), cc.y + px(5.0)), px(1.6), true, ink);
                let title = olo_kit::words::tr("Archived Conversations");
                style::label(g, b.origin.x + px(m::SPACING + 16.0), b.center().y, Align::Left, title, style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD), ink);
                agent::record(g, agent::Node::button(olo_kit::words::tr("Back to Conversations"), b));
            })
            .paint_key(0);
            div()
                .id("archive-back")
                .h(px(ARCHIVE_BACK))
                .w_full()
                .flex_shrink_0()
                .cursor(CursorStyle::PointingHand)
                .on_click(cx.listener(|v: &mut Phone, e: &ClickEvent, cx| {
                    if e.standard_click() {
                        v.show_archive(false, cx);
                    }
                }))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|v: &mut Phone, e: &MouseDownEvent, cx| {
                        let menu = archive_menu().item("Back to Conversations", "archive:hide").item("Unarchive All", "archive:unarchive-all");
                        v.popup(menu, e.position, cx);
                    }),
                )
                .child(drawn.size_full())
        });
        let list = ScrollView::new(&handle).border(false).auto_hide(true).background(p.list_background).on_scroll(cx.listener(|_: &mut Phone, _, cx| cx.invalidate())).child(content);
        let mut column = div().size_full().flex().flex_col().bg(c(p.panel_background)).child(top).children(back).child(div().flex_1().min_h_0().child(list));
        // (The music box gives way to the list in a window too short for
        // both: a third of a screen's height.)
        let room = f32::from(cx.viewport_size().height) - olo_kit::menu::BAR_HEIGHT - HEADER - m::CONTROL_HEIGHT - m::SPACING;
        if room - PLAYING_H >= 2.0 * ROW
            && let Some(playing) = self.playing(cx)
        {
            column = column.child(playing);
        }
        column.into_element()
    }

    /// Under the list while the phone plays or has played something:
    /// what, and its remote control (the phone is the player; BlueZ's
    /// own remote control of it, through the service).
    fn playing(&mut self, cx: &mut Cx<Self>) -> Option<Element> {
        let music = self.state.music.clone()?;
        let p = theme::palette();
        let press = |id: &'static str, label: &'static str, command: &'static str, cx: &mut Cx<Self>| {
            Button::new(label).id(id).small().on_click(cx.listener(move |v: &mut Phone, _: &ClickEvent, cx| {
                v.command(command, cx);
            }))
        };
        let buttons = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(m::TIGHT))
            .child(press("music-previous", "Previous", "music:previous", cx))
            .child(press("music-toggle", if music.playing { "Pause" } else { "Play" }, "music:toggle", cx))
            .child(press("music-next", "Next", "music:next", cx));
        let mut words = div().flex().flex_col().min_w_0().child(StringView::new(music.title.clone()).cut(true).bold(true));
        if !music.artist.is_empty() {
            words = words.child(StringView::new(music.artist.clone()).cut(true).dim(true).small(true));
        }
        // (The window's own edge under it: its inset, whole at every
        // scale.)
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(m::TIGHT))
                .px(px(m::SPACING))
                .pt(px(m::SPACING))
                .pb(px(m::WINDOW_INSET))
                .border_t_1()
                .border_color(c(p.shadow).opacity(0.55))
                .child(words)
                .child(buttons)
                .into_element(),
        )
    }

    /// The conversations' list's rows: the archive's row first (with
    /// all the rest shown, and something archived), then the
    /// conversations.
    fn list_rows(&self, cx: &Cx<Self>) -> Rc<Vec<ListRow>> {
        let listed = self.listed(cx);
        let searching = !self.search.read(cx).text(cx).trim().is_empty();
        let pile = !searching && !self.in_archive && self.threads.iter().any(|t| archived_in(&self.archived, t));
        Rc::new(pile.then_some(ListRow::Archive).into_iter().chain(listed.iter().map(|&i| ListRow::Thread(i))).collect())
    }

    fn thread_rows(&mut self, cx: &mut Cx<Self>) -> Element {
        let rows_now = self.list_rows(cx);
        if rows_now.is_empty() {
            let words = if self.in_archive {
                StringView::new("No archived conversations.")
            } else if !self.threads.is_empty() {
                StringView::new("No conversations match your search.")
            } else if self.state.link == Link::Ready || self.demo {
                StringView::new("No messages here yet.")
            } else {
                StringView::new("Your messages appear here when your phone connects.")
            };
            return div().p(px(m::SPACING)).child(words.dim(true).wrap(true)).into_element();
        }
        let (paint_list, pick_list, menu_list) = (rows_now.clone(), rows_now.clone(), rows_now.clone());
        let scroll = self.list_scroll.clone();
        rows(
            cx,
            "threads",
            &scroll,
            rows_now.len(),
            ROW,
            move |v, g, r, i, hot| match paint_list.get(i) {
                Some(ListRow::Archive) => v.archive_row(g, r, hot),
                Some(ListRow::Thread(k)) => {
                    if let Some(t) = v.threads.get(*k) {
                        v.thread_row(g, r, t, hot);
                    }
                }
                None => {}
            },
            move |v, i, mods, cx| match pick_list.get(i) {
                Some(ListRow::Archive) => v.show_archive(true, cx),
                Some(ListRow::Thread(k)) => {
                    let keys: Vec<String> = pick_list.iter().filter_map(|r| if let ListRow::Thread(k) = r { v.threads.get(*k).map(|t| t.key.clone()) } else { None }).collect();
                    if let Some(key) = v.threads.get(*k).map(|t| t.key.clone()) {
                        v.choose(&key, &keys, mods, cx);
                    }
                }
                None => {}
            },
            move |v, i, at, cx| match menu_list.get(i) {
                Some(ListRow::Thread(k)) => {
                    if let Some(key) = v.threads.get(*k).map(|t| t.key.clone()) {
                        v.thread_menu(&key, at, cx);
                    }
                }
                Some(ListRow::Archive) => {
                    let menu = archive_menu().item("Show Archived Conversations", "archive:show").item("Unarchive All", "archive:unarchive-all");
                    v.popup(menu, at, cx);
                }
                None => {}
            },
        )
    }

    /// `key` clicked in the list (`keys`, the conversations it shows, in
    /// order): opened; with ⌘ chosen too, or not; with ⇧ every one from
    /// the last chosen (or the one open) to it. As Telegram's list.
    fn choose(&mut self, key: &str, keys: &[String], mods: olo_kit::Modifiers, cx: &mut Cx<Self>) {
        if mods.control || mods.platform {
            match self.chosen.iter().position(|c| c == key) {
                Some(i) => {
                    self.chosen.remove(i);
                }
                None => {
                    // (The one open is chosen with it, as a list's first
                    // selection is.)
                    if self.chosen.is_empty()
                        && let Shown::Thread(open) = &self.shown
                        && open != key
                        && keys.contains(open)
                    {
                        self.chosen.push(open.clone());
                    }
                    self.chosen.push(key.to_owned());
                }
            }
            self.chosen_from = Some(key.to_owned());
            cx.invalidate();
            return;
        }
        if mods.shift {
            let open = if let Shown::Thread(k) = &self.shown { Some(k.clone()) } else { None };
            let from = self.chosen_from.clone().or(open).and_then(|f| keys.iter().position(|k| *k == f));
            if let (Some(from), Some(to)) = (from, keys.iter().position(|k| k == key)) {
                self.chosen = keys[from.min(to)..=from.max(to)].to_vec();
                cx.invalidate();
                return;
            }
        }
        self.chosen.clear();
        self.chosen_from = Some(key.to_owned());
        self.open_thread(key, cx);
    }

    /// The conversations an action from the list or the menus is for:
    /// those chosen together, else the one open.
    fn acted_on(&self) -> Vec<String> {
        if !self.chosen.is_empty() {
            return self.chosen.iter().filter(|k| self.threads.iter().any(|t| t.key == **k)).cloned().collect();
        }
        match &self.shown {
            Shown::Thread(k) if self.threads.iter().any(|t| t.key == *k) => vec![k.clone()],
            _ => Vec::new(),
        }
    }

    /// A conversation's right-click menu: for it, or (on one of several
    /// chosen) for all of them.
    fn thread_menu(&mut self, key: &str, at: olo_kit::Point<Pixels>, cx: &mut Cx<Self>) {
        if !self.chosen.iter().any(|k| k == key) {
            self.chosen.clear();
            self.chosen_from = Some(key.to_owned());
            if !matches!(&self.shown, Shown::Thread(k) if k == key) {
                self.chosen.push(key.to_owned());
            }
        }
        let keys = if self.chosen.is_empty() { vec![key.to_owned()] } else { self.chosen.clone() };
        let menu = self.archive_items(Menu::new("Conversation"), &keys);
        self.popup(menu, at, cx);
        cx.invalidate();
    }

    /// Archive and Unarchive (and Mark as Read) for `keys`: "Archive",
    /// or "Archive 3 Conversations".
    fn archive_items(&self, menu: Menu, keys: &[String]) -> Menu {
        let ts: Vec<&Conversation> = self.threads.iter().filter(|t| keys.contains(&t.key)).collect();
        let n = ts.len();
        let some = |archived: bool| ts.iter().any(|t| archived_in(&self.archived, t) == archived);
        let mut menu = menu;
        if some(false) {
            menu = if n > 1 { menu.item(olo_kit::words::count(n as u64, "Archive 1 Conversation", "Archive {n} Conversations"), "archive") } else { menu.item("Archive", "archive") };
        }
        if some(true) {
            menu = if n > 1 { menu.item(olo_kit::words::count(n as u64, "Unarchive 1 Conversation", "Unarchive {n} Conversations"), "unarchive") } else { menu.item("Unarchive", "unarchive") };
        }
        let unread = ts.iter().any(|t| t.unread() > 0);
        menu.item(if n > 1 { olo_kit::words::tr("Mark All as Read").to_owned() } else { olo_kit::words::tr("Mark as Read").to_owned() }, "mark-read").enabled(unread)
    }

    /// `menu` where the list was right-clicked; what's chosen goes to the
    /// window's commands.
    fn popup(&mut self, menu: Menu, at: olo_kit::Point<Pixels>, cx: &mut Cx<Self>) {
        let me = cx.view_ref();
        olo_kit::menu::context_menu(cx, menu, at, move |cmd, cx| {
            let cmd = cmd.to_owned();
            me.update(cx, move |v, cx| {
                v.command(&cmd, cx);
            });
        });
    }

    /// `keys` archived (`on`) or not: kept here, the lists drawn again,
    /// the archive left once it's empty.
    fn archive(&mut self, keys: &[String], on: bool, cx: &mut Cx<Self>) {
        let now = when::now();
        for k in keys {
            let Some(thread) = self.threads.iter().find(|t| t.key == *k) else { continue };
            // A phone whose clock is ahead should not immediately bring the row back.
            let at = on.then(|| now.max(thread.latest()));
            self.archive_book.set(thread, at);
            if let Some(at) = at {
                self.archived.insert(k.clone(), at);
            } else {
                self.archived.remove(k);
            }
        }
        self.chosen.clear();
        self.data += 1;
        if self.in_archive && !self.threads.iter().any(|t| archived_in(&self.archived, t)) {
            self.in_archive = false;
        }
        self.archive_book.save();
        cx.invalidate();
    }

    /// The archive shown in the list (`on`), or the conversations.
    fn show_archive(&mut self, on: bool, cx: &mut Cx<Self>) {
        self.in_archive = on;
        self.chosen.clear();
        self.tab = Tab::Messages;
        self.data += 1;
        self.list_scroll.set_offset(cx, point(px(0.0), px(0.0)));
        cx.invalidate();
    }

    /// The archive's row: its icon, "Archived", a few of its
    /// conversations' names and how many unread among them.
    fn archive_row(&self, g: &mut Painter, r: Bounds<Pixels>, hot: bool) {
        let p = theme::palette();
        let (ink, dim) = row_ground(g, r, false, hot);
        let pic = Bounds { origin: point(r.origin.x + px(10.0), r.center().y - px(PICTURE / 2.0)), size: size(px(PICTURE), px(PICTURE)) };
        g.paint_sector(pic.center(), px(0.0), px(PICTURE / 2.0), 0.0, std::f32::consts::TAU, c(olo_kit::palette::mix(p.list_background, p.list_item_text, 0.35)));
        let icon = Bounds { origin: point(pic.center().x - px(13.0), pic.center().y - px(13.0)), size: size(px(26.0), px(26.0)) };
        olo_kit::icons::paint(g, icon, "archive");
        let (x, right) = (pic.right() + px(12.0), r.right() - px(12.0));
        let (title, small) = (style::PLAIN_SIZE + 0.5, style::DETAIL_SIZE);
        let (bold, normal) = (style::ui_font(FontWeight::BOLD), style::ui_font(FontWeight::NORMAL));
        let base1 = style::baseline_at(g, r.origin.y + px(21.0), title);
        let base2 = style::baseline_at(g, r.origin.y + px(43.0), small);
        style::label_on_baseline_fit(g, x, base1, Align::Left, olo_kit::words::tr("Archived"), title, bold, ink, right - x);
        let pile: Vec<&Conversation> = self.threads.iter().filter(|t| archived_in(&self.archived, t)).collect();
        let unread: usize = pile.iter().map(|t| t.unread()).sum();
        let mut room = right - x;
        if unread > 0 {
            let count = unread.to_string();
            let w = style::pill_width(&count, small, &normal);
            style::pill_on_baseline(g, right - px(w), base2, &count, small, normal.clone(), dim, white());
            room -= px(w + 8.0);
        }
        let names = pile.iter().take(4).map(|t| thread_title(t)).collect::<Vec<_>>().join(", ");
        style::label_on_baseline_fit(g, x, base2, Align::Left, names.clone(), small, normal, dim, room);
        if g.content_mask().bounds.intersects(&r) {
            agent::record(g, agent::Node { value: Some(format!("{} archived: {names}", pile.len()).into()), ..agent::Node::button("Archived", r) });
        }
    }

    fn thread_row(&self, g: &mut Painter, r: Bounds<Pixels>, t: &Conversation, hot: bool) {
        let p = theme::palette();
        // Those chosen together, else the one open.
        let selected = if self.chosen.is_empty() { matches!(&self.shown, Shown::Thread(key) if *key == t.key) } else { self.chosen.contains(&t.key) };
        let (ink, dim) = row_ground(g, r, selected, hot);
        let pic = Bounds { origin: point(r.origin.x + px(10.0), r.center().y - px(PICTURE / 2.0)), size: size(px(PICTURE), px(PICTURE)) };
        let group = t.is_group();
        let name = thread_title(t);
        thread_picture(g, pic, &t.name, &t.address, p.mode == olo_kit::palette::ThemeMode::Dark, group);
        let (x, right) = (pic.right() + px(12.0), r.right() - px(12.0));
        let (title, small) = (style::PLAIN_SIZE + 0.5, style::DETAIL_SIZE);
        let (bold, normal) = (style::ui_font(FontWeight::BOLD), style::ui_font(FontWeight::NORMAL));
        let base1 = style::baseline_at(g, r.origin.y + px(21.0), title);
        let base2 = style::baseline_at(g, r.origin.y + px(43.0), small);
        // When, then the name in what's left of the line.
        let now = when::now();
        let at = if t.latest() > 0 { when::short(t.latest(), now, self.h24) } else { String::new() };
        let tw = style::text_width(at.clone(), small, normal.clone());
        style::label_on_baseline(g, right - tw, base1, Align::Left, at, small, normal.clone(), dim);
        style::label_on_baseline_fit(g, x, base1, Align::Left, name.clone(), title, bold.clone(), ink, right - tw - px(8.0) - x);
        // How many unread, then their latest words in what's left.
        let unread = t.unread();
        let mut room = right - x;
        if unread > 0 {
            let count = unread.to_string();
            let w = style::pill_width(&count, small, &bold);
            style::pill_on_baseline(g, right - px(w), base2, &count, small, bold.clone(), c(p.keyboard_navigation), white());
            room -= px(w + 8.0);
        }
        let last = t.messages.last();
        let words = last
            .map(|m| {
                let text = one_line(&m.text);
                if m.outgoing {
                    olo_kit::tr!("You: {}", text)
                } else if group {
                    olo_kit::tr!("{}: {}", speaker(t, m), text)
                } else {
                    text
                }
            })
            .unwrap_or_default();
        let words_ink = if unread > 0 && !selected { ink } else { dim };
        style::label_on_baseline_fit(g, x, base2, Align::Left, words.clone(), small, normal, words_ink, room);
        if g.content_mask().bounds.intersects(&r) {
            let name = if unread > 0 { format!("{name}, {}", olo_kit::words::count(unread as u64, "1 unread", "{n} unread")) } else { name };
            agent::record(g, agent::Node { value: Some(words.into()), detail: group.then(|| t.key.clone().into()), selected: Some(selected), ..agent::Node::button(name, r) });
        }
    }

    fn people_rows(&mut self, cx: &mut Cx<Self>) -> Element {
        let listed = self.people(cx);
        let typed = self.search.read(cx).text(cx).trim().to_owned();
        // A number or an address typed that's nobody's: a message to it.
        let direct = (writable(&typed) && !olo_phone::group_target(&self.threads, &typed) && self.name_of(&typed).is_none()).then_some(typed);
        if listed.is_empty() && direct.is_none() {
            let words = if !self.contacts.is_empty() {
                StringView::new("No contacts match your search. To send a message, enter a phone number or email address.")
            } else if self.state.contacts || self.demo {
                StringView::new("Your phone has no contacts.")
            } else if self.state.paired() && self.state.kind == Kind::IPhone {
                StringView::new("On your iPhone, turn on “Sync Contacts” for this computer in Bluetooth settings. You can also enter a number above.")
            } else {
                StringView::new("Your contacts appear here when your phone shares them. You can also enter a number above.")
            };
            return div().p(px(m::SPACING)).child(words.dim(true).wrap(true)).into_element();
        }
        let lead = usize::from(direct.is_some());
        let selected_contact = self.shown_contact().cloned();
        let (paint_list, pick_list) = (listed.clone(), listed.clone());
        let (paint_direct, pick_direct) = (direct.clone(), direct);
        let scroll = self.people_scroll.clone();
        rows(
            cx,
            "people",
            &scroll,
            listed.len() + lead,
            PERSON_ROW,
            move |v, g, r, i, hot| match (&paint_direct, i) {
                (Some(address), 0) => v.person_row(g, r, &olo_kit::tr!("Message {}", address), olo_kit::words::tr("Not in Contacts"), address, false, hot),
                _ => {
                    if let Some(person) = paint_list.get(i - lead).and_then(|&k| v.contacts.get(k)) {
                        let first = person.phones.first().or(person.emails.first()).cloned().unwrap_or_default();
                        let more = person.phones.len() + person.emails.len();
                        let under = if more > 1 { olo_kit::tr!("{} and {} more", first, more - 1) } else { first.clone() };
                        let selected = selected_contact.as_ref() == Some(person);
                        v.person_row(g, r, &person.name, &under, &first, selected, hot);
                    }
                }
            },
            move |v, i, _, cx| match (&pick_direct, i) {
                (Some(address), 0) => v.write_to(address, cx),
                _ => {
                    let Some(person) = pick_list.get(i - lead).and_then(|&k| v.contacts.get(k)).cloned() else { return };
                    // One way to reach them: a message; several: their card.
                    match (person.phones.len() + person.emails.len(), person.phones.first().or(person.emails.first())) {
                        (1, Some(only)) => v.write_to(only, cx),
                        _ => {
                            let address = person.phones.first().or(person.emails.first()).cloned().unwrap_or_default();
                            v.linked = None;
                            v.shown = Shown::Contact { name: person.name, address };
                            cx.invalidate();
                        }
                    }
                }
            },
            |_, _, _, _| {},
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn person_row(&self, g: &mut Painter, r: Bounds<Pixels>, name: &str, under: &str, address: &str, selected: bool, hot: bool) {
        let p = theme::palette();
        let (ink, dim) = row_ground(g, r, selected, hot);
        let d = 32.0;
        let pic = Bounds { origin: point(r.origin.x + px(12.0), r.center().y - px(d / 2.0)), size: size(px(d), px(d)) };
        picture(g, pic, name, address, p.mode == olo_kit::palette::ThemeMode::Dark);
        let (x, right) = (pic.right() + px(12.0), r.right() - px(12.0));
        let base1 = style::baseline_at(g, r.origin.y + px(16.0), style::PLAIN_SIZE);
        let base2 = style::baseline_at(g, r.origin.y + px(33.0), style::DETAIL_SIZE);
        style::label_on_baseline_fit(g, x, base1, Align::Left, name.to_owned(), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD), ink, right - x);
        style::label_on_baseline_fit(g, x, base2, Align::Left, under.to_owned(), style::DETAIL_SIZE, style::ui_font(FontWeight::NORMAL), dim, right - x);
        if g.content_mask().bounds.intersects(&r) {
            agent::record(g, agent::Node { value: Some(under.to_owned().into()), selected: Some(selected), ..agent::Node::button(name.to_owned(), r) });
        }
    }

    /// The window's right: the conversation and its field, a contact's
    /// card, or what to do first.
    fn right(&mut self, width: f32, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let ground = style::card_ink(&p).gutter;
        let settings = |_: &ClickEvent, _: &mut olo_kit::WindowCx| olo_kit::app_menu::open_settings("phone");
        // No phone yet, or no service to ask: what to do.
        if !self.demo && !self.state.paired() {
            let empty = if self.state.pid == 0 {
                EmptyState::new("The phone service isn’t running").detail("The phone service usually starts when you sign in. Open Olo Doctor to check what happened.")
            } else {
                EmptyState::new("No phone connected").detail("Connect an iPhone or Android phone to read and reply to messages. Olo can also offer texted codes when you sign in.")
            };
            return div().size_full().bg(ground).child(empty.icon("phone").action("Connect a Phone…", settings)).into_element();
        }
        let content = match self.shown.clone() {
            Shown::Person(_) | Shown::Contact { .. } => match self.shown_contact().cloned() {
                Some(person) => self.card(person, cx),
                None => div().size_full().child(EmptyState::new("No such contact").icon("phone")).into_element(),
            },
            Shown::Number(number) => self.card(Person { name: number.clone(), phones: vec![number], emails: Vec::new() }, cx),
            Shown::Nothing => div()
                .size_full()
                .relative()
                .child(EmptyState::new("No conversation chosen").icon(self.state.picture()).detail("Choose a conversation from the list, or start one with New."))
                .children(self.back(cx).map(|b| div().absolute().left(px(m::WINDOW_INSET)).top(px(m::SPACING)).child(b)))
                .into_element(),
            Shown::Thread(_) | Shown::New(_) => self.talk(width, cx),
        };
        // How the phone stands, while it isn't simply connected.
        let notice = (self.state.link != Link::Ready).then(|| {
            let words = match (self.retry_error.as_deref(), self.state.link, self.state.trouble.is_empty()) {
                (Some(why), _, _) => olo_kit::words::of_said(why),
                (None, Link::Allow, _) => olo_kit::tr!("“{}” hasn’t allowed this computer its messages yet.", self.state.name),
                (None, Link::Connecting, _) => olo_kit::tr!("Connecting to “{}”…", self.state.name),
                (None, _, false) => olo_kit::words::of_said(&self.state.trouble),
                (None, Link::Away, true) if self.state.others => olo_kit::words::tr(self.state.link_words()).to_owned(),
                _ => olo_kit::tr!("“{}” is out of reach. It’s tried again by itself.", self.state.name),
            };
            let mut row = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(m::SPACING))
                .px(px(m::SPACING))
                .py(px(m::TIGHT))
                // (As tall as two lines whatever it says: "Connecting
                // to …" is one line and what comes of it two, and the
                // window under it mustn't jump as Try Again is pressed
                // and answered. Both reviewers' looks, 2026-11-20.)
                .min_h(px((2.0 * style::PLAIN_SIZE * style::LINE_HEIGHT).ceil() + 2.0 * m::TIGHT))
                .bg(c(olo_kit::palette::mix(p.panel_background, p.warning, 0.18)))
                .child(div().flex_1().min_w_0().child(StringView::new(words).wrap(true)));
            row = match self.state.link {
                Link::Allow => row.child(Button::new("Phone Preferences…").id("notice-settings").small().on_click(settings)),
                Link::Connecting => row,
                _ => row.child(Button::new("Try Again").id("notice-again").small().on_click(cx.listener(|v: &mut Phone, _: &ClickEvent, cx| {
                    v.command("reconnect", cx);
                }))),
            };
            row
        });
        let mut column = div().size_full().flex().flex_col().bg(ground);
        if let Some(notice) = notice {
            column = column.child(notice);
        }
        column.child(div().flex_1().min_h_0().child(content)).into_element()
    }

    /// A contact's card: who, and each way to write to them.
    fn card(&mut self, person: Person, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let dark = p.mode == olo_kit::palette::ThemeMode::Dark;
        let (who, first) = (person.name.clone(), person.phones.first().or(person.emails.first()).cloned().unwrap_or_default());
        // Keep room for two addresses under the heading. In a short
        // tile put the name beside the picture, clear of the Back arrow.
        const FACE: f32 = 72.;
        let notice = if self.state.link == Link::Ready { 0. } else { HEADER };
        let room = f32::from(cx.viewport_size().height) - olo_kit::menu::BAR_HEIGHT - notice;
        let tall = 4. * m::WINDOW_INSET + FACE + m::LABEL_ROW + m::TIGHT + 4. * m::SPACING + 2. * m::CONTROL_HEIGHT;
        let compact = room < tall;
        let side = if compact { 32. } else { FACE };
        let face = canvas(move |g, b: Bounds<Pixels>| {
            let r = style::snap_centred(g, b.center(), side, side);
            picture(g, r, &who, &first, dark);
        })
        .w(px(side))
        .h(px(side))
        .flex_shrink_0();
        let name = olo_kit::widgets::heading(person.name.clone()).cut(true);
        let header = div().w_full().flex().flex_shrink_0().items_center().gap(px(m::SPACING));
        let header = if compact {
            let back = if self.side.alone() { m::CONTROL_HEIGHT + m::SPACING } else { 0. };
            header.flex_row().pl(px(back)).child(face).child(div().flex_1().min_w_0().child(name))
        } else {
            header.flex_col().child(face).child(div().w_full().child(name.centred(true))).child(div().h(px(m::TIGHT)))
        };
        let mut ways = div().w_full().flex().flex_col().flex_shrink_0().gap(px(m::SPACING));
        for (i, address) in person.phones.iter().chain(&person.emails).enumerate() {
            let (to, number) = (address.clone(), address.clone());
            // (Among others only: alone, it's the one anyway.)
            let linked = person.phones.len() > 1 && i < person.phones.len() && self.linked.as_deref() == Some(key_of(address).as_str());
            let mut way = div()
                .flex()
                .flex_row()
                .min_h(px(m::CONTROL_HEIGHT))
                .flex_shrink_0()
                .items_center()
                .gap(px(m::SPACING))
                .child(div().flex_1().min_w_0().child(StringView::new(address.clone()).cut(true).bold(linked)));
            // (A number can be called too: through the phone, the call's
            // sound here.)
            if i < person.phones.len() {
                way = way.child(Button::new("Call").id(format!("call-{i}")).on_click(cx.listener(move |v: &mut Phone, _: &ClickEvent, cx| {
                    v.command(&format!("call:{number}"), cx);
                })));
            }
            ways = ways.child(way.child(Button::new("Message").id(format!("message-{i}")).on_click(cx.listener(move |v: &mut Phone, _: &ClickEvent, cx| {
                v.write_to(&to, cx);
            }))));
        }
        let addresses = ScrollView::new(&self.address_scroll).border(false).auto_hide(true).vertical_bar_gap(m::TIGHT).background(style::card_paper(&p).0).child(ways);
        let column = div().w(px(360.0)).max_w_full().h_full().min_h_0().flex().flex_col().gap(px(m::SPACING)).child(header).child(div().w_full().flex_1().min_h_0().child(addresses));
        div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .items_center()
            .pt(px(if compact { m::WINDOW_INSET } else { m::WINDOW_INSET * 3. }))
            .pb(px(m::WINDOW_INSET))
            .px(px(m::WINDOW_INSET))
            // The list has its own scroll position. Align addresses
            // with their controls, independently of the contacts pane.
            .child(canvas(olo_kit::review::own_grid).paint_key(0).absolute().inset_0())
            .child(column)
            .children(self.back(cx).map(|b| div().absolute().left(px(m::WINDOW_INSET)).top(px(m::WINDOW_INSET)).child(b)))
            .into_element()
    }

    /// The width a message's text wraps at in a pane `width` wide: the
    /// widest a balloon gets, or a share of a narrow pane, in steps (a
    /// pane dragged narrower wraps again every few points, not at each).
    fn text_width(width: f32) -> f32 {
        let widest = ((width - olo_kit::widgets::scroll::SCROLL_BAR) * SHARE).min(WIDEST).max(120.0);
        ((widest - 2.0 * PAD.0) / 16.0).floor() * 16.0
    }

    /// Shape message `i` of conversation `t` (if it isn't).
    fn shape(shaped: &mut Shaped, t: &Conversation, i: usize, text_w: f32, ink: Hsla, h24: bool) {
        let (Some(msg), Some(None)) = (t.messages.get(i), shaped.text.get(i)) else { return };
        let font = style::ui_font(FontWeight::NORMAL);
        let time: SharedString = when::time(msg.at, h24).into();
        let sender = (t.is_group() && !msg.outgoing).then(|| {
            let label = SharedString::from(speaker(t, msg).to_owned());
            let w = style::text_width(label.clone(), style::DETAIL_SIZE, style::ui_font(FontWeight::BOLD));
            (label, f32::from(w).ceil())
        });
        shaped.text[i] = Some(Wrapped {
            text: Rc::new(Para::plain(&msg.text, TEXT, font.clone(), ink, text_w, None)),
            sender,
            code: (!msg.outgoing).then(|| codes::find(&msg.text)).flatten().map(|found| found.code),
            time_w: f32::from(style::text_width(time.clone(), META, font)) + 10.0,
            time,
        });
        shaped.count += 1;
    }

    /// Where everything of conversation `t` goes, from what's shaped
    /// (and guesses for what isn't): the items, and how tall it all is.
    /// Arithmetic alone: nothing is shaped here.
    fn arrange(&self, t: &Conversation, text_w: f32, shaped: &Shaped, now: i64) -> (Vec<Item>, f32) {
        let small = para::line_height(META);
        let line = para::line_height(TEXT);
        let (mut items, mut y, mut day) = (Vec::with_capacity(t.messages.len() + 8), 12.0, None);
        for (i, msg) in t.messages.iter().enumerate() {
            let this_day = shaped.days.get(i).copied().unwrap_or_default();
            if day != Some(this_day) {
                day = Some(this_day);
                y += if items.is_empty() { 0.0 } else { 8.0 };
                items.push(Item::Day(y, when::day(msg.at, now).into()));
                y += 30.0;
            }
            // Keep each group sender with their own message, even when
            // two members wrote at nearly the same time.
            let run = |j: usize| {
                (msg.outgoing || !t.is_group()) && t.messages.get(j).is_some_and(|o: &Message| o.outgoing == msg.outgoing && (o.at - msg.at).abs() <= RUN && shaped.days.get(j) == Some(&this_day))
            };
            let (joins_above, joins_below) = (i > 0 && run(i - 1), run(i + 1));
            y += if joins_above { 2.0 } else { 8.0 };
            let balloon = match shaped.text.get(i).and_then(Option::as_ref) {
                Some(wr) => {
                    let (last_right, _) = wr.text.last_line();
                    // The time beside the last line where there's room,
                    // else under.
                    let time_under = last_right + wr.time_w > text_w;
                    let body = if time_under { wr.text.w.max(wr.time_w - 10.0) } else { wr.text.w.max(last_right + wr.time_w) };
                    let w = body.max(wr.sender.as_ref().map_or(0.0, |(_, width)| *width)).min(text_w) + 2.0 * PAD.0;
                    let sender = wr.sender.as_ref().map(|(name, _)| name.clone());
                    let h = wr.text.h + if time_under { small } else { 0.0 } + 2.0 * PAD.1 + if sender.is_some() { m::LABEL_ROW } else { 0.0 };
                    Balloon { y, w, h, ours: msg.outgoing, text: Some(wr.text.clone()), sender, time: wr.time.clone(), time_under, joins_above, joins_below, code: wr.code.clone(), index: i }
                }
                None => {
                    // As it was at another width, or by its length.
                    let (w, h) = shaped.was.get(i).copied().flatten().unwrap_or_else(|| {
                        let chars = msg.text.chars().count() as f32 * 6.6 + 62.0;
                        let lines = (chars / text_w).ceil().max(1.0) + msg.text.matches('\n').count() as f32;
                        let sender = if t.is_group() && !msg.outgoing { m::LABEL_ROW } else { 0.0 };
                        (chars.min(text_w) + 2.0 * PAD.0, lines * line + 2.0 * PAD.1 + sender)
                    });
                    Balloon {
                        y,
                        w: w.min(text_w + 2.0 * PAD.0),
                        h,
                        ours: msg.outgoing,
                        text: None,
                        sender: None,
                        time: SharedString::default(),
                        time_under: false,
                        joins_above,
                        joins_below,
                        code: None,
                        index: i,
                    }
                }
            };
            y += balloon.h + if balloon.code.is_some() { 26.0 } else { 0.0 };
            items.push(Item::Balloon(balloon));
        }
        (items, y + 12.0)
    }

    /// The conversation shown, laid out for a pane `width` wide (a
    /// heading for each day, each message a balloon) into `laid`: its
    /// height. Laid out again only when it, the width, the look, the
    /// clock's style or the day changed, or more of it was shaped: a
    /// frame otherwise costs it nothing. What's in view is shaped here;
    /// the rest a little a frame (`shape_more`).
    fn lay(&mut self, width: f32, cx: &mut Cx<Self>) -> f32 {
        self.talk_width = width;
        let Some(t) = self.thread() else {
            self.laid.borrow_mut().clear();
            *self.laid_for.borrow_mut() = None;
            return 0.0;
        };
        let p = theme::palette();
        let ink = style::card_ink(&p).text;
        let text_w = Self::text_width(width);
        let look = style::key((p.document_text, p.mode == olo_kit::palette::ThemeMode::Dark, t.is_group(), olo_kit::words::current().code));
        let now = when::now();
        let mut shaped = self.shaped.borrow_mut();
        let of = (t.key.clone(), text_w as u32, look, self.h24);
        if shaped.of != of {
            // (What it was is what's guessed by until it's shaped again;
            // another conversation's says nothing of this one.)
            let same = shaped.of.0 == of.0;
            let mut was = Vec::new();
            if same {
                was.resize(shaped.ids.len(), None);
                for item in self.laid.borrow().iter() {
                    if let Item::Balloon(bl) = item
                        && let Some(slot) = was.get_mut(bl.index)
                    {
                        *slot = Some((bl.w, bl.h));
                    }
                }
            }
            let (ids, days) = if same { (std::mem::take(&mut shaped.ids), std::mem::take(&mut shaped.days)) } else { (Vec::new(), Vec::new()) };
            *shaped = Shaped { of, text: vec![None; ids.len()], ids, days, count: 0, was };
        }
        shaped.hold(t);
        let laid_for: LaidFor = (t.key.clone(), t.messages.len(), t.messages.last().map(|m| (m.handle.clone(), m.read)), shaped.count, text_w as u32, look, self.h24, when::day_number(now));
        if let Some((was, height)) = &*self.laid_for.borrow()
            && *was == laid_for
        {
            return *height;
        }
        let (mut items, mut height) = self.arrange(t, text_w, &shaped, now);
        // What shows, shaped now: the foot of it where it's about to be
        // brought to its end, else where it's scrolled to.
        let view_h = f32::from(self.talk_scroll.bounds().size.height).max(400.0);
        let (from, to) = if self.to_end { (height - view_h - 200.0, height) } else { in_view(&self.talk_scroll, 200.0) };
        let showing: Vec<usize> = items
            .iter()
            .filter_map(|item| match item {
                Item::Balloon(bl) if bl.text.is_none() && bl.y + bl.h >= from && bl.y <= to => Some(bl.index),
                _ => None,
            })
            .collect();
        if !showing.is_empty() {
            for i in showing {
                Self::shape(&mut shaped, t, i, text_w, ink, self.h24);
            }
            (items, height) = self.arrange(t, text_w, &shaped, now);
        }
        let rough = shaped.count < t.messages.len();
        let laid_for: LaidFor = (laid_for.0, laid_for.1, laid_for.2, shaped.count, laid_for.4, laid_for.5, laid_for.6, laid_for.7);
        drop(shaped);
        *self.laid.borrow_mut() = items;
        *self.laid_for.borrow_mut() = Some((laid_for, height));
        if rough && !self.shaping {
            // (As the next frame starts: one slice a frame. Asked for at
            // once, they ran back to back inside one frame: 10 ms of it.)
            self.shaping = true;
            let me = cx.view_ref();
            cx.on_next_frame(move |cx| me.update(cx, |v: &mut Phone, cx| v.shape_more(cx)));
        }
        height
    }

    /// Shape some more of the conversation's messages, those nearest
    /// what shows first, for a few milliseconds; lay it out again, and
    /// keep what shows where it is (the messages above it are their true
    /// height now, not a guess). Again next frame while any are left.
    fn shape_more(&mut self, cx: &mut Cx<Self>) {
        self.shaping = false;
        let Some(t) = self.thread() else { return };
        let (from, _) = in_view(&self.talk_scroll, 0.0);
        let at_end = self.to_end || -f32::from(self.talk_scroll.offset().y) >= f32::from(self.talk_scroll.max_offset().height) - 4.0;
        // The first balloon showing: what's held where it is.
        let anchor = self.laid.borrow().iter().find_map(|item| match item {
            Item::Balloon(bl) if bl.y + bl.h >= from => Some((bl.index, bl.y)),
            _ => None,
        });
        let middle = anchor.map_or(t.messages.len().saturating_sub(1), |(i, _)| i);
        let p = theme::palette();
        let (ink, text_w) = (style::card_ink(&p).text, Self::text_width(self.talk_width));
        let began = std::time::Instant::now();
        {
            let mut shaped = self.shaped.borrow_mut();
            // (Outwards from what shows: below it, above it, in turn.)
            let n = t.messages.len();
            for step in 0..n {
                for i in [middle.checked_add(step), middle.checked_sub(step)].into_iter().flatten().filter(|i| *i < n) {
                    Self::shape(&mut shaped, t, i, text_w, ink, self.h24);
                }
                if began.elapsed() >= SHAPING {
                    break;
                }
            }
        }
        // Laid out with what's shaped now, and held in place.
        let width = self.talk_width;
        self.lay(width, cx);
        if at_end {
            self.to_end = true;
        } else if let Some((index, was)) = anchor {
            let now_at = self.laid.borrow().iter().find_map(|item| match item {
                Item::Balloon(bl) if bl.index == index => Some(bl.y),
                _ => None,
            });
            if let Some(y) = now_at.filter(|y| (y - was).abs() > 0.5) {
                let at = self.talk_scroll.offset();
                self.talk_scroll.set_offset_once_laid_out(cx, point(at.x, at.y - px(y - was)));
            }
        }
        cx.invalidate();
    }

    /// The addresses explain which people with the same name are in the group.
    fn group_members(&self) -> Element {
        let members = self.thread().map(Conversation::members).unwrap_or_default();
        let mut rows = div().w_full().flex().flex_col().gap(px(m::SPACING)).p(px(m::WINDOW_INSET));
        if members.is_empty() {
            rows = rows.child(StringView::new("Unknown").dim(true));
        }
        for member in members {
            let label = member.label();
            let mut row = div().flex().flex_col().flex_shrink_0().child(StringView::new(label.to_owned()).bold(true).wrap(true));
            if label != member.address {
                row = row.child(StringView::new(member.address.clone()).dim(true).wrap(true));
            }
            rows = rows.child(row);
        }
        ScrollView::new(&self.address_scroll).border(false).auto_hide(true).background(style::card_paper(&theme::palette()).0).child(rows).into_element()
    }

    /// The conversation, with a composer only for a direct recipient.
    fn talk(&mut self, width: f32, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let dark = p.mode == olo_kit::palette::ThemeMode::Dark;
        let h = f32::from(cx.viewport_size().height);
        if (h - self.talk_h).abs() > 0.5 {
            // (At its end as last laid out, or all of it showing: kept at
            // its end at the new height.)
            if -self.talk_scroll.offset().y >= self.talk_scroll.max_offset().height - px(2.0) {
                self.to_end = true;
            }
            self.talk_h = h;
        }
        let (name, detail, group) = if let Some(t) = self.thread().filter(|t| t.is_group()) {
            let title = if self.show_members { "Members" } else { "Group conversation" };
            (olo_kit::words::tr(title).to_owned(), t.name.clone(), true)
        } else if let Some((address, name)) = self.writing_to() {
            (name, address, false)
        } else {
            // A conversation saved earlier may have disappeared.
            return div().size_full().child(EmptyState::new("No conversation chosen").icon("phone").detail("Choose a conversation from the list, or start one with New.")).into_element();
        };
        let (shadow, panel, ink, dim) = (c(p.shadow), c(p.panel_background), c(p.panel_text), style::secondary_text(&p));
        let h_name = name.clone();
        let under = if group || named(&name) { detail.clone() } else { String::new() };
        let members = group.then(|| {
            Button::new(if self.show_members { "Conversation" } else { "Members" }).id("group-members").on_click(cx.listener(|v: &mut Phone, _: &ClickEvent, cx| {
                v.command("members", cx);
            }))
        });
        let reserve = members.as_ref().map_or(0., |button| button.natural_width() + m::SPACING);
        // (One at a time: the way back to the list at its left, the
        // picture after it.)
        let back = self.back(cx);
        let lead = if back.is_some() { m::CONTROL_HEIGHT + 8.0 } else { 0.0 };
        let header = canvas(move |g, b: Bounds<Pixels>| {
            style::fill_rect(g, b, panel);
            // (Its own lines: a name over a number isn't held level with
            // the list's buttons beside it.)
            olo_kit::review::own_grid(g, b);
            let pic = Bounds { origin: point(b.origin.x + px(12.0 + lead), b.center().y - px(18.0)), size: size(px(36.0), px(36.0)) };
            thread_picture(g, pic, &h_name, &detail, dark, group);
            let (x, room) = (pic.right() + px(12.0), b.right() - pic.right() - px(24.0 + reserve));
            if under.is_empty() {
                style::label_fit(g, x, b.center().y, Align::Left, h_name.clone(), style::PLAIN_SIZE + 1.0, style::ui_font(FontWeight::BOLD), ink, room);
            } else {
                // (The name level with the list's buttons beside it.)
                let base1 = style::baseline_at(g, b.origin.y + px(22.0), style::PLAIN_SIZE + 1.0);
                let base2 = style::baseline_at(g, b.origin.y + px(40.0), style::DETAIL_SIZE);
                style::label_on_baseline_fit(g, x, base1, Align::Left, h_name.clone(), style::PLAIN_SIZE + 1.0, style::ui_font(FontWeight::BOLD), ink, room);
                style::label_on_baseline_fit(g, x, base2, Align::Left, under.clone(), style::DETAIL_SIZE, style::ui_font(FontWeight::NORMAL), dim, room);
            }
            style::hline(g, b.left(), b.right(), b.bottom() - style::hairline(g), shadow.opacity(0.5));
            let label = Bounds { origin: point(x, b.top()), size: size(room, b.size.height) };
            agent::record(g, agent::Node { role: "Heading", value: Some(detail.clone().into()), ..agent::Node::label(h_name.clone(), label) });
        })
        .size_full();
        let top = px(((HEADER - m::CONTROL_HEIGHT) / 2.0).round());
        let header = div()
            .relative()
            .w_full()
            .h(px(HEADER))
            .flex_shrink_0()
            .child(header)
            .children(back.map(|b| div().absolute().left(px(8.)).top(top).child(b)))
            .children(members.map(|button| div().absolute().right(px(m::SPACING)).top(top).child(button)));
        let column = div().size_full().flex().flex_col().child(header);
        if group && self.show_members {
            return column.child(div().flex_1().min_h_0().child(self.group_members())).into_element();
        }

        // The balloons.
        let height = self.lay(width, cx);
        let laid = self.laid.clone();
        let look = Look::of(&p);
        let scroll = self.talk_scroll.clone();
        let balloons = cx.canvas(move |v: &Phone, g, b| {
            let Some(t) = v.thread() else { return };
            // (Its own spacing: a run's balloons sit close on purpose.)
            olo_kit::review::own_grid(g, b);
            // Those in view (they're in order down the page).
            let (from, to) = in_view(&scroll, 60.0);
            let laid = laid.borrow();
            let top_of = |item: &Item| match item {
                Item::Day(y, _) => *y,
                Item::Balloon(bl) => bl.y,
            };
            let first = laid.partition_point(|item| top_of(item) < from - 400.0);
            for item in laid[first..].iter().take_while(|item| top_of(item) <= to) {
                match item {
                    Item::Day(y, text) => {
                        let r = Bounds { origin: point(b.origin.x, b.origin.y + px(*y)), size: size(b.size.width, px(22.0)) };
                        if *y + 22.0 >= from {
                            let w = style::pill_width(text, META + 0.5, &style::ui_font(FontWeight::BOLD));
                            style::pill(g, r.center().x - px(w / 2.0), r.center().y, text, META + 0.5, style::ui_font(FontWeight::BOLD), look.day, look.day_text);
                            agent::record(g, agent::Node { role: "Heading", ..agent::Node::label(text.clone(), r) });
                        }
                    }
                    Item::Balloon(bl) => {
                        let r = balloon_at(bl, b);
                        if bl.y + bl.h + 26.0 < from {
                            continue;
                        }
                        look.paint(g, bl, r);
                        if bl.code.is_some() {
                            let (chip, words) = code_chip(bl, b);
                            style::pill(g, chip.origin.x, chip.center().y, &words, META + 0.5, style::ui_font(FontWeight::BOLD), look.chip, look.chip_text);
                            agent::record(g, agent::Node::button(words, chip));
                        }
                        if let Some(m) = t.messages.get(bl.index) {
                            let who = speaker(t, m);
                            agent::record(g, agent::Node { role: "ListItem", value: Some(bl.time.clone()), ..agent::Node::label(olo_kit::tr!("{}: {}", who, &m.text), r) });
                        }
                    }
                }
            }
        });
        let (click_laid, menu_laid) = (self.laid.clone(), self.laid.clone());
        let talk = div()
            .id("balloons")
            .w_full()
            .h(px(height))
            .flex_shrink_0()
            // A code's Copy.
            .on_click(cx.listener(move |v: &mut Phone, e: &ClickEvent, cx| {
                if !e.standard_click() {
                    return;
                }
                let b = cx.listener_bounds();
                let hit = click_laid.borrow().iter().find_map(|item| match item {
                    Item::Balloon(bl) if bl.code.is_some() && code_chip(bl, b).0.contains(&e.position()) => bl.code.clone(),
                    _ => None,
                });
                if let Some(code) = hit {
                    olo_kit::clipboard::write(ClipboardItem::new_string(code));
                    v.trouble = None;
                    cx.invalidate();
                }
            }))
            // A balloon's own menu: its words copied.
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |v: &mut Phone, e: &MouseDownEvent, cx| {
                    let b = cx.listener_bounds();
                    let hit = menu_laid.borrow().iter().find_map(|item| match item {
                        Item::Balloon(bl) if balloon_at(bl, b).contains(&e.position) => Some((bl.index, bl.code.clone())),
                        _ => None,
                    });
                    let Some((index, code)) = hit else { return };
                    let Some(t) = v.thread() else { return };
                    let Some(message) = t.messages.get(index) else { return };
                    let (text, handle, key, phone) = (message.text.clone(), message.handle.clone(), t.key.clone(), v.state.path.clone());
                    let mut menu = Menu::new("").item("Copy", "copy");
                    if code.is_some() {
                        menu = menu.item("Copy Code", "copy-code");
                    }
                    if !t.is_group() {
                        use olo_kit::words::tr_keyed;
                        let mut react = Menu::new("React");
                        // Only the menu labels change language. The phone sends the text in Phone::react.
                        for (emoji, what) in [
                            ("❤️", tr_keyed("Love reaction", "Love")),
                            ("👍", tr_keyed("Like reaction", "Like")),
                            ("👎", tr_keyed("Dislike reaction", "Dislike")),
                            ("😂", tr_keyed("Laugh reaction", "Laugh")),
                            ("‼️", tr_keyed("Emphasize reaction", "Emphasize")),
                            ("❓", tr_keyed("Question reaction", "Question")),
                        ] {
                            react = react.item(format!("{emoji}  {what}"), format!("react:{emoji}"));
                        }
                        menu = menu.separator().submenu(react.separator().item("Other…", "react-other")).enabled(v.state.paired() || v.demo);
                    }
                    let to = cx.messenger();
                    olo_kit::menu::context_menu(cx, menu, e.position, move |command, _| {
                        if let Some(emoji) = command.strip_prefix("react:") {
                            to.send(Msg::Reacted { phone: phone.clone(), key: key.clone(), index, handle: handle.clone(), emoji: emoji.to_owned() });
                            return;
                        }
                        if command == "react-other" {
                            let (to, key, phone, handle) = (to.clone(), key.clone(), phone.clone(), handle.clone());
                            std::thread::spawn(move || {
                                if let Some(emoji) = olo_kit::pick_emoji() {
                                    to.send(Msg::Reacted { phone, key, index, handle, emoji });
                                }
                            });
                            return;
                        }
                        let what = if command == "copy-code" { code.clone().unwrap_or_default() } else { text.clone() };
                        olo_kit::clipboard::write(ClipboardItem::new_string(what));
                    });
                }),
            )
            .child(balloons.size_full());
        let inner: Element = if height > 24.0 {
            talk.into_element()
        } else if group {
            div().p(px(m::WINDOW_INSET)).child(StringView::new("No messages here yet.").dim(true)).into_element()
        } else {
            div()
                .p(px(m::WINDOW_INSET))
                .child(StringView::new(olo_kit::tr!("No messages with {} yet. What you write below goes as a text message from your phone.", name)).dim(true).wrap(true))
                .into_element()
        };
        let scroller = ScrollView::new(&self.talk_scroll).border(false).auto_hide(true).background(style::card_paper(&p).0).on_scroll(cx.listener(|_: &mut Phone, _, cx| cx.invalidate())).child(inner);
        if std::mem::take(&mut self.to_end) {
            // (Once it's laid out at its new height.)
            let handle = self.talk_scroll.clone();
            cx.after_do(Duration::ZERO, move |_: &mut Phone, cx| {
                handle.scroll_to_bottom(cx);
                cx.invalidate();
            });
        }

        let rule = canvas(move |g, b| style::hline(g, b.left(), b.right(), b.top(), shadow.opacity(0.5))).w_full().h(px(0.0)).flex_shrink_0();
        let column = column.child(div().flex_1().min_h_0().child(scroller)).child(rule);
        if group {
            let note = StringView::new("Reply to this group on your phone.").wrap(true).dim(true);
            return column.child(div().w_full().flex_shrink_0().px(px(m::WINDOW_INSET)).py(px(m::SPACING)).bg(panel).child(note)).into_element();
        }

        // The field, as tall as its lines (six at most), and Send.
        let field_w = (width - 2.0 * m::WINDOW_INSET - SEND - m::SPACING - 28.0).max(80.0);
        let lines = self.draft.read(cx).rows_at(px(field_w)).min(6);
        let line = f32::from(TextField::line_height_for(cx.scale_factor(), TEXT));
        let field_h = (lines as f32 * line + 16.0).max(SEND);
        let can_send = !self.sending && !self.draft.read(cx).text().trim().is_empty() && (self.demo || self.state.link == Link::Ready);
        let (well, edge) = (c(p.document_background), c(p.shadow).opacity(0.55));
        let field = div()
            .relative()
            .flex_1()
            .min_w_0()
            .h(px(field_h))
            .child(
                canvas(move |g, b: Bounds<Pixels>| {
                    let r = style::snap(g, b);
                    g.paint_quad(quad(r, Corners::all(px(SEND / 2.0)), well, style::hairline(g), edge, BorderStyle::Solid));
                })
                .absolute()
                .inset_0(),
            )
            .child(div().size_full().px(px(14.0)).py(px(8.0)).child(&self.draft));
        let accent = c(p.keyboard_navigation);
        let sending = self.sending;
        let send = div()
            .id("send")
            .w(px(SEND))
            .h(px(SEND))
            .flex_shrink_0()
            .cursor(if can_send { CursorStyle::PointingHand } else { CursorStyle::Arrow })
            .on_click(cx.listener(move |v: &mut Phone, e: &ClickEvent, cx| {
                if e.standard_click() && can_send {
                    v.send_typed(cx);
                }
            }))
            .child(
                canvas(move |g, b: Bounds<Pixels>| {
                    let r = style::snap_centred(g, b.center(), SEND, SEND);
                    let cc = r.center();
                    let fill = if can_send { accent } else { accent.opacity(0.35) };
                    g.paint_sector(cc, px(0.0), px(SEND / 2.0), 0.0, std::f32::consts::TAU, fill);
                    // An arrow up.
                    let at = |dx: f32, dy: f32| point(cc.x + px(dx), cc.y + px(dy));
                    g.paint_segments(&[(at(0.0, 6.5), at(0.0, -6.0)), (at(-5.5, -0.5), at(0.0, -6.0)), (at(5.5, -0.5), at(0.0, -6.0))], px(2.0), true, white());
                    let mut node = agent::Node::button(if sending { olo_kit::words::tr("Sending…") } else { olo_kit::words::tr("Send") }, r);
                    node.enabled = can_send;
                    agent::record(g, node);
                })
                .size_full(),
            );
        let mut bottom = div().flex().flex_col().gap(px(m::TIGHT)).px(px(m::WINDOW_INSET)).pt(px(m::SPACING)).pb(px(m::WINDOW_INSET)).bg(c(p.panel_background)).flex_shrink_0();
        if let Some(why) = &self.trouble {
            bottom = bottom.child(StringView::new(olo_kit::tr!("Not sent: {}", why)).color(style::failure_ink(&p, p.panel_background)).wrap(true));
        }
        bottom = bottom.child(div().flex().flex_row().items_end().gap(px(m::SPACING)).child(field).child(send));
        column.child(bottom).into_element()
    }
}

/// Where a balloon is in the conversation's drawing `b`: ours to its
/// right, theirs to its left.
fn balloon_at(bl: &Balloon, b: Bounds<Pixels>) -> Bounds<Pixels> {
    let x = if bl.ours { b.right() - px(14.0 + bl.w) } else { b.origin.x + px(14.0) };
    Bounds { origin: point(x, b.origin.y + px(bl.y)), size: size(px(bl.w), px(bl.h)) }
}

/// The Copy button under a balloon with a code.
fn code_chip(bl: &Balloon, b: Bounds<Pixels>) -> (Bounds<Pixels>, String) {
    let r = balloon_at(bl, b);
    let words = olo_kit::tr!("Copy {}", bl.code.as_deref().unwrap_or_default());
    let w = style::pill_width(&words, META + 0.5, &style::ui_font(FontWeight::BOLD));
    (Bounds { origin: point(r.origin.x + px(2.0), r.bottom() + px(4.0)), size: size(px(w), px(style::pill_height(META + 0.5))) }, words)
}

/// A conversation's colours.
#[derive(Clone)]
struct Look {
    theirs: Hsla,
    theirs_edge: Hsla,
    ours: Hsla,
    ours_edge: Hsla,
    dim: Hsla,
    /// A time on what the person sent: at least 4.5 to 1 on its blue,
    /// which `dim`, made for an incoming balloon, isn't.
    ours_dim: Hsla,
    lift: Hsla,
    day: Hsla,
    day_text: Hsla,
    chip: Hsla,
    chip_text: Hsla,
}

impl Look {
    fn of(p: &olo_kit::palette::Palette) -> Look {
        let ink = style::card_ink(p);
        let dark = p.mode == olo_kit::palette::ThemeMode::Dark;
        let (_, card) = style::card_paper(p);
        let ours = olo_kit::palette::mix(card, p.keyboard_navigation, if dark { 0.30 } else { 0.15 });
        let ours = olo_kit::palette::readable(ours, p.document_text, 4.5);
        Look {
            theirs: ink.card,
            theirs_edge: ink.edge,
            ours: c(ours),
            ours_edge: c(olo_kit::palette::mix(ours, p.keyboard_navigation, 0.35)),
            dim: ink.dim,
            ours_dim: c(olo_kit::palette::readable(olo_kit::palette::mix(ours, p.document_text, if dark { 0.72 } else { 0.60 }), ours, 4.5)),
            lift: hsla(0.0, 0.0, 0.0, if dark { 50.0 } else { 14.0 } / 255.0),
            day: style::day_pill(p).0,
            day_text: style::day_pill(p).1,
            chip: c(p.keyboard_navigation),
            chip_text: white(),
        }
    }

    /// A balloon at `r`: its corners full, or small where it joins its
    /// neighbour on the side it keeps to; a soft lift under it; its
    /// text, and its time.
    fn paint(&self, g: &mut Painter, bl: &Balloon, r: Bounds<Pixels>) {
        let (full, small) = (px(RADIUS), px(JOINED));
        let (above, below) = (if bl.joins_above { small } else { full }, if bl.joins_below { small } else { full });
        let corners = if bl.ours {
            Corners { top_left: full, top_right: above, bottom_left: full, bottom_right: below }
        } else {
            Corners { top_left: above, top_right: full, bottom_left: below, bottom_right: full }
        };
        let br = style::snap(g, r);
        let s = g.scale_factor();
        let lift = Bounds { origin: point(br.origin.x, br.origin.y + px(s.round().max(1.0) / s)), size: br.size };
        g.paint_quad(quad(lift, corners, self.lift, px(0.0), transparent_black(), BorderStyle::Solid));
        let (face, edge) = if bl.ours { (self.ours, self.ours_edge) } else { (self.theirs, self.theirs_edge) };
        g.paint_quad(quad(br, corners, face, style::hairline(g), edge, BorderStyle::Solid));
        // (Not shaped yet: its balloon alone, for the frame or two it takes.)
        let Some(text) = &bl.text else { return };
        let mut start = point(br.origin.x + px(PAD.0), br.origin.y + px(PAD.1));
        if let Some(sender) = &bl.sender {
            // Fit the label in the width reserved for it. Snapping the
            // balloon's two edges can shorten that width by a pixel.
            let room = px(bl.w - 2. * PAD.0);
            style::label_fit(g, start.x, start.y + px(m::LABEL_ROW / 2.), Align::Left, sender.clone(), style::DETAIL_SIZE, style::ui_font(FontWeight::BOLD), self.dim, room);
            start.y += px(m::LABEL_ROW);
        }
        text.paint(g, start);
        // Its time: at the balloon's foot, on the right.
        let small_h = para::line_height(META);
        let cy = br.bottom() - px(PAD.1 + small_h / 2.0) + px(if bl.time_under { 0.0 } else { 1.0 });
        style::label(g, br.right() - px(PAD.0), cy, Align::Right, bl.time.clone(), META, style::ui_font(FontWeight::NORMAL), if bl.ours { self.ours_dim } else { self.dim });
    }
}

#[cfg(test)]
mod tel_tests {
    /// A `tel:` link's number, as found in text or written by hand.
    #[test]
    fn a_links_number() {
        assert_eq!(super::tel_number("tel:+16505550100").as_deref(), Some("+1 (650) 555-0100"));
        assert_eq!(super::tel_number("TEL:+1-650-555-0100;ext=12").as_deref(), Some("+1 (650) 555-0100"));
        assert_eq!(super::tel_number("tel:650-555-0100").as_deref(), Some("(650) 555-0100"));
        assert_eq!(super::tel_number("tel:%2B44%2020%207946%200018").as_deref(), Some("+44 20 7946 0018"));
        assert_eq!(super::tel_number("tel:+49-30-901820").as_deref(), Some("+49 30 901820"));
        for not in ["tel:", "tel:12", "tel:+1650x", "mailto:a@b.org", "+16505550100", "tel:+1650555*0100#"] {
            assert_eq!(super::tel_number(not), None, "{not}");
        }
    }
}

#[cfg(test)]
mod look_tests {
    use super::*;

    fn family() -> Conversation {
        use phone::{GroupMessage, Participant};
        let mira = Participant { name: "Mira".into(), address: "+12025550111".into() };
        let jun = Participant { name: "Jun".into(), address: "jun@example.invalid".into() };
        let at = when::now() - 60;
        let message = |handle: &str, text: &str, sender: Option<Participant>, outgoing| Message {
            handle: handle.into(),
            at,
            text: text.into(),
            outgoing,
            group: Some(GroupMessage { sender, recipients: vec![mira.clone(), jun.clone()], ..Default::default() }),
            ..Default::default()
        };
        Conversation {
            key: "group:family".into(),
            name: "Mira, Jun".into(),
            messages: vec![message("a", "Dinner?", Some(mira.clone()), false), message("b", "Yes", None, true), message("c", "At six", None, false)],
            ..Default::default()
        }
    }

    #[test]
    fn the_empty_conversation_names_the_new_button_in_german() {
        use olo_kit::lint;
        crate::test_language::in_language("de", || {
            let _lint = lint::Lint::new();
            let window = olo_kit::open_window(WindowOptions::new("Phone", 400., 220.), |cx| {
                let phone = Phone::for_lint(cx, LintState::Nothing);
                phone.side.show_rest();
                phone
            });
            let nodes = lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
            let labels = nodes.iter().filter(|n| n.role == "Label" && !n.offscreen).filter_map(|n| n.name.as_deref()).collect::<Vec<_>>();
            assert!(labels.contains(&"Keine Unterhaltung ausgewählt") && labels.iter().any(|s| s.contains("„Neu“")), "{labels:#?}");
            let back = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("Zurück zu den Unterhaltungen")).unwrap();
            assert!(back.x >= m::WINDOW_INSET, "{back:?}");
            let at = point(px(back.x + back.width / 2.), px(back.y + back.height / 2.));
            lint::drawn(&window, move |cx| cx.headless_click(at)).recv_timeout(lint::HANG_GUARD).unwrap();
            let list = lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
            window.close();
            assert!(list.iter().any(|n| n.role == "Button" && !n.offscreen && n.name.as_deref() == Some("Neu")), "{list:#?}");
        });
    }

    #[test]
    fn the_unpaired_phone_explains_both_lists_without_assuming_an_iphone() {
        use olo_kit::lint;
        crate::test_language::in_language("de", || {
            let _lint = lint::Lint::new();
            let window = olo_kit::open_window(WindowOptions::new("Phone", 790., 360.), |cx| {
                let mut phone = Phone::for_lint(cx, LintState::Nothing);
                phone.demo = false;
                phone.state = PhoneState { pid: 1, ..Default::default() };
                phone.threads.clear();
                phone.contacts.clear();
                phone
            });
            let labels = || lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes.into_iter().filter(|n| n.role == "Label" && !n.offscreen).filter_map(|n| n.name).collect::<Vec<_>>());
            let messages = labels();
            window.update(|v, cx| {
                assert!(v.command("tab:contacts", cx));
            });
            let contacts = labels();
            window.close();
            assert!(messages.iter().any(|s| s == "Hier sehen Sie Ihre Nachrichten, sobald Ihr Telefon verbunden ist."), "{messages:?}");
            assert!(contacts.iter().any(|s| s.starts_with("Ihre Kontakte erscheinen hier, sobald Ihr Telefon sie freigibt")), "{contacts:?}");
        });
    }

    #[test]
    fn a_group_shows_members_and_senders_but_offers_only_copy_on_a_message() {
        use olo_kit::lint;
        crate::test_language::in_language("de", || {
            let _lint = lint::Lint::new();
            let window = olo_kit::open_window(WindowOptions::new("Phone", 407., 480.), |cx| {
                let mut phone = Phone::for_lint(cx, LintState::Nothing);
                phone.threads = vec![family()];
                phone.open_thread("group:family", cx);
                phone
            });
            lint::settle(&window);
            window.update(|v, cx| {
                v.command("sidebar", cx);
            });
            lint::settle(&window);
            let group = lint::nodes(&window).into_iter().find(|n| n.role == "Button" && n.name.as_deref().is_some_and(|s| s.contains("Mira, Jun"))).expect("the selected group in the list");
            let at = point(px(group.x + group.width / 2.), px(group.y + group.height / 2.));
            lint::drawn(&window, move |cx| cx.headless_click(at)).recv_timeout(lint::HANG_GUARD).unwrap();
            lint::settle(&window);
            let nodes = lint::nodes(&window);
            assert!(nodes.iter().any(|n| n.role == "Heading" && n.value.as_deref() == Some("Mira, Jun")));
            assert!(nodes.iter().any(|n| n.name.as_deref() == Some(olo_kit::words::tr("Reply to this group on your phone."))));
            assert!(!nodes.iter().any(|n| n.role == "TextInput" || n.name.as_deref() == Some("Senden")));
            let incoming = nodes.iter().find(|n| n.role == "ListItem" && n.name.as_deref() == Some("Mira: Dinner?")).unwrap();
            assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Unbekannter Absender: At six")));
            for scale in [1.25, 1.5, 1.75, 2., 1.] {
                lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
                lint::until_drawn(&window, "the group conversation scale", move |_, cx| cx.scale_factor() == scale);
                let words = lint::drawn(&window, olo_kit::review::drawn_text);
                for label in ["Mira", "Unbekannter Absender"] {
                    assert!(words.iter().any(|s| s.label == label), "{label} missing at {scale}× in {words:?}");
                }
            }
            let at = point(px(incoming.x + incoming.width / 2.), px(incoming.y + incoming.height / 2.));
            lint::drawn(&window, move |cx| cx.headless_button(at, MouseButton::Right, true)).recv_timeout(lint::HANG_GUARD).unwrap();
            let menu = lint::drawn(&window, |cx| olo_kit::menu::shown(cx).unwrap().entries(APP_ID));
            window.close();
            assert!(menu.entries.iter().any(|e| e.command == "copy"));
            assert!(!menu.entries.iter().any(|e| e.command.starts_with("react")));
        });
    }

    #[test]
    fn the_german_reaction_menu_keeps_the_emoji_commands() {
        use olo_kit::lint;
        crate::test_language::in_language("de", || {
            let _lint = lint::Lint::new();
            let window = olo_kit::open_window(WindowOptions::new("Phone", 440., 480.), |cx| Phone::for_lint(cx, LintState::Conversation));
            lint::settle(&window);
            let message = lint::nodes(&window).into_iter().rfind(|n| n.role == "ListItem" && !n.offscreen).expect("a visible demo message");
            let at = point(px(message.x + message.width / 2.), px(message.y + message.height / 2.));
            lint::drawn(&window, move |cx| cx.headless_button(at, MouseButton::Right, true)).recv_timeout(lint::HANG_GUARD).unwrap();
            let menu = lint::drawn(&window, |cx| olo_kit::menu::shown(cx).unwrap().entries(APP_ID));
            window.close();
            for (emoji, label) in [("❤️", "Gefällt mir sehr"), ("👍", "Gefällt mir"), ("👎", "Gefällt mir nicht"), ("😂", "Lachen"), ("‼️", "Betonen"), ("❓", "Nachfragen")] {
                let command = format!("react:{emoji}");
                let item = menu.entries.iter().find(|e| e.command == command && e.enabled).unwrap();
                assert_eq!(item.label.strip_prefix(emoji).map(str::trim), Some(label));
            }
        });
    }

    #[test]
    fn opening_and_archiving_a_group_never_redirects_a_private_draft() {
        let mut lint = olo_kit::lint::Lint::new();
        let nodes = lint.tree_after(
            &WindowOptions::new("Phone", 1254., 223.),
            |cx| Phone::for_lint(cx, LintState::Nothing),
            |v, cx| {
                let direct = |key: &str, address: &str, name: &str| Conversation { key: key.into(), address: address.into(), name: name.into(), ..Default::default() };
                v.threads = vec![family(), direct("mira", "+12025550111", "Mira"), direct("jun", "jun@example.invalid", "Jun")];
                assert!(v.command("open:mira", cx));
                v.draft.update(cx, |f, cx| f.set_text("Only for Mira", cx));
                v.message(Msg::Launch(vec!["--open".into(), "group:family".into()]), cx);
                let copy = v.as_text();
                assert!(copy.contains("Mira: Dinner?") && copy.contains("Me: Yes") && copy.contains("Unknown sender: At six"), "{copy}");
                for cmd in ["send", "send:Never", "to:group:family", "to:Mira, Jun", "archive:Mira, Jun"] {
                    assert!(!v.command(cmd, cx), "{cmd}");
                }
                v.react(0, "👍", cx);
                assert_eq!(v.thread().unwrap().messages.len(), 3);
                assert!(v.archived.is_empty());
                v.threads.push(direct("mei", "+12025550112", "MÉI"));
                v.threads[0].name = "Méi, Jun".into();
                assert!(!v.command("archive:MÉI, JUN", cx));
                assert!(!v.command("archive:group:gone,jun", cx));
                assert!(v.archived.is_empty());
                assert!(v.command("archive:group:family,jun", cx));
                assert!(v.archived.contains_key("jun") && v.archived.contains_key("group:family"));
                assert!(v.command("unarchive:group:family,jun", cx));
                assert!(v.archived.is_empty());
                assert!(v.command("archive:group:family", cx));
                assert!(v.archived.contains_key("group:family"));
                assert!(v.command("unarchive:group:family", cx));
                assert!(v.command("to:jun@example.invalid", cx));
                assert!(v.draft.read(cx).text().is_empty());
                assert!(v.command("open:mira", cx));
                assert_eq!(v.draft.read(cx).text(), "Only for Mira");
                assert!(v.command("send", cx));
                assert_eq!(v.thread().unwrap().messages[0].text, "Only for Mira");
                let recipient = v.recipient("+12025550111");
                assert!(v.command("open:group:family", cx));
                v.message(Msg::Sent(Err("Disconnected".into()), "Retry with Mira".into(), recipient), cx);
                assert!(v.draft.read(cx).text().is_empty());
                assert!(v.command("open:mira", cx));
                assert_eq!(v.draft.read(cx).text(), "Retry with Mira");
                assert!(v.command("open:group:family", cx));
                assert!(v.command("members", cx));
            },
        );
        for address in ["+12025550111", "jun@example.invalid"] {
            assert!(nodes.iter().any(|n| n.name.as_deref() == Some(address)), "missing {address}: {nodes:?}");
        }
    }

    #[test]
    fn archives_follow_the_phone_and_full_address_in_the_conversation_reply() {
        let mut lint = olo_kit::lint::Lint::new();
        lint.tree_after(
            &options(),
            |cx| Phone::for_lint(cx, LintState::Nothing),
            |v, cx| {
                let at = when::now() - 100;
                let direct = |key: &str, address: &str, name: &str, at| Conversation {
                    key: key.into(),
                    address: address.into(),
                    name: name.into(),
                    messages: vec![Message { text: name.into(), at, read: true, ..Default::default() }],
                };
                let first = || vec![direct("2025550111", "+44 20 2555 0111", "Maple", at), direct("2025550112", "+12025550112", "Cedar", at), family()];
                let second = |at| vec![direct("2025550111", "+12025550111", "Jun", at), direct("2025550112", "+12025550112", "Iris", at), family()];
                let state = |path: &str| Msg::State(PhoneState { path: path.into(), link: Link::Ready, ..Default::default() });
                let load = |n, path: &str, address: &str, threads: Vec<Conversation>| {
                    let response = serde_json::json!({"ok":true, "owner":{"path":path, "address":address}, "conversations":threads});
                    Msg::Loaded(n, Ok(serde_json::from_value(response).unwrap()), Vec::new())
                };
                let (a, b) = ("02:00:00:00:F0:01", "02:00:00:00:F0:02");
                v.message(state("/test/one"), cx);
                v.message(load(v.asked, "/test/one", a, first()), cx);
                assert!(v.command("archive:Maple,Cedar,group:family", cx));
                assert!(v.listed(cx).is_empty());
                v.message(state("/test/two"), cx);
                v.message(load(v.asked, "/test/two", b, second(at)), cx);
                assert_eq!(v.listed(cx).len(), 3, "all three keys belong to the second phone");
                assert!(v.command("archive:Jun", cx));
                assert_eq!(v.listed(cx).len(), 2);
                v.message(load(v.asked, "/test/two", b, second(when::now() + 1)), cx);
                assert_eq!(v.listed(cx).len(), 3);
                // A different adapter can give the original phone a new object path.
                v.message(state("/test/other"), cx);
                v.message(load(v.asked, "/test/other", a, first()), cx);
                assert!(v.listed(cx).is_empty(), "new mail for Jun must leave Maple archived");
                // An old query can complete after the switch. A current
                // request can also reach the service after it switches again.
                v.message(load(v.asked.wrapping_sub(1), "/test/other", a, second(when::now() + 2)), cx);
                v.message(load(v.asked, "/test/two", b, second(at)), cx);
                assert!(v.listed(cx).is_empty());
                let mut changed = first();
                changed[0].address = "+442025550111".into();
                changed[1].address = "+442025550112".into();
                changed[2].name = "New group name".into();
                v.message(load(v.asked, "/test/other", a, changed), cx);
                let shown = v.listed(cx);
                assert_eq!(shown.len(), 1);
                assert_eq!(v.threads[shown[0]].name, "Cedar");
            },
        );
    }

    #[test]
    fn a_draft_cannot_follow_a_reused_key_to_another_phone() {
        let mut lint = olo_kit::lint::Lint::new();
        lint.tree_after(
            &options(),
            |cx| Phone::for_lint(cx, LintState::Nothing),
            |v, cx| {
                let first = PhoneState { path: "/test/first".into(), link: Link::Ready, ..Default::default() };
                let row = |address: &str| Conversation { key: "2025550111".into(), address: address.into(), ..Default::default() };
                v.message(Msg::State(first.clone()), cx);
                v.message(Msg::Loaded(v.asked, Ok(Box::new(phone::Reply { ok: true, conversations: Some(vec![row("+442025550111")]), ..Default::default() })), Vec::new()), cx);
                assert!(v.command("open:2025550111", cx));
                v.draft.update(cx, |f, cx| f.set_text("A", cx));
                v.message(Msg::State(PhoneState { link: Link::Away, ..first.clone() }), cx);
                v.message(Msg::State(first), cx);
                assert_eq!(v.writing_to().unwrap().0, "+442025550111");
                v.message(Msg::State(PhoneState { path: "/test/second".into(), link: Link::Ready, ..Default::default() }), cx);
                v.message(Msg::Loaded(v.asked, Ok(Box::new(phone::Reply { ok: true, conversations: Some(vec![row("+12025550111")]), ..Default::default() })), Vec::new()), cx);
                v.command("send", cx);
                assert!(v.threads[0].messages.is_empty());
                assert!(!v.draft.read(cx).text().is_empty());
                assert!(v.writing_to().is_none());
            },
        );
    }

    #[test]
    fn opening_a_conversation_waits_for_its_first_nonempty_list() {
        let mut lint = olo_kit::lint::Lint::new();
        lint.tree_after(
            &options(),
            |cx| Phone::for_lint(cx, LintState::Nothing),
            |v, cx| {
                // Model the launch while the service has no matching
                // row. All reads and refreshes use the synthetic lists.
                let launch = |v: &mut Phone, cx: &mut Cx<Phone>, who: &str| {
                    v.demo = false;
                    v.message(Msg::Launch(vec!["--open".into(), who.into()]), cx);
                    v.demo = true;
                };
                v.threads.clear();
                v.message(Msg::State(PhoneState { path: "/test/first".into(), link: Link::Ready, ..Default::default() }), cx);
                launch(v, cx, "Mira");
                v.message(Msg::Loaded(v.asked, Ok(Box::new(phone::Reply { ok: true, conversations: Some(Vec::new()), ..Default::default() })), Vec::new()), cx);
                let person = Conversation { key: "2025550111".into(), name: "Mira".into(), address: "+12025550111".into(), ..Default::default() };
                let later = Conversation { key: "3035550111".into(), name: "Jun".into(), address: "+13035550111".into(), ..Default::default() };
                let request = v.asked;
                let cached = || Msg::Loaded(request, Ok(Box::new(phone::Reply { ok: true, conversations: Some(vec![person.clone()]), ..Default::default() })), Vec::new());
                let current = || Msg::Loaded(request, Ok(Box::new(phone::Reply { ok: true, conversations: Some(vec![person.clone(), later.clone()]), ..Default::default() })), Vec::new());
                v.message(cached(), cx);
                assert_eq!(v.writing_to().unwrap().0, person.address);

                // A notification can arrive before its conversation
                // appears in the service's saved list.
                launch(v, cx, &later.key);
                v.message(cached(), cx);
                assert!(v.writing_to().is_none());
                v.message(current(), cx);
                assert_eq!(v.writing_to().unwrap().0, later.address);

                v.message(cached(), cx);
                launch(v, cx, &later.key);
                assert!(v.command("open:2025550111", cx));
                v.message(current(), cx);
                assert_eq!(v.writing_to().unwrap().0, person.address);

                v.message(cached(), cx);
                launch(v, cx, &later.key);
                v.message(Msg::State(PhoneState { path: "/test/second".into(), link: Link::Ready, ..Default::default() }), cx);
                v.message(current(), cx);
                assert!(v.writing_to().is_none());
            },
        );
    }

    #[test]
    fn the_phone_window_never_guesses_a_conversation_by_name() {
        let mut lint = olo_kit::lint::Lint::new();
        lint.tree_after(
            &options(),
            |cx| Phone::for_lint(cx, LintState::Nothing),
            |v, cx| {
                v.threads = vec![
                    Conversation { key: "2025550111".into(), name: "Mira".into(), address: "+12025550111".into(), ..Default::default() },
                    Conversation { key: "3035550111".into(), name: "Mira".into(), address: "+13035550111".into(), ..Default::default() },
                    Conversation { key: "4045550111".into(), name: "2025550111".into(), address: "+14045550111".into(), ..Default::default() },
                ];
                assert!(!v.command("open:Mira", cx));
                assert!(!v.command("archive:Mira", cx));
                assert!(v.archived.is_empty());
                v.message(Msg::Launch(vec!["--open".into(), "Mira".into()]), cx);
                assert!(v.thread().is_none());
                v.threads.reverse();
                assert!(v.command("open:2025550111", cx));
                assert_eq!(v.writing_to().unwrap().0, "+12025550111");
            },
        );
    }

    #[test]
    fn composing_to_an_international_number_does_not_reuse_a_different_country() {
        let mut lint = olo_kit::lint::Lint::new();
        lint.tree_after(
            &options(),
            |cx| Phone::for_lint(cx, LintState::Nothing),
            |v, cx| {
                v.threads = vec![Conversation { key: "2025550111".into(), name: "Mira".into(), address: "+12025550111".into(), ..Default::default() }];
                assert!(v.command("to:+44 20 2555 0111", cx));
                assert!(v.command("send:Meeting Friday", cx));
                let thread = v.thread().unwrap();
                assert_eq!(thread.address, "+44 20 2555 0111");
                assert_eq!(thread.messages.last().unwrap().text, "Meeting Friday");
                assert!(v.command("open:2025550111", cx));
                assert!(v.thread().unwrap().messages.is_empty());
                assert!(v.command("to:+44-20-2555-0111", cx));
                assert_eq!(v.thread().unwrap().messages.len(), 1);
            },
        );
    }

    #[test]
    fn a_contact_arriving_with_a_conversation_cannot_redirect_an_open_local_draft() {
        let mut lint = olo_kit::lint::Lint::new();
        lint.tree_after(
            &options(),
            |cx| Phone::for_lint(cx, LintState::Nothing),
            |v, cx| {
                let owner = phone::ConversationOwner { path: "/test/one".into(), address: "02:00:00:00:F0:01".into() };
                v.message(Msg::State(PhoneState { path: owner.path.clone(), link: Link::Ready, ..Default::default() }), cx);
                v.threads.clear();
                v.contacts.clear();
                assert!(v.command("to:2025550111", cx));
                v.draft.update(cx, |f, cx| f.set_text("Meet at six", cx));
                let thread = Conversation { key: "2025550111".into(), name: "Maple".into(), address: "+12025550111".into(), ..Default::default() };
                let reply = phone::Reply { ok: true, owner: Some(owner), conversations: Some(vec![thread]), ..Default::default() };
                let contact = Person { name: "Cedar".into(), phones: vec!["+442025550111".into()], ..Default::default() };
                v.message(Msg::Loaded(v.asked, Ok(Box::new(reply)), vec![contact]), cx);
                assert_eq!(v.writing_to().unwrap().0, "2025550111");
                assert!(v.command("send", cx));
                assert!(v.threads[0].messages.is_empty());
                assert!(v.trouble.is_some());
                assert_eq!(v.draft.read(cx).text(), "Meet at six");
            },
        );
    }

    #[test]
    fn a_contact_without_messages_can_make_a_local_recipient_ambiguous() {
        let mut lint = olo_kit::lint::Lint::new();
        lint.tree_after(
            &options(),
            |cx| Phone::for_lint(cx, LintState::Nothing),
            |v, cx| {
                v.threads = vec![Conversation { key: "2025550111".into(), address: "+12025550111".into(), ..Default::default() }];
                v.contacts = vec![Person { name: "Jun".into(), phones: vec!["+442025550111".into()], ..Default::default() }];
                assert!(v.command("to:2025550111", cx));
                assert!(v.command("send:A", cx));
                assert!(v.threads.iter().all(|t| t.messages.is_empty()));
                assert!(v.trouble.is_some());
                assert!(v.command("to:+12025550111", cx));
                assert!(v.command("send:A", cx));
                assert_eq!(v.threads[0].messages.len(), 1);
            },
        );
    }

    #[test]
    fn an_ambiguous_local_number_keeps_the_draft_for_correction() {
        crate::test_language::in_language("de", || {
            let mut lint = olo_kit::lint::Lint::new();
            let tree = lint.tree_after(
                &options(),
                |cx| Phone::for_lint(cx, LintState::Nothing),
                |v, cx| {
                    v.threads = vec![
                        Conversation { key: "2025550111".into(), name: "Mira".into(), address: "+12025550111".into(), ..Default::default() },
                        Conversation { key: "+442025550111".into(), name: "Jun".into(), address: "+442025550111".into(), ..Default::default() },
                    ];
                    assert!(v.command("to:(202) 555-0111", cx));
                    v.draft.update(cx, |f, cx| f.set_text("A", cx));
                    assert!(v.command("send", cx));
                    assert!(v.threads.iter().all(|t| t.messages.is_empty()));
                    assert!(!v.draft.read(cx).text().is_empty());
                },
            );
            assert!(tree.iter().any(|node| node.name.as_deref().is_some_and(|s| s.contains("Landesvorwahl"))));
            assert!(tree.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Senden")));
            assert!(tree.iter().any(|n| n.role == "Splitter" && n.name.as_deref() == Some("Unterhaltungen")));
            let archive = lint.tree_after(
                &options(),
                |cx| Phone::for_lint(cx, LintState::Nothing),
                |v, cx| {
                    v.threads.clear();
                    assert!(v.command("archive:show", cx));
                },
            );
            assert!(archive.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Zurück zu den Unterhaltungen")));
        });
    }

    #[test]
    fn the_russian_messages_tab_fits_beside_the_narrowest_contact_card() {
        crate::test_language::in_language("ru", || {
            let mut lint = olo_kit::lint::Lint::new();
            let found = lint.window(&WindowOptions::new("Phone", LIST_MIN + TALK_LEAST, 220.), |cx| {
                let mut phone = Phone::for_lint(cx, LintState::Contacts);
                phone.threads.clear();
                let name = "Mira at the Department of Geology and Environmental Studies, North Campus";
                phone.contacts = vec![Person { name: name.into(), phones: vec!["+13035550111".into()], emails: (1..=8).map(|i| format!("mira{i}@example.invalid")).collect() }];
                phone.shown = Shown::Contact { name: name.into(), address: "+13035550111".into() };
                phone
            });
            assert!(!found.iter().any(|f| matches!(f.kind.as_str(), "text-cut" | "cramped" | "near-level" | "uneven-gaps")), "{found:#?}");
        });
    }

    #[test]
    fn a_second_contact_with_the_same_name_opens_the_chosen_addresses() {
        use olo_kit::lint;
        let _lint = lint::Lint::new();
        for (width, height) in [(1254., 226.), (407., 753.)] {
            let window = olo_kit::open_window(WindowOptions::new("Phone", width, height), |cx| {
                let mut phone = Phone::for_lint(cx, LintState::Contacts);
                phone.shown = Shown::Nothing;
                phone.threads.clear();
                phone.contacts = ["+12025550111", "+13035550111"].into_iter().map(|n| Person { name: "Mira".into(), phones: vec![n.into()], emails: vec![format!("{n}@example.invalid")] }).collect();
                phone
            });
            lint::settle(&window);
            let row = lint::nodes(&window).into_iter().find(|n| n.name.as_deref() == Some("Mira") && n.value.as_deref().is_some_and(|s| s.starts_with("+1303"))).unwrap();
            let at = point(px(row.x + row.width / 2.), px(row.y + row.height / 2.));
            lint::drawn(&window, move |cx| cx.headless_click(at)).recv_timeout(lint::HANG_GUARD).unwrap();
            lint::settle(&window);
            let tree = lint::nodes(&window);
            assert!(tree.iter().any(|n| n.name.as_deref() == Some("+13035550111")));
            assert!(!tree.iter().any(|n| n.name.as_deref() == Some("+12025550111")));
            let buttons: Vec<_> = tree.iter().filter(|n| !n.offscreen && n.role == "Button" && n.name.as_deref() == Some(olo_kit::words::tr("Message"))).collect();
            assert_eq!(buttons.len(), 2, "{width} by {height}");
            assert!(buttons.iter().all(|n| n.height >= m::CONTROL_HEIGHT - 1. && n.y + n.height <= height));
            assert!(tree.iter().any(|n| !n.offscreen && n.role == "Button" && n.name.as_deref() == Some(olo_kit::words::tr("Call")) && n.height >= m::CONTROL_HEIGHT - 1.));
            let message = buttons[1];
            let at = point(px(message.x + message.width / 2.), px(message.y + message.height / 2.));
            lint::drawn(&window, move |cx| cx.headless_click(at)).recv_timeout(lint::HANG_GUARD).unwrap();
            lint::settle(&window);
            assert!(lint::nodes(&window).iter().any(|n| n.role == "Heading" && n.value.as_deref() == Some("+13035550111@example.invalid")));
            window.close();
        }
    }

    #[test]
    fn a_long_contact_card_can_reach_its_last_address_by_keyboard() {
        use olo_kit::lint;
        const NAME: &str = "Mira at the Department of Geology and Environmental Studies, North Campus";
        let _lint = lint::Lint::new();
        let window = olo_kit::open_window(WindowOptions::new("Phone", 407., 226.), |cx| {
            let mut phone = Phone::for_lint(cx, LintState::Contacts);
            phone.threads.clear();
            phone.contacts = vec![Person { name: NAME.into(), phones: vec!["+12025550111".into()], emails: (1..=8).map(|i| format!("mira{i}@example.invalid")).collect() }];
            phone.shown = Shown::Contact { name: NAME.into(), address: "+12025550111".into() };
            phone
        });
        lint::settle(&window);
        let mut reached = false;
        for _ in 0..18 {
            lint::drawn(&window, |cx| cx.focus_next(false));
            let tree = lint::nodes(&window);
            let Some(button) = tree.iter().find(|n| n.focused && n.role == "Button" && n.name.as_deref() == Some(olo_kit::words::tr("Message"))) else { continue };
            assert!(!button.offscreen && button.height >= m::CONTROL_HEIGHT - 1.);
            if tree.iter().any(|n| n.name.as_deref() == Some("mira8@example.invalid") && !n.offscreen && n.y < button.y + button.height && n.y + n.height > button.y) {
                assert!(tree.iter().any(|n| n.name.as_deref() == Some(NAME) && !n.offscreen));
                reached = true;
                break;
            }
        }
        assert!(reached, "Tab never brought the last Message button into view");
        lint::drawn(&window, |cx| cx.headless_key("space")).recv_timeout(lint::HANG_GUARD).unwrap();
        lint::settle(&window);
        assert!(lint::nodes(&window).iter().any(|n| n.role == "Heading" && n.value.as_deref() == Some("mira8@example.invalid")));
        window.close();
    }

    #[test]
    fn a_copied_conversation_and_the_code_button_follow_the_language() {
        crate::test_language::in_language("de", || {
            let mut lint = olo_kit::lint::Lint::new();
            let nodes = lint.tree_after(
                &options(),
                |cx| Phone::for_lint(cx, LintState::Conversation),
                |v, cx| {
                    let key = v.thread().unwrap().key.clone();
                    let thread = v.threads.iter_mut().find(|t| t.key == key).unwrap();
                    thread.name = "O'Neil".into();
                    let now = when::now();
                    for m in &mut thread.messages {
                        m.at = now;
                    }
                    thread.messages[0].text = "It's Friday".into();
                    let copy = v.as_text();
                    assert!(copy.lines().any(|line| line.starts_with("Heute ") && line.ends_with("  O'Neil: It's Friday")), "{copy}");
                    assert!(copy.contains("  Ich: Yes! The usual place?"), "{copy}");
                    let bank = v.threads.iter().find(|t| t.name == "22395").unwrap().key.clone();
                    v.open_thread(&bank, cx);
                },
            );
            assert!(nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("482913 kopieren")), "{nodes:?}");
        });
    }

    /// One Dark's time was readable, but the message itself was 3.46 to 1.
    #[test]
    fn the_time_on_ones_own_message_reads_in_every_look() {
        use olo_kit::palette::{ThemeMode, contrast, looks, mix};
        let rgba = |c: Hsla| {
            let c = olo_kit::Rgba::from(c);
            [c.r, c.g, c.b, c.a].map(|v| (v * 255.0).round() as u8)
        };
        let mut faults = Vec::new();
        for theme in looks::THEMES {
            for mode in [ThemeMode::Light, ThemeMode::Dark] {
                let p = looks::palette(theme.id, mode);
                let look = Look::of(&p);
                let ground = rgba(look.ours);
                for (what, ink) in [("message", style::card_ink(&p).text), ("time", look.ours_dim)] {
                    let [r, g, b, a] = rgba(ink);
                    let reads = contrast(mix(ground, [r, g, b, 255], f32::from(a) / 255.0), ground);
                    if reads < 4.5 {
                        faults.push(format!("{} {mode:?} {what}: {reads:.2}", theme.id));
                    }
                }
            }
        }
        assert!(faults.is_empty(), "{}", faults.join("\n"));
    }
}

#[cfg(test)]
mod archive_tests {
    use super::*;

    fn conversation(key: &str, latest: i64) -> Conversation {
        Conversation { key: key.into(), name: key.into(), address: key.into(), messages: vec![Message { at: latest, text: "hi".into(), ..Default::default() }] }
    }

    #[test]
    fn archive_edits_survive_restart_without_rewriting_the_old_file() {
        use olo_kit::{lint, store};
        if !lint::own_program_in_own_state("window::archive_tests::archive_edits_survive_restart_without_rewriting_the_old_file", |_| {}) {
            return;
        }
        let dir = lint::own_state_dir().join("phone");
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("archived.json");
        let original = br#"{"cedar@example.invalid":1800000000,"unknown":1799999999}"#;
        std::fs::write(&old, original).unwrap();
        let mut lint = lint::Lint::new();
        for restart in [false, true] {
            lint.tree_after(
                &options(),
                |cx| Phone::for_lint(cx, LintState::Nothing),
                move |v, cx| {
                    v.archive_book = archive::Book::load(&olo_xdg::state_dir().join("phone"));
                    v.message(Msg::State(PhoneState { path: "/test/one".into(), link: Link::Ready, ..Default::default() }), cx);
                    let rows = vec![conversation("maple@example.invalid", 300), conversation("cedar@example.invalid", 400)];
                    let reply = serde_json::json!({"ok":true, "owner":{"path":"/test/one","address":"02:00:00:00:F0:01"}, "conversations":rows});
                    v.message(Msg::Loaded(v.asked, Ok(serde_json::from_value(reply.clone()).unwrap()), Vec::new()), cx);
                    if !restart {
                        assert_eq!(v.listed(cx).len(), 2, "an old key cannot identify a phone");
                        assert!(v.command("archive:maple@example.invalid,cedar@example.invalid", cx));
                        assert!(v.command("unarchive:maple@example.invalid", cx));
                        assert!(v.command("unarchive:cedar@example.invalid", cx));
                        assert!(v.command("archive:maple@example.invalid", cx));
                    }
                    let list = v.listed(cx);
                    assert_eq!(list.len(), 1);
                    assert_eq!(v.threads[list[0]].address, "cedar@example.invalid");
                    assert!(v.command("archive:show", cx));
                    let list = v.listed(cx);
                    assert_eq!(list.len(), 1);
                    assert_eq!(v.threads[list[0]].address, "maple@example.invalid");
                    // An older service returns rows without an owner.
                    // A late reply from it cannot apply our current owner
                    // to an unrelated message with the same key.
                    assert!(v.command("archive:hide", cx));
                    let older = vec![conversation("maple@example.invalid", when::now() + 5), conversation("cedar@example.invalid", 400)];
                    let legacy = phone::Reply { ok: true, conversations: Some(older), ..Default::default() };
                    v.message(Msg::Loaded(v.asked, Ok(Box::new(legacy)), Vec::new()), cx);
                    assert_eq!(v.listed(cx).len(), 2, "an older service cannot identify the owner of an old key either");
                    assert!(v.command("archive:cedar@example.invalid", cx));
                    v.message(Msg::Loaded(v.asked, Ok(serde_json::from_value(reply).unwrap()), Vec::new()), cx);
                    let list = v.listed(cx);
                    assert_eq!(list.len(), 1);
                    assert_eq!(v.threads[list[0]].address, "cedar@example.invalid");
                },
            );
            store::flush();
        }
        assert_eq!(std::fs::read(old).unwrap(), original);
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(std::fs::metadata(dir.join("archive-owners.json")).unwrap().permissions().mode() & 0o777, 0o600);
    }

    /// A conversation is archived until something comes after it was
    /// archived (then it's back among the rest, as Telegram's); one
    /// never archived isn't.
    #[test]
    fn archived_until_something_new() {
        let archived = std::collections::HashMap::from([("a".to_owned(), 100), ("b".to_owned(), 100)]);
        assert!(archived_in(&archived, &conversation("a", 100)));
        assert!(archived_in(&archived, &conversation("a", 50)));
        assert!(!archived_in(&archived, &conversation("b", 101)), "a message since: back");
        assert!(!archived_in(&archived, &conversation("c", 10)));
        // (As the file keeps it.)
        let text = serde_json::to_string(&archived).unwrap();
        assert_eq!(serde_json::from_str::<std::collections::HashMap<String, i64>>(&text).unwrap(), archived);
    }
}
