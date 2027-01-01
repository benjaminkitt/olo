//! `olo-phoned`: the session's phone service. It speaks to the
//! phone itself (`olo_system::phone`: Olo's profiles registered with
//! BlueZ, the Message Access and Phone Book Access profiles over the
//! channels BlueZ opens), keeps the conversations, publishes how the
//! phone stands ([`PhoneState`], none of it what a message says), tells
//! of each message as it comes in a notification of Olo's own (answered
//! in place), finds the one-time code in one (codes.rs) and gets it to
//! the browser tab that is waiting for it, and answers Phone the app and
//! the command line on its socket (the conversations, sending).
//!
//! **The link.** With a phone paired (anything paired that offers its
//! messages), the service asks BlueZ for a channel to its messages and
//! opens a session on it (a thread of its own, `session`: it waits on the
//! phone, the service's loop never does): refused, the phone's owner
//! hasn't allowed this computer yet (`Link::Allow`: tried again every
//! ten seconds, as allowing it says nothing); open, the phone is asked to
//! tell of messages as they come, which it does by connecting to Olo's
//! own Notification Server, and the newest of its inbox is read. Its
//! contacts are fetched once a session (names for numbers). A phone out
//! of reach is tried again when it returns or its retry deadline comes.
//! BlueZ can announce unrelated devices while a page is in flight.
//!
//! **Codes.** Every browser's extension host stays connected to the
//! service's socket, is asked which of its tabs are waiting for a code
//! when one comes, and says so by itself when a code field comes up; the
//! service chooses among them all (`codes::choose`) and only the chosen
//! browser is given the code. A tab on an agent's screen gets it by the
//! person's setting, and what it got goes in that screen's history,
//! without the code. A code is kept in memory only, for [`CODE_LIFE`],
//! wiped when it's used or too old.
//!
//! The service saves conversations in the paired phone's private
//! history (see `kept`). It does not log message bodies.

use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader, Write},
    os::unix::net::{UnixListener, UnixStream},
    sync::{Arc, mpsc},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

mod groups;
mod labels;

use crate::calling::{self, Calling};
use crate::others::{Effect, Others};
use olo_kit_base::notify::{Note, NoteEvent, NoteId, Notifier};
use olo_protocol::{
    notifications::NoteStyle,
    phone::{AgentCodes, CallState, Conversation, FromBrowser, Kind, Link, Message, Notify, Person, PhoneSettings, PhoneState, Reply, Request, ToBrowser, Waiting},
};
use olo_system::phone::{
    calls::{self, Telephony},
    link::{self, Channel, Opened, Profiles, Stream},
    map::{self, BMessage, Listed, Mas},
    obex, pbap,
};
use zeroize::Zeroize;

use crate::codes::{self, Code, How};

/// How long a code can be used after it came.
pub const CODE_LIFE: Duration = Duration::from_secs(5 * 60);
/// How long the browsers have to say which tabs are waiting.
const ROUND: Duration = Duration::from_millis(700);
/// How long mail is looked in for a code once a page waits for one (Ben,
/// 2026-11-17: "keep looking for up to 60s").
const MAIL_FOR: Duration = Duration::from_secs(60);
/// A message is one that has just come if it's no older than this (and
/// not from more than a minute ahead: the phone's clock and this one's).
const JUST: i64 = 5 * 60;
/// A phone calendar's reminder this near (seconds) to one Calendar
/// here shows of the same event is the same reminder.
const REMINDED_WITHIN: i64 = 120;
/// How much of the phone's inbox and sent folders are read as a session opens.
const INBOX: u16 = 60;
const SENT: u16 = 60;
/// Window (seconds) within which an outgoing message appearing in MAP `sent`
/// with the same text is treated as the same reply we already recorded when
/// sending from Olo (in case the phone assigned a new handle moving outbox → sent).
const OUTGOING_DEDUP_SECS: u64 = 180;
/// How often a phone that hasn't allowed this computer is tried.
const ALLOW_EVERY: Duration = Duration::from_secs(10);
/// How long the phone's owner is waited for so (and, an iPhone,
/// advertised to: `link::Profiles::solicit`) from when the phone first
/// refused or Try Again was last pressed; after it, every five minutes
/// and with no advertisement, so a phone never allowed costs next to
/// nothing.
const ALLOW_FOR: Duration = Duration::from_secs(15 * 60);
/// How long BlueZ has to answer when asked for a channel (it waits on
/// the phone, half a minute at most), and how long the channel has to
/// come once it has said yes (it's opened by then). Past either, the
/// asking is given up and made again: nothing waits for good.
const OPEN_ANSWER: Duration = Duration::from_secs(60);
const OPEN_COMES: Duration = Duration::from_secs(5);
/// How long the service's own loop may take over one thing (it asks
/// BlueZ what phones there are, and BlueZ can stop answering) before
/// it's taken for stuck and ended, for the session to start afresh.
const STUCK: Duration = Duration::from_secs(90);
const ALLOW_LATER: Duration = Duration::from_secs(300);
/// How long after a try a phone out of reach is tried again, try by try.
const AWAY: [u64; 5] = [15, 30, 60, 120, 300];
/// For this long after it went, a phone out of reach is tried again at
/// least every minute (`AWAY` to its third step): it doesn't connect by
/// itself when it's back (Ben's iPhone), it's found by being asked for,
/// and back in the room it waited up to five minutes for that.
const AWAY_A_WHILE: u64 = 30 * 60;
/// How long a phone has to give its first answers on a channel just
/// opened (the session's, and its inbox). A phone asleep takes the
/// channel and answers when it wakes: 50 s was seen, and nothing within
/// the 30 s first allowed, 71 times of 78 in one night, each given up,
/// the link dropped by the phone twenty seconds after and brought back by
/// the next asking, a minute a round. It's waited for while its link
/// stands (whose end ends the wait at once: `Stream::gone`).
const FIRST_ANSWER: Duration = Duration::from_secs(180);
/// How long it has to answer anything asked later.
const ANSWER: Duration = Duration::from_secs(45);
/// How long after a phone that took the channel and said nothing it's
/// tried again, silence by silence (it's asleep: asked seldom, and at
/// once when it comes by itself).
const SILENT: [u64; 4] = [30, 120, 300, 900];
/// How many times in a row BlueZ, busy with the phone, is asked again in
/// three seconds; past that, as a phone out of reach.
const BUSY_SOON: usize = 5;
/// After this many `br-connection-busy` answers in a row, reset the stuck
/// BlueZ device state (`Disconnect`, settle briefly, `Connect`) and retry.
/// If it remains busy, repeat with exponential backoff (never giving up
/// permanently, and never disconnecting while an active call is on).
const UNSTICK_AFTER: usize = 3;
const UNSTICK_SETTLE: Duration = Duration::from_secs(2);
const UNSTICK_BACKOFF: [u64; 5] = [60, 120, 300, 600, 900];

fn is_connection_busy(why: &str) -> bool {
    why.contains("br-connection-busy") || why.contains("InProgress")
}

/// Bluetooth's answer was that the connection was refused: the phone was
/// called and didn't take it. A phone out of reach never says so (there
/// the call isn't answered: "page-timeout", "Host is down"), so asking
/// whether it is nearby is the wrong question (Ben, 2026-12-01: "my phone
/// won't connect again after being away overnight"; refused every time
/// for two and a half days, the phone beside the computer, and the window
/// asked "Is it nearby, unlocked, with Bluetooth on?").
fn is_refused(why: &str) -> bool {
    why.contains("br-connection-refused") || why.contains("Connection refused")
}

/// Refused this many times running, it is said over the window without
/// being asked for (once could be the phone busy with something else).
const REFUSED_SAID: usize = 3;

/// What is said over the window of a phone whose messages Bluetooth
/// couldn't open, for its answer `why`: `connected`, whether the phone
/// is; `busy_told`, that Bluetooth is busy with it and is being let go
/// of that; `refused`, how many times running it has been refused;
/// `asked`, that the person pressed Try Again. Nothing for a phone that
/// is simply out of reach and wasn't asked for.
fn no_channel_says(name: &str, why: &str, connected: bool, busy_told: bool, refused: usize, asked: bool) -> String {
    let unanswered = why.contains("page-timeout") || why.contains("Host is down");
    if busy_told {
        olo_kit::en!("Bluetooth is busy with “{}”. Reconnecting automatically…", name)
    } else if connected && unanswered {
        olo_kit::en!("“{}” is connected, but its messages aren’t answering. Olo keeps trying.", name)
    } else if connected {
        olo_kit::en!("Bluetooth couldn’t open the phone’s messages ({}).", why.rsplit(": ").next().unwrap_or(why).trim_end_matches('.'))
    } else if is_refused(why) && (refused >= REFUSED_SAID || asked) {
        olo_kit::en!("“{}” isn’t taking this computer’s connection. On the phone, open its Bluetooth settings and tap this computer’s name there; if it isn’t listed, pair the two again.", name)
    } else if asked {
        olo_kit::en!("“{}” isn’t in reach. Is it nearby, unlocked, with Bluetooth on?", name)
    } else {
        String::new()
    }
}

fn unstick_backoff(tries: usize) -> u64 {
    UNSTICK_BACKOFF[tries.saturating_sub(1).min(UNSTICK_BACKOFF.len() - 1)]
}

fn message_note(name: &str, text: Option<&str>, code: bool) -> Note {
    olo_kit::words::choose();
    let mut note = Note::new(name).style(NoteStyle::Message).icon("phone").action("read", olo_kit::words::tr("Mark as Read")).reply(olo_kit::words::tr("Reply"));
    note = note.body(text.unwrap_or_else(|| olo_kit::words::tr("New message")));
    if code {
        note = note.action("copy", olo_kit::words::tr("Copy Code"));
    }
    note
}

fn code_question(screen: &str, host: &str, from: &str) -> Note {
    olo_kit::words::choose();
    Note::new(olo_kit::tr!("Agent Screen “{}” is waiting for a code", screen))
        .body(olo_kit::tr!("At {}. Give it the code from {}?", host, from))
        .icon("phone")
        .kind(olo_kit_base::notify::NoteKind::Important)
        .sticky(true)
        .action("give", olo_kit::words::tr("Give Code"))
        .action("no", olo_kit::words::tr("Not Now"))
}

fn failed_reply_note(why: &str) -> Note {
    olo_kit::words::choose();
    Note::new(olo_kit::words::tr("Not sent")).body(olo_kit::words::of_said(why)).kind(olo_kit_base::notify::NoteKind::Error)
}

/// Two different replies can have the same first 24 characters. Keep
/// both previews until the phone supplies the bodies, even if one
/// preview matches a complete reply sent from Olo.
fn merge_sent(messages: &mut Vec<Message>, i: usize, whole: &HashSet<String>, android: bool) -> bool {
    let complete = |m: &Message| m.handle.is_empty() || whole.contains(&m.handle) || !may_be_cut_for(&m.text, android);
    let message = &messages[i];
    if message.group.is_some() || message.retired || !message.outgoing || !complete(message) {
        return false;
    }
    let Some(j) = messages
        .iter()
        .position(|old| !old.retired && old.outgoing && old.handle != message.handle && old.at.abs_diff(message.at) <= OUTGOING_DEDUP_SECS && old.text.trim() == message.text.trim() && complete(old))
    else {
        return false;
    };
    if messages[j].handle.is_empty() {
        messages[j].handle = message.handle.clone();
    }
    messages.remove(i);
    true
}

/// A failure the same as the last is logged again after this, with how
/// many times it has been (else a service that keeps trying, and keeps
/// failing alike, says nothing: its log read as if it had stopped).
const SAY_AGAIN: Duration = Duration::from_secs(10 * 60);
/// A session the phone closed within this of its channel coming didn't
/// hold: after three such running, it's asked for again further and
/// further apart, not at once.
const HELD_UP: Duration = Duration::from_secs(10);
/// How often an open session is looked in on (its inbox's newest read)
/// while the phone hasn't connected back to tell of messages, when
/// looking is the only way they come. A phone that tells isn't looked in
/// on: its session sits idle for hours, and a phone asleep that's asked
/// something doesn't answer, which ends the session.
const CHECK_UNTOLD: Duration = Duration::from_secs(60);
/// How long after its other notifications closed as they opened (or
/// couldn't be opened) they're tried again, failure by failure; a link
/// that held this long and went is asked for again at once.
const OTHERS_AGAIN: [u64; 4] = [5, 30, 120, 600];
const OTHERS_HELD: Duration = Duration::from_secs(30);
/// How often the phone is asked to connect over low energy too, while
/// its other notifications are wanted and that link isn't up.
const LE_ASK: Duration = Duration::from_secs(300);
/// How long a message sent while the phone's messages aren't open waits
/// for them (the link is being brought back) before it's said to have
/// failed.
const HOLD: Duration = Duration::from_secs(25);

/// A wait as it's kept: divided by `OLO_PHONE_PACE` where a test sets
/// it (its stand-in phone's minutes pass in seconds).
fn paced(wait: Duration) -> Duration {
    static PACE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    wait / *PACE.get_or_init(|| std::env::var("OLO_PHONE_PACE").ok().and_then(|p| p.parse().ok()).filter(|p| *p > 0).unwrap_or(1))
}

/// How soon after the conversations or contacts change they're kept for
/// the next run (`kept`): once a burst of them has come, not at each.
const KEEP_AFTER: Duration = Duration::from_secs(2);

enum Ev {
    Upgrade(crate::Upgrade),
    /// BlueZ opened a channel.
    Opened(Opened),
    /// BlueZ said something of its devices.
    Devices,
    /// BlueZ said the phone's battery or what it's playing changed
    /// (nothing about reaching it: no try is made for it).
    Detail,
    /// The phone's notification service (its link numbered so) said
    /// something.
    Others(u64, OthersSaid),
    /// The sound server's telephony service said something.
    Calls,
    /// The session (the one numbered so) says something.
    Session(u64, FromSession),
    Settings,
    Ask(Request, bool, mpsc::Sender<Reply>),
    Hello(u64, Option<String>, u32, UnixStream),
    Said(u64, FromBrowser),
    Left(u64),
    Note(NoteEvent),
    /// A mail account (its address) watched for a code has this message
    /// (its UID there).
    Mail(String, String, olo_mail::Message),
}

/// What a session's thread is asked.
enum Cmd {
    /// Fetch the message with this handle (it has just come, in `folder`).
    Fetch {
        handle: String,
        folder: String,
        // A sync already has the original row. An event has only
        // the handle and folder until the service reads the row.
        listed: Option<(Box<Listed>, bool)>,
    },
    /// Fetch the text of the message with this handle whole (what there
    /// is of it is its listing's, which may be only its beginning).
    Whole(Box<Listed>),
    Send {
        to: String,
        text: String,
        note: Option<NoteId>,
        answer: Option<mpsc::Sender<Reply>>,
    },
    MarkRead(Vec<String>),
    /// All earlier body requests have now been answered.
    Reviewed,
    /// Look in: the newest of the inbox and sent folders.
    Check,
    /// Re-read the phone's `sent` folder (explicit refresh while connected).
    CheckSent,
    /// Ask again to be told of messages.
    Notify,
    Close,
}

/// A message held while the phone's messages aren't open.
struct Held {
    to: String,
    // The caller may have typed a local number that was also a
    // full number's conversation key before this session opened.
    typed: Option<String>,
    text: String,
    note: Option<NoteId>,
    answer: Option<mpsc::Sender<Reply>>,
    until: Instant,
}

/// What a session's thread says.
enum FromSession {
    /// Asking BlueZ for the channel failed (out of reach).
    /// (And how long Bluetooth took to say so: a refusal in a few
    /// milliseconds is this computer's own, one after most of a second
    /// the phone's.)
    NoChannel(String, Duration),
    /// The phone's owner hasn't allowed this computer.
    NotAllowed,
    /// Set before publishing any rows from a database the phone identifies.
    Database([u8; 16]),
    /// The session is open: the newest of the inbox and sent folders.
    Up {
        inbox: Vec<Listed>,
        sent: Vec<Listed>,
    },
    /// The phone took the channel and said nothing in `FIRST_ANSWER`.
    Silent,
    /// Looked in on: the newest of the inbox and sent folders now.
    Listed {
        inbox: Vec<Listed>,
        sent: Vec<Listed>,
    },
    /// Re-read of the sent folder alone.
    SentListed(Vec<Listed>),
    Reviewed,
    /// A message that came: as its listing has it, whole, whether it is
    /// outgoing (from the phone's `sent`/`outbox`), and a recent tail of
    /// `sent` fetched alongside an incoming message.
    Came {
        row: Listed,
        whole: BMessage,
        outgoing: bool,
        announce: bool,
        sent_tail: Vec<Listed>,
    },
    /// A message's text whole (`None`: the phone wouldn't give it).
    Whole(Box<Listed>, Option<BMessage>),
    Contacts(Vec<pbap::Contact>),
    Sent {
        to: String,
        text: String,
        handle: Option<String>,
        done: Result<(), String>,
        note: Option<NoteId>,
        answer: Option<mpsc::Sender<Reply>>,
    },
    /// The session ended (the link went, or it failed): why.
    Down(String),
    /// BlueZ said yes to opening the channel: it's due.
    Asked,
    /// The phone closed the channel, or the link under it went.
    Hung,
}

struct Browser {
    /// The agent's screen its Chrome is on, if it is on one.
    screen: Option<String>,
    out: UnixStream,
}

/// The browsers being asked which tabs wait for a code.
struct Round {
    waiting: HashSet<u64>,
    tabs: Vec<(u64, Waiting)>,
    until: Instant,
}

/// A code that has come and can still be used.
struct Pending {
    id: u64,
    code: Code,
    /// Who it's from, as told: the service the message names, else the
    /// conversation's name.
    from: String,
    until: Instant,
    round: Option<Round>,
    /// The person is being asked whether an agent's tab gets it: the
    /// notification asking, and the tab.
    asking: Option<(NoteId, u64, Waiting)>,
    /// Tabs it's been shown or put in (browser, tab): not again.
    given: HashSet<(u64, i64)>,
    /// Not a code but a link to sign in with, from a mail message
    /// (`code.code` is empty then): offered to the tab it's for.
    link: Option<codes::SignInLink>,
    /// The mail account it came to (a code or a link by mail): said in
    /// the offer.
    account: String,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.code.code.zeroize();
    }
}

fn contact_numbers(contacts: &[pbap::Contact]) -> impl Iterator<Item = &str> + Clone {
    contacts.iter().flat_map(|c| c.phones.iter().map(String::as_str))
}

/// What a notification of ours is about.
#[derive(Clone)]
enum About {
    /// Conversation key, optional code, message handle and whether
    /// the phone supplied enough addressing for an inline reply.
    Message(String, Option<u64>, String, bool),
    /// Whether an agent's tab gets code `id`.
    Agent(u64),
    /// One of the phone's other notifications (its number there, in the
    /// link numbered so); an incoming call among them.
    Other(u64, u32),
    Call(u64, u32),
    /// The call taken here, as the telephony service has it.
    CallHere,
    /// Something of a call that couldn't be done, said.
    CallFailed,
}

/// The phone's other notifications, while their link is open.
struct OthersLink {
    /// Which opening this is (an earlier one's packets are old news).
    generation: u64,
    /// When it opened, and whether the phone has said anything on it.
    opened_at: Instant,
    heard: bool,
    /// The same sockets the readers hold. Shutting them wakes both readers.
    sockets: [Arc<std::fs::File>; 2],
    state: Others,
    /// To the thread that writes its commands to the phone.
    write: mpsc::Sender<(Option<u64>, Vec<u8>)>,
    /// The notifications shown, by the phone's numbers.
    notes: HashMap<u32, NoteId>,
}

/// What's asked of the telephony service.
enum CallJob {
    Dial(String, String),
    Answer(String),
    HangUp(String),
}

/// What the notification service's threads say.
enum OthersSaid {
    Told(Vec<u8>),
    Data(Vec<u8>),
    WriteFailed(Option<u64>, Box<olo_system::Error>),
    /// A stream ended: the link went.
    Gone,
}

struct Service {
    /// Olo's profiles with BlueZ (None: not registered, `state.trouble`
    /// says why).
    profiles: Option<Arc<Profiles>>,
    profiles_at: Option<Instant>,
    /// Olo's advertisement to an iPhone whose switches are waited for,
    /// while it's broadcast; whether it couldn't be (said once); and
    /// since when its owner has been waited for.
    solicit: Option<link::Solicit>,
    solicit_failed: bool,
    allow_since: Option<Instant>,
    /// Why the last channel couldn't be had (logged when it changes),
    /// how many times running, and when it was last logged.
    said_why: String,
    why_times: usize,
    /// How many times running Bluetooth has said the phone refused the
    /// connection (`is_refused`).
    refused: usize,
    why_said_at: Option<Instant>,
    /// BlueZ is to reset a stuck `br-connection-busy` device state before
    /// the next asking (`UNSTICK_AFTER`), when it last did, and how many
    /// self-heal attempts have run in this busy spell.
    unstick: bool,
    unstuck_at: Option<Instant>,
    unstick_tries: usize,
    /// Keep a user-requested failure visible until the phone works again.
    report_retries: bool,
    /// While a channel is being opened: when to give up on it
    /// (`OPEN_ANSWER`, `OPEN_COMES`).
    opening_until: Option<Instant>,
    /// BlueZ said yes to the last asking and opened nothing: it's told
    /// to let go of the profile before it's asked again.
    let_go: bool,
    /// What the conversations and contacts came to when last published
    /// (`PhoneState::changes` counts its changes), and when to keep them
    /// for the next run (`kept`).
    digest: Option<u64>,
    keep_at: Option<Instant>,
    keep_retry: Duration,
    upgrade: Option<crate::Upgrade>,
    /// The phone in use, and its music's player with BlueZ while it
    /// has one.
    phone: Option<link::Phone>,
    music_player: Option<String>,
    /// Its other notifications, while their link is open; how many
    /// times it has opened; and since when it's been waited for (the
    /// phone connected: advertised to and asked for a while).
    others: Option<OthersLink>,
    others_opened: u64,
    others_since: Option<Instant>,
    /// Calls taken here: the sound server's telephony service (none:
    /// it couldn't be reached), what it has for the phone now (its
    /// gateway there while it's connected hands-free, and its calls),
    /// when the hands-free side is connected and what's asked, the
    /// call's notification, and the thread that asks the service.
    telephony: Option<Arc<Telephony>>,
    calls_now: (Option<String>, Vec<calls::Call>),
    calling: Calling,
    /// How the call taken here stands (the telephony service's word).
    call_here: Option<CallState>,
    call_note: Option<NoteId>,
    call_jobs: Option<mpsc::Sender<CallJob>>,
    /// The session open or being opened: its number, and its thread's ear
    /// once the channel has come.
    generation: u64,
    opening: bool,
    session: Option<mpsc::Sender<Cmd>>,
    /// When to try the phone again, and how many tries have failed.
    retry_at: Option<Instant>,
    tries: usize,
    /// How many times in a row the phone took the channel and said
    /// nothing (`SILENT`), and BlueZ was busy with it (`BUSY_SOON`).
    silent: usize,
    busy: usize,
    /// How many sessions running the phone closed within `HELD_UP` of
    /// their channel coming.
    hangs: usize,
    /// When the phone was last asked for while it wasn't connected (its
    /// connecting just after is that asking's doing, not its own), and
    /// when the session's channel came.
    paged_at: Option<Instant>,
    /// A brief down/up on a failing bearer adds no new evidence of reachability.
    lost_at: Option<Instant>,
    channel_at: Option<Instant>,
    /// When the open session is next looked in on (`CHECK`); whether
    /// the phone has connected back to tell of messages this session,
    /// and whether it was asked a second time to.
    check_at: Option<Instant>,
    told: bool,
    asked_again: bool,
    /// The deadlines found still past after a turn of the loop, nothing
    /// having moved them (each said once: see `run`).
    past_said: HashSet<&'static str>,
    /// Messages sent while the phone's messages weren't open (`HOLD`).
    held: Vec<Held>,
    /// Its other notifications: when they're tried again after closing
    /// as they opened, how many times running they have (`OTHERS_AGAIN`),
    /// and when the phone is next asked to connect over low energy
    /// (`LE_ASK`).
    others_at: Option<Instant>,
    others_fails: usize,
    le_ask_at: Option<Instant>,
    /// When to ask for its contacts again (they come only once the
    /// phone's owner allows them, which says nothing), and how often
    /// they've been asked for this session.
    contacts_at: Option<Instant>,
    contacts_tries: u32,
    settings: PhoneSettings,
    state: PhoneState,
    published: Option<PhoneState>,
    contacts: Vec<pbap::Contact>,
    labels: labels::Labels,
    threads: Vec<Conversation>,
    /// Only handles from this database are current.
    database: Option<[u8; 16]>,
    scope: groups::Scope,
    /// The messages seen (their handles): one not among them is new.
    seen: HashSet<String>,
    /// The messages whose text is known whole (`kept::Kept::whole`).
    whole: HashSet<String>,
    /// Some until we check a cache from before replies were compared
    /// in full. Keys identify the sent messages awaiting their bodies.
    old_replies: Option<HashMap<String, Listed>>,
    codes: Vec<Pending>,
    next_code: u64,
    browsers: HashMap<u64, Browser>,
    /// The mail accounts watched for a code while a page waits for one
    /// (by address): stopped when dropped.
    mail: HashMap<String, olo_mail::Watch>,
    /// The mail messages looked in (account, UID): each once.
    mail_seen: HashSet<(String, String)>,
    notes: Notifier,
    about: Vec<(NoteId, About)>,
    tx: mpsc::Sender<Ev>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// When a message says it was sent, in Unix seconds: a listing's
/// `YYYYMMDDTHHMMSS`, with `Z` or an offset (`+0100`) when the phone
/// knows the zone, and otherwise (an iPhone often) as this computer's
/// time.
pub fn when(at: &str) -> Option<i64> {
    use chrono::TimeZone as _;
    let at = at.trim();
    let (stamp, zone) = at.split_at_checked(15)?;
    let naive = chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%dT%H%M%S").ok()?;
    match zone {
        "" => chrono::Local.from_local_datetime(&naive).earliest().map(|t| t.timestamp()),
        "Z" | "z" => Some(naive.and_utc().timestamp()),
        z => {
            let sign = match z.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let digits: String = z[1..].chars().filter(char::is_ascii_digit).collect();
            let (h, m): (i64, i64) = (digits.get(..2)?.parse().ok()?, digits.get(2..4).unwrap_or("00").parse().ok()?);
            Some(naive.and_utc().timestamp() - sign * (h * 3600 + m * 60))
        }
    }
}

/// Whether a message sent at `at` has just come (`now` in Unix seconds).
/// One that doesn't say when counts: it is new to us.
/// Whether a listing's text for a message may be only its beginning:
/// none at all, or as long as phones give. An iPhone gives a message's
/// first 128 bytes whatever is asked for (Ben's, 2026-11-17: "call us
/// using Contac"; cut where a character ends, so up to three fewer); an
/// Android phone may give a short subject preview (24+ characters).
fn may_be_cut_for(subject: &str, android: bool) -> bool {
    subject.is_empty() || subject.len() >= 125 || (android && subject.chars().count() >= 24)
}

/// Some MMS listings carry the actual subject. Others repeat the
/// beginning of the text. Keep a distinct subject above the message.
fn include_subject(row: &Listed, body: &mut BMessage) {
    let subject = row.subject.trim();
    if !body.text.is_empty() && !subject.is_empty() && !body.text.trim_start().starts_with(subject) {
        body.text = format!("{subject}\n{}", body.text);
    }
}

/// Whether the phone came (its messages are worth asking for now) or
/// went, between one look at it and the next. BlueZ's `Connected` is of
/// any link: with the low-energy one up (the phone's notifications), the
/// classic one that its messages need comes and goes without `Connected`
/// changing, as when the phone itself connects back, so the classic
/// bearer's own word counts too where BlueZ gives it
/// (`Phone::bredr_connected`, `org.bluez.Bearer.BREDR1`; the second
/// investigator's, 2026-11-20: a phone that connected back was noticed
/// only at the next paced attempt, up to ten minutes on).
fn came_or_went(old: Option<&link::Phone>, new: Option<&link::Phone>) -> (bool, bool) {
    let same = old.zip(new).filter(|(old, new)| old.path == new.path);
    let classic = same.and_then(|(old, new)| old.bredr_connected.zip(new.bredr_connected));
    let came = (new.is_some_and(|p| p.connected) && !old.is_some_and(|p| p.connected)) || classic == Some((false, true));
    let went = same.is_some_and(|(old, new)| old.connected && !new.connected) || classic == Some((true, false));
    (came, went)
}

fn just_came(at: &str, now: i64) -> bool {
    when(at).is_none_or(|t| (now - t) <= JUST && (t - now) <= 60)
}

/// Read the phone's `sent` folder, if it exposes one. Some phones (notably
/// iOS over Bluetooth MAP) return an empty listing or refuse the folder; a
/// refusal is treated as empty so inbox sync is never disrupted.
fn list_sent(mas: &mut Mas<Stream>, most: u16) -> obex::Result<Vec<Listed>> {
    match mas.listing("sent", most) {
        Ok(rows) => Ok(rows),
        Err(obex::Error::Refused(_)) => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// One session with the phone's messages, on a thread of its own: from
/// asking BlueZ for the channel to the link's end. It says what happens
/// (`FromSession`) and does what it's asked (`Cmd`).
fn session(stream: Stream, cmds: mpsc::Receiver<Cmd>, said: impl Fn(FromSession)) {
    // However it ends, the channel is shut (not only closed here: what
    // waits for its end, `Stream::gone`, holds it too).
    struct Shut(link::Closer);
    impl Drop for Shut {
        fn drop(&mut self) {
            self.0.close();
        }
    }
    let _shut = Shut(stream.closer());
    // (Its first answers are waited for long: a phone asleep.)
    let patient = stream.patient();
    patient.set(paced(FIRST_ANSWER));
    let down = |e: obex::Error| if waited_out(&e) { FromSession::Silent } else { FromSession::Down(e.to_string()) };
    let mut mas = match Mas::open(stream) {
        Ok(m) => m,
        Err(obex::Error::Refused(obex::code::FORBIDDEN | obex::code::UNAUTHORIZED)) => return said(FromSession::NotAllowed),
        Err(e) => return said(down(e)),
    };
    // Told of messages as they come (the phone connects back), and what
    // the inbox and sent folders have now.
    let opened = mas.notify(true).and_then(|()| {
        let inbox = mas.listing("inbox", INBOX)?;
        let sent = list_sent(&mut mas, SENT)?;
        Ok((inbox, sent))
    });
    let mut reported = None;
    let mut report = |mas: &Mas<Stream>, rows| {
        if let Some(id) = mas.database()
            && reported != Some(id)
        {
            reported = Some(id);
            said(FromSession::Database(id));
        }
        said(rows);
    };
    match opened {
        Ok((inbox, sent)) => report(&mas, FromSession::Up { inbox, sent }),
        Err(e) => return said(down(e)),
    }
    patient.set(paced(ANSWER));
    for cmd in cmds {
        let done = match cmd {
            Cmd::Fetch { handle, folder, listed } => (|| {
                // (Its listing's row has when it came; the message
                // whole has all of its text, which an Android's row
                // doesn't.)
                let from_sent = map::folder_is_sent(&folder);
                let (row, announce) = match listed {
                    Some((row, announce)) => (*row, announce),
                    None => {
                        let rows = if from_sent { list_sent(&mut mas, 12)? } else { mas.listing("inbox", 12)? };
                        let row = rows.into_iter().find(|m| m.handle == handle).unwrap_or(Listed { handle: handle.clone(), sent: from_sent, ..Default::default() });
                        (row, true)
                    }
                };
                let whole = match mas.listed_message(&row) {
                    Ok(w) => w,
                    Err(obex::Error::Refused(_)) if row.may_have_more_recipients() || from_sent || !announce => BMessage::default(),
                    Err(e) => return Err(e),
                };
                let outgoing = from_sent || row.sent || map::folder_is_sent(&whole.folder);
                // When an incoming message arrives, also catch up recent `sent`
                // entries for phones that don't emit MNS events on user replies.
                let sent_tail = if !outgoing && announce { list_sent(&mut mas, 12)? } else { Vec::new() };
                report(&mas, FromSession::Came { row, whole, outgoing, announce, sent_tail });
                Ok(())
            })(),
            Cmd::Whole(row) => match mas.listed_message(&row) {
                Ok(whole) => {
                    said(FromSession::Whole(row, Some(whole)));
                    Ok(())
                }
                // (The phone no longer has it, or won't give it: what
                // there is of it stays.)
                Err(obex::Error::Refused(_)) => {
                    said(FromSession::Whole(row, None));
                    Ok(())
                }
                Err(e) => Err(e),
            },
            Cmd::Send { to, text, note, answer } => {
                let done = match BMessage::outgoing(&[to.as_str()], &text) {
                    None => Err(olo_kit::words::en("That isn't a telephone number or an address.").to_owned()),
                    Some(b) => mas.send(&b).map_err(|e| e.to_string()),
                };
                let broke = done.is_err() && !mas_alive(&mut mas);
                let (handle, done) = match done {
                    Ok(handle) => (handle, Ok(())),
                    Err(e) => (None, Err(e)),
                };
                said(FromSession::Sent { to, text, handle, done, note, answer });
                if broke { Err(obex::Error::Malformed("the link went")) } else { Ok(()) }
            }
            Cmd::MarkRead(handles) => handles.iter().try_for_each(|h| mas.mark_read(h).or_else(|e| if matches!(e, obex::Error::Refused(_)) { Ok(()) } else { Err(e) })),
            // (Waited for as its first answers are: asleep, it says
            // nothing, and the session is over.)
            Cmd::Check => {
                patient.set(paced(FIRST_ANSWER));
                let listed = mas.listing("inbox", 12).and_then(|inbox| {
                    let sent = list_sent(&mut mas, 12)?;
                    Ok((inbox, sent))
                });
                patient.set(paced(ANSWER));
                listed.map(|(inbox, sent)| report(&mas, FromSession::Listed { inbox, sent }))
            }
            Cmd::CheckSent => list_sent(&mut mas, SENT).map(|sent| report(&mas, FromSession::SentListed(sent))),
            // (Refused: it's told already, or won't be; the looking in
            // goes on.)
            Cmd::Notify => mas.notify(true).or_else(|e| if matches!(e, obex::Error::Refused(_)) { Ok(()) } else { Err(e) }),
            Cmd::Reviewed => {
                said(FromSession::Reviewed);
                Ok(())
            }
            Cmd::Close => break,
        };
        if let Err(e) = done {
            return said(down(e));
        }
    }
    mas.close();
    said(FromSession::Down(String::new()))
}

/// Whether an error is a wait that ran out (nothing came in the
/// channel's patience), not the link going.
fn waited_out(e: &obex::Error) -> bool {
    matches!(e, obex::Error::Io(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut))
}

/// Whether the session still answers (after something failed: a refusal
/// leaves it up, a link gone doesn't).
fn mas_alive(mas: &mut Mas<Stream>) -> bool {
    mas.listing("inbox", 1).is_ok()
}

/// The service's own loop, watched: it's told when the loop takes
/// something up (true) and when it's done with it (false), and if the
/// second doesn't come within `STUCK` the service is stuck (waiting on a
/// BlueZ that has stopped answering, most likely) and is ended; the
/// session starts it again, and it starts from what the phone and BlueZ
/// say then. Asleep whenever the loop is: it costs two messages a turn
/// of the loop and nothing at rest.
fn watchdog() -> mpsc::Sender<bool> {
    watch(STUCK, || {
        tracing::error!("phone: stuck for {} s (Bluetooth not answering?): ending, to be started afresh", STUCK.as_secs());
        std::process::exit(75);
    })
}

/// [`watchdog`]'s thread: `stuck` is called if what was taken up (true)
/// isn't done with (false) within `limit`.
fn watch(limit: Duration, stuck: impl Fn() + Send + 'static) -> mpsc::Sender<bool> {
    let (tx, rx) = mpsc::channel::<bool>();
    let _ = std::thread::Builder::new().name("phone-watch".into()).spawn(move || {
        loop {
            match rx.recv() {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => return,
            }
            loop {
                match rx.recv_timeout(limit) {
                    Ok(false) => break,
                    Ok(true) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        stuck();
                        break;
                    }
                }
            }
        }
    });
    tx
}

fn service(tx: mpsc::Sender<Ev>, notes: Notifier, settings: PhoneSettings) -> Service {
    Service {
        profiles: None,
        profiles_at: None,
        solicit: None,
        solicit_failed: false,
        allow_since: None,
        said_why: String::new(),
        why_times: 0,
        refused: 0,
        why_said_at: None,
        unstick: false,
        unstuck_at: None,
        unstick_tries: 0,
        report_retries: false,
        opening_until: None,
        let_go: false,
        digest: None,
        phone: None,
        music_player: None,
        others: None,
        others_opened: 0,
        others_since: None,
        telephony: None,
        calls_now: (None, Vec::new()),
        calling: Calling::default(),
        call_here: None,
        call_note: None,
        call_jobs: None,
        keep_at: None,
        keep_retry: KEEP_AFTER,
        upgrade: None,
        generation: 0,
        opening: false,
        session: None,
        retry_at: None,
        tries: 0,
        silent: 0,
        busy: 0,
        hangs: 0,
        paged_at: None,
        lost_at: None,
        channel_at: None,
        check_at: None,
        told: false,
        asked_again: false,
        past_said: HashSet::new(),
        held: Vec::new(),
        others_at: None,
        others_fails: 0,
        le_ask_at: None,
        contacts_at: None,
        contacts_tries: 0,
        settings,
        state: PhoneState { pid: std::process::id(), start: olo_protocol::program::started(std::process::id() as i32).ok().flatten().unwrap_or_default(), ..Default::default() },
        published: None,
        contacts: Vec::new(),
        labels: labels::Labels::default(),
        threads: Vec::new(),
        database: None,
        scope: groups::Scope::default(),
        seen: HashSet::new(),
        whole: HashSet::new(),
        old_replies: None,
        codes: Vec::new(),
        next_code: 0,
        browsers: HashMap::new(),
        mail: HashMap::new(),
        mail_seen: HashSet::new(),
        notes,
        about: Vec::new(),
        tx,
    }
}

pub fn run() -> ! {
    let (tx, rx) = mpsc::channel::<Ev>();
    let upgrades = tx.clone();
    crate::upgrade_on_signal(move |restart| {
        let _ = upgrades.send(Ev::Upgrade(restart));
    });
    let to = tx.clone();
    let _watch = olo_kit_base::watch::watch([PhoneSettings::path()], move |_| {
        let _ = to.send(Ev::Settings);
    });
    let to = tx.clone();
    let notes = Notifier::with_events("Phone", "olo-phone", move |e| {
        let _ = to.send(Ev::Note(e));
    });
    serve(tx.clone());
    let mut s = service(tx, notes, PhoneSettings::load());
    let beat = watchdog();
    let _ = beat.send(true);
    s.register();
    s.devices();
    s.publish();
    let _ = beat.send(false);
    loop {
        // Asleep until something is said, or until a round of asking
        // ends, a code gets too old, or it's time to try the phone again.
        let next = s.deadlines().into_iter().map(|(_, at)| at).min();
        let due: Vec<(&'static str, Instant)> = s.deadlines().into_iter().filter(|(_, at)| *at <= Instant::now()).collect();
        let ev = match next {
            Some(at) => match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(ev) => Some(ev),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => std::process::exit(1),
            },
            None => match rx.recv() {
                Ok(ev) => Some(ev),
                Err(_) => std::process::exit(1),
            },
        };
        // (Watched while it works: see `watchdog`.)
        let _ = beat.send(true);
        s.step(ev);
        // Each deadline that was past has been acted on: moved, or let go
        // of. One left as it was would have the loop turn without
        // waiting, a core's worth of it, for as long as it stays (the
        // phone's asking over low energy, for ten minutes at a time,
        // 2026-11-19): said, once each, by name.
        for (name, at) in s.deadlines() {
            if due.contains(&(name, at)) && s.past_said.insert(name) {
                tracing::error!("phone: {name} is past and nothing moved it: the loop turns without waiting");
            }
        }
        let _ = beat.send(false);
    }
}

/// When to ask the phone again to connect over low energy (`le_ask_at`),
/// if that's what's waited for: its other notifications aren't open, are
/// wanted since a while (`others_since`), and no try of theirs is set for
/// later (`others_at`: `others_link` waits for that, and does nothing
/// before; counted here, the asking's past time had the loop turn
/// without waiting until the try, ten minutes at a time, a core's worth:
/// 2026-11-19).
fn le_ask_due(le_ask_at: Option<Instant>, others_open: bool, others_since: Option<Instant>, others_at: Option<Instant>) -> Option<Instant> {
    le_ask_at.filter(|_| !others_open && others_since.is_some() && others_at.is_none())
}

impl Service {
    /// Stop the old phone's session before loading the next phone.
    fn leave_phone(&mut self, phone: Option<&link::Phone>) {
        // A retry can keep its queue, a different phone cannot. The
        // old notice can still be answered from the notification center.
        if self.phone.as_ref().is_some_and(|previous| phone.is_none_or(|p| p.address.is_empty() || p.address != previous.address)) {
            for held in std::mem::take(&mut self.held) {
                self.fail_held(held);
            }
            self.about.retain(|(id, about)| {
                if matches!(about, About::Message(..)) {
                    self.notes.close(*id);
                    false
                } else {
                    true
                }
            });
        }
        self.end_session();
        self.others_end();
        (self.others_since, self.others_at, self.others_fails, self.le_ask_at) = (None, None, 0, None);
        (self.tries, self.busy, self.hangs, self.silent, self.refused) = (0, 0, 0, 0, 0);
        (self.retry_at, self.paged_at, self.unstuck_at) = (None, None, None);
        self.lost_at = phone.filter(|p| !p.bredr_connected.unwrap_or(p.connected)).map(|_| Instant::now());
        (self.unstick, self.unstick_tries, self.let_go, self.report_retries) = (false, 0, false, false);
        self.state.trouble.clear();
        (self.threads, self.contacts, self.seen, self.whole) = (Vec::new(), Vec::new(), HashSet::new(), HashSet::new());
        self.labels = labels::Labels::default();
        self.old_replies = None;
        self.database = None;
        self.codes.clear();
        (self.state.conversations, self.state.unread, self.state.contacts, self.state.code_at) = (0, 0, false, None);
        self.keep_at = None;
        self.keep_retry = KEEP_AFTER;
    }

    /// What the loop wakes for, each by name: a round of asking ending, a
    /// code getting too old, a try of the phone again, a link's answer
    /// due.
    fn deadlines(&self) -> Vec<(&'static str, Instant)> {
        let mut out: Vec<(&'static str, Instant)> = Vec::new();
        for c in &self.codes {
            out.push(("a code's end", c.until));
            if let Some(r) = &c.round {
                out.push(("a code's round", r.until));
            }
        }
        let named = [
            ("retry_at", self.retry_at),
            ("profiles_at", self.profiles_at),
            ("contacts_at", self.contacts_at),
            ("opening_until", self.opening_until),
            ("keep_at", self.keep_at),
            ("check_at", self.check_at),
            ("others_at", self.others_due()),
            ("le_ask_at", le_ask_due(self.le_ask_at, self.others.is_some(), self.others_since, self.others_at)),
            ("its other notifications' answer", self.others.as_ref().and_then(|o| o.state.due())),
            ("a call's", self.calling.due()),
            // (When advertising for its other notifications ends.)
            ("advertising's end", self.others_since.filter(|_| self.others.is_none() && self.solicit.is_some()).map(|since| since + ALLOW_FOR).filter(|at| *at > Instant::now())),
        ];
        out.extend(named.into_iter().filter_map(|(name, at)| Some((name, at?))));
        out.extend(self.held.iter().map(|h| ("a held message", h.until)));
        out
    }

    fn step(&mut self, ev: Option<Ev>) {
        if let Some(ev) = ev {
            self.take(ev);
        }
        self.tick();
        self.publish();
        // Only this loop owns the history. A failed write leaves the
        // service available and the retry uses any intervening edits.
        if self.keep_at.is_none()
            && let Some(restart) = self.upgrade.take()
        {
            restart();
        }
    }

    fn take(&mut self, ev: Ev) {
        match ev {
            Ev::Upgrade(restart) => {
                self.upgrade = Some(restart);
                self.keep_at = self.keep_at.map(|_| Instant::now());
            }
            Ev::Opened(opened) => self.opened(opened),
            Ev::Devices => self.devices(),
            Ev::Detail => {
                if let (Some(profiles), Some(phone)) = (self.profiles.clone(), self.phone.as_mut())
                    && let Ok(phones) = profiles.phones()
                    && let Some(now) = phones.iter().find(|p| p.path == phone.path)
                {
                    phone.battery = now.battery;
                }
                self.details();
            }
            Ev::Calls => self.calls_survey(),
            Ev::Others(generation, said) => {
                if self.others.as_ref().is_some_and(|o| o.generation == generation) {
                    self.others_said(said);
                }
            }
            Ev::Session(generation, said) if generation == self.generation => self.from_session(said),
            // (An earlier session's: old news; but an answer owed is given.)
            Ev::Session(_, FromSession::Sent { answer: Some(answer), .. }) => {
                let _ = answer.send(Reply { ok: false, error: Some(olo_kit::words::en("The phone went.").into()), ..Default::default() });
            }
            Ev::Session(..) => {}
            Ev::Settings => {
                let settings = PhoneSettings::load();
                if settings != self.settings {
                    self.settings = settings;
                    if !self.settings.codes {
                        self.codes.retain(|c| c.code.mail);
                    }
                    // (Mail no longer looked in: its watch stopped.)
                    let unwatched = &self.settings.unwatched_mail;
                    let in_browser = self.settings.codes_in_browser;
                    self.mail.retain(|address, _| in_browser && !unwatched.contains(address));
                    // (Its other notifications, turned on or off; calls
                    // taken here or not.)
                    self.others_link();
                    self.calls_survey();
                }
            }
            Ev::Ask(request, on_a_screen, answer) => self.ask(request, on_a_screen, answer),
            Ev::Hello(id, screen, pid, out) => {
                tracing::info!("phone: a browser is listening (process {pid}{})", screen.as_ref().map(|s| format!(", on agent screen {s}")).unwrap_or_default());
                self.browsers.insert(id, Browser { screen, out });
            }
            Ev::Said(id, FromBrowser::Waiting { id: asked, tabs, now }) => self.waiting(id, asked, tabs, now),
            Ev::Said(id, FromBrowser::Outcome { id: code, outcome }) => self.outcome(id, code, &outcome),
            Ev::Left(id) => {
                self.browsers.remove(&id);
                for c in &mut self.codes {
                    if let Some(r) = &mut c.round {
                        r.waiting.remove(&id);
                    }
                }
            }
            Ev::Note(e) => self.note(e),
            Ev::Mail(address, key, message) => self.mail_came(address, key, message),
        }
    }

    /// Olo's profiles, registered with the BlueZ running now: registered
    /// at first, and again with a BlueZ started since (it forgets them
    /// and says nothing: an update, Olo Doctor changing how it's started,
    /// a crash). Looked at whenever BlueZ says anything, before every
    /// try, and again in a minute where it can't be done (no BlueZ, or
    /// another program has them). `PhoneState::profiles` says how it
    /// stands, for Olo Doctor.
    fn register(&mut self) {
        self.profiles_at = None;
        let done = match &self.profiles {
            Some(p) => p.ensure(),
            None => {
                let to = self.tx.clone();
                Profiles::register(move |opened| {
                    let _ = to.send(Ev::Opened(opened));
                })
                .and_then(|p| {
                    let to = self.tx.clone();
                    p.watch(move |change| {
                        let _ = to.send(match change {
                            link::Change::Link => Ev::Devices,
                            link::Change::Detail => Ev::Detail,
                        });
                    })?;
                    self.profiles = Some(Arc::new(p));
                    Ok(true)
                })
            }
        };
        match done {
            Ok(again) => {
                if again || !self.state.profiles {
                    tracing::info!("phone: Olo's profiles (messages, contacts, its notification server) are registered with BlueZ");
                    // (Every channel there was went with the BlueZ that
                    // had them.)
                    self.end_session();
                    (self.solicit, self.solicit_failed) = (None, false);
                    (self.tries, self.retry_at) = (0, None);
                    self.state.trouble.clear();
                    if self.state.link == Link::Taken {
                        self.state.link = Link::Away;
                    }
                }
                self.state.profiles = true;
            }
            Err(e) => {
                let taken = e.to_string().contains("AlreadyExists");
                let trouble = if taken {
                    olo_kit::words::en("Another program has the phone’s message profiles (BlueFerry’s or GNOME’s obexd). Olo Doctor removes BlueFerry.").to_owned()
                } else {
                    olo_kit::words::en("Bluetooth isn’t answering.").to_owned()
                };
                if self.state.profiles || self.state.trouble != trouble {
                    tracing::info!("phone: can't register with BlueZ: {e}");
                }
                self.end_session();
                self.solicit = None;
                self.state.profiles = false;
                self.state.trouble = trouble;
                self.state.link = if taken {
                    Link::Taken
                } else if self.phone.is_some() {
                    Link::Away
                } else {
                    self.state.link
                };
                self.profiles_at = Some(Instant::now() + Duration::from_secs(60));
            }
        }
    }

    /// The phones there are now: the one in use, and a session opened to
    /// it if there's none.
    fn devices(&mut self) {
        self.register();
        // (With no BlueZ to ask, what's known stands: it's asked again
        // when BlueZ is back.)
        let Some(profiles) = self.profiles.clone().filter(|_| self.state.profiles) else { return };
        let Ok(phones) = profiles.phones() else { return };
        // (The one in use while it's still paired; else one in reach;
        // else the first.)
        let phone = self.phone.as_ref().and_then(|had| phones.iter().find(|p| p.path == had.path)).or_else(|| phones.iter().find(|p| p.connected)).or(phones.first()).cloned();
        if phone.as_ref().map(|p| (&p.path, p.kind, p.connected)) != self.phone.as_ref().map(|p| (&p.path, p.kind, p.connected)) {
            match &phone {
                Some(p) => {
                    tracing::info!("phone: {} ({}), {}", p.name, if p.kind == link::Kind::IPhone { "an iPhone" } else { "not an iPhone" }, if p.connected { "connected" } else { "not connected" })
                }
                None => tracing::info!("phone: none paired that offers its messages"),
            }
            // (Its owner is waited for afresh each time it comes.)
            self.allow_since = None;
        }
        if phone.as_ref().map(|p| (&p.path, &p.address)) != self.phone.as_ref().map(|p| (&p.path, &p.address)) {
            self.leave_phone(phone.as_ref());
            match &phone {
                // What was kept of it when the service last ran: there
                // at once, before the phone has been asked anything.
                Some(p) => {
                    if let Some(kept) = crate::kept::load(&p.address) {
                        tracing::info!("phone: {} conversations and {} contacts kept from before", kept.threads.len(), kept.contacts.len());
                        self.threads = kept.threads;
                        self.database = kept.database.filter(|id| *id != [0; 16]);
                        self.seen = kept.seen.into_iter().collect();
                        self.whole = kept.whole.into_iter().collect();
                        self.old_replies = (!kept.replies_checked).then(HashMap::new);
                        self.contacts = kept.contacts.into_iter().map(|c| pbap::Contact { name: c.name, phones: c.phones, emails: c.emails }).collect();
                        self.labels.refresh(&mut self.threads, &self.contacts, !kept.message_names);
                        self.count();
                    }
                }
                // Unpaired (its device gone while the adapter is
                // there): nothing of it stays.
                None if self.phone.is_some() && profiles.has_adapter() => crate::kept::forget(),
                None => {}
            }
        }
        let (came, went) = came_or_went(self.phone.as_ref(), phone.as_ref());
        self.phone = phone;
        if went {
            self.lost_at = Some(Instant::now());
            // Hung closes an established session and paces repeated short-lived channels.
            // A page in flight owns its result even while Device1 still says disconnected.
            if self.session.is_some() {
                self.from_session(FromSession::Hung);
            }
        }
        self.details();
        self.others_link();
        self.calls_survey();
        let st = &mut self.state;
        match &self.phone {
            None => {
                (st.name, st.path, st.battery, st.link) = (String::new(), String::new(), None, Link::NotPaired);
                self.retry_at = None;
            }
            Some(p) => {
                st.name = p.name.clone();
                st.path = p.path.clone();
                st.kind = if p.kind == link::Kind::IPhone { Kind::IPhone } else { Kind::Android };
                st.battery = p.battery.filter(|_| p.connected);
                if self.session.is_none() && !self.opening {
                    if st.link == Link::NotPaired || st.link == Link::Ready {
                        st.link = Link::Away;
                    }
                    // The phone came by itself (not paged from here just
                    // now): it's awake, and asked at once; after
                    // silences, no sooner than its first waits (a phone
                    // asleep that comes and goes isn't asked a minute a
                    // round).
                    let quiet = Duration::from_secs(20);
                    let long_absence = self.lost_at.is_some_and(|at| at.elapsed() > quiet);
                    let first_return = self.tries == 0 && self.hangs <= 2 && self.paged_at.is_none_or(|at| at.elapsed() > quiet);
                    if came && (long_absence || first_return) {
                        let soon = Instant::now() + if self.silent == 0 { Duration::ZERO } else { paced(Duration::from_secs(SILENT[self.silent.min(2) - 1])) };
                        if self.retry_at.is_some_and(|at| at > soon) {
                            (self.retry_at, self.tries) = (Some(soon), 0);
                        }
                    }
                    if self.retry_at.is_none() {
                        self.open();
                    }
                }
            }
        }
    }

    /// The sound server's telephony service, reached once and followed
    /// (`calls`): what it says comes as `Ev::Calls`.
    fn telephony(&mut self) -> Option<Arc<Telephony>> {
        if self.telephony.is_none() {
            let t = Telephony::open().ok()?;
            let to = self.tx.clone();
            t.watch(move || {
                let _ = to.send(Ev::Calls);
            })
            .ok()?;
            let t = Arc::new(t);
            // What's asked of it, on a thread: an answer waits for the
            // phone.
            let (jobs, asked) = mpsc::channel::<CallJob>();
            let service = t.clone();
            let _ = std::thread::Builder::new().name("phone-call".into()).spawn(move || {
                for job in asked {
                    let done = match &job {
                        CallJob::Dial(gateway, number) => service.dial(gateway, number),
                        CallJob::Answer(call) => service.answer(call),
                        CallJob::HangUp(call) => service.hang_up(call),
                    };
                    if let Err(e) = done {
                        tracing::info!("phone: the telephony service didn't take it: {e}");
                    }
                }
            });
            (self.telephony, self.call_jobs) = (Some(t), Some(jobs));
        }
        self.telephony.clone()
    }

    /// What the telephony service has for the phone now, and what
    /// follows from it (`calling`).
    fn calls_survey(&mut self) {
        let phone = self.phone.clone().filter(|p| p.connected && self.settings.calls);
        let now = match (phone, self.telephony()) {
            (Some(phone), Some(t)) => {
                let (gateways, calls) = t.survey();
                match gateways.into_iter().find(|g| g.address.eq_ignore_ascii_case(&phone.address)) {
                    Some(g) => {
                        let calls = calls.into_iter().filter(|c| c.gateway() == g.path).collect();
                        (Some(g.path), calls)
                    }
                    None => (None, Vec::new()),
                }
            }
            _ => (None, Vec::new()),
        };
        if now.0 != self.calls_now.0 {
            tracing::info!("phone: {}", if now.0.is_some() { "connected hands-free: its calls can be taken here" } else { "no longer connected hands-free" });
        }
        self.calls_now = now;
        let effects = self.calling.survey(self.calls_now.0.as_deref(), &self.calls_now.1, Instant::now());
        self.calls_do(effects);
    }

    /// The call ringing, answered here (the hands-free way, its sound
    /// here); where calls aren't taken here, on the phone.
    fn call_answer(&mut self) {
        if !self.settings.calls {
            return self.call_on_the_phone(true);
        }
        let effects = self.calling.answer(self.calls_now.0.as_deref(), &self.calls_now.1, Instant::now());
        self.calls_do(effects);
    }

    /// The ringing call's own action, done on the phone through its
    /// notification (an iPhone's): answered there, or declined.
    fn call_on_the_phone(&mut self, answer: bool) {
        let Some(o) = &self.others else { return };
        let ringing = self.about.iter().rev().find_map(|(id, about)| match about {
            About::Call(generation, uid) if *generation == o.generation && o.notes.get(uid) == Some(id) => Some(*uid),
            _ => None,
        });
        if let Some(uid) = ringing {
            let effects = o.state.act(uid, answer);
            self.others_do(effects);
        }
    }

    fn calls_do(&mut self, effects: Vec<calling::Effect>) {
        use calling::Effect as E;
        for effect in effects {
            match effect {
                E::HandsFree(on) => {
                    if let (Some(profiles), Some(phone)) = (&self.profiles, &self.phone) {
                        tracing::info!("phone: {}", if on { "connecting its hands-free side for a call here" } else { "letting go of its hands-free side" });
                        profiles.hands_free(&phone.path, on);
                    }
                }
                E::Dial { gateway, number } => self.call_job(CallJob::Dial(gateway, number)),
                E::Answer(call) => self.call_job(CallJob::Answer(call)),
                E::HangUp(call) => self.call_job(CallJob::HangUp(call)),
                E::OnThePhone => {
                    tracing::info!("phone: its hands-free side didn't come: the call is answered on the phone");
                    self.call_on_the_phone(true);
                }
                E::Show(shown) => {
                    use calls::State;
                    self.call_here = Some(match shown.state {
                        State::Incoming | State::Waiting => CallState::Ringing,
                        State::Dialing | State::Alerting => CallState::Calling,
                        State::Held => CallState::Held,
                        _ => CallState::Active,
                    });
                    // (Ringing, with the phone's own notification of
                    // it up: that one is the call's, with who it is.)
                    if shown.state.ringing() && self.rung() {
                        continue;
                    }
                    // (A notification's words are the person's: the language
                    // as it is now, the service having started before.)
                    olo_kit::words::choose();
                    let who = pbap::name_of(&self.contacts, &shown.number)
                        .or_else(|| Some(shown.name.clone()).filter(|n| !n.is_empty()))
                        .or_else(|| Some(shown.number.clone()).filter(|n| !n.is_empty()))
                        .unwrap_or_else(|| olo_kit::words::tr("Unknown caller").into());
                    let mut note = Note::new(who).subtitle(self.call_here.map_or("", |c| olo_kit::words::tr(c.words()))).icon("phone").sticky(true);
                    note = if shown.state.ringing() {
                        note.action("answer", olo_kit::words::tr("Answer")).action("hangup", olo_kit::words::tr("Decline"))
                    } else {
                        note.action("hangup", olo_kit::words::tr("Hang Up"))
                    };
                    let had = self.call_note;
                    let id = self.notes.show(had, note);
                    self.call_note = Some(id);
                    if had.is_none() {
                        self.remember(id, About::CallHere);
                    }
                }
                E::Close => {
                    self.call_here = None;
                    if let Some(id) = self.call_note.take() {
                        self.notes.close(id);
                    }
                }
                E::Failed(why) => {
                    olo_kit::words::choose();
                    let id = self.notes.show(None, Note::new(olo_kit::words::tr("Call")).body(olo_kit::words::of_said(&why)).icon("phone").kind(olo_kit_base::notify::NoteKind::Error));
                    self.remember(id, About::CallFailed);
                }
            }
        }
    }

    /// The phone's own notification of a call ringing is up.
    fn rung(&self) -> bool {
        self.others.as_ref().is_some_and(|o| self.about.iter().any(|(id, about)| matches!(about, About::Call(g, uid) if *g == o.generation && o.notes.get(uid) == Some(id))))
    }

    fn call_job(&mut self, job: CallJob) {
        if let Some(jobs) = &self.call_jobs {
            let _ = jobs.send(job);
        }
    }

    /// The phone's other notifications (an iPhone's, `others`): their
    /// link opened when the phone shows the service (connected over low
    /// energy, its owner having allowed it), closed when the phone goes
    /// or they're turned off. While the phone is connected without it,
    /// it's asked to connect that way too, once, and advertised to for
    /// a while (`solicit`).
    fn others_link(&mut self) {
        let wanted = self.settings.others;
        let phone = self.phone.clone().filter(|p| p.kind == link::Kind::IPhone && wanted);
        let Some((phone, profiles)) = phone.zip(self.profiles.clone()) else {
            self.others_end();
            (self.others_since, self.others_at, self.others_fails, self.le_ask_at) = (None, None, 0, None);
            return;
        };
        if !phone.connected {
            if self.others.is_some() {
                self.others_lost();
            }
            self.others_since = None;
            return;
        }
        if self.state.model.is_empty()
            && let Some(model) = profiles.model(&phone.path)
        {
            tracing::info!("phone: it says it is {model}");
            self.state.model = model;
        }
        if self.others.is_some() {
            return;
        }
        // (After closing as they opened: not before their time. Without
        // this they were opened again the moment they closed, 4667
        // times in twelve minutes on Ben's iPhone, whose characteristics
        // BlueZ showed over the classic link.)
        let now = Instant::now();
        if self.others_at.is_some_and(|at| at > now) {
            return;
        }
        self.others_at = None;
        let mut link = match profiles.notifications(&phone.path) {
            Ok(Some(link)) => link,
            Ok(None) => {
                // Not there (yet): no low-energy link, or it shows none
                // of this. The phone is asked to connect that way now
                // and every few minutes, and advertised to for a while
                // from when it came (`solicit`); the link is taken the
                // moment BlueZ says it's up.
                self.others_since.get_or_insert(now);
                if self.le_ask_at.is_none_or(|at| at <= now) {
                    self.le_ask_at = Some(now + paced(LE_ASK));
                    profiles.connect_low_energy(&phone.path);
                }
                return;
            }
            Err(e) => {
                tracing::info!("phone: its other notifications can't be opened: {e}");
                self.others_failed();
                return;
            }
        };
        let Some((source, data)) = link.streams() else {
            self.others_failed();
            return;
        };
        self.others_opened += 1;
        let generation = self.others_opened;
        // A thread each: the two streams (a packet a read, until the
        // link goes), and the commands (a write waits for the phone).
        let sockets = [Arc::new(source), Arc::new(data)];
        for (name, socket, data) in [("phone-told", sockets[0].clone(), false), ("phone-answers", sockets[1].clone(), true)] {
            let to = self.tx.clone();
            let _ = std::thread::Builder::new().name(name.into()).spawn(move || {
                use std::io::Read as _;
                let mut stream = socket.as_ref();
                let mut packet = [0u8; 1024];
                loop {
                    match stream.read(&mut packet) {
                        Ok(n) if n > 0 => {
                            let said = if data { OthersSaid::Data(packet[..n].to_vec()) } else { OthersSaid::Told(packet[..n].to_vec()) };
                            if to.send(Ev::Others(generation, said)).is_err() {
                                return;
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        _ => break,
                    }
                }
                let _ = to.send(Ev::Others(generation, OthersSaid::Gone));
            });
        }
        let (write, commands) = mpsc::channel::<(Option<u64>, Vec<u8>)>();
        let writer = link.writer();
        let to = self.tx.clone();
        let _ = std::thread::Builder::new().name("phone-asks".into()).spawn(move || {
            for (number, command) in commands {
                if let Err(e) = writer(&command)
                    && to.send(Ev::Others(generation, OthersSaid::WriteFailed(number, Box::new(e)))).is_err()
                {
                    break;
                }
            }
        });
        if self.others_fails == 0 {
            tracing::info!("phone: its other notifications are open");
        }
        let mut state = Others::default();
        state.message_settings(self.session.as_ref().map(|_| self.state.link), &self.settings);
        // What Calendar here reminds of at this moment (the small file
        // its service keeps: read when the phone's calendar reminds).
        state.reminded = crate::others::Reminded(Some(Box::new(|title| {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
            olo_protocol::calendar::Coming::read().is_some_and(|coming| coming.reminds(title, now, REMINDED_WITHIN))
        })));
        self.others = Some(OthersLink { generation, opened_at: now, heard: false, sockets, state, write, notes: HashMap::new() });
        self.state.others = true;
    }

    /// Its other notifications couldn't be opened, or closed as they
    /// opened: tried again further and further apart.
    fn others_failed(&mut self) {
        let wait = paced(Duration::from_secs(OTHERS_AGAIN[self.others_fails.min(OTHERS_AGAIN.len() - 1)]));
        self.others_fails += 1;
        self.others_at = Some(Instant::now() + wait);
        if self.others_fails == 1 || self.others_fails == OTHERS_AGAIN.len() {
            tracing::info!("phone: its other notifications don't stay open: tried again in {} s", wait.as_secs());
        }
    }

    // Keep the deadline across a flap, without waking up for it while offline.
    fn others_due(&self) -> Option<Instant> {
        self.others_at.filter(|_| self.phone.as_ref().is_some_and(|p| p.connected))
    }

    fn others_lost(&mut self) {
        let Some(link) = &self.others else { return };
        let held = link.heard || link.opened_at.elapsed() >= paced(OTHERS_HELD);
        self.others_end();
        self.others_since = None;
        if held {
            (self.others_fails, self.others_at, self.le_ask_at) = (0, None, None);
        } else {
            self.others_failed();
        }
    }

    /// The link to the phone's other notifications is over: a call
    /// still shown as ringing goes (nothing more will be heard of it);
    /// the rest stay, as read.
    fn others_end(&mut self) {
        let Some(link) = self.others.take() else { return };
        for socket in &link.sockets {
            link::shutdown_socket(socket);
        }
        // (Said of one that held; one closed as it opened is said of in
        // `others_failed`, not a line an opening.)
        if link.heard || link.opened_at.elapsed() >= paced(OTHERS_HELD) || self.others_fails == 0 {
            tracing::info!("phone: its other notifications are closed");
        }
        self.state.others = false;
        let calls: Vec<NoteId> =
            self.about.iter().filter(|(id, about)| matches!(about, About::Call(g, _) if *g == link.generation) && link.notes.values().any(|n| n == id)).map(|(id, _)| *id).collect();
        for id in calls {
            self.notes.close(id);
        }
    }

    fn others_said(&mut self, said: OthersSaid) {
        let now = Instant::now();
        let Some(o) = &mut self.others else { return };
        // (Text messages come whole another way while their session is
        // open: theirs aren't shown twice.)
        o.state.message_settings(self.session.as_ref().map(|_| self.state.link), &self.settings);
        let effects = match said {
            OthersSaid::Told(packet) => {
                tracing::debug!("phone: told of a notification ({} bytes)", packet.len());
                o.heard = true;
                o.state.told(&packet, now)
            }
            OthersSaid::Data(packet) => {
                o.heard = true;
                o.state.data(&packet, now)
            }
            OthersSaid::WriteFailed(number, error) => o.state.write_failed(number, &error, now),
            OthersSaid::Gone => {
                // A link that held and went (the phone out of its reach
                // a moment) may come again: asked for anew, at once. One
                // that closed as it opened isn't asked for at once.
                self.others_lost();
                self.others_link();
                return;
            }
        };
        self.others_do(effects);
    }

    fn others_do(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            let Some(o) = &mut self.others else { return };
            match effect {
                Effect::Write(command) => {
                    let _ = o.write.send((o.state.lookup_number(&command), command));
                }
                Effect::Show(shown) => {
                    let mut note = Note::new(shown.title.clone()).subtitle(shown.app.clone()).body(shown.body.clone()).icon("phone");
                    if shown.call {
                        note = note.sticky(true);
                        // (The telephony service's word of the same
                        // call ringing, shown first: this one, with who
                        // it is as the phone says, is the call's.)
                        if self.call_here == Some(CallState::Ringing)
                            && let Some(id) = self.call_note.take()
                        {
                            self.notes.close(id);
                        }
                    }
                    if let Some(label) = &shown.positive {
                        note = note.action("positive", label.clone());
                    }
                    if let Some(label) = &shown.negative {
                        note = note.action("negative", label.clone());
                    }
                    // (Which app, never what it says.)
                    tracing::info!("phone: a notification of its {} shown{}", shown.app, if shown.call { " (a call)" } else { "" });
                    let (generation, had) = (o.generation, o.notes.get(&shown.uid).copied());
                    let id = self.notes.show(had, note);
                    if let Some(o) = &mut self.others {
                        o.notes.insert(shown.uid, id);
                    }
                    if had.is_none() {
                        self.remember(id, if shown.call { About::Call(generation, shown.uid) } else { About::Other(generation, shown.uid) });
                    }
                }
                Effect::Close(uid) => {
                    if let Some(id) = o.notes.remove(&uid) {
                        self.notes.close(id);
                    }
                }
            }
        }
    }

    /// Keep the conversations, the messages seen and the contacts for
    /// the next run (`kept`).
    fn keep_for_next_run(&mut self) {
        self.keep_at = None;
        let Some(phone) = &self.phone else { return };
        let mut seen: Vec<String> = self.seen.iter().cloned().collect();
        seen.sort();
        let mut whole: Vec<String> = self.whole.iter().filter(|h| self.seen.contains(*h)).cloned().collect();
        whole.sort();
        let kept = crate::kept::Kept {
            phone: phone.address.clone(),
            message_names: true,
            database: self.database,
            threads: self.threads.clone(),
            seen,
            whole,
            replies_checked: self.old_replies.is_none(),
            contacts: self.contacts.iter().map(|c| Person { name: c.name.clone(), phones: c.phones.clone(), emails: c.emails.clone() }).collect(),
        };
        if let Err(e) = crate::kept::save(&kept) {
            if self.keep_retry == KEEP_AFTER {
                tracing::warn!("phone: can't keep its conversations in {}: {e}", crate::kept::path().display());
            }
            self.keep_at = Some(Instant::now() + self.keep_retry);
            self.keep_retry = (self.keep_retry * 2).min(Duration::from_secs(60));
        } else {
            self.keep_retry = KEEP_AFTER;
        }
    }

    /// The phone's battery and what it's playing (BlueZ's own remote
    /// control of its player), while it's connected.
    fn details(&mut self) {
        let phone = self.phone.as_ref().filter(|p| p.connected);
        let music = phone.zip(self.profiles.as_ref()).and_then(|(p, profiles)| profiles.music(&p.path));
        self.state.battery = phone.and_then(|p| p.battery);
        self.music_player = music.as_ref().map(|m| m.player.clone());
        self.state.music = music.map(|m| olo_protocol::phone::Music { playing: m.playing, title: m.title, artist: m.artist, album: m.album });
    }

    /// Ask BlueZ for a channel to the phone's messages (on a thread: it
    /// waits while the phone is looked for, half a minute with a real
    /// one); the channel comes as `Ev::Opened`, a failure as the
    /// session's `NoChannel`.
    fn open(&mut self) {
        self.register();
        let (Some(profiles), Some(phone)) = (self.profiles.clone().filter(|_| self.state.profiles), &self.phone) else { return };
        self.generation += 1;
        (self.opening, self.retry_at) = (true, None);
        self.opening_until = Some(Instant::now() + OPEN_ANSWER);
        if !phone.bredr_connected.unwrap_or(phone.connected) {
            self.paged_at = Some(Instant::now());
        }
        if self.state.link != Link::Allow {
            self.state.link = if phone.connected { Link::Connecting } else { Link::Away };
        }
        let (tx, generation, path) = (self.tx.clone(), self.generation, phone.path.clone());
        let let_go = std::mem::take(&mut self.let_go);
        // A call can start in the three seconds between BlueZ's busy
        // reply and this retry. Count a reset only when we request it.
        let unstick = std::mem::take(&mut self.unstick) && self.call_here.is_none();
        if unstick {
            self.unstick_tries += 1;
            self.unstuck_at = Some(Instant::now());
            tracing::info!(
                "phone: Bluetooth has said it's busy with the phone {} times running ({}): told to let go of what it's stuck on, and asked again (attempt {})",
                self.busy,
                if phone.connected { "connected" } else { "not connected" },
                self.unstick_tries
            );
        }
        self.opening_until = Some(Instant::now() + OPEN_ANSWER + if unstick { Duration::from_secs(15) } else { Duration::ZERO });
        let _ = std::thread::Builder::new().name("phone-open".into()).spawn(move || {
            if unstick && let Err(e) = profiles.unstick(&path, paced(UNSTICK_SETTLE)) {
                tracing::info!("phone: Bluetooth wasn't let go of what it's stuck on: {e}");
            }
            if let_go {
                profiles.let_go(&path, Channel::Messages);
            }
            let asked = Instant::now();
            let said = match profiles.open(&path, Channel::Messages) {
                Ok(()) => FromSession::Asked,
                Err(e) => FromSession::NoChannel(e.to_string(), asked.elapsed()),
            };
            let _ = tx.send(Ev::Session(generation, said));
        });
    }

    /// A channel BlueZ opened.
    fn opened(&mut self, opened: Opened) {
        if self.phone.as_ref().map(|p| p.path.as_str()) != Some(opened.phone.as_str()) {
            return;
        }
        let tx = self.tx.clone();
        match opened.channel {
            Channel::Messages => {
                // BlueZ can hand over another channel before the old one
                // closes or ConnectProfile returns. Both can still report
                // an error, which belongs to the previous generation.
                self.end_session();
                let generation = self.generation;
                tracing::info!("phone: a channel to its messages is open ({})", if opened.stream.packets() { "packets: L2CAP" } else { "a stream: RFCOMM" });
                let (cmds, heard) = mpsc::channel();
                self.session = Some(cmds);
                // A replacement channel has yet to identify its database.
                // The previous channel's Ready state cannot authorize a
                // read receipt or release a reply to an old notification.
                if self.state.link == Link::Ready {
                    self.state.link = Link::Connecting;
                }
                self.let_go = false;
                self.channel_at = Some(Instant::now());
                // Its end is waited for (asleep): a phone that closes the
                // channel, or a link that goes under it, is known of at
                // once, not when next something is asked of it.
                let (gone, hung) = (opened.stream.gone(), tx.clone());
                let _ = std::thread::Builder::new().name("phone-link".into()).spawn(move || {
                    gone.wait();
                    let _ = hung.send(Ev::Session(generation, FromSession::Hung));
                });
                let _ = std::thread::Builder::new().name("phone-session".into()).spawn(move || {
                    session(opened.stream, heard, |said| {
                        let _ = tx.send(Ev::Session(generation, said));
                    })
                });
            }
            // The phone telling of messages: each fetched by the session.
            Channel::Notifications => {
                let Some(cmds) = self.session.clone() else { return };
                if !self.told {
                    tracing::info!("phone: it connected back to tell of messages");
                }
                (self.told, self.check_at) = (true, None);
                opened.stream.patience(Duration::ZERO);
                let _ = std::thread::Builder::new().name("phone-events".into()).spawn(move || {
                    let _ = map::serve_notifications(opened.stream, |event| match event {
                        map::Event::New { handle, folder } => {
                            let _ = cmds.send(Cmd::Fetch { handle, folder, listed: None });
                        }
                        map::Event::Other { kind, handle, folder }
                            if map::is_handle(&handle) && (kind.eq_ignore_ascii_case("SendingSuccess") || (kind.eq_ignore_ascii_case("MessageShift") && map::folder_is_sent(&folder))) =>
                        {
                            let folder = if folder.is_empty() { "TELECOM/MSG/SENT".into() } else { folder };
                            let _ = cmds.send(Cmd::Fetch { handle, folder, listed: None });
                        }
                        _ => {}
                    });
                });
            }
            Channel::Contacts => {
                let generation = self.generation;
                let _ = std::thread::Builder::new().name("phone-contacts".into()).spawn(move || {
                    if let Ok(contacts) = pbap::contacts(opened.stream) {
                        let _ = tx.send(Ev::Session(generation, FromSession::Contacts(contacts)));
                    }
                });
            }
        }
    }

    /// Olo's advertisement to an iPhone, broadcast while its switches for
    /// this computer are waited for (its messages refused; or its
    /// contacts, for the first minutes after its messages opened) and
    /// for no longer than `ALLOW_FOR`: an iPhone offers the switches only
    /// while it's asked so (`link::Profiles::solicit`).
    fn solicit(&mut self) {
        let waited = self.allow_since.is_some_and(|since| since.elapsed() < ALLOW_FOR);
        let wanting = match self.state.link {
            Link::Allow => true,
            Link::Ready => !self.state.contacts,
            _ => false,
        };
        // (And for its other notifications, which come over low energy:
        // an iPhone connects that way to a computer advertising for
        // them. For a while after the phone came, while they aren't
        // open.)
        let others = self.settings.others && self.others.is_none() && self.others_since.is_some_and(|since| since.elapsed() < ALLOW_FOR);
        let phone = self.phone.as_ref().filter(|p| p.kind == link::Kind::IPhone && p.connected && self.state.profiles && ((wanting && waited) || others));
        let Some(phone) = phone else {
            if self.solicit.take().is_some() {
                tracing::info!("phone: no longer advertising for the iPhone's switches");
            }
            return;
        };
        if self.solicit.is_some() || self.solicit_failed {
            return;
        }
        let Some(profiles) = &self.profiles else { return };
        match profiles.solicit(&phone.path) {
            Ok(s) => {
                tracing::info!("phone: advertising to the iPhone for its switches (Show Notifications, Sync Contacts)");
                self.solicit = Some(s);
            }
            Err(e) => {
                tracing::info!("phone: can't advertise for the iPhone's switches: {e}");
                self.solicit_failed = true;
            }
        }
    }

    fn end_session(&mut self) {
        // An explicit replacement ends the old channel's work.
        if let Some(o) = &mut self.others {
            let effects = o.state.discard_texts();
            self.others_do(effects);
        }
        self.scope = groups::Scope::default();
        if let Some(cmds) = self.session.take() {
            let _ = cmds.send(Cmd::Close);
        }
        (self.opening, self.opening_until) = (false, None);
        self.generation += 1;
    }

    /// How long until a phone out of reach is asked for again: further
    /// and further apart (`AWAY`), but at least every minute for its
    /// first half hour away (`AWAY_A_WHILE`).
    fn away_wait(&self) -> u64 {
        let away_for = now().saturating_sub(self.state.since);
        let last = if self.state.link == Link::Away && away_for < AWAY_A_WHILE { 2 } else { AWAY.len() - 1 };
        AWAY[self.tries.min(last)]
    }

    /// What the session says.
    fn from_session(&mut self, said: FromSession) {
        match said {
            FromSession::Asked => {
                if self.opening {
                    self.opening_until = Some(Instant::now() + OPEN_COMES);
                }
            }
            FromSession::Hung => {
                // (Its own end, after it ended here, says nothing new.)
                let Some(cmds) = self.session.take() else { return };
                let _ = cmds.send(Cmd::Close);
                self.generation += 1;
                (self.opening, self.opening_until, self.check_at) = (false, None, None);
                self.state.link = Link::Away;
                // Asked for again at once (its owner turned the switch
                // off and on; the link dropped a moment). A phone that
                // closes it as it opens, time after time, is asked
                // further and further apart: never a second a round for
                // good.
                self.hangs = if self.channel_at.is_none_or(|at| at.elapsed() >= HELD_UP) { 0 } else { self.hangs + 1 };
                if self.hangs <= 2 {
                    tracing::info!("phone: it closed the channel to its messages (or the link went): asking again");
                    (self.tries, self.retry_at) = (0, Some(Instant::now() + Duration::from_secs(1)));
                } else {
                    let wait = AWAY[(self.hangs - 3).min(AWAY.len() - 1)];
                    tracing::info!("phone: it closes the channel to its messages as it opens: asking again in {wait} s");
                    self.retry_at = Some(Instant::now() + paced(Duration::from_secs(wait)));
                }
            }
            // It took the channel and said nothing: asleep. Asked again
            // seldom; at once when it comes by itself (`devices`).
            FromSession::Silent => {
                (self.opening, self.session, self.opening_until, self.check_at) = (false, None, None, None);
                let wait = paced(Duration::from_secs(SILENT[self.silent.min(SILENT.len() - 1)]));
                self.silent += 1;
                tracing::info!("phone: it took the channel to its messages and said nothing for {} s (asleep?): asked again in {} s", paced(FIRST_ANSWER).as_secs(), wait.as_secs());
                self.state.link = Link::Away;
                if self.phone.as_ref().is_some_and(|p| p.connected) {
                    self.state.trouble = olo_kit::words::en("The phone is connected but isn’t answering (it may be asleep). It’s asked again from time to time, and at once when it wakes.").into();
                }
                self.retry_at = Some(Instant::now() + wait);
            }
            FromSession::NoChannel(why, took) => {
                (self.opening, self.session, self.opening_until) = (false, None, None);
                // (An answer of the low-energy side between two refusals
                // isn't the phone taking the connection.)
                self.refused = if is_refused(&why) {
                    self.refused + 1
                } else if why.contains("le-connection") {
                    self.refused
                } else {
                    0
                };
                self.state.link = Link::Away;
                // (BlueZ busy with the phone, connecting or pairing:
                // soon; otherwise further and further apart.)
                // (Busy for good, it's asked as a phone out of reach is:
                // not every three seconds for ever.)
                let conn_busy = is_connection_busy(&why);
                let busy = conn_busy || why.contains("no channel came");
                self.busy = if busy { self.busy + 1 } else { 0 };
                if !conn_busy {
                    self.unstick_tries = 0;
                }
                let connected = self.phone.as_ref().is_some_and(|p| p.connected);
                // When BlueZ gets wedged in `br-connection-busy` (either while
                // Connected=true on a stale classic ACL/LE bearer or while
                // Connected=false with a stranded page/SDP request), recover
                // automatically via Device1.Disconnect + settle + Device1.Connect,
                // repeating with exponential backoff if it stays stuck. Never
                // disconnect while an active hands-free call is in progress.
                let stuck = conn_busy && self.busy >= UNSTICK_AFTER && self.call_here.is_none();
                let unstick_wait = paced(Duration::from_secs(unstick_backoff(self.unstick_tries)));
                if stuck && self.unstuck_at.is_none_or(|at| at.elapsed() >= unstick_wait) {
                    self.unstick = true;
                }
                let wait = if busy && (self.busy <= BUSY_SOON || self.unstick) { 3 } else { self.away_wait() };
                self.tries += 1;
                self.retry_at = Some(Instant::now() + Duration::from_secs(wait));
                // Why, said plainly when the phone is there and still
                // can't be spoken to (out of reach needs no more words).
                // Said when it changes, and again now and then while it
                // doesn't, with how many times it has been.
                if self.said_why != why {
                    tracing::info!("phone: no channel to its messages, the phone {} ({why}, said after {} ms)", if connected { "connected" } else { "not connected" }, took.as_millis());
                    (self.said_why, self.why_times, self.why_said_at) = (why.clone(), 1, Some(Instant::now()));
                } else {
                    self.why_times += 1;
                    if self.why_said_at.is_none_or(|at| at.elapsed() >= SAY_AGAIN) {
                        tracing::info!(
                            "phone: still no channel to its messages, the phone {} ({why}, said after {} ms; {} times running, asked again in {wait} s)",
                            if connected { "connected" } else { "not connected" },
                            took.as_millis(),
                            self.why_times
                        );
                        self.why_said_at = Some(Instant::now());
                    }
                }
                let busy_told = conn_busy && (connected || self.unstick || self.unstick_tries > 0 || self.report_retries);
                self.state.trouble = no_channel_says(&self.state.name, &why, connected, busy_told, self.refused, self.report_retries);
            }
            FromSession::NotAllowed => {
                (self.opening, self.session, self.opening_until) = (false, None, None);
                if self.state.link != Link::Allow {
                    tracing::info!("phone: it refuses its messages until its owner allows this computer (its switches for it)");
                }
                self.state.link = Link::Allow;
                self.state.trouble.clear();
                self.said_why.clear();
                let since = *self.allow_since.get_or_insert_with(Instant::now);
                self.retry_at = Some(Instant::now() + if since.elapsed() < ALLOW_FOR { ALLOW_EVERY } else { ALLOW_LATER });
            }
            FromSession::Database(id) => self.message_database(id),
            FromSession::Up { inbox, sent } => {
                (self.tries, self.retry_at, self.silent, self.busy, self.refused) = (0, None, 0, 0, 0);
                (self.report_retries, self.unstick_tries, self.unstick, self.unstuck_at) = (false, 0, false, None);
                tracing::info!("phone: its messages are open ({} in inbox, {} in sent)", inbox.len(), sent.len());
                self.state.link = Link::Ready;
                self.state.trouble.clear();
                self.said_why.clear();
                self.allow_since.get_or_insert_with(Instant::now);
                // Looked in on from here on; what was sent meanwhile goes.
                (self.told, self.asked_again, self.check_at) = (false, false, Some(Instant::now() + paced(CHECK_UNTOLD)));
                self.discover(&inbox, &sent);
                self.check_old_replies(&sent);
                self.take_listed(inbox, false);
                self.take_listed(sent, true);
                if self.scope.pending_reviews == 0 {
                    if self.held.iter().any(|h| h.note.is_some()) {
                        self.review_addresses();
                    } else {
                        self.release_held();
                    }
                }
                // Its contacts (names for numbers): asked for now, and
                // again while they haven't come.
                self.contacts_tries = 0;
                self.ask_contacts();
                self.count();
            }
            // Looked in on: what it didn't tell of is taken as what it
            // tells of is. A phone that hasn't connected back to tell is
            // asked to once more, and looked in on often.
            FromSession::Listed { inbox, sent } => {
                self.discover(&inbox, &sent);
                self.take_listed(inbox, false);
                self.take_listed(sent, true);
                self.count();
                if !self.told && !self.asked_again {
                    self.asked_again = true;
                    if let Some(cmds) = &self.session {
                        let _ = cmds.send(Cmd::Notify);
                    }
                }
                self.check_at = (!self.told).then(|| Instant::now() + paced(CHECK_UNTOLD));
            }
            FromSession::Reviewed => {
                self.scope.pending_reviews = self.scope.pending_reviews.saturating_sub(1);
                if self.scope.pending_reviews == 0 {
                    self.release_held();
                }
            }
            FromSession::SentListed(sent) => {
                self.discover(&[], &sent);
                if self.old_replies.as_ref().is_some_and(HashMap::is_empty) {
                    self.check_old_replies(&sent);
                }
                self.take_listed(sent, true);
                self.count();
            }
            FromSession::Came { row, mut whole, outgoing, announce, sent_tail } => {
                if !sent_tail.is_empty() {
                    self.discover(std::slice::from_ref(&row), &sent_tail);
                    self.take_listed(sent_tail, true);
                }
                let row = Listed { read: outgoing || row.read || whole.read, sent: outgoing, ..row };
                if row.mms {
                    include_subject(&row, &mut whole);
                }
                if self.seen.contains(&row.handle) {
                    self.checked_envelope(&row, Some(&whole));
                    self.review_message(&row, Some(&whole), outgoing);
                    self.count();
                    return;
                }
                let text = if whole.text.is_empty() { row.subject.clone() } else { whole.text.clone() };
                let kept = self.keep_addressed(&row, text, outgoing, Some(&whole));
                let addressed = self.checked_envelope(&row, Some(&whole));
                if (row.may_have_more_recipients() || !whole.text.is_empty()) && self.seen.contains(&row.handle) {
                    self.whole.insert(row.handle.clone());
                }
                self.count();
                if announce
                    && !row.read
                    && let Some((ti, mi)) = kept
                {
                    self.came(ti, mi, addressed);
                }
            }
            FromSession::Whole(row, body) => self.whole_came(*row, body),
            FromSession::Contacts(contacts) => {
                if !self.state.contacts {
                    tracing::info!("phone: its contacts came ({})", contacts.len());
                }
                self.state.contacts = true;
                self.contacts_at = None;
                if self.contacts != contacts {
                    self.contacts = contacts;
                    self.labels.refresh(&mut self.threads, &self.contacts, false);
                    // A changed card may have no messages. Compare books
                    // only when PBAP supplies one, then publish and save.
                    self.digest = None;
                }
            }
            FromSession::Sent { to, text, handle, done, note, answer } => {
                if done.is_ok() {
                    // (An iPhone keeps nothing of what was sent through
                    // it: kept here. Keeping the handle when the phone
                    // gives one avoids duplicating it if `sent` syncs.)
                    let at = now() as i64;
                    let ti = self.thread_for(&to, "");
                    let handle = handle.unwrap_or_default();
                    if !handle.is_empty() {
                        self.seen.insert(handle.clone());
                        self.whole.insert(handle.clone());
                    }
                    self.threads[ti].messages.push(Message { handle, text, at, outgoing: true, read: true, ..Default::default() });
                    self.count();
                    // (Kept at once: what was sent is nowhere else.)
                    self.keep_for_next_run();
                }
                if let (Err(why), Some(note)) = (&done, note) {
                    self.notes.show(Some(note), failed_reply_note(why));
                }
                if let Some(answer) = answer {
                    let _ = answer.send(Reply { ok: done.is_ok(), error: done.err(), ..Default::default() });
                }
            }
            FromSession::Down(why) => {
                (self.opening, self.session, self.opening_until, self.check_at) = (false, None, None, None);
                if !why.is_empty() {
                    tracing::info!("phone: the session ended: {why}");
                    if self.phone.as_ref().is_some_and(|p| p.connected) {
                        self.state.trouble = olo_kit::en!("The phone’s messages stopped ({}).", why.trim_end_matches('.'));
                    }
                }
                self.state.link = Link::Away;
                // (Tried again at once, once: a link dropped and still there.)
                self.retry_at = Some(Instant::now() + Duration::from_secs(if self.tries == 0 { 2 } else { self.away_wait() }));
                self.tries += 1;
            }
        }
    }

    /// What a listing of the inbox or sent folder has that's new here: an
    /// incoming message that has just come is fetched whole and told of, the
    /// rest is kept as what there was (outgoing replies from `sent` are kept
    /// read and silent, deduplicated against replies sent from Olo); and what
    /// may be only a message's beginning is asked for whole.
    fn take_listed(&mut self, listed: Vec<Listed>, from_sent: bool) {
        let now_s = now() as i64;
        let mut fetch = Vec::new();
        // What a listing has of a message may be only its
        // beginning: those are asked for whole, once each (the
        // ones kept from before too, the newest first).
        let mut cut = Vec::new();
        let android = self.state.kind == Kind::Android;
        // (Oldest first, as conversations keep them.)
        for mut row in listed.into_iter().rev() {
            let outgoing = from_sent || row.sent;
            row.sent = outgoing;
            if self.seen.contains(&row.handle) {
                self.review_message(&row, None, outgoing);
                // A reused handle can now own a different preview.
                if !self.whole.contains(&row.handle) && (self.scope.needs_envelope(&row) || may_be_cut_for(&row.subject, android)) && self.scope.requested_envelopes.insert(row.handle.clone()) {
                    cut.push(row);
                }
                continue;
            }
            let fresh = !outgoing && !row.read && when(&row.datetime).is_some() && just_came(&row.datetime, now_s);
            if self.scope.needs_envelope(&row) {
                // An iPhone also lists iMessages as SMS_GSM. The full
                // envelope can name more recipients even for a short
                // text. Wait for it before offering a direct reply.
                if self.scope.requested_envelopes.insert(row.handle.clone()) {
                    fetch.push((row, if outgoing { "sent" } else { "inbox" }, fresh));
                }
                continue;
            }
            let may_be_cut = may_be_cut_for(&row.subject, android) && !self.whole.contains(&row.handle);
            if outgoing {
                // If the phone omitted `recipient_addressing` in the listing,
                // fetch the full bMessage so `BENV` gives us the counterpart.
                if row.recipients().is_empty() {
                    fetch.push((row, "sent", false));
                } else {
                    let inserted = self.keep_addressed(&row, row.subject.clone(), true, None).is_some();
                    if inserted && may_be_cut {
                        cut.push(row);
                    }
                }
                continue;
            }
            // One that has just come (while the service wasn't
            // there to be told) is fetched whole and told of; the
            // rest is what there was.
            // A short, read message may still need its originator
            // vCard. Never combine unrelated senders under a blank key.
            if fresh || row.sender.trim().is_empty() {
                fetch.push((row, "inbox", fresh));
            } else {
                self.keep_addressed(&row, row.subject.clone(), false, None);
                if may_be_cut {
                    cut.push(row);
                }
            }
        }
        let pending = !fetch.is_empty() || !cut.is_empty();
        if let Some(cmds) = &self.session {
            for (row, folder, announce) in fetch {
                let _ = cmds.send(Cmd::Fetch { handle: row.handle.clone(), folder: folder.into(), listed: Some((Box::new(row), announce)) });
            }
            for row in cut.into_iter().rev() {
                let _ = cmds.send(Cmd::Whole(Box::new(row)));
            }
        }
        if pending {
            self.review_addresses();
        }
    }

    // Even a short sent listing can omit a second recipient's country
    // code. A fetch can start another batch, so wait for each batch's
    // acknowledgment. Refused and empty bodies also finish normally.
    fn review_addresses(&mut self) {
        if let Some(cmds) = &self.session
            && cmds.send(Cmd::Reviewed).is_ok()
        {
            self.scope.pending_reviews += 1;
        }
    }

    /// Older versions could discard a sent reply on a prefix match.
    /// Leave the seen set alone. It also covers rejected messages.
    /// Ask only about handles missing from every conversation and
    /// still listed in this phone's sent folder with the old match.
    fn check_old_replies(&mut self, sent: &[Listed]) {
        let Some(cmds) = &self.session else { return };
        let Some(missing) = &mut self.old_replies else { return };
        missing.clear();
        if sent.is_empty() {
            return;
        }
        let android = self.state.kind == Kind::Android;
        missing.extend(
            sent.iter()
                .filter(|row| self.seen.contains(&row.handle) && self.whole.contains(&row.handle) && may_be_cut_for(&row.subject, android) && !row.subject.trim().is_empty())
                .map(|row| (row.handle.clone(), row.clone())),
        );
        for m in self.threads.iter().flat_map(|t| &t.messages).filter(|m| !m.retired) {
            if missing.is_empty() {
                break;
            }
            missing.remove(&m.handle);
        }
        missing.retain(|_, row| {
            let Some(at) = when(&row.datetime) else { return false };
            let recipients = row.recipients();
            let [(address, _)] = recipients.as_slice() else { return false };
            let key = crate::conversation_key(&self.threads, address, self.scope.numbers(&self.contacts));
            if key.is_empty() {
                return false;
            }
            let Some(thread) = self.threads.iter().find(|t| t.key == key) else { return false };
            thread.messages.iter().any(|m| !m.retired && m.outgoing && m.at.abs_diff(at) <= OUTGOING_DEDUP_SECS && m.text.trim().starts_with(row.subject.trim()))
        });
        for row in missing.values() {
            let _ = cmds.send(Cmd::Whole(Box::new(row.clone())));
        }
        if missing.is_empty() {
            self.old_replies = None;
            self.keep_at.get_or_insert(Instant::now() + KEEP_AFTER);
        } else {
            self.review_addresses();
        }
    }

    /// Replace a preview with the full text. A reply that looked like
    /// another reply can now be compared, even if the preview was exact.
    fn whole_came(&mut self, row: Listed, mut body: Option<BMessage>) {
        let handle = row.handle.clone();
        self.checked_envelope(&row, body.as_ref());
        if row.mms
            && let Some(whole) = &mut body
        {
            include_subject(&row, whole);
        }
        if let Some(pending) = &mut self.old_replies
            && let Some(row) = pending.remove(&handle)
        {
            if pending.is_empty() {
                self.old_replies = None;
                self.keep_at.get_or_insert(Instant::now() + KEEP_AFTER);
            }
            if let Some(whole) = body.filter(|m| m.text.trim().starts_with(row.subject.trim())) {
                self.keep_addressed(&row, whole.text.clone(), true, Some(&whole));
            }
            return;
        }
        if let Some(whole) = body.as_ref() {
            self.review_message(&row, Some(whole), row.sent);
        }
        if self.whole.insert(handle.clone()) && self.phone.is_some() {
            // A completed envelope check need not change the text.
            // Remember the handle even when there is no new group.
            self.keep_at.get_or_insert(Instant::now() + KEEP_AFTER);
        }
        let Some(text) = body.map(|b| b.text).filter(|t| !t.is_empty()) else { return };
        for thread in &mut self.threads {
            let Some(i) = thread.messages.iter().position(|m| !m.retired && m.handle == handle) else { continue };
            if thread.messages[i].text != text {
                // The change counter normally compares lengths. A full
                // message can replace an equally long preview.
                self.digest = None;
                thread.messages[i].text = text;
            }
            merge_sent(&mut thread.messages, i, &self.whole, self.state.kind == Kind::Android);
            break;
        }
    }

    /// Ask BlueZ for a channel to the phone's contacts; and, until they
    /// come, again: every 15 s for the first five minutes of a session
    /// (the phone's owner is turning its switches on), then every five
    /// minutes.
    fn ask_contacts(&mut self) {
        self.contacts_at = None;
        let (Some(profiles), Some(phone)) = (self.profiles.clone(), &self.phone) else { return };
        if !phone.contacts || self.state.link != Link::Ready {
            return;
        }
        let path = phone.path.clone();
        let _ = std::thread::Builder::new().name("phone-open".into()).spawn(move || {
            if let Err(e) = profiles.open(&path, Channel::Contacts) {
                tracing::debug!("phone: its contacts: {e}");
            }
        });
        if !self.state.contacts {
            self.contacts_tries += 1;
            self.contacts_at = Some(Instant::now() + Duration::from_secs(if self.contacts_tries <= 20 { 15 } else { 300 }));
        }
    }

    /// Keep the label from the message even when a contact matches.
    fn thread_for(&mut self, address: &str, named: &str) -> usize {
        let key = crate::conversation_key(&self.threads, address, self.scope.numbers(&self.contacts));
        if let Some(i) = self.threads.iter().position(|t| t.key == key) {
            return i;
        }
        self.labels.remember(&self.contacts, address);
        let name = if named.trim().is_empty() { address } else { named.trim() }.to_owned();
        self.threads.push(Conversation { key, name, address: address.to_owned(), messages: Vec::new() });
        self.threads.len() - 1
    }

    /// How many conversations and unread messages there are, said.
    fn count(&mut self) {
        self.state.conversations = self.threads.len() as u32;
        self.state.unread = self.threads.iter().map(|t| t.unread() as u32).sum();
        self.notes.badge(self.state.unread);
    }

    /// A message has just come: told of, and its code taken up.
    fn came(&mut self, ti: usize, mi: usize, addressed: bool) {
        let thread = &self.threads[ti];
        let message = &thread.messages[mi];
        let name = self.labels.title(thread);
        let code = if self.settings.codes { codes::find(&message.text) } else { None };
        let id = code.map(|code| {
            self.next_code += 1;
            let from = code.service.clone().unwrap_or_else(|| name.to_owned());
            let age = Duration::from_secs((now() as i64 - message.at).clamp(0, JUST) as u64);
            self.codes.push(Pending {
                id: self.next_code,
                code,
                from,
                until: Instant::now() + CODE_LIFE.saturating_sub(age),
                round: None,
                asking: None,
                given: HashSet::new(),
                link: None,
                account: String::new(),
            });
            self.state.codes += 1;
            self.state.code_at = Some(now());
            self.next_code
        });
        if self.settings.notify == Notify::Messages {
            let mut note = message_note(name, self.settings.show_text.then_some(message.text.as_str()), id.is_some());
            if !addressed || thread.is_group() {
                note.reply = None;
            }
            if thread.is_group() {
                note.summary = olo_kit::tr!("Group: {}", thread.name);
                if self.settings.show_text {
                    let sender = self.labels.sender(message).unwrap_or_else(|| olo_kit::words::tr("Unknown sender"));
                    note.body = olo_kit::tr!("{}: {}", sender, message.text);
                }
            }
            let key = thread.key.clone();
            let note_id = self.notes.show(None, note);
            self.remember(note_id, About::Message(key, id, message.handle.clone(), addressed && !thread.is_group()));
        }
        if let Some(id) = id {
            self.ask_browsers(id);
        }
    }

    /// Send `text` to `to`: a conversation's key, or a number or an
    /// address.
    fn send(&mut self, to: &str, text: String, note: Option<NoteId>, answer: Option<mpsc::Sender<Reply>>) {
        let refuse = |why: &str, answer: Option<mpsc::Sender<Reply>>| {
            if let Some(answer) = answer {
                let _ = answer.send(Reply { ok: false, error: Some(why.to_owned()), ..Default::default() });
            }
        };
        if crate::group_target(&self.threads, to) {
            return refuse(olo_kit::words::en("Reply to this group on your phone."), answer);
        }
        let address = self.threads.iter().find(|t| t.key == to).map_or_else(|| to.trim(), |t| t.address.as_str());
        // A notification supplies an exact conversation key, which can
        // look like a local number. Its resolved address still has to
        // identify one recipient, as a typed address must.
        let ambiguous = |number| crate::needs_country_code(&self.threads, number, self.scope.numbers(&self.contacts));
        let typed = (note.is_none() && to != address).then_some(to);
        if ambiguous(address) || typed.is_some_and(ambiguous) {
            let why = olo_kit::words::en("Use the full phone number, including the country code.");
            if let Some(note) = note {
                self.notes.show(Some(note), failed_reply_note(why));
            }
            return refuse(why, answer);
        }
        if address.trim().is_empty() {
            return refuse(olo_kit::words::en("Reply to this group on your phone."), answer);
        }
        let to = pbap::number(address).unwrap_or_else(|| address.to_owned());
        let explicit = note.is_none() && (typed.unwrap_or(&to).trim_start().starts_with('+') || to.contains('@'));
        match &self.session {
            Some(cmds) if self.state.link == Link::Ready && (explicit || self.scope.pending_reviews == 0) => {
                if let Err(mpsc::SendError(Cmd::Send { answer, .. })) = cmds.send(Cmd::Send { to, text, note, answer }) {
                    refuse("The phone went.", answer);
                }
            }
            // The link is down or coming back (a moment, most often):
            // held for it, and the phone asked for now.
            _ if self.phone.is_some() && matches!(self.state.link, Link::Away | Link::Connecting | Link::Ready) => {
                self.held.push(Held { to, typed: typed.map(str::to_owned), text, note, answer, until: Instant::now() + paced(HOLD).max(Duration::from_secs(3)) });
                if self.session.is_none() && !self.opening {
                    self.retry_at = None;
                    self.open();
                }
            }
            _ => {
                if let Some(note) = note {
                    self.notes.show(Some(note), failed_reply_note("The phone isn’t connected."));
                }
                refuse("The phone isn’t connected.", answer);
            }
        }
    }

    /// A conversation's messages read, here and on the phone.
    fn mark_read(&mut self, key: &str) {
        let Some(t) = self.threads.iter_mut().find(|t| t.key == key) else { return };
        let handles: Vec<String> = t
            .messages
            .iter_mut()
            .filter(|m| !m.outgoing && !m.read)
            .filter_map(|m| {
                m.read = true;
                (!m.retired && !m.handle.is_empty()).then(|| m.handle.clone())
            })
            .collect();
        if self.state.link == Link::Ready
            && !handles.is_empty()
            && let Some(cmds) = &self.session
        {
            let _ = cmds.send(Cmd::MarkRead(handles));
        }
        self.count();
    }

    /// What's asked on the socket.
    fn ask(&mut self, request: Request, on_a_screen: bool, answer: mpsc::Sender<Reply>) {
        let no = |why: &str| Reply { ok: false, error: Some(why.to_owned()), ..Default::default() };
        // (What a message says is the person's: not a program's on an
        // agent's screen.)
        let private = !matches!(request, Request::Status | Request::Browser { .. });
        let reply = match request {
            _ if private && on_a_screen => no("not from an agent's screen"),
            Request::Status => Reply { ok: true, state: Some(self.state.clone()), ..Default::default() },
            Request::Code => match self.codes.last() {
                Some(c) => Reply { ok: true, code: Some(c.code.code.clone()), from: Some(c.from.clone()), ..Default::default() },
                None => no("no code has come in the last few minutes"),
            },
            Request::Conversations => {
                let mut all = self.threads.clone();
                for thread in &mut all {
                    self.labels.for_display(thread);
                }
                all.sort_by_key(|t| std::cmp::Reverse(t.latest()));
                let owner = self
                    .phone
                    .as_ref()
                    .filter(|p| !p.address.trim().is_empty() && !p.path.is_empty())
                    .map(|p| olo_protocol::phone::ConversationOwner { address: p.address.clone(), path: p.path.clone() });
                Reply { ok: true, conversations: Some(all), owner, ..Default::default() }
            }
            Request::Contacts { query } => {
                let q = query.trim().to_lowercase();
                let digits: String = q.chars().filter(char::is_ascii_digit).collect();
                let found = self.contacts.iter().filter(|c| {
                    q.is_empty()
                        || c.name.to_lowercase().contains(&q)
                        || c.emails.iter().any(|e| e.to_lowercase().contains(&q))
                        || (digits.len() >= 3 && c.phones.iter().any(|p| p.chars().filter(char::is_ascii_digit).collect::<String>().contains(&digits)))
                });
                Reply { ok: true, contacts: Some(found.map(|c| Person { name: c.name.clone(), phones: c.phones.clone(), emails: c.emails.clone() }).collect()), ..Default::default() }
            }
            Request::Send { to, text } => {
                if text.trim().is_empty() {
                    no("nothing to send")
                } else {
                    // (Answered when the phone has taken it.)
                    return self.send(&to, text, None, Some(answer));
                }
            }
            Request::MarkRead { key } => {
                self.mark_read(&key);
                Reply { ok: true, ..Default::default() }
            }
            Request::Reconnect => {
                self.tries = 0;
                // (Asked for: its owner is waited for afresh, and what
                // couldn't be done is tried again.)
                (self.allow_since, self.solicit_failed) = (None, false);
                self.devices();
                if !self.state.contacts {
                    self.contacts_tries = 0;
                    self.ask_contacts();
                }
                if self.phone.is_some() && self.state.profiles {
                    if self.state.link == Link::Ready {
                        if let Some(cmds) = &self.session {
                            let _ = cmds.send(Cmd::CheckSent);
                        }
                    } else {
                        self.report_retries = true;
                        self.unstick_tries = 0;
                        self.unstick = self.busy > 0 && self.call_here.is_none();
                        if self.session.is_none() && !self.opening {
                            self.open();
                        }
                        if self.opening || self.session.is_some() {
                            self.state.link = Link::Connecting;
                            self.state.trouble.clear();
                        }
                    }
                }
                Reply { ok: true, state: Some(self.state.clone()), ..Default::default() }
            }
            Request::Music { action } => {
                use olo_protocol::phone::MusicAction;
                use olo_system::phone::music::Action;
                let playing = self.state.music.as_ref().is_some_and(|m| m.playing);
                let action = match action {
                    MusicAction::Play => Action::Play,
                    MusicAction::Pause => Action::Pause,
                    MusicAction::Toggle if playing => Action::Pause,
                    MusicAction::Toggle => Action::Play,
                    MusicAction::Next => Action::Next,
                    MusicAction::Previous => Action::Previous,
                };
                // (What it then plays comes as BlueZ says so.)
                match (self.profiles.as_ref(), self.music_player.as_deref()) {
                    (Some(profiles), Some(player)) => match profiles.music_act(player, action) {
                        Ok(()) => Reply { ok: true, ..Default::default() },
                        Err(e) => no(&olo_kit::en!("the phone didn't take it: {}", e)),
                    },
                    _ => no("the phone isn't playing anything"),
                }
            }
            Request::Call { number } if crate::group_target(&self.threads, &number) => no("No number to call."),
            Request::Call { number } => {
                let number = number.trim().to_owned();
                // (Said as a notification too: whoever asked may be a
                // button.)
                let refused = if !self.settings.calls {
                    Some("Calls aren’t taken on this computer (Preferences ▸ Phone).")
                } else if number.is_empty() {
                    Some("No number to call.")
                } else if !self.phone.as_ref().is_some_and(|p| p.connected) || self.telephony().is_none() {
                    Some("The phone isn’t in reach.")
                } else {
                    None
                };
                if let Some(why) = refused {
                    self.calls_do(vec![calling::Effect::Failed(why)]);
                    no(why)
                } else {
                    let effects = self.calling.dial(&number, self.calls_now.0.as_deref(), Instant::now());
                    self.calls_do(effects);
                    Reply { ok: true, ..Default::default() }
                }
            }
            Request::Answer => {
                self.call_answer();
                Reply { ok: true, ..Default::default() }
            }
            Request::HangUp => {
                let effects = self.calling.hang_up(&self.calls_now.1);
                if effects.is_empty() {
                    // (Not a call here: one ringing on the phone, declined.)
                    self.call_on_the_phone(false);
                }
                self.calls_do(effects);
                Reply { ok: true, ..Default::default() }
            }
            Request::Browser { .. } => Reply::default(),
        };
        // (What it changed is published before it's answered: who asked
        // may read the state next.)
        self.publish();
        let _ = answer.send(reply);
    }

    /// Ask every browser which of its tabs are waiting for a code.
    fn ask_browsers(&mut self, id: u64) {
        if !self.settings.codes_in_browser || self.browsers.is_empty() {
            self.no_tab(id);
            return;
        }
        let mut gone = Vec::new();
        let mut asked = HashSet::new();
        for (b, browser) in &self.browsers {
            if say(&browser.out, &ToBrowser::Any { id }) {
                asked.insert(*b);
            } else {
                gone.push(*b);
            }
        }
        for b in gone {
            self.browsers.remove(&b);
        }
        if let Some(c) = self.codes.iter_mut().find(|c| c.id == id) {
            c.round = Some(Round { waiting: asked, tabs: Vec::new(), until: Instant::now() + ROUND });
        }
    }

    /// A browser says which of its tabs are waiting: its answer to being
    /// asked about code `asked`, or by itself (a code field has come up:
    /// any code still good may be for it).
    fn waiting(&mut self, browser: u64, asked: Option<u64>, tabs: Vec<Waiting>, now: bool) {
        match asked {
            Some(id) => {
                let Some(c) = self.codes.iter_mut().find(|c| c.id == id) else { return };
                let Some(r) = &mut c.round else { return };
                r.waiting.remove(&browser);
                r.tabs.extend(tabs.into_iter().map(|t| (browser, t)));
                if r.waiting.is_empty() {
                    self.decide(id);
                }
            }
            None => {
                if !self.settings.codes_in_browser {
                    return;
                }
                // A page that may be waiting for a code sent by mail (it
                // says so, or says nothing of a text message or an app).
                // (Not an agent's tab, when agents are never given codes.)
                let agents = self.browsers.get(&browser).is_some_and(|b| b.screen.is_some());
                let by_mail = tabs.iter().any(|t| t.by_mail || !(t.by_app || t.by_text)) && !(agents && self.settings.agent_screens == AgentCodes::Never);
                let tabs: Vec<(u64, Waiting)> = tabs.into_iter().map(|t| (browser, t)).collect();
                let ids: Vec<u64> = self.codes.iter().rev().filter(|c| c.round.is_none() && c.asking.is_none()).map(|c| c.id).collect();
                for id in ids {
                    if self.give(id, &tabs) {
                        return;
                    }
                }
                // No code had is for it: the mail looked in, for the
                // minute to come. Asked for by the person ("Check for
                // Codes"): looked in afresh, at once, whatever the page
                // says of how its code comes (a watch under way waits
                // for the server's word of a new message; a new one
                // reads what came in the last minutes first).
                if now {
                    self.mail.clear();
                    self.watch_mail();
                } else if by_mail {
                    self.watch_mail();
                }
            }
        }
    }

    /// Look in the mail accounts set up (but those left out) for a code,
    /// for the minute to come: what came in the last minutes, then each
    /// message as it comes (`olo_mail::Watch`, a thread each, the server
    /// telling). One already watched watches longer.
    fn watch_mail(&mut self) {
        let until = Instant::now() + paced(MAIL_FOR);
        for account in olo_mail::accounts() {
            if self.settings.unwatched_mail.contains(&account.address) {
                continue;
            }
            if let Some(w) = self.mail.get(&account.address).filter(|w| w.running()) {
                w.extend(until);
                continue;
            }
            let (tx, key, address) = (self.tx.clone(), account.address.clone(), account.address.clone());
            let w = olo_mail::Watch::start(account, Duration::from_secs(JUST as u64), until, move |key, m| tx.send(Ev::Mail(address.clone(), key, m)).is_ok());
            self.mail.insert(key, w);
        }
    }

    /// A message in a mail account watched: its code, if it has one,
    /// given to the tab waiting for it as a texted one is.
    fn mail_came(&mut self, address: String, key: String, m: olo_mail::Message) {
        // (Once each: by its Message-ID, found in two mailboxes or two
        // watches.)
        if !self.mail_seen.insert((address.clone(), key)) {
            return;
        }
        let Some(code) = codes::find_mail(&m.subject, &m.text, &m.from) else { return self.mail_link(address, m) };
        // (The same code had already, from the phone or another account.)
        if self.codes.iter().any(|c| c.code.code == code.code) {
            return;
        }
        self.next_code += 1;
        let from = code.service.clone().unwrap_or(m.from);
        self.codes.push(Pending { id: self.next_code, code, from, until: Instant::now() + CODE_LIFE, round: None, asking: None, given: HashSet::new(), link: None, account: address });
        self.state.codes += 1;
        self.state.code_at = Some(now());
        self.ask_browsers(self.next_code);
    }

    /// A mail message with no code in it: its link to sign in with, if
    /// it carries one (Claude's does: "Click the button below to finish
    /// signing in"), offered to the tab waiting, as a code is.
    fn mail_link(&mut self, address: String, m: olo_mail::Message) {
        let links: Vec<(String, String)> = m.links.iter().map(|l| (l.text.clone(), l.url.clone())).collect();
        let Some(link) = codes::find_link(&m.subject, &m.text, &links, &m.from) else { return };
        if self.codes.iter().any(|c| c.link.as_ref().is_some_and(|l| l.url == link.url)) {
            return;
        }
        self.next_code += 1;
        let from = link.service.clone().unwrap_or(m.from);
        let code = Code { code: String::new(), domain: None, service: link.service.clone(), mail: true };
        self.codes.push(Pending { id: self.next_code, code, from, until: Instant::now() + CODE_LIFE, round: None, asking: None, given: HashSet::new(), link: Some(link), account: address });
        self.ask_browsers(self.next_code);
    }

    /// The asking is over: the tab it's for, of those that answered.
    fn decide(&mut self, id: u64) {
        let Some(c) = self.codes.iter_mut().find(|c| c.id == id) else { return };
        let Some(round) = c.round.take() else { return };
        if !self.give(id, &round.tabs) {
            self.no_tab(id);
        }
    }

    /// Give code `id` to the best of `tabs`, if any is for it.
    fn give(&mut self, id: u64, tabs: &[(u64, Waiting)]) -> bool {
        let Some(c) = self.codes.iter().find(|c| c.id == id) else { return false };
        let tabs: Vec<(u64, Waiting)> = tabs.iter().filter(|(b, t)| self.browsers.contains_key(b) && !c.given.contains(&(*b, t.tab))).cloned().collect();
        let with_screens: Vec<(Option<String>, Waiting)> = tabs.iter().map(|(b, t)| (self.browsers[b].screen.clone(), t.clone())).collect();
        // A link to sign in with: offered to the person's own tab it's
        // for, never put in, never an agent's.
        if let Some(link) = c.link.clone() {
            // (Offered once: it's for the page that asked for it, not for
            // whichever page waits for something mailed next.)
            if !c.given.is_empty() {
                return false;
            }
            let Some(i) = codes::choose_link(&link, &with_screens) else { return false };
            let (browser, tab) = tabs[i].clone();
            self.send_link(id, browser, &tab, &link);
            return true;
        }
        let Some((i, how)) = codes::choose(&c.code, &with_screens, self.settings.agent_screens) else { return false };
        let (browser, tab) = tabs[i].clone();
        match how {
            How::Offer => self.send_code(id, browser, &tab, false),
            How::Fill => self.send_code(id, browser, &tab, true),
            How::Ask => {
                let screen = with_screens[i].0.clone().unwrap_or_default();
                let note = code_question(&screen, &tab.host, &c.from);
                let note_id = self.notes.show(None, note);
                self.remember(note_id, About::Agent(id));
                if let Some(c) = self.codes.iter_mut().find(|c| c.id == id) {
                    c.asking = Some((note_id, browser, tab));
                }
            }
        }
        true
    }

    fn send_code(&mut self, id: u64, browser: u64, tab: &Waiting, fill: bool) {
        // (A code has come for the page: the mail needn't be watched for
        // one any longer.)
        self.mail.clear();
        let Some(c) = self.codes.iter_mut().find(|c| c.id == id) else { return };
        let Some(b) = self.browsers.get(&browser) else { return };
        c.given.insert((browser, tab.tab));
        let mut message = ToBrowser::Code { id, tab: tab.tab, frame: tab.frame, code: c.code.code.clone(), from: c.from.clone(), fill, mail: c.code.mail, account: c.account.clone() };
        if !say(&b.out, &message) {
            self.browsers.remove(&browser);
        }
        if let ToBrowser::Code { code, .. } = &mut message {
            code.zeroize();
        }
        if fill && let Some(screen) = self.browsers.get(&browser).and_then(|b| b.screen.clone()) {
            // What the agent's tab got, in its screen's history (never
            // the code), and said to the person.
            let _ = record(&screen, &c.from, tab);
            olo_kit::words::choose();
            self.notes.show(None, Note::new(olo_kit::tr!("Code given to Agent Screen “{}”", screen)).body(olo_kit::tr!("The code from {}, at {}.", c.from, tab.host)).icon("phone"));
        }
    }

    /// (The offer says the link's site, not its whole host: the end of
    /// a long host is what tells whose it is, and the first to be cut.)
    fn send_link(&mut self, id: u64, browser: u64, tab: &Waiting, link: &codes::SignInLink) {
        self.mail.clear();
        let Some(c) = self.codes.iter_mut().find(|c| c.id == id) else { return };
        let Some(b) = self.browsers.get(&browser) else { return };
        c.given.insert((browser, tab.tab));
        let message = ToBrowser::Link { id, tab: tab.tab, frame: tab.frame, url: link.url.clone(), to: codes::site_of(&link.host), from: c.from.clone(), account: c.account.clone() };
        if !say(&b.out, &message) {
            self.browsers.remove(&browser);
        }
    }

    /// No tab is waiting for code `id` (yet): copied, if that's wanted.
    /// It stays, for a field that comes up while it's still good.
    fn no_tab(&mut self, id: u64) {
        if !self.settings.copy_codes {
            return;
        }
        // (A link isn't copied: it's for a page that asked for it.)
        if let Some(c) = self.codes.iter().find(|c| c.id == id && c.link.is_none()) {
            copy(c.code.code.clone());
        }
    }

    /// What came of a code given to a browser.
    fn outcome(&mut self, browser: u64, id: u64, outcome: &str) {
        // (A link's offer that couldn't be shown, its tab or field gone:
        // it may be offered again, to the page that asks next.)
        if outcome == "gone"
            && let Some(c) = self.codes.iter_mut().find(|c| c.id == id && c.link.is_some())
        {
            c.given.clear();
        }
        if outcome != "filled" {
            return;
        }
        // Used: gone from everywhere else it shows, and from here.
        for (b, other) in &self.browsers {
            if *b != browser {
                say(&other.out, &ToBrowser::Gone { id });
            }
        }
        self.drop_code(id);
    }

    fn drop_code(&mut self, id: u64) {
        if let Some(c) = self.codes.iter().find(|c| c.id == id)
            && let Some((note, ..)) = &c.asking
        {
            self.notes.close(*note);
        }
        self.codes.retain(|c| c.id != id);
        if self.codes.is_empty() {
            self.state.code_at = None;
        }
    }

    fn release_held(&mut self) {
        if let Some(cmds) = &self.session {
            for h in self.held.drain(..) {
                // A new listing can make a local number ambiguous. Check
                // the address again without interpreting it as another key.
                let ambiguous = |number| crate::needs_country_code(&self.threads, number, self.scope.numbers(&self.contacts));
                if ambiguous(&h.to) || h.typed.as_deref().is_some_and(ambiguous) {
                    let why = olo_kit::words::en("Use the full phone number, including the country code.");
                    if let Some(note) = h.note {
                        self.notes.show(Some(note), failed_reply_note(why));
                    }
                    if let Some(answer) = h.answer {
                        let _ = answer.send(Reply { ok: false, error: Some(why.to_owned()), ..Default::default() });
                    }
                    continue;
                }
                let _ = cmds.send(Cmd::Send { to: h.to, text: h.text, note: h.note, answer: h.answer });
            }
        }
    }

    fn fail_held(&self, h: Held) {
        if let Some(note) = h.note {
            self.notes.show(Some(note), failed_reply_note("The phone isn’t connected."));
        }
        if let Some(answer) = h.answer {
            let _ = answer.send(Reply { ok: false, error: Some(olo_kit::words::en("The phone isn’t connected.").into()), ..Default::default() });
        }
    }

    /// Rounds that have waited long enough are decided; codes too old
    /// go; a phone out of reach is tried again when it's time.
    fn tick(&mut self) {
        let t = Instant::now();
        if self.keep_at.is_some_and(|at| at <= t) {
            self.keep_for_next_run();
        }
        if self.calling.due().is_some_and(|at| at <= t) {
            let effects = self.calling.tick(t);
            self.calls_do(effects);
        }
        if let Some(o) = &mut self.others
            && (o.state.message_settings(self.session.as_ref().map(|_| self.state.link), &self.settings) || o.state.due().is_some_and(|at| at <= t))
        {
            let effects = o.state.tick(t);
            self.others_do(effects);
        }
        if self.profiles_at.is_some_and(|at| at <= t) {
            self.register();
            self.devices();
        }
        if self.contacts_at.is_some_and(|at| at <= t) {
            self.ask_contacts();
        }
        // A channel asked for that never came: given up, BlueZ told to
        // let go of it, and asked again (what comes of the old asking
        // now is old news).
        if self.opening && self.opening_until.is_some_and(|at| at <= t) {
            self.generation += 1;
            self.let_go = true;
            self.from_session(FromSession::NoChannel(olo_kit::words::en("Bluetooth said it would open them and no channel came").into(), OPEN_COMES));
        }
        // An open session, looked in on (answered with `Listed`, which
        // sets the next; unanswered, the session ends and is asked for
        // again).
        if self.check_at.is_some_and(|at| at <= t) {
            self.check_at = None;
            if let Some(cmds) = self.session.as_ref().filter(|_| self.state.link == Link::Ready && !self.told) {
                let _ = cmds.send(Cmd::Check);
            }
        }
        // What was held for the link and it didn't come back in time.
        if self.held.iter().any(|h| h.until <= t) {
            let (late, held): (Vec<Held>, Vec<Held>) = std::mem::take(&mut self.held).into_iter().partition(|h| h.until <= t);
            self.held = held;
            for h in late {
                self.fail_held(h);
            }
        }
        // Its other notifications, tried again; the phone asked again
        // to connect over low energy.
        if self.others_due().is_some_and(|at| at <= t) || le_ask_due(self.le_ask_at, self.others.is_some(), self.others_since, self.others_at).is_some_and(|at| at <= t) {
            self.others_link();
        }
        if self.retry_at.is_some_and(|at| at <= t) {
            self.retry_at = None;
            if self.session.is_none() && !self.opening && self.phone.is_some() {
                self.open();
            }
        }
        let due: Vec<u64> = self.codes.iter().filter(|c| c.round.as_ref().is_some_and(|r| r.until <= t)).map(|c| c.id).collect();
        for id in due {
            self.decide(id);
        }
        let old: Vec<u64> = self.codes.iter().filter(|c| c.until <= t).map(|c| c.id).collect();
        for id in old {
            for b in self.browsers.values() {
                say(&b.out, &ToBrowser::Gone { id });
            }
            self.drop_code(id);
        }
    }

    /// What the person did with a notification of ours.
    fn note(&mut self, e: NoteEvent) {
        match e {
            NoteEvent::Action { id, key, token } => match (self.about(id).cloned(), key.as_str()) {
                (Some(About::Message(thread, ..)), "read") => self.mark_read(&thread),
                // Clicked: Phone, at its conversation (in front, by the
                // click's own leave to be).
                (Some(About::Message(thread, ..)), "default") => {
                    // (Phone is the program beside this one.)
                    let me = std::env::current_exe().map(|p| p.with_file_name("olo-phone").to_string_lossy().into_owned()).unwrap_or_else(|_| "olo-phone".into());
                    let env: Vec<(&str, &str)> = token.as_deref().map(|t| ("XDG_ACTIVATION_TOKEN", t)).into_iter().collect();
                    if let Err(e) = olo_xdg::spawn_detached_app_with(&format!("'{}' --open '{}'", me.replace('\'', "'\\''"), thread.replace('\'', "'\\''")), "olo.phone", &env) {
                        tracing::warn!("phone: opening Phone: {e}");
                    }
                }
                (Some(About::Message(_, Some(code), ..)), "copy") => {
                    if let Some(c) = self.codes.iter().find(|c| c.id == code) {
                        copy(c.code.code.clone());
                    }
                }
                // A call ringing on the phone: answered here (its sound
                // here), or declined; the call taken here, hung up.
                (Some(About::Call(..)), "positive") | (Some(About::CallHere), "answer") => self.call_answer(),
                (Some(About::CallHere), "hangup") => {
                    let effects = self.calling.hang_up(&self.calls_now.1);
                    self.calls_do(effects);
                }
                // One of the phone's other notifications: its action,
                // done on the phone (Decline, Clear).
                (Some(About::Other(generation, uid) | About::Call(generation, uid)), "positive" | "negative") => {
                    if let Some(o) = self.others.as_ref().filter(|o| o.generation == generation) {
                        let effects = o.state.act(uid, key == "positive");
                        self.others_do(effects);
                    }
                }
                (Some(About::Agent(code)), "give") => {
                    if let Some(c) = self.codes.iter_mut().find(|c| c.id == code)
                        && let Some((_, browser, tab)) = c.asking.take()
                    {
                        self.send_code(code, browser, &tab, true);
                    }
                }
                (Some(About::Agent(code)), _) => {
                    if let Some(c) = self.codes.iter_mut().find(|c| c.id == code) {
                        c.asking = None;
                    }
                }
                _ => {}
            },
            NoteEvent::Replied { id, text } => {
                let Some(About::Message(key, _, _, true)) = self.about(id).cloned() else { return };
                if crate::group_target(&self.threads, &key) {
                    return;
                }
                self.mark_read(&key);
                self.send(&key, text, Some(id), None);
            }
            // (Gone from the screen; a message's stays in the
            // notification centre, where it can still be answered, so
            // the newest couple of hundred are remembered.)
            NoteEvent::Closed { id } => {
                if let Some(About::Agent(code)) = self.about(id) {
                    let code = *code;
                    if let Some(c) = self.codes.iter_mut().find(|c| c.id == code) {
                        c.asking = None;
                    }
                    self.about.retain(|(i, _)| *i != id);
                }
            }
        }
    }

    /// Remember what a notification is about (the newest couple of
    /// hundred: older ones can no longer be answered from).
    fn remember(&mut self, id: NoteId, about: About) {
        self.about.retain(|(i, _)| *i != id);
        self.about.push((id, about));
        if self.about.len() > 200 {
            self.about.remove(0);
        }
    }

    fn about(&self, id: NoteId) -> Option<&About> {
        self.about.iter().find(|(i, _)| *i == id).map(|(_, a)| a)
    }

    fn publish(&mut self) {
        self.solicit();
        // (A count of what changed in the conversations and the
        // contacts, for a window that shows them to ask again by.)
        let digest = {
            use std::hash::{Hash as _, Hasher as _};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            self.database.hash(&mut h);
            for t in &self.threads {
                (&t.key, &t.name, t.messages.len()).hash(&mut h);
                for m in &t.messages {
                    (&m.handle, m.retired, m.outgoing, m.read, m.at, m.text.len()).hash(&mut h);
                    if let Some(group) = &m.group {
                        // A later envelope can fill in the recipients of
                        // one message without changing the group title.
                        (group.conversation_id, group.uncertain, group.sender.is_some(), group.recipients.len()).hash(&mut h);
                        for p in group.sender.iter().chain(&group.recipients) {
                            (&p.address, &p.name).hash(&mut h);
                        }
                    }
                }
            }
            h.finish()
        };
        if Some(digest) != self.digest {
            self.digest = Some(digest);
            self.state.changes += 1;
            // (Kept for the next run, once a burst of them has come.)
            if self.phone.is_some() && self.keep_at.is_none() {
                self.keep_at = Some(Instant::now() + KEEP_AFTER);
            }
        }
        // (A call: as the telephony service has it, or ringing on the
        // phone with its notification up.)
        self.state.call = self.call_here.or_else(|| self.rung().then_some(CallState::Ringing));
        // (Since when the link has stood as it does.)
        if self.published.as_ref().map(|p| p.link) != Some(self.state.link) {
            self.state.since = now();
        }
        if self.published.as_ref() != Some(&self.state) {
            if let Err(e) = self.state.save() {
                tracing::warn!("phone: can't write {}: {e}", PhoneState::path().display());
            }
            self.published = Some(self.state.clone());
        }
    }
}

/// A line to a browser's host; false if it has gone.
fn say(out: &UnixStream, message: &ToBrowser) -> bool {
    let Ok(mut line) = serde_json::to_vec(message) else { return false };
    line.push(b'\n');
    let sent = (&*out).write_all(&line).is_ok();
    line.zeroize();
    sent
}

/// A code on the clipboard, held until something else is copied.
fn copy(mut code: String) {
    std::thread::spawn(move || {
        if let Err(e) = olo_kit_base::clipboard::hold(olo_kit_base::clipboard::text(&code)) {
            tracing::warn!("phone: can't copy: {e}");
        }
        code.zeroize();
    });
}

/// A code went to a tab on agent screen `screen`: in that screen's
/// history (Agent Screens' `history::Action`, a JSON object a line), who
/// it was from and where it went. Never the code.
fn record(screen: &str, from: &str, tab: &Waiting) -> std::io::Result<olo_screen_codec::history_files::ActionReceipt> {
    let at = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let line = serde_json::json!({
        "at": at, "ms": 0, "kind": "code", "args": [tab.host],
        "result": {"from": from, "host": tab.host, "title": tab.title, "what": "a one-time code from the person's phone, put in the field waiting for it"},
    });
    olo_screen_codec::history_files::queue_action(olo_xdg::screens_state_dir(), screen.to_owned(), line.to_string())
}

/// The process at the other end of `stream`, and the agent's screen it
/// runs on, if it does (`OLO_SCREEN` in its environment; one that can't
/// be read counts as on one).
fn peer(stream: &UnixStream) -> (u32, Option<String>) {
    use std::os::fd::AsRawFd as _;
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the kernel fills a ucred of the size given.
    let r = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) };
    if r != 0 || cred.pid <= 0 {
        return (0, Some(String::new()));
    }
    let screen = match std::fs::read(format!("/proc/{}/environ", cred.pid)) {
        Ok(env) => env.split(|b| *b == 0).find_map(|kv| kv.strip_prefix(b"OLO_SCREEN=")).filter(|v| !v.is_empty()).map(|v| String::from_utf8_lossy(v).into_owned()),
        Err(_) => Some(String::new()),
    };
    (cred.pid as u32, screen)
}

/// Answer on the socket: a thread a connection. A browser's stays, a
/// line each way; the others ask once.
fn serve(tx: mpsc::Sender<Ev>) {
    let path = PhoneState::socket();
    // One service at a time: a socket someone answers on is theirs.
    if UnixStream::connect(&path).is_ok() {
        tracing::warn!("phone: another service is running");
        std::process::exit(0);
    }
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("phone: can't listen on {}: {e}", path.display());
            std::process::exit(1);
        }
    };
    use std::os::unix::fs::PermissionsExt as _;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    std::thread::Builder::new()
        .name("phone-socket".into())
        .spawn(move || {
            let mut next = 0u64;
            for stream in listener.incoming().flatten() {
                next += 1;
                let (id, tx) = (next, tx.clone());
                std::thread::spawn(move || {
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                    let (pid, screen) = peer(&stream);
                    let mut lines = BufReader::new(&stream).lines();
                    let Some(Ok(first)) = lines.next() else { return };
                    match serde_json::from_str::<Request>(&first) {
                        Ok(Request::Browser { pid: chrome, .. }) => {
                            let Ok(out) = stream.try_clone() else { return };
                            let _ = tx.send(Ev::Hello(id, screen, if chrome != 0 { chrome } else { pid }, out));
                            for line in lines.map_while(Result::ok) {
                                if let Ok(said) = serde_json::from_str::<FromBrowser>(&line) {
                                    let _ = tx.send(Ev::Said(id, said));
                                }
                            }
                            let _ = tx.send(Ev::Left(id));
                        }
                        Ok(request) => {
                            let (answer, got) = mpsc::channel();
                            let _ = tx.send(Ev::Ask(request, screen.is_some(), answer));
                            let reply =
                                got.recv_timeout(Duration::from_secs(45)).unwrap_or_else(|_| Reply { ok: false, error: Some(olo_kit::words::en("the service is busy").into()), ..Default::default() });
                            let mut out = serde_json::to_vec(&reply).unwrap_or_default();
                            out.push(b'\n');
                            let _ = (&stream).write_all(&out);
                            out.zeroize();
                        }
                        Err(e) => {
                            let reply = Reply { ok: false, error: Some(olo_kit::en!("not understood: {}", e)), ..Default::default() };
                            let mut out = serde_json::to_vec(&reply).unwrap_or_default();
                            out.push(b'\n');
                            let _ = (&stream).write_all(&out);
                        }
                    }
                });
            }
        })
        .expect("thread");
}

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
mod tests {
    // A conversations request publishes olo-phone.json before it replies.
    fn in_private_runtime() -> bool {
        let mut runtime = None;
        olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            let dir = runtime.insert(super::test_dir::new("phone-runtime-"));
            child.env("XDG_RUNTIME_DIR", dir.path());
            child.env("OLO_PHONE_KEPT", dir.path().join("kept.json"));
        })
        .is_none()
    }

    // Return the body requests seen on the MAP connection. The commands
    // queued while handling the opening listings finish before Close.
    fn read_mailbox(phone_state: &mut super::Service, database: Option<&str>, inbox: &str, sent: &str, bodies: &[(&str, &str)]) -> Vec<String> {
        use super::*;
        use obex::{Asked, Headers, Params, Server, id};
        let wait = Duration::from_secs(5);
        let (client, remote) = UnixStream::pair().unwrap();
        remote.set_read_timeout(Some(wait)).unwrap();
        remote.set_write_timeout(Some(wait)).unwrap();
        let (commands, hear) = mpsc::channel();
        let (answers, events) = mpsc::channel();
        phone_state.session = Some(commands);
        std::thread::scope(|scope| {
            let fetched = scope.spawn(move || {
                let mut fetched = Vec::new();
                let mut peer = Server::new(remote);
                let mut params = Params::new();
                if let Some(id) = database {
                    params.0.push((0x1a, id.as_bytes().to_vec()));
                }
                loop {
                    match peer.next().unwrap() {
                        Asked::Connect { .. } => peer.accept(Some(&map::MAS), 1).unwrap(),
                        Asked::Put { headers, .. } if headers.kind().as_deref() == Some("x-bt/message") => panic!("a group reply reached the phone"),
                        Asked::SetPath { .. } | Asked::Put { .. } => peer.done(&Headers::new()).unwrap(),
                        Asked::Get { headers } => match headers.get_text(id::NAME).unwrap() {
                            folder @ ("inbox" | "sent") => {
                                let rows = if folder == "inbox" { inbox } else { sent };
                                let xml = format!(r#"<MAP-msg-listing version="1.1">{rows}</MAP-msg-listing>"#);
                                peer.send(&params, xml.as_bytes()).unwrap();
                            }
                            key => {
                                fetched.push(key.to_owned());
                                match bodies.iter().find(|(handle, _)| *handle == key) {
                                    Some((_, body)) => peer.send(&Params::new(), body.as_bytes()).unwrap(),
                                    None => peer.refuse(obex::code::NOT_FOUND).unwrap(),
                                }
                            }
                        },
                        Asked::Disconnect => break fetched,
                    }
                }
            });
            scope.spawn(move || session(Stream::adopt(client.into()), hear, |message| answers.send(message).unwrap()));
            loop {
                let next = events.recv_timeout(wait).unwrap();
                let opening = matches!(next, FromSession::Up { .. } | FromSession::Reviewed);
                assert!(!matches!(next, FromSession::Down(_) | FromSession::Silent));
                phone_state.from_session(next);
                // Keep the worker attached through review so a leaked
                // reply would reach the phone before Close.
                if opening && phone_state.scope.pending_reviews == 0 {
                    break;
                }
            }
            phone_state.session.take().unwrap().send(Cmd::Close).unwrap();
            loop {
                let next = events.recv_timeout(wait).unwrap();
                if let FromSession::Down(why) = next {
                    assert!(why.is_empty(), "{why}");
                    break;
                }
                phone_state.from_session(next);
            }
            phone_state.end_session();
            fetched.join().unwrap()
        })
    }

    fn conversations(phone_state: &mut super::Service) -> Vec<super::Conversation> {
        use super::*;
        let (tx, rx) = mpsc::channel();
        phone_state.ask(Request::Conversations, false, tx);
        rx.try_recv().unwrap().conversations.unwrap()
    }

    #[test]
    fn an_incoming_message_cannot_cross_a_database_change_in_the_sent_listing() {
        use super::*;
        use obex::{Asked, Headers, Params, Server, id};

        let wait = Duration::from_secs(5);
        let (client, remote) = UnixStream::pair().unwrap();
        remote.set_read_timeout(Some(wait)).unwrap();
        remote.set_write_timeout(Some(wait)).unwrap();
        let (commands, requests) = mpsc::channel();
        let (reports, events) = mpsc::channel();
        let worker = std::thread::spawn(move || session(Stream::adopt(client.into()), requests, |message| reports.send(message).unwrap()));
        for handle in ["D1", "D2"] {
            commands.send(Cmd::Fetch { handle: handle.into(), folder: "inbox".into(), listed: None }).unwrap();
        }

        let mut peer = Server::new(remote);
        let database = |id: &str| Params(vec![(map::tag::DATABASE_IDENTIFIER, id.as_bytes().to_vec())]);
        let inbox = br#"<MAP-msg-listing version="1.1"><msg handle="D1" sender_addressing="+12025550111"/><msg handle="D2" sender_addressing="+12025550112"/></MAP-msg-listing>"#;
        let empty = br#"<MAP-msg-listing version="1.1"/>"#;
        let mut sent = 0;
        loop {
            match peer.next().unwrap() {
                Asked::Connect { .. } => peer.accept(Some(&map::MAS), 1).unwrap(),
                Asked::SetPath { .. } | Asked::Put { .. } => peer.done(&Headers::new()).unwrap(),
                Asked::Get { headers } => match headers.get_text(id::NAME).unwrap() {
                    "inbox" => peer.send(&database("CAFE"), inbox).unwrap(),
                    "D1" | "D2" => peer.send(&Params::new(), b"BEGIN:BMSG\nBEGIN:BENV\nBEGIN:MSG\nReady\nEND:MSG\nEND:BENV\nEND:BMSG").unwrap(),
                    "sent" => {
                        sent += 1;
                        match sent {
                            1 => peer.send(&database("CAFE"), empty).unwrap(),
                            2 => peer.refuse(obex::code::NOT_FOUND).unwrap(),
                            _ => {
                                peer.send(&database("B001"), empty).unwrap();
                                break;
                            }
                        }
                    }
                    _ => panic!("unexpected request"),
                },
                Asked::Disconnect => panic!("the message channel closed early"),
            }
        }

        assert!(matches!(events.recv_timeout(wait), Ok(FromSession::Database(_))));
        assert!(matches!(events.recv_timeout(wait), Ok(FromSession::Up { .. })));
        assert!(matches!(events.recv_timeout(wait), Ok(FromSession::Came { row, .. }) if row.handle == "D1"), "the missing sent folder must not suppress an incoming message");
        let last = events.recv_timeout(wait);
        drop(commands);
        drop(peer);
        worker.join().unwrap();
        assert!(matches!(last, Ok(FromSession::Down(why)) if !why.is_empty()), "the second handle belongs to the previous database");
    }

    #[test]
    fn inbox_without_sender_fetches_each_originator_and_keeps_the_listing_date_and_read_state() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        let rows = r#"<msg handle="D1" subject="Hi" read="yes" datetime="20261118T121001Z"/>
                      <msg handle="D2" subject="Hi" read="no" datetime="20261118T121002Z"/>"#;
        let a = "BEGIN:BMSG\nSTATUS:READ\nBEGIN:VCARD\nTEL:+12025550111\nEND:VCARD\nBEGIN:BENV\nBEGIN:MSG\nHi\nEND:MSG\nEND:BENV\nEND:BMSG";
        let b = a.replace("111\n", "112\n").replace("STATUS:READ", "STATUS:UNREAD");
        read_mailbox(&mut service, None, rows, "", &[("D1", a), ("D2", &b)]);
        let threads = conversations(&mut service);
        assert_eq!(threads.len(), 2);
        for (who, handle, read, date) in [("+12025550111", "D1", true, "20261118T121001Z"), ("+12025550112", "D2", false, "20261118T121002Z")] {
            let t = threads.iter().find(|t| t.address == who).unwrap();
            assert_eq!(t.messages.len(), 1);
            let m = &t.messages[0];
            assert_eq!((m.handle.as_str(), m.text.as_str(), m.read, m.at), (handle, "Hi", read, when(date).unwrap()));
        }
        assert_eq!(service.state.unread, 1);
        assert!(service.about.is_empty(), "Reading old mail must not announce it");
    }

    #[test]
    fn the_private_conversation_list_identifies_its_phone_in_the_same_reply() {
        use super::*;
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        service.phone = Some(link::Phone {
            address: "02:00:00:00:F0:01".into(),
            path: "/test/device".into(),
            name: "Work phone".into(),
            kind: link::Kind::Other,
            connected: true,
            bredr_connected: Some(true),
            contacts: false,
            battery: None,
        });
        let query = |s: &mut Service| {
            let (tx, rx) = mpsc::channel();
            s.ask(Request::Conversations, false, tx);
            serde_json::to_value(rx.try_recv().unwrap()).unwrap()
        };
        let reply = query(&mut service);
        assert_eq!(reply["owner"], serde_json::json!({"address":"02:00:00:00:F0:01", "path":"/test/device"}));
        service.phone.as_mut().unwrap().address.clear();
        assert!(query(&mut service).get("owner").is_none(), "no owner can be inferred from the object path");
    }

    #[test]
    fn a_reused_group_handle_cannot_take_another_senders_private_message() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        service.state.kind = Kind::Android;
        let old = r#"<msg handle="D1" sender_addressing="+12025550111" recipient_addressing="+12025550112;+12025550113" subject="Group trip" datetime="20261118T121001Z" read="no"/>"#;
        read_mailbox(&mut service, None, old, "", &[]);
        let first = conversations(&mut service);
        let [group] = first.as_slice() else { panic!("expected one group") };
        assert!(group.is_group());

        // A shorter listing may reformat the sender or leave it out.
        for sender in ["(202) 555-0111", ""] {
            let short = old.replace(";+12025550113", "").replace("+12025550111", sender);
            read_mailbox(&mut service, None, &short, "", &[]);
            assert_eq!(conversations(&mut service), first);
        }

        // A later connection reuses D1. Its full text must not replace the group's text.
        let next = r#"<msg handle="D1" sender_addressing="+12025550114" recipient_addressing="+12025550112" subject="The private meeting is at" datetime="20261119T121001Z" read="no"/>"#;
        let body = "BEGIN:BMSG\nBEGIN:VCARD\nTEL:+12025550114\nEND:VCARD\nBEGIN:BENV\nBEGIN:VCARD\nTEL:+12025550112\nEND:VCARD\nBEGIN:MSG\nThe private meeting is at noon\nEND:MSG\nEND:BENV\nEND:BMSG";
        read_mailbox(&mut service, None, next, "", &[("D1", body)]);
        let rows = conversations(&mut service);
        let previous = rows.iter().find(|t| t.key == group.key).unwrap();
        assert_eq!(previous.messages[0].text, "Group trip");
        assert_eq!(rows.len(), 2);
        let direct = rows.iter().find(|t| t.address == "+12025550114").unwrap();
        assert_eq!(direct.messages[0].text, "The private meeting is at noon");
        let (tx, commands) = mpsc::channel();
        service.session = Some(tx);
        let (tx, reply) = mpsc::channel();
        service.ask(Request::MarkRead { key: group.key.clone() }, false, tx);
        assert!(reply.try_recv().unwrap().ok);
        assert!(commands.try_recv().is_err(), "reading the old group marked a private message");
        assert_eq!(service.state.unread, 1);
    }

    #[test]
    fn a_reused_handle_with_a_different_sender_and_no_database_id_keeps_both_messages() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        service.state.kind = Kind::Android;
        let old = r#"<msg handle="D1" subject="Private message from the" read="no" sender_addressing="+12025550111" datetime="20261118T121001Z"/>"#;
        let original = "BEGIN:BMSG\nBEGIN:VCARD\nTEL:+12025550111\nEND:VCARD\nBEGIN:BENV\nBEGIN:MSG\nPrivate message from the first trip\nEND:MSG\nEND:BENV\nEND:BMSG";
        read_mailbox(&mut service, None, old, "", &[("D1", original)]);
        service.came(0, 0, true);
        let id = service.about.last().unwrap().0;
        let next = r#"<msg handle="D1" subject="The second trip starts at" read="no" sender_addressing="+12025550112" datetime="20261119T121001Z"/>"#;
        let body = "BEGIN:BMSG\nBEGIN:VCARD\nTEL:+12025550112\nEND:VCARD\nBEGIN:BENV\nBEGIN:MSG\nThe second trip starts at the river\nEND:MSG\nEND:BENV\nEND:BMSG";
        read_mailbox(&mut service, None, next, "", &[("D1", body)]);
        // Formatting and a new contact name alone do not change the sender.
        let again = next.replace("+12025550112", "+1 (202) 555-0112").replace("subject=", r#"sender_name="Jun" subject="#);
        read_mailbox(&mut service, None, &again, "", &[]);
        let all = conversations(&mut service);
        assert_eq!(all.len(), 2);
        let (new, old) = (&all[0], &all[1]);
        assert_eq!((new.address.as_str(), new.messages.len(), new.messages[0].text.as_str()), ("+12025550112", 1, "The second trip starts at the river"));
        assert_eq!((old.address.as_str(), old.messages.len(), old.messages[0].text.as_str()), ("+12025550111", 1, "Private message from the first trip"));
        let (tx, commands) = mpsc::channel();
        service.session = Some(tx);
        service.note(NoteEvent::Replied { id, text: "Reply to the old notification".into() });
        assert_eq!(service.state.unread, 2);
        let (tx, reply) = mpsc::channel();
        service.ask(Request::MarkRead { key: old.key.clone() }, false, tx);
        assert!(reply.try_recv().unwrap().ok);
        assert!(commands.try_recv().is_err(), "only the new conversation owns the current handle");
        assert_eq!(service.state.unread, 1);
    }

    #[test]
    fn reused_message_handles_after_a_database_change_keep_the_history_and_only_mark_the_current_message() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        service.state.kind = Kind::Android;
        let old = r#"<msg handle="D1" subject="First trip" read="no" sender_addressing="+12025550111" datetime="20261118T121001Z"/>"#;
        for db in ["0000000000000000000000000000CAFE", "cafe", "FFFF!", "0", "100000000000000000000000000000000"] {
            read_mailbox(&mut service, Some(db), old, "", &[]);
        }
        let first = conversations(&mut service);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].messages.len(), 1);
        let next = r#"<msg handle="D1" subject="Second trip starts at the" read="no" sender_addressing="+12025550112" datetime="20261119T121001Z"/>"#;
        let text = "BEGIN:BMSG\nBEGIN:VCARD\nTEL:+12025550112\nEND:VCARD\nBEGIN:BENV\nBEGIN:MSG\nSecond trip starts at the river\nEND:MSG\nEND:BENV\nEND:BMSG";
        read_mailbox(&mut service, Some("b001"), next, "", &[("D1", text)]);
        let both = conversations(&mut service);
        assert_eq!(both.len(), 2);
        assert_eq!(both[0].address, "+12025550112");
        assert_eq!(both[0].messages[0].text, "Second trip starts at the river");
        assert_eq!(both[1].messages[0].text, "First trip");
        assert_eq!(service.state.unread, 2);

        let (tx, rx) = mpsc::channel();
        service.session = Some(tx);
        for t in [&both[1], &both[0]] {
            let (reply, got) = mpsc::channel();
            service.ask(Request::MarkRead { key: t.key.clone() }, false, reply);
            assert!(got.try_recv().unwrap().ok);
            if t.key == first[0].key {
                assert!(rx.try_recv().is_err(), "An old read receipt would mark someone else’s message");
            } else {
                assert!(matches!(rx.try_recv(), Ok(Cmd::MarkRead(handles)) if handles == ["D1"]));
            }
        }
        assert_eq!(service.state.unread, 0);
    }

    #[test]
    fn an_unidentified_message_database_cannot_assign_another_databases_group() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        let private = r#"<msg handle="D1" sender_addressing="+12025550114" recipient_addressing="+12025550113" conversation_id="0000000000000000000000000000c0de" subject="First route" read="yes"/>"#;
        read_mailbox(&mut service, Some("cafe"), private, "", &[]);
        let direct_key = conversations(&mut service)[0].key.clone();

        // A different connection supplies a conversation ID but no
        // persistent database identifier. Its two messages belong together.
        let group = r#"<msg handle="B2" sender_addressing="+12025550112" conversation_id="0000000000000000000000000000c0de" subject="Meet at six" read="yes"/>
                       <msg handle="B1" sender_addressing="+12025550111" recipient_addressing="+12025550112;+12025550113" conversation_id="0000000000000000000000000000c0de" subject="On the way" read="yes"/>"#;
        read_mailbox(&mut service, None, group, "", &[]);
        let threads = conversations(&mut service);
        let chat = threads.iter().find(|t| t.is_group()).unwrap();
        assert_eq!(chat.messages.len(), 2);
        read_mailbox(&mut service, Some("0"), group, "", &[]);
        assert_eq!(conversations(&mut service), threads);

        let back = format!(
            r#"<msg handle="D2" sender_addressing="+12025550114" recipient_addressing="+12025550113" conversation_id="0000000000000000000000000000c0de" subject="Latest route" read="yes"/>{private}"#
        );
        read_mailbox(&mut service, Some("00CAFE"), &back, "", &[]);
        let after = conversations(&mut service);
        assert_eq!(after.len(), 2);
        assert_eq!(after.iter().find(|t| t.is_group()).unwrap(), chat);
        let direct = after.iter().find(|t| t.key == direct_key).unwrap();
        assert_eq!(direct.messages.iter().map(|m| m.handle.as_str()).collect::<Vec<_>>(), ["D1", "D2"]);
    }

    #[test]
    fn a_disputed_group_cannot_classify_a_new_message_after_reconnect() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let first =
            r#"<msg handle="A1" type="SMS_GSM" sender_addressing="+12025550111" recipient_addressing="+12025550113" subject="Lunch" read="yes" conversation_id="00000000000000000000000000000061"/>"#;
        let next = first.replace("A1", "A2").replace("Lunch", "Dinner");
        let direct = "BEGIN:BMSG\nTYPE:SMS_GSM\nBEGIN:VCARD\nTEL:+12025550111\nEND:VCARD\nBEGIN:BENV\nBEGIN:VCARD\nTEL:+12025550113\nEND:VCARD\nBEGIN:MSG\nDinner at six\nEND:MSG\nEND:BENV\nEND:BMSG";
        let full = direct.replace("BEGIN:MSG", "BEGIN:VCARD\nTEL:+12025550112\nEND:VCARD\nBEGIN:MSG").replace("Dinner at six", "Lunch");
        for disputed in [true, false] {
            let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
            let row = if disputed { first.replace("+12025550113", "+12025550114") } else { first.to_owned() };
            assert_eq!(read_mailbox(&mut service, Some("abcd"), &row, "", &[("A1", &full)]), ["A1"]);
            let before = conversations(&mut service);
            assert!(before[0].is_group());
            let fetched = read_mailbox(&mut service, Some("00ABCD"), &next, "", &[("A2", direct)]);
            let threads = conversations(&mut service);
            let group = threads.iter().find(|t| t.key == before[0].key).unwrap();
            if disputed {
                assert_eq!(fetched, ["A2"]);
                assert_eq!(group, &before[0]);
                let private = threads.iter().find(|t| !t.is_group()).unwrap();
                assert_eq!(private.address, "+12025550111");
                assert_eq!(private.messages[0].text, "Dinner at six");
            } else {
                assert!(fetched.is_empty());
                assert_eq!(threads.len(), 1);
                assert_eq!(group.messages.len(), 2);
            }
        }
    }

    #[test]
    fn a_short_read_message_can_identify_its_group_in_the_full_envelope() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        // Only the envelopes distinguish a group from an identically
        // worded private message and supply the second sent recipient.
        let inbox = r#"<msg handle="11" type="SMS_GSM" sender_addressing="+12025550111" subject="Lunch" read="yes" conversation_id="00000000000000000000000000000001"/>
                       <msg handle="12" type="SMS_GSM" sender_addressing="+12025550111" subject="Lunch" read="yes" conversation_id="00000000000000000000000000000002"/>"#;
        let sent = r#"<msg handle="13" type="IM" recipient_addressing="+12025550111" subject="Yes" sent="yes" conversation_id="00000000000000000000000000000002"/>"#;
        let direct =
            "BEGIN:BMSG\nTYPE:SMS_GSM\nSTATUS:READ\nBEGIN:VCARD\nTEL:+12025550111\nEND:VCARD\nBEGIN:BENV\nBEGIN:VCARD\nTEL:+12025550113\nEND:VCARD\nBEGIN:MSG\nLunch\nEND:MSG\nEND:BENV\nEND:BMSG";
        let group = direct.replace("BEGIN:MSG", "BEGIN:VCARD\nTEL:+12025550112\nEND:VCARD\nBEGIN:MSG");
        let reply = "BEGIN:BMSG\nTYPE:IM\nBEGIN:BENV\nBEGIN:VCARD\nTEL:+12025550111\nEND:VCARD\nBEGIN:VCARD\nTEL:+12025550112\nEND:VCARD\nBEGIN:MSG\nYes\nEND:MSG\nEND:BENV\nEND:BMSG";
        let mut gets = read_mailbox(&mut service, Some("abcd"), inbox, sent, &[("11", direct), ("12", &group), ("13", reply)]);
        let rows = conversations(&mut service);
        assert_eq!(rows.len(), 2);
        let private = rows.iter().find(|t| !t.is_group()).unwrap();
        assert_eq!(private.messages.len(), 1);
        assert_eq!(private.messages[0].handle, "11");
        let group = rows.iter().find(|t| t.is_group()).unwrap();
        assert_eq!(group.messages.len(), 2);
        assert_eq!(group.members().len(), 3);
        let outgoing = group.messages.iter().find(|msg| msg.outgoing).unwrap();
        assert_eq!(outgoing.group.as_ref().unwrap().recipients.len(), 2);
        gets.sort();
        assert_eq!(gets, ["11", "12", "13"]);

        // The next visit also has a full page of ordinary texts.
        // Neither those nor the checked handles need a body request.
        let plain: String = (0..INBOX).map(|h| format!(r#"<msg handle="1{h:02x}" type="SMS_GSM" sender_addressing="+12025550114" subject="Hi" read="yes"/>"#)).collect();
        assert!(read_mailbox(&mut service, Some("00ABCD"), &plain, "", &[]).is_empty());
        assert!(read_mailbox(&mut service, Some("ABCD"), inbox, sent, &[]).is_empty());
        assert_eq!(conversations(&mut service).iter().find(|t| t.is_group()), Some(group));
    }

    #[test]
    fn a_short_mms_subject_keeps_the_envelope_body_and_direction() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        let inbox = r#"<msg handle="01" type="MMS" sender_addressing="+12025550111" recipient_addressing="+12025550113" subject="Lunch" read="yes"/>
                       <msg handle="02" type="SMS_GSM" sender_addressing="+12025550111" subject="Lunch" read="yes"/>"#;
        let sent = r#"<msg handle="03" type="MMS" recipient_addressing="+12025550111" subject="See you" sent="yes"/>"#;
        let received = "BEGIN:BMSG\nTYPE:MMS\nBEGIN:VCARD\nTEL:+12025550111\nEND:VCARD\nBEGIN:BENV\nBEGIN:VCARD\nTEL:+12025550113\nEND:VCARD\nBEGIN:VCARD\nTEL:+12025550112\nEND:VCARD\nBEGIN:MSG\nPark at noon\nEND:MSG\nEND:BENV\nEND:BMSG";
        let reply = "BEGIN:BMSG\nTYPE:MMS\nBEGIN:VCARD\nTEL:+12025550113\nEND:VCARD\nBEGIN:BENV\nBEGIN:VCARD\nTEL:+12025550111\nEND:VCARD\nBEGIN:VCARD\nTEL:+12025550112\nEND:VCARD\nBEGIN:MSG\nSee you there\nEND:MSG\nEND:BENV\nEND:BMSG";
        read_mailbox(&mut service, Some("abcd"), inbox, sent, &[("01", received), ("03", reply)]);
        let all = conversations(&mut service);
        assert_eq!(all.len(), 2);
        let private = all.iter().find(|t| !t.is_group()).unwrap();
        assert_eq!(private.messages.len(), 1);
        assert_eq!(private.messages[0].text, "Lunch");
        let group = all.iter().find(|t| t.is_group()).unwrap();
        assert_eq!(group.messages.len(), 2);
        assert!(group.messages.iter().any(|m| !m.outgoing && m.text == "Lunch\nPark at noon"));
        assert!(group.messages.iter().any(|m| m.outgoing && m.text == "See you there"));
        assert_eq!(group.members().len(), 3);
        assert!(service.about.is_empty());
    }

    #[test]
    fn a_refused_mms_keeps_its_subject_without_authorizing_a_reply_or_repeating_the_fetch() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        let now = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        let inbox = format!(
            r#"<msg handle="AA" type="MMS" sender_addressing="+12025550111" subject="Lunch" datetime="{now}" read="no"/>
               <msg handle="AC" type="SMS_GSM" sender_addressing="+12025550111" subject="Coffee" datetime="{now}" read="no" conversation_id="00000000000000000000000000000011"/>
               <msg handle="AD" type="SMS_GSM" sender_addressing="+12025550111" subject="Tea" datetime="{now}" read="no" conversation_id="00000000000000000000000000000012"/>"#
        );
        let sent = r#"<msg handle="AB" type="MMS" recipient_addressing="+12025550112;+12025550113" subject="Trip" sent="yes"/>"#;
        read_mailbox(&mut service, Some("abcd"), &inbox, sent, &[("AB", ""), ("AD", "")]);
        let rows = conversations(&mut service);
        let direct = rows.iter().find(|t| !t.is_group()).unwrap();
        assert_eq!(direct.messages.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["Tea", "Coffee", "Lunch"]);
        let group = rows.iter().find(|t| t.is_group()).unwrap();
        assert!(group.messages[0].outgoing && group.messages[0].text == "Trip");
        let ids = service.about.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        assert_eq!(ids.len(), 3);
        let (tx, commands) = mpsc::channel();
        service.session = Some(tx);
        service.from_session(FromSession::Listed { inbox: map::listing(inbox.as_bytes()), sent: map::listing(sent.as_bytes()) });
        for id in ids {
            service.note(NoteEvent::Replied { id, text: "Private".into() });
        }
        assert!(!commands.try_iter().any(|cmd| matches!(cmd, Cmd::Send { .. } | Cmd::Fetch { .. } | Cmd::Whole(_))));
        assert_eq!(conversations(&mut service), rows);
    }

    #[test]
    fn group_envelopes_survive_late_bodies_reordered_recipients_and_a_return_to_messages() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        service.state.kind = Kind::Android;
        let inbox = r#"<msg handle="A1" sender_addressing="+12025550111" sender_name="Maple" subject="For you" read="yes"/>
                      <msg handle="A2" sender_addressing="+12025550111" sender_name="Maple" recipient_addressing="+12025550113; +12025550112" recipient_name="Aster; Cedar" subject="Park" read="no"/>
                      <msg handle="A3" sender_addressing="+12025550112" recipient_addressing="+12025550113" sender_name="Cedar" subject="The trail follows the river" read="yes"/>
                      <msg handle="A4" sender_addressing="+12025550112" subject="For you" read="yes"/>"#;
        let sent = r#"<msg handle="B1" recipient_addressing="+12025550111" subject="Same reply" sent="yes"/>
                     <msg handle="B2" sender_addressing="+12025550113" recipient_addressing="+12025550111;+12025550112" subject="Same reply" sent="yes"/>
                     <msg handle="B3" subject="Other reply" sent="yes"/>
                     <msg handle="B4" sender_addressing="+12025550113" recipient_addressing="+12025550112; +1 (202) 555-0111" subject="Reversed" sent="yes"/>
                     <msg handle="B5" recipient_addressing="+12025550111; +12025550114" subject="Another group" sent="yes"/>"#;
        let incoming = "BEGIN:BMSG\nSTATUS:READ\nBEGIN:VCARD\nFN:Cedar\nTEL:+12025550112\nEND:VCARD\nBEGIN:BENV\nBEGIN:VCARD\nTEL:+12025550113\nEND:VCARD\nBEGIN:VCARD\nTEL:+12025550111\nEND:VCARD\nBEGIN:MSG\nThe trail follows the river past the tower.\nEND:MSG\nEND:BENV\nEND:BMSG";
        let outgoing = "BEGIN:BMSG\nSTATUS:READ\nFOLDER:telecom/msg/sent\nBEGIN:VCARD\nTEL:+12025550113\nEND:VCARD\nBEGIN:BENV\nBEGIN:VCARD\nTEL:+12025550112\nEND:VCARD\nBEGIN:VCARD\nTEL:+12025550111\nEND:VCARD\nBEGIN:MSG\nOther reply\nEND:MSG\nEND:BENV\nEND:BMSG";
        read_mailbox(&mut service, Some("aa"), inbox, sent, &[("A3", incoming), ("B3", outgoing)]);
        let all = conversations(&mut service);
        let thread = |handle: &str| all.iter().find(|t| t.messages.iter().any(|m| m.handle == handle)).unwrap();
        assert_eq!(thread("A1").messages.len(), 2, "private history should include B1 and no group text");
        assert_eq!(thread("A4").messages.len(), 1);
        let group = thread("A2");
        assert!(group.is_group() && group.address.is_empty());
        assert!(group.name.contains("Maple") && group.name.contains("Cedar"));
        assert_eq!(group.members().len(), 3);
        assert_eq!(group.unread(), 1);
        assert_ne!(thread("B5").key, group.key);
        for h in ["A3", "B2", "B3", "B4"] {
            assert_eq!(thread(h).key, group.key, "{h}");
        }
        let body = group.messages.iter().find(|m| m.handle == "A3").unwrap();
        assert_eq!(body.sender_label(), Some("Cedar"));
        assert_eq!(body.text, "The trail follows the river past the tower.");
        // A later, shorter listing must not move it back to Cedar.
        read_mailbox(&mut service, Some("00AA"), inbox, sent, &[]);
        let again = conversations(&mut service);
        let same = again.iter().find(|t| t.key == group.key).unwrap();
        assert_eq!(same, group);
        assert_eq!(again.iter().map(|t| t.messages.len()).sum::<usize>(), 9);
        let (commands, sent) = mpsc::channel();
        service.session = Some(commands);
        for to in [group.key.as_str(), group.name.as_str(), "group:expired"] {
            let (tx, reply) = mpsc::channel();
            service.ask(Request::Send { to: to.into(), text: "Test".into() }, false, tx);
            assert!(!reply.try_recv().unwrap().ok);
            assert!(sent.try_recv().is_err());
        }
        let (tx, _) = mpsc::channel();
        service.ask(Request::Send { to: "+12025550111".into(), text: "Direct".into() }, false, tx);
        assert!(matches!(sent.try_recv(), Ok(Cmd::Send { to, .. }) if to == "+12025550111"));
    }

    #[test]
    fn a_relisted_group_can_supply_its_id_without_repeating_all_recipients() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let full = r#"<msg handle="A1" sender_addressing="+12025550111" recipient_addressing="+12025550112;+12025550113" subject="Morning" read="yes"/>"#;
        let short = r#"<msg handle="A1" sender_addressing="+12025550111" recipient_addressing="+12025550113" conversation_id="00000000000000000000000000000061" subject="Morning" read="yes"/>"#;
        let other = r#"<msg handle="A2" sender_addressing="+12025550112" recipient_addressing="+12025550113" conversation_id="00000000000000000000000000000061" subject="Morning" read="no"/>"#;
        let direct = r#"<msg handle="A3" sender_addressing="+12025550112" recipient_addressing="+12025550113" subject="Morning" read="yes"/>"#;
        let row = |version: &str, item: &str| map::listing(format!(r#"<MAP-msg-listing version="{version}">{item}</MAP-msg-listing>"#).as_bytes()).pop().unwrap();
        for (id_first, change) in [(false, ""), (true, ""), (false, "recipient"), (false, "sender"), (false, "reconnect"), (true, "other ID")] {
            let mut phone = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
            let short = match change {
                "recipient" => short.replace("50113", "50114"),
                "sender" => short.replace("50111", "50115"),
                _ => short.to_owned(),
            };
            let (first, second) = if id_first { (row("1.1", &short), row("1.0", full)) } else { (row("1.0", full), row("1.1", &short)) };
            for item in [first, row("1.0", direct)] {
                phone.from_session(FromSession::Came { row: item, whole: BMessage::default(), outgoing: false, announce: false, sent_tail: Vec::new() });
            }
            let prior = conversations(&mut phone).into_iter().find(Conversation::is_group);
            if change == "reconnect" {
                phone.end_session();
            } else if change == "other ID" {
                phone.from_session(FromSession::Listed { inbox: vec![row("1.1", &short.replace("0061", "0062"))], sent: Vec::new() });
            }
            let whole = BMessage { to: vec!["+12025550113".into()], ..Default::default() };
            phone.from_session(FromSession::Came { row: row("1.1", other), whole, outgoing: false, announce: true, sent_tail: Vec::new() });
            let note = phone.about.last().unwrap().0;
            phone.from_session(FromSession::Listed { inbox: vec![second], sent: Vec::new() });
            let threads = conversations(&mut phone);
            let group = threads.iter().find(|t| t.is_group()).unwrap();
            let peer = threads.iter().find(|t| t.messages.iter().any(|m| m.handle == "A3")).unwrap();
            assert!(!peer.is_group());
            assert_eq!(group.messages.iter().find(|m| m.handle == "A1").unwrap().group.as_ref().unwrap().recipients.len(), 2);
            if let Some(prior) = prior {
                assert_eq!(group.key, prior.key);
            }
            assert_eq!(group.messages.iter().any(|m| m.handle == "A2"), change.is_empty(), "{change}");
            assert_eq!(peer.messages.iter().any(|m| m.handle == "A2"), !change.is_empty(), "{change}");
            if change.is_empty() {
                assert!(group.address.is_empty());
                let (tx, commands) = mpsc::channel();
                phone.state.link = Link::Ready;
                phone.session = Some(tx);
                phone.note(NoteEvent::Replied { id: note, text: "Reply from the earlier alert".into() });
                assert!(commands.try_recv().is_err());
            }
        }
    }

    #[test]
    fn conflicting_message_records_withdraw_queued_and_late_replies() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        for change in ["body", "recipient", "sender", "id", "unidentified", "unchanged"] {
            let mut phone = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
            let mut row = Listed { handle: "A2".into(), sender: "+12025550112".into(), recipient: "+12025550113".into(), conversation_id: Some([1; 16]), subject: "Hi".into(), ..Default::default() };
            let whole = BMessage { from: row.sender.clone(), to: vec![if change == "body" { "+12025550114".into() } else { row.recipient.clone() }], ..Default::default() };
            phone.from_session(FromSession::Came { row: row.clone(), whole, outgoing: false, announce: true, sent_tail: Vec::new() });
            let note = phone.about.last().unwrap().0;
            match change {
                "recipient" => row.recipient = "+12025550114".into(),
                "sender" => row.sender = "+12025550114".into(),
                "id" => row.conversation_id = Some([2; 16]),
                "unidentified" => phone.end_session(),
                _ => {}
            }
            phone.phone = Some(link::Phone {
                address: "fixture".into(),
                path: "/test/phone".into(),
                name: "Phone".into(),
                kind: link::Kind::IPhone,
                connected: true,
                bredr_connected: Some(true),
                contacts: false,
                battery: None,
            });
            let (tx, commands) = mpsc::channel();
            phone.session = Some(tx);
            phone.state.link = Link::Ready;
            phone.review_addresses();
            phone.note(NoteEvent::Replied { id: note, text: "Queued".into() });
            if !matches!(change, "body" | "unchanged") {
                phone.from_session(FromSession::Listed { inbox: vec![row], sent: Vec::new() });
                // The other message confirms the group. A2 is still ambiguous.
                let other =
                    Listed { handle: "A1".into(), sender: "+12025550111".into(), recipient: "+12025550112;+12025550113".into(), conversation_id: Some([1; 16]), read: true, ..Default::default() };
                phone.from_session(FromSession::Listed { inbox: vec![other], sent: Vec::new() });
            }
            phone.from_session(FromSession::Reviewed);
            phone.note(NoteEvent::Replied { id: note, text: "Late".into() });
            phone.send("+12025550112", "Direct".into(), None, None);
            let sent: Vec<_> = commands.try_iter().filter_map(|cmd| if let Cmd::Send { to, text, .. } = cmd { Some((to, text)) } else { None }).collect();
            let expected = if change == "unchanged" { &["Queued", "Late", "Direct"][..] } else { &["Direct"][..] };
            assert_eq!(sent, expected.iter().map(|s| ("+12025550112".to_owned(), (*s).to_owned())).collect::<Vec<_>>(), "{change}");
            let threads = conversations(&mut phone);
            let direct = threads.iter().find(|t| t.messages.iter().any(|m| m.handle == "A2")).unwrap();
            assert!(!direct.is_group(), "{change}");
        }
    }

    #[test]
    fn late_group_confirmation_keeps_the_message_envelope_and_rechecks_relisted_rows() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        let repeat = r#"<msg handle="A3" sender_addressing="+12025550111" recipient_addressing="+12025550113" conversation_id="00000000000000000000000000000022" subject="Same text" datetime="20261118T121003Z" read="yes"/>"#;
        let inbox = format!(
            r#"{repeat}
            <msg handle="A2" sender_addressing="+12025550112" conversation_id="00000000000000000000000000000011" read="yes"/>
            <msg handle="A1" recipient_addressing="+12025550113" conversation_id="00000000000000000000000000000011" datetime="20261118T121001Z" read="no"/>
            <msg handle="D1" sender_addressing="+12025550111" subject="Same text" datetime="20261118T121000Z" read="yes"/>"#
        );
        let sent = r#"<msg handle="C2" recipient_addressing="+12025550111" conversation_id="00000000000000000000000000000033" sent="yes"/>
                       <msg handle="C1" conversation_id="00000000000000000000000000000033" sent="yes"/>"#;
        let body = |from: &str, to: &[&str], text: &str| {
            let card = |p: &str| {
                let name = match p {
                    "111" => "Maple",
                    "112" => "Cedar",
                    "113" => "Aster",
                    _ => unreachable!(),
                };
                format!("BEGIN:VCARD\nFN:{name}\nTEL:+12025550{p}\nEND:VCARD\n")
            };
            let cards: String = to.iter().map(|p| card(p)).collect();
            format!("BEGIN:BMSG\n{}BEGIN:BENV\n{cards}BEGIN:MSG\n{text}\nEND:MSG\nEND:BENV\nEND:BMSG", card(from))
        };
        let incoming = body("111", &["113"], "Same text");
        let group = body("112", &["111", "113"], "Group message");
        let sent_one = body("113", &["111"], "Sent text");
        let sent_group = body("113", &["111", "112"], "Sent to both");
        read_mailbox(&mut service, Some("CAFE"), &inbox, sent, &[("A1", &incoming), ("A2", &group), ("C1", &sent_one), ("C2", &sent_group)]);

        let first = conversations(&mut service);
        let direct = first.iter().find(|t| t.address == "+12025550111").unwrap();
        assert_eq!(direct.messages.iter().map(|m| m.handle.as_str()).collect::<Vec<_>>(), ["D1", "A3"]);
        assert_eq!(service.state.unread, 1);

        // The link drops after A3 was filed as a direct message. Only
        // A4's full envelope establishes the group in the new session.
        let next = format!(r#"<msg handle="A4" sender_addressing="+12025550112" conversation_id="00000000000000000000000000000022" read="yes"/>{repeat}"#);
        read_mailbox(&mut service, Some("00cafe"), &next, "", &[("A4", &group)]);
        let all = conversations(&mut service);
        let private = all.iter().find(|t| t.address == "+12025550111").unwrap();
        assert_eq!(private.messages.iter().map(|m| m.handle.as_str()).collect::<Vec<_>>(), ["D1"]);
        assert_eq!(all.len(), 4);
        for (first, second, text, from, to) in [("A1", "A2", "Same text", "111", "113"), ("A3", "A4", "Same text", "111", "113"), ("C1", "C2", "Sent text", "113", "111")] {
            let thread = all.iter().find(|t| t.messages.iter().any(|m| m.handle == second)).unwrap();
            assert!(thread.is_group());
            assert_eq!(thread.messages.len(), 2);
            let m = thread.messages.iter().find(|m| m.handle == first).unwrap();
            assert_eq!(m.text, text);
            let envelope = m.group.as_ref().unwrap();
            assert_eq!(envelope.sender.as_ref().unwrap().address, format!("+12025550{from}"));
            assert_eq!(envelope.recipients[0].address, format!("+12025550{to}"));
            if first == "A1" {
                assert_eq!(m.sender_label(), Some("Maple"));
                assert_eq!((m.read, m.at), (false, when("20261118T121001Z").unwrap()));
            }
        }
        assert_eq!(service.state.unread, 1);
    }

    #[test]
    fn later_group_evidence_cancels_a_stale_notification_reply_without_losing_direct_history() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        let direct = r#"<msg handle="55" sender_addressing="+12025550111" subject="Private" read="yes"/>
                       <msg handle="56" sender_addressing="+12025550111" subject="Two riders" datetime="20261118T121001Z" read="no"/>"#;
        read_mailbox(&mut service, Some("121"), direct, "", &[]);
        let first = conversations(&mut service);
        assert_eq!(first.len(), 1);
        let index = first[0].messages.iter().position(|m| m.handle == "56").unwrap();
        service.came(0, index, true);
        let id = service.about.last().unwrap().0;
        let detailed = r#"<msg handle="56" sender_addressing="+12025550111" recipient_addressing="+12025550113;+12025550112" conversation_id="0000000000000000000000000000CD01" subject="Two riders" read="no"/>
                         <msg handle="57" sender_addressing="+12025550112" conversation_id="0000000000000000000000000000cd01" subject="On my way" read="yes"/>
                         <msg handle="58" sender_addressing="+12025550111" recipient_addressing="+12025550113;+12025550112" conversation_id="0000000000000000000000000000CD02" subject="Other thread" read="yes"/>"#;
        read_mailbox(&mut service, Some("121"), detailed, "", &[]);
        let threads = conversations(&mut service);
        let private = threads.iter().find(|t| t.key == first[0].key).unwrap();
        assert_eq!(private.messages.len(), 1);
        assert_eq!(private.messages[0].text, "Private");
        let group = threads.iter().find(|t| t.messages.iter().any(|m| m.handle == "56")).unwrap();
        assert_eq!(group.messages.len(), 2);
        assert!(group.messages.iter().any(|m| m.handle == "57"));
        let moved = group.messages.iter().find(|m| m.handle == "56").unwrap();
        assert_eq!((moved.read, moved.at, &moved.text), (false, first[0].messages[index].at, &first[0].messages[index].text));
        assert_eq!(threads.iter().filter(|t| t.is_group()).count(), 2);
        let (tx, commands) = mpsc::channel();
        service.session = Some(tx);
        service.note(NoteEvent::Replied { id, text: "Reply from an old notification".into() });
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn a_reply_during_the_initial_body_fetch_uses_the_full_envelope() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        for (short, recipients) in [(false, 1), (false, 2), (true, 1), (true, 2), (true, 0)] {
            let group = recipients == 2;
            let missing = recipients == 0;
            let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
            service.state.kind = Kind::Android;
            let mut row = Listed { handle: "5A".into(), sender: "+12025550111".into(), subject: "Meet at noon".into(), datetime: "20261118T121001Z".into(), ..Default::default() };
            service.from_session(FromSession::Database([1; 16]));
            service.from_session(FromSession::Up { inbox: vec![row.clone()], sent: vec![] });
            service.came(0, 0, true);
            let id = service.about.last().unwrap().0;
            service.end_session();
            service.phone = Some(link::Phone {
                address: "fixture".into(),
                path: "/test/phone".into(),
                name: "Phone".into(),
                kind: link::Kind::Other,
                connected: true,
                bredr_connected: Some(true),
                contacts: false,
                battery: None,
            });
            let (worker, requests) = mpsc::channel();
            service.session = Some(worker);
            if short {
                row.conversation_id = Some([2; 16]);
            } else {
                row.subject = "Meet at noon with the entire".into();
            }
            service.from_session(FromSession::Database([1; 16]));
            service.from_session(FromSession::Up { inbox: vec![row], sent: vec![] });
            // The listing has arrived. The full envelope is still on its way.
            service.note(NoteEvent::Replied { id, text: "See you there".into() });
            let mut sent = Vec::new();
            while let Ok(request) = requests.try_recv() {
                match request {
                    Cmd::Whole(row) => {
                        let mut to = vec!["+12025550112".to_owned()];
                        if group {
                            to.push("+12025550113".to_owned());
                        }
                        let body = BMessage { from: row.sender.clone(), to, text: "Meet at noon with the entire team.".into(), ..Default::default() };
                        service.from_session(FromSession::Whole(row, (!missing).then_some(body)));
                    }
                    Cmd::Reviewed => service.from_session(FromSession::Reviewed),
                    Cmd::MarkRead(_) => {}
                    Cmd::Send { to, .. } => sent.push(to),
                    _ => panic!("unexpected request"),
                }
            }
            let threads = conversations(&mut service);
            assert_eq!(threads.len(), 1);
            assert_eq!(threads[0].is_group(), group);
            assert_eq!(sent, if group || missing { Vec::new() } else { vec!["+12025550111".to_owned()] });
        }
    }

    #[test]
    fn a_reply_waiting_for_reconnect_waits_for_the_envelope_too() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        service.state.kind = Kind::Android;
        let old = r#"<msg handle="5A" sender_addressing="+12025550111" subject="Meet at noon" read="no"/>"#;
        read_mailbox(&mut service, Some("2301"), old, "", &[]);
        service.came(0, 0, true);
        let id = service.about.last().unwrap().0;
        service.phone = Some(link::Phone {
            address: "fixture".into(),
            path: "/test/phone".into(),
            name: "Phone".into(),
            kind: link::Kind::Other,
            connected: true,
            bredr_connected: Some(true),
            contacts: false,
            battery: None,
        });
        service.state.link = Link::Connecting;
        service.opening = true;
        service.note(NoteEvent::Replied { id, text: "This reply must not reach one person".into() });
        let full = "BEGIN:BMSG\nBEGIN:VCARD\nTEL:+12025550111\nEND:VCARD\nBEGIN:BENV\nBEGIN:VCARD\nTEL:+12025550112\nEND:VCARD\nBEGIN:VCARD\nTEL:+12025550113\nEND:VCARD\nBEGIN:MSG\nMeet at noon with the entire team.\nEND:MSG\nEND:BENV\nEND:BMSG";
        let updated = r#"<msg handle="5A" sender_addressing="+12025550111" subject="Meet at noon with the entire" read="yes"/>"#;
        read_mailbox(&mut service, Some("2301"), updated, "", &[("5A", full)]);
        let threads = conversations(&mut service);
        assert_eq!(threads.len(), 1);
        assert!(threads[0].is_group());
        assert_eq!(threads[0].messages.len(), 1);
        assert_eq!(threads[0].messages[0].text, "Meet at noon with the entire team.");
    }

    #[test]
    fn an_extra_recipient_on_one_message_is_saved_even_when_the_group_title_does_not_change() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        service.phone = Some(link::Phone {
            address: "fixture".into(),
            path: "/test/phone".into(),
            name: "Phone".into(),
            kind: link::Kind::Other,
            connected: true,
            bredr_connected: Some(true),
            contacts: false,
            battery: None,
        });
        let first = r#"<msg handle="A6" sender_addressing="+12025550111" recipient_addressing="+12025550113" conversation_id="0000000000000000000000000000CAFE" subject="Different route" read="yes"/>
                      <msg handle="B7" sender_addressing="+12025550111" recipient_addressing="+12025550113;+12025550114" conversation_id="0000000000000000000000000000CAFE" subject="Other chat" read="yes"/>"#;
        let later = first.replacen("50113", "50113;+12025550114", 1);
        let sync = |phone: &mut Service, inbox: &str| {
            read_mailbox(phone, Some("ac"), inbox, "", &[]);
            phone.publish();
            // Advance an already scheduled save without making the
            // test wait for the quiet period after each message burst.
            phone.keep_at = phone.keep_at.map(|_| Instant::now());
            phone.tick();
            crate::kept::load("fixture").unwrap().threads
        };
        let before = sync(&mut service, first);
        let saved = sync(&mut service, &later);
        let live = conversations(&mut service);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].name, before[0].name);
        let recipients = |t: &Conversation| t.messages.iter().find(|m| m.handle == "A6").unwrap().group.as_ref().unwrap().recipients.len();
        assert_eq!(recipients(&before[0]), 1);
        assert_eq!(recipients(&live[0]), 2);
        assert_eq!(saved, live);
    }

    #[test]
    fn group_labels_from_the_phone_can_arrive_after_the_addresses() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        let row =
            r#"<msg handle="71" conversation_id="000000000000000000000000000071AF" sender_addressing="+12025550111" recipient_addressing="+12025550112;+12025550113" subject="Coffee" read="yes"/>"#;
        read_mailbox(&mut service, Some("7A"), row, "", &[]);
        let first = conversations(&mut service);
        let named = row.replace("subject=", r#"sender_name="Maple" recipient_name="Cedar; Aster" subject="#);
        read_mailbox(&mut service, Some("7a"), &named, "", &[]);
        // The same envelope can be filled in after the first listing.
        // Its saved key must continue to open the one-message thread.
        let more = row.replace("50113", "50113;+12025550114");
        read_mailbox(&mut service, Some("7a"), &more, "", &[]);
        read_mailbox(&mut service, Some("007A"), row, "", &[]);
        let after = conversations(&mut service);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].key, first[0].key);
        assert_eq!(after[0].messages[0].sender_label(), Some("Maple"));
        assert_eq!(after[0].members().len(), 4);
        assert_eq!(after[0].messages.len(), 1);
        assert!(after[0].name.contains("Cedar") && after[0].name.contains("Aster"));
    }

    #[test]
    fn a_sent_groups_missing_sender_can_arrive_in_the_body_without_changing_the_open_key() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        service.state.kind = Kind::Android;
        let row = r#"<msg handle="71" conversation_id="000000000000000000000000000071AF" recipient_addressing="+12025550112;+12025550113" subject="Coffee" read="yes" sent="yes"/>"#;
        read_mailbox(&mut service, Some("cafe"), "", row, &[]);
        let first = conversations(&mut service);
        let key = &first[0].key;
        assert!(first[0].is_group());
        assert!(first[0].messages[0].sender_label().is_none());
        let later = row.replace("Coffee", "Coffee at the park this weekend");
        let whole = "BEGIN:BMSG\nSTATUS:READ\nFOLDER:telecom/msg/sent\nBEGIN:VCARD\nFN:Maple\nTEL:+12025550111\nEND:VCARD\nBEGIN:BENV\nBEGIN:VCARD\nTEL:+12025550112\nEND:VCARD\nBEGIN:VCARD\nTEL:+12025550113\nEND:VCARD\nBEGIN:MSG\nCoffee at the park this weekend.\nEND:MSG\nEND:BENV\nEND:BMSG";
        read_mailbox(&mut service, Some("00CAFE"), "", &later, &[("71", whole)]);
        let after = conversations(&mut service);
        assert_eq!(after.len(), 1);
        assert_eq!(&after[0].key, key);
        assert_eq!(after[0].members().len(), 3);
        assert_eq!(after[0].messages[0].sender_label(), Some("Maple"));
        assert_eq!(after[0].messages[0].text, "Coffee at the park this weekend.");

        let conflict = row.replace("subject=", r#"sender_addressing="+12025550114" subject="#);
        read_mailbox(&mut service, Some("cafe"), "", &conflict, &[]);
        let both = conversations(&mut service);
        let original = both.iter().find(|t| &t.key == key).unwrap();
        assert_eq!(original.messages[0].sender_label(), Some("Maple"));
        assert!(original.messages[0].retired);
        assert!(both.iter().any(|t| &t.key != key && t.is_group() && t.messages[0].sender_label() == Some("+12025550114")));
    }

    #[test]
    fn a_contact_without_messages_disambiguates_the_first_local_message() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        service.threads = vec![Conversation { key: "2025550111".into(), address: "+12025550111".into(), ..Default::default() }];
        service.contacts = vec![pbap::Contact { name: "Jun".into(), phones: vec!["+442025550111".into()], ..Default::default() }];
        let (commands, sent) = mpsc::channel();
        service.session = Some(commands);
        service.state.link = Link::Ready;
        let (answer, rejected) = mpsc::channel();
        service.ask(Request::Send { to: "2025550111".into(), text: "A".into() }, false, answer);
        assert!(sent.try_recv().is_err());
        assert!(!rejected.try_recv().unwrap().ok);
        service.from_session(FromSession::Listed {
            inbox: vec![Listed { handle: "B".into(), sender: "2025550111".into(), read: true, datetime: "20261118T120000Z".into(), ..Default::default() }],
            sent: vec![],
        });
        let (tx, rows) = mpsc::channel();
        service.ask(Request::Conversations, false, tx);
        let rows = rows.try_recv().unwrap().conversations.unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|t| t.address == "+12025550111" && t.messages.is_empty()));
        assert!(rows.iter().any(|t| t.address == "2025550111" && t.messages.len() == 1));
    }

    fn phone_with_unsaved_messages() -> super::Service {
        use super::*;
        assert_eq!(crate::kept::path(), std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join("kept.json"));
        let mut phone = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        phone.phone = Some(link::Phone {
            address: "fixture".into(),
            path: "/test/phone".into(),
            name: "Phone".into(),
            kind: link::Kind::Other,
            connected: true,
            bredr_connected: Some(true),
            contacts: false,
            battery: None,
        });
        let row = r#"<msg handle="A2" sender_addressing="+12025550111" recipient_addressing="+12025550112;+12025550113" subject="Two riders" read="no"/>"#;
        read_mailbox(&mut phone, Some("CAFE"), row, "", &[]);
        phone.publish();
        phone
    }

    /// Read the same file the replacement service will see at exec.
    fn request_upgrade(phone: &mut super::Service) -> std::sync::mpsc::Receiver<Option<crate::kept::Kept>> {
        let (tx, rx) = std::sync::mpsc::channel();
        phone.step(Some(super::Ev::Upgrade(Box::new(move || {
            tx.send(crate::kept::load("fixture")).unwrap();
        }))));
        rx
    }

    #[test]
    fn an_upgrade_preserves_a_group_visible_before_the_first_scheduled_save() {
        if !in_private_runtime() {
            return;
        }
        let mut phone = phone_with_unsaved_messages();
        let visible = conversations(&mut phone);
        let next = request_upgrade(&mut phone).try_recv().unwrap().expect("the replacement must see the group");
        assert!(visible[0].is_group());
        assert_eq!(next.threads, visible);
    }

    #[test]
    fn an_upgrade_after_a_failed_save_keeps_serving_and_retries_with_the_latest_history() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut phone = phone_with_unsaved_messages();
        let blocked = crate::kept::path().with_extension("json.new");
        std::fs::create_dir(&blocked).unwrap();
        // The scheduled write fails before the upgrade signal.
        phone.keep_at = phone.keep_at.map(|_| Instant::now());
        phone.step(None);
        let next = request_upgrade(&mut phone);
        assert!(matches!(next.try_recv(), Err(mpsc::TryRecvError::Empty)), "exec would lose the unsaved history");
        let key = conversations(&mut phone)[0].key.clone();
        let (tx, rx) = mpsc::channel();
        phone.step(Some(Ev::Ask(Request::MarkRead { key: key.clone() }, false, tx)));
        assert!(rx.try_recv().unwrap().ok);
        std::fs::remove_dir(&blocked).unwrap();
        phone.keep_at = phone.keep_at.map(|_| Instant::now());
        phone.step(None);
        let saved = next.try_recv().unwrap().expect("the new service must load the retry");
        assert_eq!(saved.threads[0].key, key);
        assert_eq!(saved.threads[0].messages[0].text, "Two riders");
        assert!(saved.threads[0].messages[0].read);
    }

    #[test]
    fn a_contact_rename_without_messages_survives_the_next_start() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut phone = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        assert_eq!(crate::kept::path(), std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join("kept.json"));
        phone.phone = Some(link::Phone {
            address: "fixture".into(),
            path: "/test/phone".into(),
            name: "Phone".into(),
            kind: link::Kind::Other,
            connected: true,
            bredr_connected: Some(true),
            contacts: true,
            battery: None,
        });
        let sync = |phone: &mut Service, name: &str| {
            phone.from_session(FromSession::Contacts(vec![pbap::Contact { name: name.into(), phones: vec!["+12025550111".into()], ..Default::default() }]));
            phone.publish();
            // Only advance the clock if the service scheduled a save.
            phone.keep_at = phone.keep_at.map(|_| Instant::now());
            phone.tick();
            let stored = crate::kept::load("fixture").unwrap();
            (PhoneState::load().changes, stored.contacts[0].name.clone())
        };
        let (initial, _) = sync(&mut phone, "Sage");
        let (changed, name) = sync(&mut phone, "River");
        assert_eq!(name, "River");
        assert!(changed > initial, "the open Contacts tab needs a fresh list");
        assert_eq!(sync(&mut phone, "River").0, changed, "the book is unchanged");
    }

    #[test]
    fn an_ambiguous_contact_leaves_the_message_name_or_the_address() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut phone = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        let contact = |name: &str, address: &str| pbap::Contact { name: name.into(), phones: vec![address.into()], ..Default::default() };
        let willow = contact("Willow", "+12025550111");
        phone.from_session(FromSession::Contacts(vec![willow.clone(), willow.clone()]));
        let rows = r#"<msg handle="A1" sender_addressing="2025550111" sender_name="Map name" subject="Direct" read="yes"/>
                      <msg handle="A2" sender_addressing="2025550111" sender_name="Trail guide" recipient_addressing="+12025550112;+12025550113" subject="First" read="yes"/>
                      <msg handle="A3" sender_addressing="2025550111" recipient_addressing="+12025550112;+12025550113" subject="Second" read="yes"/>"#;
        read_mailbox(&mut phone, Some("CAFE"), rows, "", &[]);
        let before = conversations(&mut phone);
        let original = before.iter().find(|t| t.is_group()).unwrap();
        assert!(original.messages.iter().all(|m| m.sender_label() == Some("Willow")));
        assert!(before.iter().any(|t| !t.is_group() && t.name == "Willow"));
        phone.from_session(FromSession::Contacts(vec![willow, contact("Indigo", "+442025550111")]));
        let after = conversations(&mut phone);
        let group = after.iter().find(|t| t.key == original.key).unwrap();
        assert_eq!(group.messages.iter().find(|m| m.handle == "A2").unwrap().sender_label(), Some("Trail guide"));
        assert_eq!(group.messages.iter().find(|m| m.handle == "A3").unwrap().sender_label(), Some("2025550111"));
        assert!(group.name.contains("Trail guide") && !group.name.contains("Willow"));
        assert!(after.iter().any(|t| !t.is_group() && t.name == "Map name"));
    }

    #[test]
    fn a_saved_international_conversation_keeps_its_key_and_only_its_own_messages() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        // An older saved address had a ten-digit key, also the end
        // of another recipient's number.
        let old: crate::kept::Kept = serde_json::from_value(serde_json::json!({
            "phone": "private-a",
            "threads": [{"key":"2025550111", "name":"Jun", "address":"+44 20 2555 0111", "messages":[{"handle":"01","read":true}]}]
        }))
        .unwrap();
        service.threads = old.threads;
        let incoming = |handle: &str, sender: &str| Listed { handle: handle.into(), sender: sender.into(), read: true, datetime: "20261118T120000Z".into(), ..Default::default() };
        service.from_session(FromSession::Listed { inbox: vec![incoming("03", "+442025550111"), incoming("02", "+12025550111")], sent: vec![] });
        let (tx, rx) = mpsc::channel();
        service.ask(Request::Conversations, false, tx);
        let rows = rx.try_recv().unwrap().conversations.unwrap();
        assert_eq!(rows.len(), 2);
        let uk = rows.iter().find(|t| t.key == "2025550111").unwrap();
        assert_eq!(uk.address, "+44 20 2555 0111");
        assert_eq!(uk.messages.iter().map(|m| m.handle.as_str()).collect::<Vec<_>>(), ["01", "03"]);
        let other = rows.iter().find(|t| t.key != uk.key).unwrap();
        assert_eq!(other.address, "+12025550111");
        assert_eq!(other.messages.len(), 1);
        assert_eq!(other.messages[0].handle, "02");

        let (commands, sent) = mpsc::channel();
        service.session = Some(commands);
        service.state.link = Link::Ready;
        let (answer, rejected) = mpsc::channel();
        service.ask(Request::Send { to: "2025550111".into(), text: "A".into() }, false, answer);
        assert!(sent.try_recv().is_err());
        assert!(!rejected.try_recv().unwrap().ok);
        for number in ["+442025550111", "+12025550111"] {
            service.ask(Request::Send { to: number.into(), text: "A".into() }, false, mpsc::channel().0);
            assert!(matches!(sent.try_recv(), Ok(Cmd::Send { to, .. }) if to == number));
        }
    }

    #[test]
    fn a_replacement_channel_waits_for_its_listing_before_reading_or_replying() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        let phone = olo_system::phone::standin::Phone::default();
        phone.0.lock().unwrap().messages_allowed = true;
        let handle = phone.receive("Jun", "+12025550112", "New message", "20261118T123000");
        let old = format!(r#"<msg handle="{handle}" subject="Private" sender_addressing="+12025550111" datetime="20261118T121001Z" read="no"/>"#);
        read_mailbox(&mut service, Some("10"), &old, "", &[]);
        service.came(0, 0, true);
        let id = service.about.last().unwrap().0;
        service.phone = Some(link::Phone {
            address: "fixture".into(),
            path: "/test/phone".into(),
            name: "Phone".into(),
            kind: link::Kind::Other,
            connected: true,
            bredr_connected: Some(true),
            contacts: false,
            battery: None,
        });

        // The old channel was ready. Answer its notification while
        // the new one still waits for the phone's first response.
        assert_eq!(service.state.link, Link::Ready);
        let (client, remote) = UnixStream::pair().unwrap();
        remote.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        remote.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        service.take(Ev::Opened(Opened { phone: "/test/phone".into(), channel: Channel::Messages, stream: Stream::adopt(client.into()) }));
        service.note(NoteEvent::Replied { id, text: "Private reply".into() });
        assert_eq!(service.state.unread, 0, "the original message was read locally");
        // Close follows any requests already submitted to the worker.
        // No listing has reached the service to authorize either action.
        service.end_session();
        phone.serve_messages(remote).unwrap();
        let result = phone.0.lock().unwrap();
        assert_eq!((result.inbox[0].read, result.sent.len()), (false, 0));
    }

    #[test]
    fn a_same_size_message_body_refreshes_the_window_after_a_classic_reconnect() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut phone = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        phone.state.kind = Kind::IPhone;
        phone.phone = Some(link::Phone {
            address: "fixture".into(),
            path: "/test/phone".into(),
            name: "Phone".into(),
            kind: link::Kind::IPhone,
            connected: true,
            bredr_connected: Some(true),
            contacts: false,
            battery: None,
        });
        // The listing ends in a three-byte ellipsis. The full message
        // replaces it with the last three bytes of the text.
        let prefix = "The nursery set aside two apple trees and a plum. Please meet us at the garden gate on Saturday and bring the old wooden crat";
        let preview = format!("{prefix}…");
        let complete = format!("{prefix}es.");
        let list = |phone: &mut Service| {
            let (send, requests) = mpsc::channel();
            phone.session = Some(send);
            let generation = phone.generation;
            let row = Listed { handle: "D1".into(), sender: "+12025550111".into(), subject: preview.clone(), read: true, ..Default::default() };
            phone.step(Some(Ev::Session(generation, FromSession::Database([1; 16]))));
            phone.step(Some(Ev::Session(generation, FromSession::Up { inbox: vec![row], sent: Vec::new() })));
            let Cmd::Whole(row) = requests.try_recv().unwrap() else { panic!("expected a full message request") };
            (generation, row)
        };

        // Low energy stays up. Only the message channel goes away.
        let (old, first) = list(&mut phone);
        phone.phone.as_mut().unwrap().bredr_connected = Some(false);
        phone.step(Some(Ev::Session(old, FromSession::Hung)));
        phone.end_session();
        phone.phone.as_mut().unwrap().bredr_connected = Some(true);
        let (current, second) = list(&mut phone);
        let shown = PhoneState::load();
        assert_eq!(shown.link, Link::Ready);
        assert_eq!(conversations(&mut phone)[0].messages[0].text, preview);

        let body = |row, text| FromSession::Whole(row, Some(BMessage { text, ..Default::default() }));
        phone.step(Some(Ev::Session(old, body(first, "Stale reply".into()))));
        assert_eq!(PhoneState::load().changes, shown.changes);
        assert_eq!(conversations(&mut phone)[0].messages[0].text, preview);
        phone.step(Some(Ev::Session(current, body(second, complete.clone()))));
        assert_eq!(conversations(&mut phone)[0].messages[0].text, complete);
        assert!(PhoneState::load().changes > shown.changes, "the open window would still show the preview");
    }

    #[test]
    fn losing_the_previous_message_channel_leaves_its_replacement_ready() {
        use super::*;
        let (tx, events) = mpsc::channel();
        let mut service = service(tx, Notifier::unconnected(), PhoneSettings::default());
        service.phone = Some(link::Phone {
            address: "test".into(),
            path: "/test/phone".into(),
            name: "Phone".into(),
            kind: link::Kind::IPhone,
            connected: true,
            bredr_connected: Some(true),
            contacts: false,
            battery: None,
        });
        let channel = |socket: UnixStream| Ev::Opened(Opened { phone: "/test/phone".into(), channel: Channel::Messages, stream: Stream::adopt(socket.into()) });
        let wait = Duration::from_secs(5);
        // The first channel has yet to answer its OBEX connect request.
        let (first, old) = UnixStream::pair().unwrap();
        service.take(channel(first));
        let (second, new) = UnixStream::pair().unwrap();
        new.set_read_timeout(Some(wait)).unwrap();
        new.set_write_timeout(Some(wait)).unwrap();
        let phone = olo_system::phone::standin::Phone::default();
        phone.0.lock().unwrap().messages_allowed = true;
        let serving = std::thread::spawn(move || phone.serve_messages(new));
        service.take(channel(second));
        service.take(events.recv_timeout(wait).expect("the replacement did not open"));
        assert_eq!(service.state.link, Link::Ready);

        drop(old);
        service.take(events.recv_timeout(wait).expect("the old channel did not close"));
        assert_eq!(service.state.link, Link::Ready);
        service.end_session();
        serving.join().unwrap().unwrap();
    }

    #[test]
    fn notification_replies_and_conversation_keys_recheck_the_local_address() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let row = |handle: &str, sender: &str| Listed { handle: handle.into(), sender: sender.into(), subject: "Lunch".into(), read: true, ..Default::default() };
        for reverse in [false, true] {
            let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
            let mut inbox = vec![row("A1", "+12025550111"), row("A2", "+442025550111")];
            if reverse {
                inbox.reverse();
            }
            // A fresh local sender arrives after the two complete
            // numbers already own their conversation keys.
            service.from_session(FromSession::Up { inbox, sent: vec![] });
            service.from_session(FromSession::Listed { inbox: vec![row("A3", "2025550111")], sent: vec![] });
            let threads = conversations(&mut service);
            let key = |who: &str| threads.iter().find(|t| t.address == who).unwrap().key.clone();
            let local = key("2025550111");
            let (tx, commands) = mpsc::channel();
            service.session = Some(tx);
            let (answer, reply) = mpsc::channel();
            service.ask(Request::Send { to: local.clone(), text: "By key".into() }, false, answer);
            assert!(!reply.try_recv().unwrap().ok);
            for (target, handle, text) in [(local, "A3", "Local"), (key("+12025550111"), "A1", "Full")] {
                let id = service.notes.new_id();
                service.remember(id, About::Message(target, None, handle.into(), true));
                service.note(NoteEvent::Replied { id, text: text.into() });
            }
            let sent: Vec<_> = commands.try_iter().filter_map(|c| if let Cmd::Send { to, text, .. } = c { Some((to, text)) } else { None }).collect();
            assert_eq!(sent, [("+12025550111".to_owned(), "Full".to_owned())]);
        }
    }

    #[test]
    fn a_partial_sent_listing_cannot_clear_competing_recipient_numbers() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        let (tx, commands) = mpsc::channel();
        service.session = Some(tx);
        service.from_session(FromSession::Database([1; 16]));
        let group = Listed { handle: "AB".into(), recipient: "+12025550111; +442025550111".into(), subject: "Lunch".into(), ..Default::default() };
        service.from_session(FromSession::Up { inbox: vec![], sent: vec![group] });
        service.from_session(FromSession::SentListed(vec![Listed { handle: "AC".into(), subject: "No address".into(), ..Default::default() }]));
        service.from_session(FromSession::Came {
            row: Listed { handle: "AD".into(), sender: "+12025550114".into(), ..Default::default() },
            whole: BMessage { text: "Other message".into(), ..Default::default() },
            outgoing: false,
            announce: false,
            sent_tail: vec![Listed { handle: "AE".into(), recipient: "+12025550112".into(), subject: "Other reply".into(), ..Default::default() }],
        });
        let (answer, reply) = mpsc::channel();
        service.ask(Request::Send { to: "2025550111".into(), text: "Private".into() }, false, answer);
        assert!(!reply.try_recv().unwrap().ok);
        assert!(!commands.try_iter().any(|cmd| matches!(cmd, Cmd::Send { .. })));

        // The replacement database has unrelated recipients. Its
        // numbers can stand alone, independent of the old group.
        service.end_session();
        let (tx, commands) = mpsc::channel();
        service.session = Some(tx);
        service.from_session(FromSession::Database([2; 16]));
        service.from_session(FromSession::Up { inbox: vec![], sent: vec![] });
        service.ask(Request::Send { to: "2025550111".into(), text: "New".into() }, false, mpsc::channel().0);
        assert!(matches!(commands.try_recv(), Ok(Cmd::Send { to, .. }) if to == "2025550111"));
    }

    #[test]
    fn a_held_local_number_can_become_ambiguous_when_the_new_listing_arrives() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let row = |handle: &str, sender: &str| Listed { handle: handle.into(), sender: sender.into(), subject: "Lunch".into(), read: true, ..Default::default() };
        let us = row("A1", "+12025550111");
        let uk = row("A2", "+442025550111");
        let outgoing = Listed { recipient: uk.sender.clone(), sender: String::new(), ..uk.clone() };
        for (inbox, sent) in [(vec![us.clone(), uk.clone()], vec![]), (vec![uk, us.clone()], vec![]), (vec![us], vec![outgoing])] {
            let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
            service.phone = Some(link::Phone {
                address: "fixture".into(),
                path: "/test/phone".into(),
                name: "Phone".into(),
                kind: link::Kind::Other,
                connected: true,
                bredr_connected: Some(true),
                contacts: false,
                battery: None,
            });
            service.from_session(FromSession::Listed { inbox: vec![row("A0", "2025550111")], sent: vec![] });
            service.state.link = Link::Connecting;
            service.opening = true;
            let (tx, reply) = mpsc::channel();
            service.ask(Request::Send { to: "2025550111".into(), text: "Local".into() }, false, tx);
            assert!(matches!(reply.try_recv(), Err(mpsc::TryRecvError::Empty)));
            service.ask(Request::Send { to: "+12025550111".into(), text: "Full address".into() }, false, mpsc::channel().0);
            let id = service.notes.new_id();
            service.remember(id, About::Message("2025550111".into(), None, "A0".into(), true));
            service.note(NoteEvent::Replied { id, text: "Inline reply".into() });

            let (tx, commands) = mpsc::channel();
            service.session = Some(tx);
            service.from_session(FromSession::Up { inbox, sent });
            assert!(matches!(commands.try_recv(), Ok(Cmd::Reviewed)));
            assert!(matches!(commands.try_recv(), Err(mpsc::TryRecvError::Empty)));
            service.from_session(FromSession::Reviewed);
            let sent: Vec<_> = commands.try_iter().filter_map(|c| if let Cmd::Send { to, text, .. } = c { Some((to, text)) } else { None }).collect();
            assert_eq!(sent, [("+12025550111".to_owned(), "Full address".to_owned())]);
            assert!(!reply.try_recv().unwrap().ok);
            let rows = conversations(&mut service);
            assert_eq!(rows.len(), 3);
            for (address, handle) in [("2025550111", "A0"), ("+12025550111", "A1"), ("+442025550111", "A2")] {
                let t = rows.iter().find(|t| t.address == address).unwrap();
                assert_eq!(t.messages.len(), 1);
                assert_eq!(t.messages[0].handle, handle);
            }
        }
    }

    #[test]
    fn a_typed_local_number_waits_for_the_sent_envelope_even_without_a_notification() {
        use super::*;
        if !in_private_runtime() {
            return;
        }
        let send = |phone: &mut Service, to: &str, text: &str| {
            let (reply, result) = mpsc::channel();
            phone.ask(Request::Send { to: to.into(), text: text.into() }, false, reply);
            result
        };
        for (previous, refused, tail) in [(false, false, false), (true, false, false), (false, false, true), (false, true, false)] {
            let mut phone = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
            phone.phone = Some(link::Phone {
                address: "fixture".into(),
                path: "/test/phone".into(),
                name: "Phone".into(),
                kind: link::Kind::Other,
                connected: true,
                bredr_connected: Some(true),
                contacts: false,
                battery: None,
            });
            if previous {
                // A local string can already be a full number's key.
                let old = Listed { handle: "A0".into(), sender: "+12025550111".into(), subject: "Yesterday".into(), read: true, ..Default::default() };
                phone.from_session(FromSession::Listed { inbox: vec![old], sent: vec![] });
            }
            phone.state.link = Link::Connecting;
            phone.opening = true;
            let before = send(&mut phone, "2025550111", "Before");
            let (worker, requests) = mpsc::channel();
            phone.session = Some(worker);
            let sent = Listed { handle: "B1".into(), mms: true, recipient: "+12025550111".into(), subject: "Lunch".into(), ..Default::default() };
            let now = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
            let first = Listed { handle: "A1".into(), mms: true, sender: "+12025550114".into(), datetime: now, ..Default::default() };
            let (inbox, listed) = if tail { (vec![first], vec![]) } else { (vec![], vec![sent.clone()]) };
            phone.from_session(FromSession::Up { inbox, sent: listed });
            let during = send(&mut phone, "2025550111", "During");
            let mut delivered = Vec::new();
            while let Ok(cmd) = requests.try_recv() {
                match cmd {
                    Cmd::Fetch { listed: Some((row, announce)), .. } => {
                        let outgoing = row.sent;
                        let mut whole = BMessage::default();
                        let mut sent_tail = Vec::new();
                        if outgoing && !refused {
                            whole.to = vec!["+12025550111".into(), "+442025550111".into()];
                        } else if !outgoing {
                            sent_tail.push(sent.clone());
                        }
                        phone.from_session(FromSession::Came { row: *row, whole, outgoing, announce, sent_tail });
                    }
                    Cmd::Reviewed => phone.from_session(FromSession::Reviewed),
                    Cmd::Send { to, text, .. } => delivered.push((to, text)),
                    _ => panic!("unexpected request"),
                }
            }
            if refused {
                assert_eq!(delivered, [("2025550111".to_owned(), "Before".to_owned()), ("2025550111".to_owned(), "During".to_owned())]);
            } else {
                assert!(delivered.is_empty(), "{delivered:?}");
                assert!(!before.try_recv().unwrap().ok && !during.try_recv().unwrap().ok);
            }
        }
    }

    #[test]
    fn a_held_send_and_a_notification_reply_stay_with_the_original_phone() {
        use super::*;
        let phone = |name: &str| link::Phone {
            address: name.into(),
            path: format!("/test/{name}"),
            name: name.into(),
            kind: link::Kind::Other,
            connected: false,
            bredr_connected: None,
            contacts: false,
            battery: None,
        };
        for changed in [false, true] {
            let notes = Notifier::unconnected();
            let note = notes.new_id();
            let mut service = service(mpsc::channel().0, notes, PhoneSettings::default());
            service.phone = Some(phone("first"));
            service.state.link = Link::Connecting;
            service.opening = true;
            service.remember(note, About::Message("2025550111".into(), None, "a1".into(), true));
            let (tx, reply) = mpsc::channel();
            service.ask(Request::Send { to: "+12025550111".into(), text: "A".into() }, false, tx);
            assert!(matches!(reply.try_recv(), Err(mpsc::TryRecvError::Empty)));
            if changed {
                let next = phone("second");
                service.leave_phone(Some(&next));
                service.phone = Some(next);
            }
            let (out, received) = mpsc::channel();
            service.session = Some(out);
            service.from_session(FromSession::Up { inbox: vec![Listed { handle: "a1".into(), sender: "+12025550111".into(), read: true, ..Default::default() }], sent: Vec::new() });
            service.note(NoteEvent::Replied { id: note, text: "B".into() });
            // The empty subject requires a body. Neither message may
            // leave before the worker has returned its envelope.
            let Cmd::Whole(row) = received.try_recv().unwrap() else { panic!("expected the missing message body") };
            assert_eq!(row.handle, "a1");
            let body = BMessage { from: row.sender.clone(), to: vec!["+12025550112".into()], text: "Lunch".into(), ..Default::default() };
            service.from_session(FromSession::Whole(row, Some(body)));
            assert!(matches!(received.try_recv(), Ok(Cmd::Reviewed)));
            assert!(matches!(received.try_recv(), Err(mpsc::TryRecvError::Empty)));
            service.from_session(FromSession::Reviewed);
            if changed {
                assert!(!reply.try_recv().unwrap().ok);
            } else {
                assert!(matches!(received.try_recv(), Ok(Cmd::Send { to, text, note: None, .. }) if to == "+12025550111" && text == "A"));
                assert!(matches!(received.try_recv(), Ok(Cmd::Send { to, text, note: Some(id), .. }) if to == "+12025550111" && text == "B" && id == note));
            }
            assert!(matches!(received.try_recv(), Err(mpsc::TryRecvError::Empty)));
        }
    }

    #[test]
    fn a_failed_message_handshake_recovers_only_live_text_alerts_on_the_same_notification_link() {
        use super::*;
        use olo_system::phone::ancs::{self, Answer, Category, Event, Notification, Told};
        let new_link = |service: &mut Service| {
            let (a, b) = UnixStream::pair().unwrap();
            let (write, commands) = mpsc::channel();
            service.others = Some(OthersLink {
                generation: 1,
                opened_at: Instant::now(),
                heard: false,
                sockets: [a, b].map(|s| Arc::new(std::fs::File::from(std::os::fd::OwnedFd::from(s)))),
                state: Others::default(),
                write,
                notes: HashMap::new(),
            });
            commands
        };
        let tell = |uid, event| {
            let t = Told { uid, event, silent: false, important: false, pre_existing: false, positive: false, negative: true, category: Category::Other };
            OthersSaid::Told(ancs::told_bytes(&t, 1))
        };
        let body = |uid, text: &str| {
            let n = Notification { uid, app: ancs::MESSAGES_APP.into(), title: "Maple".into(), message: text.into(), ..Default::default() };
            OthersSaid::Data(ancs::answer_bytes(&Answer::Notification(n)))
        };
        for outcome in ["failed", "ready", "muted", "replaced", "disconnected"] {
            let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
            let mut commands = new_link(&mut service);
            service.session = Some(mpsc::channel().0);
            service.state.link = Link::Connecting;
            for uid in [41, 42] {
                service.others_said(tell(uid, Event::Added));
                assert_eq!(commands.try_recv().unwrap().1, ancs::get_notification(uid));
                service.others_said(body(uid, "Before opening"));
                assert!(commands.try_recv().is_err());
            }
            service.others_said(tell(42, Event::Removed));
            match outcome {
                "ready" => {
                    service.from_session(FromSession::Up { inbox: Vec::new(), sent: Vec::new() });
                    service.tick();
                }
                "muted" => service.settings.notify = Notify::Nothing,
                "replaced" => service.end_session(),
                "disconnected" => {
                    service.others_end();
                    commands = new_link(&mut service);
                }
                _ => {}
            }
            service.from_session(FromSession::Down(String::new()));
            service.tick();
            if outcome == "failed" {
                assert_eq!(commands.try_recv().unwrap().1, ancs::get_notification(41));
                service.settings.show_text = false;
                service.others_said(body(41, "Changed on the phone"));
                assert_eq!(commands.try_recv().unwrap().1, ancs::get_app(ancs::MESSAGES_APP));
                let answer = ancs::answer_bytes(&Answer::App(ancs::MESSAGES_APP.into(), "Messages".into()));
                let shown = service.others.as_mut().unwrap().state.data(&answer, Instant::now());
                assert!(matches!(&shown[..], [Effect::Show(s)] if s.title == "Maple" && s.body.is_empty()));
            }
            assert!(commands.try_recv().is_err(), "{outcome}");
        }
    }

    #[test]
    fn texts_over_low_energy_follow_the_message_notification_settings() {
        use super::*;
        use olo_system::phone::ancs::{self, Answer, Category, Event, Notification, Told};
        let mut service = service(mpsc::channel().0, Notifier::unconnected(), PhoneSettings::default());
        let (a, b) = UnixStream::pair().unwrap();
        service.others = Some(OthersLink {
            generation: 1,
            opened_at: Instant::now(),
            heard: false,
            sockets: [a, b].map(|s| Arc::new(std::fs::File::from(std::os::fd::OwnedFd::from(s)))),
            state: Others::default(),
            write: mpsc::channel().0,
            notes: HashMap::new(),
        });
        let mut receive = |uid, app: &str, notify, show_text| {
            let added = Told { event: Event::Added, silent: false, important: false, pre_existing: false, positive: false, negative: true, category: Category::Other, uid };
            service.others_said(OthersSaid::Told(ancs::told_bytes(&added, 1)));
            service.settings.notify = notify;
            service.settings.show_text = show_text;
            let text = Notification { uid, app: app.into(), title: "Jo".into(), subtitle: "Outing".into(), message: "Thursday".into(), ..Default::default() };
            service.others_said(OthersSaid::Data(ancs::answer_bytes(&Answer::Notification(text))));
            // Inspect the alert before the service hands it to the notifier.
            let name = ancs::answer_bytes(&Answer::App(app.into(), "Test".into()));
            service.others.as_mut().unwrap().state.data(&name, Instant::now())
        };
        assert!(receive(1, ancs::MESSAGES_APP, Notify::Nothing, true).is_empty());
        let private = receive(2, ancs::MESSAGES_APP, Notify::Messages, false);
        assert!(matches!(&private[..], [Effect::Show(s)] if s.title == "Jo" && s.body.is_empty()));
        let other = receive(3, "test.calendar", Notify::Nothing, false);
        assert!(matches!(&other[..], [Effect::Show(s)] if s.title == "Jo" && s.body == "Outing\nThursday"));
    }

    #[test]
    fn phone_banners_keep_names_messages_and_actions_in_german() {
        crate::test_language::in_locale("de", "UTC", &[("OLO_SOCKET", "/dev/null")], || {
            let note = super::message_note("O'Neil", Some("Open"), true);
            assert_eq!(note.summary, "O'Neil");
            assert_eq!(note.body, "Open");
            assert_eq!(note.actions, [("read".to_owned(), "Als gelesen markieren".to_owned()), ("copy".to_owned(), "Code kopieren".to_owned())]);
            let ask = super::code_question("Screen 2", "example.invalid", "O'Neil");
            assert_eq!(ask.summary, "Agenten-Bildschirm „Screen 2“ wartet auf einen Code");
            assert_eq!(ask.body, "Bei example.invalid. Ihm den Code von O'Neil geben?");
            assert_eq!(ask.actions, [("give".to_owned(), "Code weitergeben".to_owned()), ("no".to_owned(), "Nicht jetzt".to_owned())]);
            let failure = super::failed_reply_note("The phone isn’t connected.");
            assert_eq!(failure.summary, "Nicht gesendet");
            assert_eq!(failure.body, "Das Telefon ist nicht verbunden.");
            assert_eq!(super::failed_reply_note("OBEX 0x53").body, "OBEX 0x53");
            let busy = super::no_channel_says("O'Neil", "", true, true, 0, false);
            assert_eq!(busy, "Bluetooth is busy with “O'Neil”. Reconnecting automatically…");
            assert_eq!(olo_kit::words::of_said(&busy), "Bluetooth ist mit „O'Neil“ beschäftigt. Die Verbindung wird automatisch wiederhergestellt…");
        });
    }

    #[test]
    #[ignore]
    fn history_fix1_phone_log_child() {
        let scratch = std::env::current_dir().unwrap();
        assert!(scratch.file_name().unwrap().as_encoded_bytes().starts_with(b"phone-history-"));
        let state = scratch.join("state");
        assert_eq!(std::env::var_os("XDG_STATE_HOME").as_deref(), Some(state.as_os_str()));
        assert_eq!(olo_xdg::screens_state_dir(), state.join("olo/screens"));
        let name = std::env::var("OLO_PHONE_HISTORY_TEST").unwrap();
        std::fs::write(scratch.join("ready"), []).unwrap();
        let receipt = super::record(&name, "Bank", &olo_protocol::phone::Waiting { host: "bank.example".into(), title: "Sign in".into(), ..Default::default() }).unwrap();
        std::fs::write(scratch.join("returned"), []).unwrap();
        let result = receipt.recv_timeout(std::time::Duration::from_secs(6)).unwrap();
        assert_eq!(result.is_err(), matches!(name.as_str(), "fifo" | "alias" | ".."));
    }

    #[test]
    fn history_fix1_phone_append_shares_the_lock_and_refuses_unsafe_paths() {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::{
            ffi::OsStrExt as _,
            fs::{FileTypeExt as _, OpenOptionsExt as _},
        };
        use std::process::{Child, Command, ExitStatus};
        use std::time::{Duration, Instant};

        struct Fixture(Child);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        fn wait(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    return Some(status);
                }
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        let folder = tempfile::Builder::new().prefix("phone-history-").tempdir().unwrap();
        let scratch = std::fs::canonicalize(folder.path()).unwrap();
        let state = scratch.join("state");
        let root = state.join("olo/screens");
        let launch = |name: &str| {
            let marker = scratch.join("ready");
            let _ = std::fs::remove_file(&marker);
            let _ = std::fs::remove_file(scratch.join("returned"));
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["service::tests::history_fix1_phone_log_child", "--ignored", "--exact"])
                .current_dir(&scratch)
                .env("XDG_STATE_HOME", &state)
                .env("OLO_PHONE_HISTORY_TEST", name)
                .env_remove("OLO_SCREENS_STATE")
                .spawn()
                .unwrap();
            let fixture = Fixture(child);
            let deadline = Instant::now() + Duration::from_secs(3);
            while !marker.is_file() {
                assert!(Instant::now() < deadline, "phone fixture didn't start");
                std::thread::sleep(Duration::from_millis(10));
            }
            fixture
        };
        let dir = root.join("qa");
        std::fs::create_dir_all(&dir).unwrap();
        let old = r#"{"at":100,"kind":"click","args":[]}"#;
        std::fs::write(dir.join("actions.jsonl"), old).unwrap();
        let lock = std::fs::OpenOptions::new().write(true).create_new(true).open(dir.join("actions.lock")).unwrap();
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        let mut app = launch("qa");
        let until = Instant::now() + Duration::from_millis(500);
        while !scratch.join("returned").is_file() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let returned_while_locked = scratch.join("returned").is_file();
        let while_locked = wait(&mut app.0, Duration::ZERO);
        let unchanged = std::fs::read_to_string(dir.join("actions.jsonl")).unwrap() == old;
        drop(lock);
        assert!(wait(&mut app.0, Duration::from_secs(3)).unwrap().success());
        let actions = std::fs::read_to_string(dir.join("actions.jsonl")).unwrap();
        let fifo = root.join("fifo/actions.jsonl");
        std::fs::create_dir_all(fifo.parent().unwrap()).unwrap();
        let cpath = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        let mut blocked = launch("fifo");
        let fifo_prompt = wait(&mut blocked.0, Duration::from_secs(1)).is_some_and(|status| status.success());
        if !fifo_prompt {
            // Keep the broken baseline from hanging in FIFO open.
            let _reader = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&fifo).unwrap();
            assert!(wait(&mut blocked.0, Duration::from_secs(3)).unwrap().success());
        }
        assert!(std::fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());
        let outside = scratch.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("alias")).unwrap();
        for name in ["alias", ".."] {
            let mut app = launch(name);
            assert!(wait(&mut app.0, Duration::from_secs(3)).unwrap().success());
        }
        assert_eq!(
            (
                returned_while_locked,
                while_locked.is_none(),
                unchanged,
                fifo_prompt,
                actions.lines().count(),
                outside.join("actions.jsonl").exists(),
                root.parent().unwrap().join("actions.jsonl").exists()
            ),
            (true, true, true, true, 2, false, false)
        );
        let rows: Vec<serde_json::Value> = actions.lines().map(|row| serde_json::from_str(row).unwrap()).collect();
        assert_eq!(rows[0]["kind"], "click");
        assert_eq!(rows[1]["kind"], "code");
        assert_eq!(rows[1]["result"]["from"], "Bank");
        assert_eq!(rows[1]["result"]["host"], "bank.example");
    }

    /// Asking the phone again over low energy is waited for only while
    /// nothing else will be done first: with a try of its other
    /// notifications set for later, its past time isn't (it had the
    /// service's loop turn without waiting until then, a core's worth,
    /// 2026-11-19).
    #[test]
    fn asking_over_low_energy_waits_for_a_try_set_for_later() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let past = now - Duration::from_secs(60);
        let later = Some(now + Duration::from_secs(600));
        // Waited for: due, and acted on.
        assert_eq!(super::le_ask_due(Some(past), false, Some(past), None), Some(past));
        // A try set for later: not waited for.
        assert_eq!(super::le_ask_due(Some(past), false, Some(past), later), None);
        // Open, or not wanted: not waited for.
        assert_eq!(super::le_ask_due(Some(past), true, Some(past), None), None);
        assert_eq!(super::le_ask_due(Some(past), false, None, None), None);
    }

    /// The loop's watch: quiet while each thing taken up is done with in
    /// time, and at rest however long; it says so when one isn't.
    #[test]
    fn a_loop_that_stops_is_noticed() {
        let fired = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let f = fired.clone();
        let beat = super::watch(std::time::Duration::from_millis(150), move || {
            f.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        let count = || fired.load(std::sync::atomic::Ordering::SeqCst);
        // At rest for longer than the limit: nothing.
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert_eq!(count(), 0);
        // Work done in time, again and again: nothing.
        for _ in 0..5 {
            beat.send(true).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(40));
            beat.send(false).unwrap();
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(count(), 0);
        // Taken up and never done with: said, once.
        beat.send(true).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert_eq!(count(), 1);
    }

    use super::*;

    /// With the low-energy link up all along, the classic link's coming
    /// and going is the phone's coming and going for its messages; and
    /// where BlueZ doesn't say of each link, `Connected` alone decides.
    #[test]
    fn the_classic_link_comes_and_goes_beside_the_low_energy_one() {
        let phone = |connected: bool, classic: Option<bool>| link::Phone {
            path: "/org/bluez/hci0/dev_X".into(),
            name: "Phone".into(),
            address: "X".into(),
            kind: link::Kind::IPhone,
            connected,
            bredr_connected: classic,
            contacts: false,
            battery: None,
        };
        let (le, both, away) = (phone(true, Some(false)), phone(true, Some(true)), phone(false, Some(false)));
        assert_eq!(came_or_went(Some(&le), Some(&both)), (true, false), "the phone connected back over classic");
        assert_eq!(came_or_went(Some(&both), Some(&le)), (false, true), "classic went, low energy stayed");
        assert_eq!(came_or_went(Some(&le), Some(&le)), (false, false), "nothing changed");
        assert_eq!(came_or_went(Some(&away), Some(&le)), (true, false), "it came into reach");
        assert_eq!(came_or_went(Some(&both), Some(&away)), (false, true));
        assert_eq!(came_or_went(None, Some(&le)), (true, false), "found, and connected");
        // An older BlueZ: no word of each link.
        let (old_up, old_down) = (phone(true, None), phone(false, None));
        assert_eq!(came_or_went(Some(&old_down), Some(&old_up)), (true, false));
        assert_eq!(came_or_went(Some(&old_up), Some(&old_up)), (false, false));
        assert_eq!(came_or_went(Some(&old_up), Some(&old_down)), (false, true));
        // Another phone's object isn't this one's going.
        let mut other = phone(false, Some(false));
        other.path = "/org/bluez/hci0/dev_Y".into();
        assert_eq!(came_or_went(Some(&both), Some(&other)), (false, false));
    }

    #[test]
    fn when_a_message_came() {
        assert_eq!(when("20260812T100000Z"), Some(1_786_528_800));
        assert_eq!(when("20260812T120000+0200"), Some(1_786_528_800));
        assert_eq!(when("20260812T030000-0700"), Some(1_786_528_800));
        // (Without a zone: this computer's, whatever it is.)
        let local = when("20260812T100000").unwrap();
        assert!((local - 1_786_528_800).abs() <= 14 * 3600);
        assert_eq!(when("20260812T10000é"), None);
        assert_eq!(when("yesterday"), None);
        assert_eq!(when(""), None);
        let now = 1_786_528_800;
        assert!(just_came("20260812T095600Z", now));
        assert!(!just_came("20260812T095400Z", now), "older than five minutes");
        assert!(!just_came("20260812T100200Z", now), "from the future");
        assert!(just_came("", now), "one that doesn't say when is new to us");
        // A listing's text that may be only a message's beginning.
        assert!(may_be_cut_for("", false) && may_be_cut_for(&"a".repeat(128), false) && may_be_cut_for(&"é".repeat(63), false) && may_be_cut_for(&"a".repeat(255), false));
        assert!(!may_be_cut_for("Are you still coming on Saturday?", false) && !may_be_cut_for(&"a".repeat(124), false));
        assert!(may_be_cut_for(&"a".repeat(24), true) && !may_be_cut_for("Short reply", true));
    }

    /// What the window says of a phone that can't be connected to, by
    /// what Bluetooth answered: one that refuses is there, and the person
    /// is told what to do on it, not asked whether it is nearby (as they
    /// were for two and a half days, 2026-12-01, with BlueZ's own words
    /// below); one that doesn't answer is asked for only when they
    /// pressed Try Again; and one refusal isn't said unasked.
    #[test]
    fn a_phone_that_refuses_isnt_said_to_be_out_of_reach() {
        let refused = "org.bluez.Error.Failed: br-connection-refused";
        let away = "org.bluez.Error.Failed: br-connection-page-timeout";
        let on_the_phone = |said: &str| said.contains("isn’t taking this computer’s connection") && said.contains("FazerPhone");
        assert!(on_the_phone(&no_channel_says("FazerPhone", refused, false, false, 1, true)), "asked for, and refused");
        assert!(on_the_phone(&no_channel_says("FazerPhone", refused, false, false, REFUSED_SAID, false)), "refused again and again, unasked");
        assert_eq!(no_channel_says("FazerPhone", refused, false, false, 1, false), "", "once could be anything");
        assert!(no_channel_says("FazerPhone", away, false, false, 0, true).contains("isn’t in reach"));
        assert_eq!(no_channel_says("FazerPhone", away, false, false, 0, false), "", "out of reach needs no words");
        // (Refusals counted before don't make an unanswered call a refusal.)
        assert!(no_channel_says("FazerPhone", away, false, false, 9, true).contains("isn’t in reach"));
        assert!(is_refused("Unable to get Olo Messages SDP record: Connection refused") && !is_refused("org.bluez.Error.Failed: br-connection-timeout"));
    }

    #[test]
    fn br_connection_busy_detection_and_backoff() {
        assert!(is_connection_busy("org.bluez.Error.Failed: br-connection-busy"));
        assert!(is_connection_busy("org.bluez.Error.InProgress: br-connection-busy"));
        assert!(is_connection_busy("org.bluez.Error.InProgress: Operation already in progress"));
        assert!(!is_connection_busy("org.bluez.Error.Failed: br-connection-page-timeout"));
        assert!(!is_connection_busy("no channel came"));

        assert_eq!(unstick_backoff(0), 60);
        assert_eq!(unstick_backoff(1), 60);
        assert_eq!(unstick_backoff(2), 120);
        assert_eq!(unstick_backoff(3), 300);
        assert_eq!(unstick_backoff(4), 600);
        assert_eq!(unstick_backoff(5), 900);
        assert_eq!(unstick_backoff(99), 900);
    }

    #[test]
    fn outgoing_replies_wait_for_the_full_text_before_merging() {
        let row = Listed {
            handle: "30000001".into(),
            sender: "+15550000000".into(),
            sender_name: "Me".into(),
            recipient: "+15550100142; +15550100117".into(),
            recipient_name: "Mira Kovač; Tomas Lind".into(),
            sent: true,
            ..Default::default()
        };
        let sent_from_olo = Message { handle: String::new(), text: "See you at the lake house on Saturday around noon!".into(), at: 1_786_528_800, outgoing: true, read: true, ..Default::default() };
        let copy = Message { handle: row.handle.clone(), at: sent_from_olo.at + 20, ..sent_from_olo.clone() };
        let mut replies = vec![sent_from_olo, copy.clone()];
        let whole = HashSet::from([row.handle.clone()]);
        assert!(!merge_sent(&mut replies, 1, &HashSet::new(), true), "unconfirmed preview");
        assert!(merge_sent(&mut replies, 1, &whole, true));
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].handle, row.handle);
        replies.push(Message { handle: "30000002".into(), at: copy.at + 700, ..copy.clone() });
        assert!(!merge_sent(&mut replies, 1, &whole, false), "sent again much later");
        replies.push(Message { handle: "30000003".into(), outgoing: false, ..copy });
        assert!(!merge_sent(&mut replies, 2, &whole, false), "incoming");
    }
}
