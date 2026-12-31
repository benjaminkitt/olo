//! Stand-in mail servers on loopback, for tests (this crate's, the
//! phone service's, which reads mail for codes, and Mail's, whose demo
//! and headless tests run on them): no real account, no network.
//!
//! [`Server`], IMAP: an inbox of messages, other mailboxes beside it
//! (a folder, the junk, Gmail's All Mail, each with its special-use
//! flags), a message delivered to one while a client waits (told at
//! once, as IDLE tells, of the mailbox it has open), and what was asked
//! of it. Messages keep their UIDs and flags; SEARCH, STORE, COPY and
//! MOVE (with UIDPLUS's COPYUID), APPEND (APPENDUID) and EXPUNGE do what
//! they say. Accounts of their own ([`Server::account`]) are signed in
//! to by their address; one made `gmail` keeps every message in All Mail
//! as Gmail does (a label's message is one message: archived, it leaves
//! the inbox and stays there; in the trash, it leaves every label). Any
//! password but "wrong" signs in. Plain TCP: a session reaches it
//! through `OLO_MAIL_IMAP` (`HOST:PORT`).
//!
//! [`Smtp`]: submission, signed in as the IMAP stand-in is, each
//! message kept as it came; given the IMAP stand-in, it delivers what's
//! sent to one of its accounts, and puts it in a Gmail account's Sent
//! Mail as Gmail does. Through `OLO_MAIL_SMTP`.

use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read as _, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use base64::Engine as _;

/// The password a session gives the stand-in (`crate::password` with
/// `OLO_MAIL_IMAP` set).
pub const PASSWORD: &str = "standin";
/// The Google token it takes (`AUTHENTICATE XOAUTH2`); any other is
/// refused as Google refuses one: a line of why, then NO.
pub const TOKEN: &str = "ya29.standin";

/// When it was, `secs` seconds ago (Unix seconds).
pub fn ago(secs: u64) -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()).saturating_sub(secs)
}

/// A message kept: its UID, arrival (Unix seconds), bytes and flags.
#[derive(Debug, Clone)]
pub struct Kept {
    pub uid: u32,
    pub at: u64,
    pub raw: String,
    pub flags: Vec<String>,
}

impl Kept {
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.raw.len() + fields_size(&self.flags)
    }

    fn id(&self) -> String {
        crate::mime::read(self.raw.as_bytes()).id
    }

    fn has(&self, flag: &str) -> bool {
        self.flags.iter().any(|f| f.eq_ignore_ascii_case(flag))
    }
}

/// A mailbox: its name, its flags as LIST says them (`\\Junk`), its
/// messages.
struct Mailbox {
    name: String,
    flags: String,
    validity: u32,
    next: u32,
    messages: Vec<Kept>,
    /// Goes up at every change (a message come or gone, flags set), so
    /// an IDLE is told.
    changes: u64,
}

impl Mailbox {
    fn new(name: &str, flags: &str) -> Mailbox {
        Mailbox { name: name.into(), flags: flags.into(), validity: 1, next: 1, messages: Vec::new(), changes: 0 }
    }

    fn add(&mut self, at: u64, raw: &str, flags: Vec<String>) -> u32 {
        let uid = self.next;
        self.next += 1;
        self.messages.push(Kept { uid, at, raw: raw.into(), flags });
        self.changes += 1;
        uid
    }

    fn role(&self, flag: &str) -> bool {
        self.flags.split_whitespace().any(|f| f.eq_ignore_ascii_case(flag))
    }
}

// All Mail is a view, not a writable label. Gmail returns flag atoms
// for system labels and modified UTF-7 names for user labels.
fn gmail_label(folder: &Mailbox) -> Option<String> {
    if folder.role("\\All") {
        return None;
    }
    if folder.name == "INBOX" {
        return Some("\\Inbox".into());
    }
    for (flag, label) in [("\\Trash", "\\Trash"), ("\\Sent", "\\Sent"), ("\\Drafts", "\\Draft"), ("\\Junk", "\\Spam"), ("\\Flagged", "\\Starred")] {
        if folder.role(flag) {
            return Some(label.into());
        }
    }
    Some(crate::utf7::encode(&folder.name))
}

/// An account's mailboxes, the inbox first.
struct Boxes {
    boxes: Vec<Mailbox>,
    gmail: bool,
}

impl Boxes {
    fn new(gmail: bool) -> Boxes {
        Boxes { boxes: vec![Mailbox::new("INBOX", "")], gmail }
    }

    fn find(&self, name: &str) -> Option<usize> {
        self.boxes.iter().position(|b| b.name == name || b.name == "INBOX" && name.eq_ignore_ascii_case("INBOX"))
    }

    fn of_role(&self, flag: &str) -> Option<usize> {
        self.boxes.iter().position(|b| b.role(flag))
    }

    fn all_mail_copy(&self, i: usize) -> Option<usize> {
        if !self.gmail || self.boxes[i].role("\\Trash") || self.boxes[i].role("\\Junk") {
            return None;
        }
        self.of_role("\\All").filter(|&all| all != i)
    }

    fn added_bytes(&self, i: usize, raw: &str, flags: &[String]) -> usize {
        let bytes = std::mem::size_of::<Kept>() + raw.len() + fields_size(flags);
        if self.all_mail_copy(i).is_some() { bytes.saturating_mul(2) } else { bytes }
    }

    /// A message put in mailbox `i`: in a Gmail account, in All Mail too
    /// (where it isn't, by its Message-ID). Its UID there.
    fn put(&mut self, i: usize, at: u64, raw: &str, flags: Vec<String>) -> u32 {
        let uid = self.boxes[i].add(at, raw, flags.clone());
        if let Some(all) = self.all_mail_copy(i) {
            let id = crate::mime::read(raw.as_bytes()).id;
            if id.is_empty() || !self.boxes[all].messages.iter().any(|m| m.id() == id) {
                self.boxes[all].add(at, raw, flags);
            }
        }
        uid
    }
}

struct State {
    kept_limit: usize,
    smtp_bytes: usize,
    /// The mailboxes of any sign-in that has no account of its own.
    any: Boxes,
    accounts: HashMap<String, Boxes>,
    logins: Transcript,
    said: Transcript,
    /// It lists with what each mailbox has (LIST-STATUS).
    list_status: bool,
    ignore_count: bool,
    /// It has MOVE (else a client copies and expunges).
    moves: bool,
    /// It says UIDPLUS (a server without it can't take only some
    /// messages away).
    uidplus: bool,
    /// How it takes a password.
    sign_in: SignIn,
    /// It wants to be told who's asking (ID, RFC 2971).
    id: bool,
}

impl State {
    /// Count the shared inbox too. A connection without a named account
    /// delivers there, while the SMTP log also holds its own copies.
    fn room(&self) -> usize {
        let kept = self.accounts.values().chain(std::iter::once(&self.any)).flat_map(|a| &a.boxes).flat_map(|b| &b.messages).map(Kept::bytes);
        self.kept_limit.saturating_sub(kept.fold(self.smtp_bytes, usize::saturating_add))
    }

    fn boxes(&mut self, user: &str) -> &mut Boxes {
        match self.accounts.get_mut(&user.to_ascii_lowercase()) {
            Some(b) => b,
            None => &mut self.any,
        }
    }
}

/// How the IMAP stand-in takes a password.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignIn {
    /// LOGIN only (it says nothing of AUTH=).
    Login,
    /// AUTHENTICATE PLAIN too, in one line (AUTH=PLAIN, SASL-IR).
    Plain,
    /// Neither: LOGINDISABLED, as a server says over a connection it
    /// won't take a password on.
    Disabled,
    /// Signed in before a word is said (a PREAUTH greeting, RFC 3501
    /// 7.1.4), as the person whose mailboxes it has (`any`'s, else).
    Preauth,
}

impl State {
    /// What it says it can do before signing in.
    fn greeting_caps(&self) -> String {
        let auth = match self.sign_in {
            SignIn::Login => "",
            SignIn::Plain => " AUTH=PLAIN SASL-IR",
            SignIn::Disabled | SignIn::Preauth => " LOGINDISABLED",
        };
        format!("IMAP4rev1 IDLE{auth}{}", if self.id { " ID" } else { "" })
    }
}

/// Rung at every change (a message come or gone, flags set): what a
/// client in IDLE waits on, asleep until then (it was asked every 40 ms,
/// 25 wakeups a second a connection, Mail's demo's two accounts 48 of a
/// window at rest).
struct Bell {
    rung: Mutex<u64>,
    cv: std::sync::Condvar,
}

impl Bell {
    fn ring(&self) {
        *self.rung.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.cv.notify_all();
    }

    fn now(&self) -> u64 {
        *self.rung.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Asleep until it's rung past `heard`: what it's rung to now.
    fn wait_past(&self, heard: u64) -> u64 {
        let rung = self.rung.lock().unwrap_or_else(|e| e.into_inner());
        *self.cv.wait_while(rung, |n| *n == heard).unwrap_or_else(|e| e.into_inner())
    }
}

/// The IMAP server, running for as long as the test does.
#[derive(Clone)]
pub struct Server {
    address: String,
    state: Arc<Mutex<State>>,
    bell: Arc<Bell>,
}

impl Server {
    pub fn start(messages: Vec<(u64, String)>) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let address = listener.local_addr().expect("its address").to_string();
        let mut any = Boxes::new(false);
        for (at, raw) in messages {
            any.boxes[0].add(at, &raw, Vec::new());
        }
        let state = Arc::new(Mutex::new(State {
            kept_limit: MOST_KEPT,
            smtp_bytes: 0,
            any,
            accounts: HashMap::new(),
            logins: Transcript::default(),
            said: Transcript::default(),
            list_status: true,
            ignore_count: false,
            moves: true,
            uidplus: true,
            sign_in: SignIn::Login,
            id: false,
        }));
        let bell = Arc::new(Bell { rung: Mutex::new(0), cv: std::sync::Condvar::new() });
        let (st, b) = (state.clone(), bell.clone());
        let _ = std::thread::Builder::new().name("standin-imap".into()).spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let (st, b) = (st.clone(), b.clone());
                let _ = std::thread::Builder::new().name("standin-imap".into()).spawn(move || serve(stream, &st, &b));
            }
        });
        Server { address, state, bell }
    }

    /// What changed told to every client in IDLE.
    pub(crate) fn ring(&self) {
        self.bell.ring();
    }

    /// Where it listens (`HOST:PORT`).
    pub fn address(&self) -> String {
        self.address.clone()
    }

    /// A message comes to the inbox, now.
    pub fn deliver(&self, raw: &str) {
        self.deliver_to("INBOX", raw);
    }

    /// A message comes to mailbox `name`, now.
    pub fn deliver_to(&self, name: &str, raw: &str) {
        self.put(name, ago(0), raw);
    }

    /// A message in mailbox `name` that came at `at` (Unix seconds).
    pub fn put(&self, name: &str, at: u64, raw: &str) {
        {
            let mut st = self.lock();
            let i = st.any.find(name).expect("a mailbox of the stand-in's");
            st.any.put(i, at, raw, Vec::new());
        }
        self.ring();
    }

    /// A mailbox beside the inbox, its special-use flags as LIST says
    /// them (`"\\Junk"`, `"\\All"`, `""` for a folder of the person's).
    pub fn mailbox(&self, name: &str, flags: &str) {
        self.lock().any.boxes.push(Mailbox::new(name, flags));
    }

    /// An account of its own (signed in to by `address`), with an inbox;
    /// `gmail`: kept as Gmail keeps mail (All Mail has every message).
    pub fn account(&self, address: &str, gmail: bool) {
        self.lock().accounts.insert(address.to_ascii_lowercase(), Boxes::new(gmail));
    }

    /// A mailbox of `address`'s.
    pub fn mailbox_of(&self, address: &str, name: &str, flags: &str) {
        self.lock().boxes(address).boxes.push(Mailbox::new(name, flags));
    }

    /// A message in `address`'s mailbox `name`, come at `at`, with
    /// `flags` (`\\Seen`): its UID.
    pub fn put_of(&self, address: &str, name: &str, at: u64, raw: &str, flags: &[&str]) -> u32 {
        let uid = {
            let mut st = self.lock();
            let b = st.boxes(address);
            let i = b.find(name).unwrap_or_else(|| panic!("{address} has no mailbox {name}"));
            b.put(i, at, raw, flags.iter().map(|f| f.to_string()).collect())
        };
        self.ring();
        uid
    }

    /// The messages in `address`'s mailbox `name`, as they are now.
    pub fn messages_of(&self, address: &str, name: &str) -> Vec<Kept> {
        let mut st = self.lock();
        let b = st.boxes(address);
        b.find(name).map(|i| b.boxes[i].messages.clone()).unwrap_or_default()
    }

    /// It asks each mailbox's STATUS, not listing them with it.
    pub fn without_list_status(&self) {
        self.lock().list_status = false;
    }

    /// Send the entire section even when a client asks for a prefix.
    pub fn without_partial_fetch(&self) {
        self.lock().ignore_count = true;
    }

    /// It has no MOVE: a client copies, flags deleted and expunges.
    pub fn without_move(&self) {
        self.lock().moves = false;
    }

    /// It has no UIDPLUS (nor MOVE: a server without it seldom has that).
    pub fn without_uidplus(&self) {
        let mut st = self.lock();
        st.uidplus = false;
        st.moves = false;
    }

    /// It takes a password the way given.
    pub fn signs_in(&self, how: SignIn) {
        self.lock().sign_in = how;
    }

    /// It wants to be told who's asking (ID).
    pub fn wants_id(&self) {
        self.lock().id = true;
    }

    /// Each sign-in: "ADDRESS PASSWORD".
    pub fn logins(&self) -> Vec<String> {
        self.lock().logins.lines()
    }

    /// Each command asked, without its tag (a LOGIN's address and
    /// password left out).
    pub fn said(&self) -> Vec<String> {
        self.lock().said.lines()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// An IMAP quoted string's text, or an atom.
fn unquote(s: &str) -> (String, &str) {
    let s = s.trim_start();
    if let Some(rest) = s.strip_prefix('"') {
        let mut out = String::new();
        let mut escaped = false;
        for (i, c) in rest.char_indices() {
            if escaped {
                out.push(c);
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                return (out, &rest[i + 1..]);
            } else {
                out.push(c);
            }
        }
        (out, "")
    } else {
        let end = s.find(' ').unwrap_or(s.len());
        (s[..end].to_owned(), &s[end..])
    }
}

/// The numbers of a set ("2", "1,3", "2:4", "5:*") there are, as IMAP
/// has them: "N:*" is N to the last, or the last alone if N is past it.
fn set(s: &str, last: u32) -> Vec<u32> {
    let mut out = Vec::new();
    for part in s.split(',') {
        let (a, b) = part.split_once(':').unwrap_or((part, part));
        let n = |x: &str| if x == "*" { Some(last) } else { x.parse().ok() };
        if let (Some(a), Some(b)) = (n(a), n(b)) {
            out.extend((a.min(b)..=a.max(b)).filter(|n| (1..=last).contains(n)));
        }
    }
    out
}

/// Of `uids` (a mailbox's, in order), those a UID set names: `*` the
/// last of them.
fn uid_set(s: &str, uids: &[u32]) -> Vec<u32> {
    let last = uids.last().copied().unwrap_or(0);
    let mut out: Vec<u32> = Vec::new();
    for part in s.split(',') {
        let (a, b) = part.split_once(':').unwrap_or((part, part));
        let n = |x: &str| if x == "*" { Some(last) } else { x.parse::<u32>().ok() };
        if let (Some(a), Some(b)) = (n(a), n(b)) {
            let (lo, hi) = (a.min(b), a.max(b));
            out.extend(uids.iter().copied().filter(|u| (lo..=hi).contains(u)));
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Gmail's ids of a message, as the stand-in makes them (X-GM-EXT-1):
/// its conversation's (that of the first message it refers to, or its
/// own) and its own (its Message-ID's: one message in every label).
pub(crate) fn gmail_ids(raw: &str) -> (u64, u64) {
    let m = crate::mime::read(raw.as_bytes());
    let own = if m.id.is_empty() { crate::store::fnv(&[raw]) } else { crate::store::fnv(&[&m.id]) } >> 1;
    let root = m.references.first().cloned().filter(|r| !r.is_empty()).or_else(|| Some(m.in_reply_to.clone()).filter(|r| !r.is_empty()));
    (root.map_or(own, |r| crate::store::fnv(&[&r]) >> 1), own)
}

/// "17-Nov-2026 13:45:02 +0000".
fn internal_date(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rest = secs % 86_400;
    // (Howard Hinnant's civil_from_days.)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!("{day:02}-{}-{year} {:02}:{:02}:{:02} +0000", MONTHS[(month - 1) as usize], rest / 3600, rest % 3600 / 60, rest % 60)
}

/// A SEARCH's keys, read one at a time.
struct Keys<'a> {
    rest: &'a str,
}

impl Keys<'_> {
    fn next(&mut self) -> Option<String> {
        let s = self.rest.trim_start();
        if s.is_empty() {
            return None;
        }
        let (word, rest) = unquote(s);
        self.rest = rest;
        Some(word)
    }
}

/// Whether `m` matches the next key of `keys` (and what it takes).
fn matches(m: &Kept, keys: &mut Keys, uids: &[u32]) -> bool {
    let Some(key) = keys.next() else { return true };
    let read = || crate::mime::read(m.raw.as_bytes());
    let has = |hay: &str, needle: &str| hay.to_lowercase().contains(&needle.to_lowercase());
    let people = |ps: &[crate::mime::Person], w: &str| ps.iter().any(|p| has(&p.name, w) || has(&p.address, w));
    match key.to_ascii_uppercase().as_str() {
        "ALL" => true,
        "SEEN" => m.has("\\Seen"),
        "UNSEEN" => !m.has("\\Seen"),
        "FLAGGED" => m.has("\\Flagged"),
        "UNFLAGGED" => !m.has("\\Flagged"),
        "ANSWERED" => m.has("\\Answered"),
        "DELETED" => m.has("\\Deleted"),
        "DRAFT" => m.has("\\Draft"),
        "X-GM-MSGID" => keys.next().and_then(|s| s.parse().ok()) == Some(gmail_ids(&m.raw).1),
        "UID" => {
            let s = keys.next().unwrap_or_default();
            uid_set(&s, uids).contains(&m.uid)
        }
        "SUBJECT" => {
            let w = keys.next().unwrap_or_default();
            has(&read().subject, &w)
        }
        "FROM" => {
            let w = keys.next().unwrap_or_default();
            people(std::slice::from_ref(&read().from), &w)
        }
        "TO" => {
            let w = keys.next().unwrap_or_default();
            people(&read().to, &w)
        }
        "CC" => {
            let w = keys.next().unwrap_or_default();
            people(&read().cc, &w)
        }
        "TEXT" | "BODY" => {
            let w = keys.next().unwrap_or_default();
            has(&m.raw, &w)
        }
        "HEADER" => {
            let (name, w) = (keys.next().unwrap_or_default(), keys.next().unwrap_or_default());
            m.raw.lines().take_while(|l| !l.is_empty()).any(|l| l.split_once(':').is_some_and(|(n, v)| n.eq_ignore_ascii_case(&name) && has(v, &w)))
        }
        "SINCE" | "BEFORE" | "ON" | "SENTSINCE" | "SENTBEFORE" | "LARGER" | "SMALLER" => {
            keys.next();
            true
        }
        "NOT" => !matches(m, keys, uids),
        "OR" => {
            let before = keys.rest;
            let a = matches(m, keys, uids);
            let b = matches(m, keys, uids);
            let _ = before;
            a || b
        }
        // (A set of UIDs alone, as some write it.)
        k if k.chars().all(|c| c.is_ascii_digit() || matches!(c, ':' | ',' | '*')) => uid_set(k, uids).contains(&m.uid),
        _ => true,
    }
}

/// What a client has: who signed in, the mailbox it has open and how,
/// and how much of it it's been told of.
struct Conn {
    user: Option<String>,
    current: usize,
    read_only: bool,
    told: u32,
    changes: u64,
}

fn serve(stream: TcpStream, state: &Mutex<State>, bell: &Bell) {
    let lock = || state.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(read) = stream.try_clone() else { return };
    let mut reader = BufReader::new(read);
    let mut w = stream;
    let say = |w: &mut TcpStream, s: &str| w.write_all(s.as_bytes()).is_ok();
    let (caps, preauth) = {
        let st = lock();
        (st.greeting_caps(), (st.sign_in == SignIn::Preauth).then(|| st.accounts.keys().next().cloned().unwrap_or_default()))
    };
    let greeting = if preauth.is_some() { "PREAUTH" } else { "OK" };
    if !say(&mut w, &format!("* {greeting} [CAPABILITY {caps}] Stand-in ready\r\n")) {
        return;
    }
    let mut c = Conn { user: preauth, current: 0, read_only: false, told: 0, changes: 0 };
    let mut line = String::new();
    loop {
        line.clear();
        // (At most a line a client may send: past it, it's no client of
        // ours, and the connection ends: Astra's review.)
        match std::io::Read::by_ref(&mut reader).take(MOST_COMMAND).read_line(&mut line) {
            Ok(n) if n > 0 && line.ends_with('\n') => {}
            _ => return,
        }
        let Some((tag, cmd)) = line.trim_end().split_once(' ') else { continue };
        let (tag, cmd) = (tag.to_owned(), cmd.to_owned());
        let upper = cmd.to_ascii_uppercase();
        let user = c.user.clone().unwrap_or_default();
        let reply = if let Some(args) = cmd.strip_prefix("LOGIN ") {
            lock().said.push("LOGIN".into());
            let (address, rest) = unquote(args);
            let (password, _) = unquote(rest);
            if matches!(lock().sign_in, SignIn::Disabled | SignIn::Preauth) {
                format!("{tag} NO [PRIVACYREQUIRED] LOGIN is disabled\r\n")
            } else if password == "wrong" {
                format!("{tag} NO [AUTHENTICATIONFAILED] Invalid credentials (Failure)\r\n")
            } else {
                lock().logins.push(format!("{address} {password}"));
                c.user = Some(address);
                format!("{tag} OK signed in\r\n")
            }
        } else if let Some(said) = cmd.strip_prefix("AUTHENTICATE PLAIN ").filter(|_| lock().sign_in == SignIn::Plain) {
            lock().said.push("AUTHENTICATE PLAIN".into());
            let text = base64::engine::general_purpose::STANDARD.decode(said.trim()).ok().and_then(|b| String::from_utf8(b).ok()).unwrap_or_default();
            let mut parts = text.split('\0');
            let (_, who, password) = (parts.next(), parts.next().unwrap_or_default().to_owned(), parts.next().unwrap_or_default().to_owned());
            if password == "wrong" {
                format!("{tag} NO [AUTHENTICATIONFAILED] Invalid credentials\r\n")
            } else {
                lock().logins.push(format!("{who} {password}"));
                c.user = Some(who);
                format!("{tag} OK signed in\r\n")
            }
        } else if let Some(said) = cmd.strip_prefix("AUTHENTICATE XOAUTH2 ") {
            lock().said.push("AUTHENTICATE XOAUTH2".into());
            let text = base64::engine::general_purpose::STANDARD.decode(said.trim()).ok().and_then(|b| String::from_utf8(b).ok()).unwrap_or_default();
            let mut parts = text.split('\x01');
            let (who, auth) = (parts.next().unwrap_or_default().trim_start_matches("user=").to_owned(), parts.next().unwrap_or_default().to_owned());
            if auth == format!("auth=Bearer {TOKEN}") {
                lock().logins.push(format!("{who} token"));
                c.user = Some(who);
                format!("{tag} OK signed in\r\n")
            } else {
                // (Why, base64, then it waits for a line before saying NO.)
                let _ = w.write_all(b"+ eyJzdGF0dXMiOiI0MDAifQ==\r\n");
                let _ = w.flush();
                let mut empty = String::new();
                let _ = std::io::Read::by_ref(&mut reader).take(MOST_COMMAND).read_line(&mut empty);
                format!("{tag} NO [AUTHENTICATIONFAILED] Invalid credentials (Failure)\r\n")
            }
        } else if let Some(rest) = cmd.strip_prefix("APPEND ") {
            lock().said.push(format!("APPEND {}", rest.split(" {").next().unwrap_or(rest)));
            let (name, after) = unquote(rest);
            let flags: Vec<String> = after.split_once('(').and_then(|(_, f)| f.split_once(')')).map(|(f, _)| f.split_whitespace().map(str::to_owned).collect()).unwrap_or_default();
            let size: usize = after.rsplit_once('{').and_then(|(_, n)| n.trim_end_matches('}').trim_end_matches('+').parse().ok()).unwrap_or(0);
            // (Too big for a message, or for what it keeps: refused before
            // anything's made of the size said.)
            if size > crate::MOST_LITERAL || size > lock().room() {
                let _ = say(&mut w, &format!("{tag} NO [TOOBIG] too big\r\n"));
                return;
            }
            if !say(&mut w, "+ Ready for literal data\r\n") {
                return;
            }
            let mut bytes = vec![0u8; size];
            if reader.read_exact(&mut bytes).is_err() {
                return;
            }
            let mut end = String::new();
            let _ = std::io::Read::by_ref(&mut reader).take(MOST_COMMAND).read_line(&mut end);
            let raw = String::from_utf8_lossy(&bytes).into_owned();
            let mut st = lock();
            // Another connection could have used the remaining space
            // while this one supplied the literal.
            let room = st.room();
            let b = st.boxes(&user);
            match b.find(&name) {
                Some(i) if b.added_bytes(i, &raw, &flags) > room => format!("{tag} NO [TOOBIG] too big\r\n"),
                Some(i) => {
                    let uid = b.put(i, ago(0), &raw, flags);
                    format!("{tag} OK [APPENDUID {} {uid}] appended\r\n", b.boxes[i].validity)
                }
                None => format!("{tag} NO [TRYCREATE] no such mailbox\r\n"),
            }
        } else {
            lock().said.push(cmd.clone());
            let mut st = lock();
            let ignore_count = st.ignore_count;
            let (list_status, moves, st_uidplus, id, before) = (st.list_status, st.moves, st.uidplus, st.id, st.greeting_caps());
            let copy_room = if upper.starts_with("UID COPY ") || upper.contains(" +X-GM-LABELS (") { st.room() } else { usize::MAX };
            let b = st.boxes(&user);
            let current = c.current.min(b.boxes.len() - 1);
            let count = b.boxes[current].messages.len() as u32;
            if upper == "CAPABILITY" {
                let more = format!("{}{}{}", if list_status { " LIST-STATUS" } else { "" }, if moves { " MOVE" } else { "" }, if b.gmail { " X-GM-EXT-1" } else { "" });
                let uidplus = if st_uidplus { " UIDPLUS" } else { "" };
                // (Before signing in, how it takes a password; after, what
                // it can do with the mail.)
                let caps = if c.user.is_none() { before } else { format!("IMAP4rev1 IDLE{uidplus} SPECIAL-USE{more}{}", if id { " ID" } else { "" }) };
                format!("* CAPABILITY {caps}\r\n{tag} OK\r\n")
            } else if upper.starts_with("ID ") && id {
                format!("* ID (\"name\" \"standin\")\r\n{tag} OK\r\n")
            } else if let Some((verb, name)) = cmd.split_once(' ').filter(|(v, _)| v.eq_ignore_ascii_case("SELECT") || v.eq_ignore_ascii_case("EXAMINE")) {
                let (name, _) = unquote(name);
                match b.find(&name) {
                    Some(i) => {
                        c.current = i;
                        c.read_only = verb.eq_ignore_ascii_case("EXAMINE");
                        let mb = &b.boxes[i];
                        let n = mb.messages.len() as u32;
                        (c.told, c.changes) = (n, mb.changes);
                        let how = if c.read_only { "READ-ONLY" } else { "READ-WRITE" };
                        format!(
                            "* {n} EXISTS\r\n* FLAGS (\\Seen \\Answered \\Flagged \\Deleted \\Draft)\r\n* OK [UIDVALIDITY {}] valid\r\n* OK [UIDNEXT {}] next\r\n{tag} OK [{how}] selected\r\n",
                            mb.validity, mb.next
                        )
                    }
                    None => format!("{tag} NO no such mailbox\r\n"),
                }
            } else if upper == "CLOSE" || upper == "UNSELECT" {
                if upper == "CLOSE" && !c.read_only {
                    b.boxes[current].messages.retain(|m| !m.has("\\Deleted"));
                }
                format!("{tag} OK\r\n")
            } else if upper.starts_with("LIST \"\" \"*\"") {
                let with_status = upper.contains("RETURN (STATUS");
                let mut out = String::new();
                for mb in &b.boxes {
                    out.push_str(&format!("* LIST ({}) \"/\" \"{}\"\r\n", mb.flags, mb.name));
                    if with_status && list_status {
                        out.push_str(&format!("* STATUS \"{}\" (UIDNEXT {})\r\n", mb.name, mb.next));
                    }
                }
                format!("{out}{tag} OK\r\n")
            } else if let Some(rest) = cmd.strip_prefix("STATUS ") {
                let (name, _) = unquote(rest);
                match b.find(&name) {
                    Some(i) => {
                        let mb = &b.boxes[i];
                        let unseen = mb.messages.iter().filter(|m| !m.has("\\Seen")).count();
                        format!("* STATUS \"{}\" (MESSAGES {} UNSEEN {unseen} UIDNEXT {} UIDVALIDITY {})\r\n{tag} OK\r\n", mb.name, mb.messages.len(), mb.next, mb.validity)
                    }
                    None => format!("{tag} NO no such mailbox\r\n"),
                }
            } else if upper == "NOOP" {
                let mb = &b.boxes[current];
                let news = if count != c.told || mb.changes != c.changes { format!("* {count} EXISTS\r\n") } else { String::new() };
                (c.told, c.changes) = (count, mb.changes);
                format!("{news}{tag} OK\r\n")
            } else if let Some(rest) = upper.strip_prefix("UID SEARCH ") {
                let uids: Vec<u32> = b.boxes[current].messages.iter().map(|m| m.uid).collect();
                // (The criteria as written, quoted words and all.)
                let criteria = &cmd[cmd.len() - rest.len()..];
                let found: Vec<u32> = b.boxes[current]
                    .messages
                    .iter()
                    .filter(|m| {
                        let mut keys = Keys { rest: criteria };
                        let mut all = true;
                        while !keys.rest.trim().is_empty() {
                            all &= matches(m, &mut keys, &uids);
                        }
                        all
                    })
                    .map(|m| m.uid)
                    .collect();
                // ("UID N:*" alone: the last too, as IMAP has it.)
                let mut found = found;
                if let Some(s) = rest.strip_prefix("UID ").filter(|s| s.ends_with(":*") && !s.contains(' '))
                    && found.is_empty()
                    && let Some(last) = uids.last()
                {
                    let _ = s;
                    found.push(*last);
                }
                format!("* SEARCH{}\r\n{tag} OK\r\n", found.iter().map(|u| format!(" {u}")).collect::<String>())
            } else if let Some((by_uid, rest)) = upper.strip_prefix("UID FETCH ").map(|r| (true, r)).or_else(|| upper.strip_prefix("FETCH ").map(|r| (false, r))) {
                let (s, items) = rest.split_once(' ').unwrap_or((rest, "(UID)"));
                let mb = &b.boxes[current];
                let uids: Vec<u32> = mb.messages.iter().map(|m| m.uid).collect();
                let places: Vec<usize> = if by_uid {
                    uid_set(s, &uids).into_iter().filter_map(|u| mb.messages.iter().position(|m| m.uid == u)).collect()
                } else {
                    set(s, count).into_iter().map(|n| n as usize - 1).collect()
                };
                let mut out: Vec<u8> = Vec::new();
                let specs = parse_body_specs(items);
                let marks = !c.read_only && specs.iter().any(|b| !b.peek);
                for p in places {
                    let labels = (b.gmail && items.contains("X-GM-LABELS")).then(|| {
                        let own = gmail_ids(&b.boxes[current].messages[p].raw).1;
                        let names: Vec<_> = b
                            .boxes
                            .iter()
                            .filter_map(|folder| {
                                let name = gmail_label(folder)?;
                                if !folder.messages.iter().any(|m| gmail_ids(&m.raw).1 == own) {
                                    return None;
                                }
                                Some(if name.starts_with('\\') || name.bytes().all(|b| b.is_ascii_alphanumeric()) { name } else { crate::quoted(&name) })
                            })
                            .collect();
                        format!("X-GM-LABELS ({})", names.join(" "))
                    });
                    let m = &mut b.boxes[current].messages[p];
                    if marks && !m.has("\\Seen") {
                        m.flags.push("\\Seen".into());
                    }
                    let mut parts = vec![format!("UID {}", m.uid)];
                    parts.extend(labels);
                    if items.contains("FLAGS") {
                        parts.push(format!("FLAGS ({})", m.flags.join(" ")));
                    }
                    if items.contains("INTERNALDATE") {
                        parts.push(format!("INTERNALDATE \"{}\"", internal_date(m.at)));
                    }
                    if items.contains("RFC822.SIZE") {
                        parts.push(format!("RFC822.SIZE {}", m.raw.len()));
                    }
                    if items.contains("X-GM-THRID") || items.contains("X-GM-MSGID") {
                        let (thread, own) = gmail_ids(&m.raw);
                        parts.push(format!("X-GM-THRID {thread} X-GM-MSGID {own}"));
                    }
                    let _ = write!(out, "* {} FETCH ({}", p + 1, parts.join(" "));
                    for spec in &specs {
                        let whole = body_section(m.raw.as_bytes(), spec.section);
                        let (piece, origin) = match spec.range.filter(|_| !ignore_count) {
                            Some((from, most)) => {
                                let start = from.min(whole.len());
                                let end = from.saturating_add(most).min(whole.len());
                                (&whole[start..end], format!("<{from}>"))
                            }
                            None => (whole.as_slice(), String::new()),
                        };
                        let _ = write!(out, " BODY[{}]{origin} {{{}}}\r\n", spec.section, piece.len());
                        out.extend_from_slice(piece);
                    }
                    out.extend_from_slice(b")\r\n");
                }
                let _ = write!(out, "{tag} OK\r\n");
                drop(st);
                bell.ring();
                if w.write_all(&out).is_err() {
                    return;
                }
                continue;
            } else if let Some((set, list)) = cmd.strip_prefix("UID STORE ").and_then(|r| r.split_once(" +X-GM-LABELS (")).and_then(|(set, l)| Some((set, l.strip_suffix(')')?))) {
                let mut words = list;
                let mut result = format!("{tag} OK labels added\r\n");
                while !words.trim().is_empty() {
                    let (label, rest) = unquote(words);
                    words = rest;
                    let Some(name) = b.boxes.iter().find(|f| gmail_label(f).as_deref() == Some(&label)).map(|f| f.name.clone()).filter(|_| b.gmail) else {
                        result = format!("{tag} NO no such Gmail label\r\n");
                        break;
                    };
                    let copy = transfer(b, current, set, &name, false, &tag, copy_room);
                    if !copy.starts_with(&format!("{tag} OK")) {
                        result = copy;
                        break;
                    }
                }
                result
            } else if let Some(rest) = upper.strip_prefix("UID STORE ") {
                let mut words = rest.splitn(3, ' ');
                let (s, how, list) = (words.next().unwrap_or_default(), words.next().unwrap_or_default(), words.next().unwrap_or_default());
                let flags: Vec<String> = cmd[cmd.len() - list.len()..].trim_matches(['(', ')']).split_whitespace().map(str::to_owned).collect();
                let gmail = b.gmail;
                let mb = &mut b.boxes[current];
                let uids: Vec<u32> = mb.messages.iter().map(|m| m.uid).collect();
                let chosen = uid_set(s, &uids);
                let mut out = String::new();
                let mut ids = Vec::new();
                for (p, m) in mb.messages.iter_mut().enumerate().filter(|(_, m)| chosen.contains(&m.uid)) {
                    apply(&mut m.flags, how, &flags);
                    ids.push((m.id(), m.flags.clone()));
                    if !how.contains("SILENT") {
                        out.push_str(&format!("* {} FETCH (UID {} FLAGS ({}))\r\n", p + 1, m.uid, m.flags.join(" ")));
                    }
                }
                mb.changes += 1;
                // (Gmail's flags are the message's, in every label.)
                if gmail {
                    for (i, other) in b.boxes.iter_mut().enumerate() {
                        if i == current {
                            continue;
                        }
                        for m in &mut other.messages {
                            if let Some((_, f)) = ids.iter().find(|(id, _)| !id.is_empty() && *id == m.id()) {
                                let deleted = m.has("\\Deleted");
                                m.flags = f.iter().filter(|x| !x.eq_ignore_ascii_case("\\Deleted")).cloned().collect();
                                if deleted {
                                    m.flags.push("\\Deleted".into());
                                }
                                other.changes += 1;
                            }
                        }
                    }
                }
                format!("{out}{tag} OK\r\n")
            } else if let Some((moving, rest)) = upper.strip_prefix("UID MOVE ").map(|r| (true, r)).or_else(|| upper.strip_prefix("UID COPY ").map(|r| (false, r))) {
                if moving && !moves {
                    format!("{tag} BAD not known here\r\n")
                } else {
                    let (s, _) = rest.split_once(' ').unwrap_or((rest, ""));
                    let (to, _) = unquote(&cmd[cmd.len() - rest.len() + s.len()..]);
                    transfer(b, current, s, &to, moving, &tag, copy_room)
                }
            } else if upper == "EXPUNGE" || upper.starts_with("UID EXPUNGE ") {
                let only = upper.strip_prefix("UID EXPUNGE ").map(|s| s.to_owned());
                let mb = &mut b.boxes[current];
                let uids: Vec<u32> = mb.messages.iter().map(|m| m.uid).collect();
                let chosen = only.as_deref().map(|s| uid_set(s, &uids));
                let mut out = String::new();
                let mut p = 0;
                while p < mb.messages.len() {
                    let m = &mb.messages[p];
                    if m.has("\\Deleted") && chosen.as_ref().is_none_or(|c| c.contains(&m.uid)) {
                        mb.messages.remove(p);
                        out.push_str(&format!("* {} EXPUNGE\r\n", p + 1));
                    } else {
                        p += 1;
                    }
                }
                mb.changes += 1;
                c.told = mb.messages.len() as u32;
                format!("{out}{tag} OK\r\n")
            } else if upper == "IDLE" {
                drop(st);
                if !say(&mut w, "+ idling\r\n") {
                    return;
                }
                // Told of each change as it comes (asleep on the bell till
                // then), until the client's DONE, which a helper waits for.
                let finished = std::sync::atomic::AtomicBool::new(false);
                let (gone, done) = std::thread::scope(|scope| {
                    let helper = scope.spawn(|| {
                        let mut line = String::new();
                        let r = std::io::Read::by_ref(&mut reader).take(MOST_COMMAND).read_line(&mut line);
                        finished.store(true, std::sync::atomic::Ordering::SeqCst);
                        bell.ring();
                        r.ok().filter(|n| *n > 0).map(|_| line)
                    });
                    let mut heard = bell.now();
                    let mut gone = false;
                    loop {
                        let news = {
                            let mut st = lock();
                            let b = st.boxes(&user);
                            let mb = &b.boxes[current.min(b.boxes.len() - 1)];
                            let now = mb.messages.len() as u32;
                            (now != c.told || mb.changes != c.changes).then(|| {
                                (c.told, c.changes) = (now, mb.changes);
                                now
                            })
                        };
                        if let Some(now) = news
                            && !say(&mut w, &format!("* {now} EXISTS\r\n"))
                        {
                            gone = true;
                            let _ = w.shutdown(std::net::Shutdown::Both);
                        }
                        if gone || finished.load(std::sync::atomic::Ordering::SeqCst) {
                            break;
                        }
                        heard = bell.wait_past(heard);
                    }
                    (gone, helper.join().ok().flatten())
                });
                let Some(done) = done.filter(|_| !gone) else { return };
                lock().said.push(done.trim().to_owned());
                format!("{tag} OK IDLE terminated\r\n")
            } else if upper == "LOGOUT" {
                let _ = say(&mut w, &format!("* BYE\r\n{tag} OK\r\n"));
                return;
            } else {
                format!("{tag} BAD not known here\r\n")
            }
        };
        // (Whatever it changed, told to whoever's in IDLE.)
        bell.ring();
        if !say(&mut w, &reply) {
            return;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BodySpec<'a> {
    peek: bool,
    section: &'a str,
    range: Option<(usize, usize)>,
}

fn parse_body_specs(items: &str) -> Vec<BodySpec<'_>> {
    let bytes = items.as_bytes();
    let mut specs = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let boundary = i == 0 || matches!(bytes[i - 1], b' ' | b'(');
        if boundary {
            let rest = &items[i..];
            let (peek, prefix_len) = if rest.starts_with("BODY.PEEK[") {
                (true, "BODY.PEEK[".len())
            } else if rest.starts_with("BODY[") {
                (false, "BODY[".len())
            } else {
                i += 1;
                continue;
            };
            let sec_start = i + prefix_len;
            let Some(rel_end) = items[sec_start..].find(']') else { break };
            let sec_end = sec_start + rel_end;
            let section = &items[sec_start..sec_end];
            i = sec_end + 1;
            let mut range = None;
            if items[i..].starts_with('<')
                && let Some(rel_gt) = items[i + 1..].find('>')
            {
                let inside = &items[i + 1..i + 1 + rel_gt];
                if let Some((a, b)) = inside.split_once('.')
                    && let (Ok(from), Ok(most)) = (a.parse::<usize>(), b.parse::<usize>())
                {
                    range = Some((from, most));
                }
                i += 1 + rel_gt + 1;
            }
            specs.push(BodySpec { peek, section, range });
            continue;
        }
        i += 1;
    }
    specs
}

struct RawParts<'a> {
    headers: &'a [u8],
    header_with_blank_line: Option<&'a [u8]>,
    body: &'a [u8],
}

fn split_raw(raw: &[u8]) -> RawParts<'_> {
    let mut i = 0;
    while i < raw.len() {
        let end = raw[i..].iter().position(|&b| b == b'\n').map_or(raw.len(), |p| i + p);
        let line = &raw[i..end];
        if line.is_empty() || line == b"\r" {
            let body_start = (end + 1).min(raw.len());
            return RawParts { headers: &raw[..i], header_with_blank_line: Some(&raw[..body_start]), body: &raw[body_start..] };
        }
        i = end + 1;
    }
    RawParts { headers: raw, header_with_blank_line: None, body: &[] }
}

fn body_section(raw: &[u8], section: &str) -> Vec<u8> {
    if section.is_empty() {
        return raw.to_vec();
    }
    let upper = section.to_ascii_uppercase();
    let parts = split_raw(raw);
    if upper == "TEXT" {
        return parts.body.to_vec();
    }
    if upper == "HEADER" {
        if let Some(full) = parts.header_with_blank_line {
            return full.to_vec();
        }
        let mut out = parts.headers.to_vec();
        if out.ends_with(b"\n") {
            out.extend_from_slice(b"\r\n");
        } else {
            out.extend_from_slice(b"\r\n\r\n");
        }
        return out;
    }
    if let Some(rest) = upper.strip_prefix("HEADER.FIELDS (") {
        let list = rest.split(')').next().unwrap_or_default();
        let wanted: Vec<&str> = list.split_whitespace().collect();
        let mut out = Vec::new();
        let mut keep = false;
        let mut i = 0;
        let head = parts.headers;
        while i < head.len() {
            let end = head[i..].iter().position(|&b| b == b'\n').map_or(head.len(), |p| i + p);
            let next = (end + 1).min(head.len());
            let line_with_nl = &head[i..next];
            let line = head[i..end].strip_suffix(b"\r").unwrap_or(&head[i..end]);
            if line.starts_with(b" ") || line.starts_with(b"\t") {
                if keep {
                    out.extend_from_slice(line_with_nl);
                    if !line_with_nl.ends_with(b"\n") {
                        out.extend_from_slice(b"\r\n");
                    }
                }
            } else if let Some(colon) = line.iter().position(|&b| b == b':') {
                let name = std::str::from_utf8(&line[..colon]).unwrap_or_default().trim();
                keep = wanted.iter().any(|w| w.eq_ignore_ascii_case(name));
                if keep {
                    out.extend_from_slice(line_with_nl);
                    if !line_with_nl.ends_with(b"\n") {
                        out.extend_from_slice(b"\r\n");
                    }
                }
            } else {
                keep = false;
            }
            i = next;
        }
        out.extend_from_slice(b"\r\n");
        return out;
    }
    raw.to_vec()
}

/// Flags as STORE changes them (`+FLAGS`, `-FLAGS`, `FLAGS`).
fn apply(flags: &mut Vec<String>, how: &str, given: &[String]) {
    if how.starts_with('+') {
        for f in given {
            if !flags.iter().any(|x| x.eq_ignore_ascii_case(f)) {
                flags.push(f.clone());
            }
        }
    } else if how.starts_with('-') {
        flags.retain(|x| !given.iter().any(|f| f.eq_ignore_ascii_case(x)));
    } else {
        *flags = given.to_vec();
    }
}

/// A COPY or MOVE of messages `s` of mailbox `current` to `to`, as the
/// account keeps mail (Gmail's: archived to All Mail, it's there
/// already; to the trash, it leaves All Mail too): what's answered.
fn transfer(b: &mut Boxes, current: usize, s: &str, to: &str, moving: bool, tag: &str, room: usize) -> String {
    let Some(dest) = b.find(to) else { return format!("{tag} NO [TRYCREATE] no such mailbox\r\n") };
    let uids: Vec<u32> = b.boxes[current].messages.iter().map(|m| m.uid).collect();
    let chosen = uid_set(s, &uids);
    if chosen.is_empty() {
        return format!("{tag} OK nothing to do\r\n");
    }
    let mut pairs: Vec<(u32, u32)> = Vec::new();
    let selected = b.boxes[current].messages.iter().filter(|m| chosen.contains(&m.uid));
    if !moving && selected.clone().map(Kept::bytes).fold(0, usize::saturating_add) > room {
        return format!("{tag} NO [OVERQUOTA] no room for a copy\r\n");
    }
    let going: Vec<Kept> = selected.cloned().collect();
    let to_trash = b.boxes[dest].role("\\Trash");
    let gmail = b.gmail;
    for m in &going {
        let id = m.id();
        let there = (gmail && !id.is_empty()).then(|| b.boxes[dest].messages.iter().find(|x| x.id() == id).map(|x| x.uid)).flatten();
        let new = match there {
            Some(uid) => uid,
            None => b.boxes[dest].add(m.at, &m.raw, m.flags.iter().filter(|f| !f.eq_ignore_ascii_case("\\Deleted")).cloned().collect()),
        };
        pairs.push((m.uid, new));
    }
    // (Into Gmail's trash, it leaves every label: All Mail's copy too.)
    if gmail && to_trash && moving {
        let ids: Vec<String> = going.iter().map(Kept::id).filter(|i| !i.is_empty()).collect();
        for (i, other) in b.boxes.iter_mut().enumerate() {
            if i != dest && i != current {
                let before = other.messages.len();
                other.messages.retain(|m| !ids.contains(&m.id()));
                if other.messages.len() != before {
                    other.changes += 1;
                }
            }
        }
    }
    let validity = b.boxes[dest].validity;
    // (Each source UID beside its own destination UID, in the source's
    // order: the two sorted apart, a Gmail move into a label holding both
    // already paired them wrong: Astra's review.)
    pairs.sort_by_key(|&(src, _)| src);
    let list = |v: Vec<u32>| v.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
    let (src, dst): (Vec<u32>, Vec<u32>) = pairs.iter().copied().unzip();
    let copyuid = format!("[COPYUID {validity} {} {}]", list(src), list(dst));
    if !moving {
        return format!("{tag} OK {copyuid} copied\r\n");
    }
    let mut out = format!("* OK {copyuid}\r\n");
    let mb = &mut b.boxes[current];
    let mut p = 0;
    while p < mb.messages.len() {
        if chosen.contains(&mb.messages[p].uid) {
            mb.messages.remove(p);
            out.push_str(&format!("* {} EXPUNGE\r\n", p + 1));
        } else {
            p += 1;
        }
    }
    mb.changes += 1;
    format!("{out}{tag} OK moved\r\n")
}

/// The longest line either stand-in reads (a client's command, a line
/// of a message), and all the IMAP one keeps: what a buggy client sends
/// past them isn't held in the process it runs in.
const MOST_COMMAND: u64 = 1 << 20;
const MOST_KEPT: usize = 512 << 20;

/// A demo can run all day. Keep the latest commands within the same
/// byte limit as one incoming command.
#[derive(Default)]
struct Transcript {
    lines: std::collections::VecDeque<String>,
    bytes: usize,
}

impl Transcript {
    fn push(&mut self, line: String) {
        self.bytes += line.capacity() + std::mem::size_of::<String>();
        self.lines.push_back(line);
        while self.bytes > MOST_COMMAND as usize {
            let Some(old) = self.lines.pop_front() else { break };
            self.bytes -= old.capacity() + std::mem::size_of::<String>();
        }
    }

    fn lines(&self) -> Vec<String> {
        self.lines.iter().cloned().collect()
    }
}

fn fields_size(fields: &[String]) -> usize {
    std::mem::size_of_val(fields) + fields.iter().map(String::len).sum::<usize>()
}

/// A message as the SMTP stand-in took it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    /// Who signed in to send it.
    pub user: String,
    pub from: String,
    pub to: Vec<String>,
    /// Its bytes, dots undone.
    pub data: String,
}

impl Sent {
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.user.len() + self.from.len() + fields_size(&self.to) + self.data.len()
    }
}

struct SmtpState {
    sent: Vec<Sent>,
    imap: Option<Server>,
    /// What EHLO says of signing in ("PLAIN XOAUTH2", "LOGIN").
    auth: String,
    /// The biggest message it takes (SIZE), if it says.
    size: Option<usize>,
    /// It offers STARTTLS; and, `inject`, says more right after its
    /// go-ahead, as an attacker before TLS would.
    starttls: bool,
    inject: bool,
    /// It files what it sends in the sender's Sent itself (Office 365's
    /// way), for any account of the IMAP stand-in's.
    files_sent: bool,
    /// Each command, a password's words left out.
    said: Transcript,
}

impl SmtpState {
    /// Reserve the whole delivery before the first mailbox changes.
    /// The receipt, each inbox, All Mail and Sent all keep message bytes.
    fn accept(&mut self, sent: Sent) -> bool {
        let mut state = self.imap.as_ref().map(Server::lock);
        let mut needed = sent.bytes();
        let mut targets = Vec::new();
        let mut room = if let Some(st) = state.as_ref() {
            for to in &sent.to {
                let address = to.to_ascii_lowercase();
                if let Some(account) = st.accounts.get(&address) {
                    needed = needed.saturating_add(account.added_bytes(0, &sent.data, &[]));
                    targets.push((address, 0, Vec::new()));
                }
            }
            let from = sent.from.to_ascii_lowercase();
            if let Some(account) = st.accounts.get(&from)
                && (account.gmail || self.files_sent)
                && let Some(i) = account.of_role("\\Sent")
            {
                let flags = vec!["\\Seen".to_owned()];
                needed = needed.saturating_add(account.added_bytes(i, &sent.data, &flags));
                targets.push((from, i, flags));
            }
            st.room()
        } else {
            MOST_KEPT.saturating_sub(self.sent.iter().map(Sent::bytes).sum::<usize>())
        };
        // As before, keep at most the last hundred submissions. A large
        // one can displace several older entries, never a mailbox copy.
        let mut discard = 0;
        for old in &self.sent {
            if self.sent.len() - discard < 100 && room >= needed {
                break;
            }
            room = room.saturating_add(old.bytes());
            discard += 1;
        }
        if room < needed {
            return false;
        }
        let retired = self.sent.drain(..discard).map(|m| m.bytes()).sum::<usize>();
        if let Some(st) = state.as_mut() {
            st.smtp_bytes = st.smtp_bytes.saturating_sub(retired) + sent.bytes();
            for (address, i, flags) in targets {
                st.boxes(&address).put(i, ago(0), &sent.data, flags);
            }
        }
        self.sent.push(sent);
        drop(state);
        if let Some(imap) = self.imap.as_ref() {
            imap.ring();
        }
        true
    }
}

/// The SMTP stand-in.
#[derive(Clone)]
pub struct Smtp {
    address: String,
    state: Arc<Mutex<SmtpState>>,
}

impl Smtp {
    pub fn start() -> Smtp {
        Smtp::start_with(None)
    }

    /// One that delivers to `imap`'s accounts.
    pub fn start_with(imap: Option<Server>) -> Smtp {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let address = listener.local_addr().expect("its address").to_string();
        let state =
            Arc::new(Mutex::new(SmtpState { sent: Vec::new(), imap, auth: "PLAIN XOAUTH2".into(), size: None, starttls: false, inject: false, files_sent: false, said: Transcript::default() }));
        let st = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let st = st.clone();
                std::thread::spawn(move || serve_smtp(stream, &st));
            }
        });
        Smtp { address, state }
    }

    pub fn address(&self) -> String {
        self.address.clone()
    }

    /// What's been sent, in order.
    pub fn sent(&self) -> Vec<Sent> {
        self.lock().sent.clone()
    }

    /// It offers only these ways of signing in (EHLO's AUTH: "LOGIN").
    pub fn auth(&self, mechanisms: &str) {
        self.lock().auth = mechanisms.into();
    }

    /// It takes messages of at most `bytes` (SIZE).
    pub fn size(&self, bytes: usize) {
        self.lock().size = Some(bytes);
    }

    /// It offers STARTTLS; `inject`: and says more right after its
    /// go-ahead (what a client must not read as said over TLS).
    pub fn starttls(&self, inject: bool) {
        let mut st = self.lock();
        st.starttls = true;
        st.inject = inject;
    }

    /// It files what it sends in the sender's Sent itself.
    pub fn files_sent(&self) {
        self.lock().files_sent = true;
    }

    /// Each command it was given (AUTH's words left out).
    pub fn said(&self) -> Vec<String> {
        self.lock().said.lines()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SmtpState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn serve_smtp(stream: TcpStream, state: &Mutex<SmtpState>) {
    let Ok(read) = stream.try_clone() else { return };
    let mut reader = BufReader::new(read);
    let mut w = stream;
    let say = |w: &mut TcpStream, s: &str| w.write_all(format!("{s}\r\n").as_bytes()).is_ok();
    if !say(&mut w, "220 standin ESMTP ready") {
        return;
    }
    let (mut user, mut from, mut to): (Option<String>, String, Vec<String>) = (None, String::new(), Vec::new());
    let mut recipient_bytes = 0;
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.decode(s.trim()).ok().and_then(|b| String::from_utf8(b).ok()).unwrap_or_default();
    let mut line = String::new();
    loop {
        line.clear();
        match std::io::Read::by_ref(&mut reader).take(MOST_COMMAND).read_line(&mut line) {
            Ok(n) if n > 0 && line.ends_with('\n') => {}
            _ => return,
        }
        let l = line.trim_end().to_owned();
        let upper = l.to_ascii_uppercase();
        let (auth, size, starttls, inject) = {
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            st.said.push(if upper.starts_with("AUTH ") { upper.split(' ').take(2).collect::<Vec<_>>().join(" ") } else { l.clone() });
            (st.auth.clone(), st.size, st.starttls, st.inject)
        };
        let offers = |m: &str| auth.split_whitespace().any(|a| a == m);
        let ok = if upper.starts_with("EHLO") || upper.starts_with("HELO") {
            let mut lines = vec!["standin".to_owned(), format!("AUTH {auth}")];
            if let Some(n) = size {
                lines.push(format!("SIZE {n}"));
            }
            if starttls {
                lines.push("STARTTLS".into());
            }
            lines.push("8BITMIME".into());
            let last = lines.len() - 1;
            let text: Vec<String> = lines.iter().enumerate().map(|(i, l)| format!("250{}{l}", if i == last { ' ' } else { '-' })).collect();
            say(&mut w, &text.join("\r\n"))
        } else if upper == "STARTTLS" && starttls {
            // (Its go-ahead, then, where it's an attacker's, more words
            // before TLS: a client must end the connection.)
            say(&mut w, if inject { "220 2.0.0 Ready to start TLS\r\n250 injected" } else { "220 2.0.0 Ready to start TLS" })
        } else if upper == "AUTH LOGIN" && offers("LOGIN") {
            // (The name, then the password, each asked for.)
            let mut ask = |w: &mut TcpStream, prompt: &str| -> Option<String> {
                if !say(w, prompt) {
                    return None;
                }
                let mut l = String::new();
                std::io::Read::by_ref(&mut reader).take(MOST_COMMAND).read_line(&mut l).ok()?;
                Some(b64(l.trim_end()))
            };
            let (Some(who), Some(pass)) = (ask(&mut w, "334 VXNlcm5hbWU6"), ask(&mut w, "334 UGFzc3dvcmQ6")) else { return };
            if pass == "wrong" {
                say(&mut w, "535 5.7.8 Authentication failed")
            } else {
                user = Some(who);
                say(&mut w, "235 2.7.0 Accepted")
            }
        } else if let Some(said) = l.strip_prefix("AUTH PLAIN ").filter(|_| offers("PLAIN")) {
            let text = b64(said);
            let mut parts = text.split('\0');
            let (_, who, pass) = (parts.next(), parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
            if pass == "wrong" {
                say(&mut w, "535 5.7.8 Username and Password not accepted")
            } else {
                user = Some(who.to_owned());
                say(&mut w, "235 2.7.0 Accepted")
            }
        } else if let Some(said) = l.strip_prefix("AUTH XOAUTH2 ") {
            let text = b64(said);
            let mut parts = text.split('\x01');
            let (who, auth) = (parts.next().unwrap_or_default().trim_start_matches("user=").to_owned(), parts.next().unwrap_or_default().to_owned());
            if auth == format!("auth=Bearer {TOKEN}") {
                user = Some(who);
                say(&mut w, "235 2.7.0 Accepted")
            } else {
                let _ = say(&mut w, "334 eyJzdGF0dXMiOiI0MDAifQ==");
                let mut empty = String::new();
                let _ = std::io::Read::by_ref(&mut reader).take(MOST_COMMAND).read_line(&mut empty);
                say(&mut w, "535 5.7.8 Invalid credentials")
            }
        } else if upper.starts_with("MAIL FROM:") {
            let said_size = upper.split_whitespace().find_map(|w| w.strip_prefix("SIZE=")).and_then(|n| n.parse::<usize>().ok());
            if user.is_none() {
                say(&mut w, "530 5.7.0 Authentication Required")
            } else if let (Some(most), Some(n)) = (size, said_size)
                && n > most
            {
                say(&mut w, "552 5.3.4 Message size exceeds fixed maximum message size")
            } else {
                from = l[10..].split_whitespace().next().unwrap_or_default().trim_matches(['<', '>']).to_owned();
                to.clear();
                recipient_bytes = 0;
                say(&mut w, "250 2.1.0 OK")
            }
        } else if upper.starts_with("RCPT TO:") {
            let recipient = l[8..].trim().trim_matches(['<', '>']);
            let bytes = recipient.len() + std::mem::size_of::<String>();
            if recipient_bytes + bytes > MOST_COMMAND as usize {
                say(&mut w, "452 4.5.3 Too many recipients")
            } else {
                to.push(recipient.to_owned());
                recipient_bytes += bytes;
                say(&mut w, "250 2.1.5 OK")
            }
        } else if upper == "DATA" {
            if !say(&mut w, "354 Go ahead") {
                return;
            }
            let mut data = String::new();
            loop {
                let mut l = String::new();
                match std::io::Read::by_ref(&mut reader).take(MOST_COMMAND).read_line(&mut l) {
                    Ok(n) if n > 0 => {}
                    _ => return,
                }
                if l == ".\r\n" || l == ".\n" {
                    break;
                }
                data.push_str(l.strip_prefix('.').filter(|_| l.starts_with("..")).unwrap_or(&l));
                if data.len() > crate::MOST_LITERAL {
                    let _ = say(&mut w, "552 5.3.4 Message too big");
                    return;
                }
            }
            let sent = Sent { user: user.clone().unwrap_or_default(), from: std::mem::take(&mut from), to: std::mem::take(&mut to), data };
            recipient_bytes = 0;
            if state.lock().unwrap_or_else(|e| e.into_inner()).accept(sent) { say(&mut w, "250 2.0.0 OK queued") } else { say(&mut w, "552 5.2.2 No room for this message") }
        } else if upper == "RSET" || upper == "NOOP" {
            if upper == "RSET" {
                from.clear();
                to.clear();
                recipient_bytes = 0;
            }
            say(&mut w, "250 OK")
        } else if upper == "QUIT" {
            let _ = say(&mut w, "221 2.0.0 Bye");
            return;
        } else {
            say(&mut w, "502 5.5.1 Not known here")
        };
        if !ok {
            return;
        }
    }
}

/// A peer that greets with `greeting` and answers each line it's sent
/// with `answer(line)` (its whole reply, line ends included), for one
/// connection: a test's own server, saying what no real one should.
pub fn scripted(greeting: &str, answer: impl Fn(&str) -> String + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let at = listener.local_addr().expect("its address").to_string();
    let greeting = greeting.to_owned();
    std::thread::spawn(move || {
        let Ok((socket, _)) = listener.accept() else { return };
        let Ok(mut out) = socket.try_clone() else { return };
        if out.write_all(greeting.as_bytes()).is_err() {
            return;
        }
        for line in BufReader::new(socket).lines() {
            let Ok(line) = line else { break };
            if out.write_all(answer(&line).as_bytes()).is_err() {
                break;
            }
        }
    });
    at
}

#[cfg(test)]
mod tests {
    #[test]
    fn gmail_trash_requires_complete_labels_and_restores_only_the_moved_message() {
        use crate::sync::{Act, TrashLabels, act_in};

        let dir = tempfile::Builder::new().prefix("mail-labels-").tempdir().unwrap();
        let store = crate::store::Store::at(dir.path());
        let account = crate::Account { provider: crate::Provider::Gmail, address: "jo@example.org".into() };
        let user = &account.address;
        let imap = super::Server::start(Vec::new());
        imap.account(user, true);
        let label = "Projet \"été\" & café";
        for (name, role) in [("All", "\\All"), ("Bin", "\\Trash"), (label, ""), ("Later", "")] {
            imap.mailbox_of(user, name, role);
        }
        let put = |name: &str, id: &str| imap.put_of(user, name, 1, &format!("Message-ID: <{id}@example.org>\r\n\r\n{id}"), &[]);
        let mut s = crate::Session::open_at(&crate::Server::Plain(imap.address()), &account, crate::Auth::Password(super::PASSWORD.into())).unwrap();
        let mut act = |labels: &TrashLabels, from: &str, uids: Vec<u32>, to: &str| {
            let change = Act::Move { from: from.to_owned(), validity: 1, uids, to: to.to_owned(), copy: false };
            act_in(&mut s, &account, &store, &Act::GmailTrash { change: Box::new(change), labels: labels.clone(), restore: from == "Bin" })
        };
        let count = |name: &str| imap.messages_of(user, name).len();
        let labels = TrashLabels::new(None, Vec::new());
        let first = put("INBOX", "first");
        put(label, "first");
        assert!(act(&labels, "INBOX", vec![first, first + 1], "Bin").is_err());
        assert_eq!((count("INBOX"), count("Bin"), count(label)), (1, 0, 1), "a missing FETCH row must stop the move");
        let bin = act(&labels, "INBOX", vec![first], "Bin").unwrap().moved[0].1;
        assert_eq!(count(label), 0);
        let other = put("Bin", "other");
        assert!(act(&labels, "Bin", vec![other], "INBOX").is_err());
        assert_eq!(count("Bin"), 2, "a different message cannot inherit the saved labels");
        put("Later", "first");
        act(&labels, "Bin", vec![bin], "INBOX").unwrap();
        assert_eq!((count("INBOX"), count("Bin"), count(label), count("Later")), (1, 1, 1, 1));
        assert_eq!(imap.messages_of(user, label)[0].id(), "first@example.org");

        // An archived message may have a complete but empty label list.
        let empty = put("All", "archived");
        let archived = TrashLabels::new(None, Vec::new());
        let bin = act(&archived, "All", vec![empty], "Bin").unwrap().moved[0].1;
        act(&archived, "Bin", vec![bin], "All").unwrap();
        assert_eq!(count("Bin"), 1);

        // The move succeeds and the subsequent label write fails. Report
        // the partial result. A second move would target a different UID.
        let again = labels.fresh();
        let uid = imap.messages_of(user, "INBOX")[0].uid;
        let bin = act(&again, "INBOX", vec![uid], "Bin").unwrap().moved[0].1;
        imap.lock().kept_limit = 0;
        let moved = act(&again, "Bin", vec![bin], "INBOX").unwrap();
        assert_eq!(moved.moved[0].0, bin);
        assert!(moved.unrestored_labels.as_deref().is_some_and(|why| why.contains("[OVERQUOTA]")));
        assert_eq!((count("INBOX"), count("Bin"), count(label)), (1, 1, 0));

        let duplicate = put("INBOX", "first");
        let first = imap.messages_of(user, "INBOX")[0].uid;
        assert!(act(&again.fresh(), "INBOX", vec![first, duplicate], "Bin").is_err());
        assert_eq!((count("INBOX"), count("Bin")), (2, 1), "ambiguous Gmail IDs cannot identify a snapshot");
    }

    #[test]
    fn the_demo_counts_each_delivery_before_accepting_a_message() {
        let account = crate::Account { provider: crate::Provider::Fastmail, address: "kim@example.org".into() };
        let auth = crate::Auth::Password(super::PASSWORD.into());
        let raw = format!("Subject: Notice\r\n\r\n{}\r\n", "a".repeat(4096));
        let imap = super::Server::start(vec![(super::ago(60), raw.clone())]);
        imap.lock().kept_limit = raw.len() + 512;
        let mut s = crate::Session::open_at(&crate::Server::Plain(imap.address()), &account, auth.clone()).unwrap();
        let full = s.append("INBOX", &[], raw.as_bytes());

        let imap = super::Server::start(vec![]);
        let recipient = "jo@example.org";
        imap.account(recipient, true);
        imap.mailbox_of(recipient, "All", "\\All");
        imap.lock().kept_limit = 2 * raw.len() + 512;
        let smtp = super::Smtp::start_with(Some(imap.clone()));
        let server = crate::smtp::Submission::Plain(smtp.address());
        let delivered = crate::smtp::send_at(&server, &account, &auth, &account.address, &[recipient.into()], raw.as_bytes());
        assert!(full.is_err() && delivered.is_err(), "the demo accepted too much mail: {full:?} {delivered:?}");
        assert!(smtp.sent().is_empty() && imap.messages_of(recipient, "INBOX").is_empty() && imap.messages_of(recipient, "All").is_empty());
        imap.lock().kept_limit = 4 * raw.len();
        crate::smtp::send_at(&server, &account, &auth, &account.address, &[recipient.into()], raw.as_bytes()).unwrap();
        assert_eq!((smtp.sent().len(), imap.messages_of(recipient, "INBOX").len(), imap.messages_of(recipient, "All").len()), (1, 1, 1));
    }

    #[test]
    fn gmail_trash_undo_also_keeps_the_message_without_a_message_id() {
        use crate::sync::{Act, TrashLabels, act_in};

        let dir = tempfile::Builder::new().prefix("mail-label-group-").tempdir().unwrap();
        let store = crate::store::Store::at(dir.path());
        let account = crate::Account { provider: crate::Provider::Gmail, address: "jo@example.org".into() };
        let user = &account.address;
        let imap = super::Server::start(Vec::new());
        imap.account(user, true);
        imap.mailbox_of(user, "Bin", "\\Trash");
        let first = imap.put_of(user, "INBOX", 1, "Message-ID: <first@example.org>\r\nSubject: Plans\r\n\r\nFirst", &[]);
        let reply = "References: <first@example.org>\r\nSubject: Re: Plans\r\n\r\nSecond";
        let second = imap.put_of(user, "INBOX", 2, reply, &[]);
        let mut s = crate::Session::open_at(&crate::Server::Plain(imap.address()), &account, crate::Auth::Password(super::PASSWORD.into())).unwrap();
        let labels = TrashLabels::new(None, Vec::new());
        let mut act = |restore, change| {
            act_in(&mut s, &account, &store, &Act::GmailTrash { change: Box::new(change), labels: labels.clone(), restore }).unwrap();
        };
        act(false, Act::Move { from: "INBOX".into(), validity: 1, uids: vec![first, second], to: "Bin".into(), copy: false });
        assert_eq!(imap.messages_of(user, "Bin").len(), 2);
        // The window queued Undo before seeing COPYUID. The second message
        // has only its Gmail ID, so the list of Message-IDs has one entry.
        act(true, Act::MoveIds { from: "Bin".into(), ids: vec!["first@example.org".into()], to: "INBOX".into(), copy: false });
        assert_eq!(imap.messages_of(user, "INBOX").len(), 2, "Undo silently left the second message in Trash");
        assert!(imap.messages_of(user, "INBOX").iter().any(|m| m.raw == reply));
        assert!(imap.messages_of(user, "Bin").is_empty());

        // Redo following a partial UID mapping must not select by an
        // Internet header when the new connection lacks the extension.
        imap.lock().boxes(user).gmail = false;
        let mut again = crate::Session::open_at(&crate::Server::Plain(imap.address()), &account, crate::Auth::Password(super::PASSWORD.into())).unwrap();
        assert!(!again.can("X-GM-EXT-1"));
        let change = Act::MoveIds { from: "INBOX".into(), ids: vec!["first@example.org".into()], to: "Bin".into(), copy: false };
        let redo = Act::GmailTrash { change: Box::new(change), labels: labels.fresh(), restore: false };
        assert!(act_in(&mut again, &account, &store, &redo).is_err(), "Redo lost the identity of the group");
        assert_eq!(imap.messages_of(user, "INBOX").len(), 2);
        assert!(imap.messages_of(user, "Bin").is_empty());
    }

    #[test]
    fn gmail_trash_undo_does_not_recreate_memberships_removed_before_trash() {
        use crate::sync::{Act, TrashLabels, act_in};

        let dir = tempfile::Builder::new().prefix("mail-removed-").tempdir().unwrap();
        let store = crate::store::Store::at(dir.path());
        let account = crate::Account { provider: crate::Provider::Gmail, address: "jo@example.org".into() };
        let user = &account.address;
        let imap = super::Server::start(Vec::new());
        imap.account(user, true);
        for (name, role) in [("All", "\\All"), ("Bin", "\\Trash"), ("Travel", "")] {
            imap.mailbox_of(user, name, role);
        }
        let raw = "Message-ID: <trip@example.org>\r\n\r\nTrip";
        let uid = imap.put_of(user, "INBOX", 1, raw, &[]);
        imap.put_of(user, "Travel", 1, raw, &[]);
        let labels = TrashLabels::new(Some("All".into()), vec![super::gmail_ids(raw).1]);
        let mut s = crate::Session::open_at(&crate::Server::Plain(imap.address()), &account, crate::Auth::Password(super::PASSWORD.into())).unwrap();
        // The window still knows both extra copies. A different client
        // removes them before this account's worker processes Trash.
        for name in ["Travel", "All"] {
            s.open_box(name, false).unwrap();
            s.store_flags(&[1], true, &["\\Deleted"]).unwrap();
            s.expunge(&[1]).unwrap();
        }
        let mut act = |restore, change| {
            act_in(&mut s, &account, &store, &Act::GmailTrash { change: Box::new(change), labels: labels.clone(), restore }).unwrap();
        };
        act(false, Act::Move { from: "INBOX".into(), validity: 1, uids: vec![uid], to: "Bin".into(), copy: false });
        act(true, Act::MoveIds { from: "Bin".into(), ids: vec!["trip@example.org".into()], to: "INBOX".into(), copy: false });
        for name in ["Travel", "All"] {
            act(true, Act::MoveIds { from: "INBOX".into(), ids: vec!["trip@example.org".into()], to: name.into(), copy: true });
            assert!(imap.messages_of(user, name).is_empty(), "Undo restored a stale {name} copy");
        }
        assert_eq!(imap.messages_of(user, "INBOX")[0].id(), "trip@example.org");
    }

    #[test]
    fn without_gmail_extensions_trash_undo_still_uses_the_known_copies() {
        use crate::sync::{Act, TrashLabels, act_in};

        let dir = tempfile::Builder::new().prefix("mail-cached-").tempdir().unwrap();
        let store = crate::store::Store::at(dir.path());
        let account = crate::Account { provider: crate::Provider::Gmail, address: "jo@example.org".into() };
        let user = &account.address;
        let imap = super::Server::start(Vec::new());
        imap.account(user, false);
        imap.mailbox_of(user, "Bin", "\\Trash");
        imap.mailbox_of(user, "Travel", "");
        let first = imap.put_of(user, "INBOX", 1, "Message-ID: <first@example.org>\r\n\r\nBody", &[]);
        let mut s = crate::Session::open_at(&crate::Server::Plain(imap.address()), &account, crate::Auth::Password(super::PASSWORD.into())).unwrap();
        let labels = TrashLabels::new(None, Vec::new());
        let mut act = |restore, change| {
            act_in(&mut s, &account, &store, &Act::GmailTrash { change: Box::new(change), labels: labels.clone(), restore }).unwrap();
        };
        act(false, Act::Move { from: "INBOX".into(), validity: 1, uids: vec![first], to: "Bin".into(), copy: false });
        act(true, Act::MoveIds { from: "Bin".into(), ids: vec!["first@example.org".into()], to: "INBOX".into(), copy: false });
        act(true, Act::MoveIds { from: "INBOX".into(), ids: vec!["first@example.org".into()], to: "Travel".into(), copy: true });
        assert_eq!(imap.messages_of(user, "Travel")[0].id(), "first@example.org");
        assert_eq!(imap.messages_of(user, "INBOX")[0].id(), "first@example.org");
        assert!(imap.messages_of(user, "Bin").is_empty());
        assert!(!imap.said().iter().any(|line| line.contains("X-GM-")));
    }

    #[test]
    fn dates_and_sets() {
        assert_eq!(super::internal_date(1_794_923_102), "17-Nov-2026 13:45:02 +0000");
        assert_eq!(super::set("2:4", 9), [2, 3, 4]);
        assert_eq!(super::set("5:*", 7), [5, 6, 7]);
        assert_eq!(super::set("1,3", 3), [1, 3]);
        assert_eq!(super::set("8:*", 7), [7]);
        assert_eq!(super::set("1:*", 0), [] as [u32; 0]);
        assert_eq!(super::uid_set("4:*", &[2, 5, 9]), [5, 9]);
        assert_eq!(super::uid_set("12:*", &[2, 5, 9]), [9], "past the last: the last");
        assert_eq!(super::uid_set("1,5", &[2, 5, 9]), [5]);
    }

    #[test]
    fn fetch_sections_and_header_fields() {
        let specs = super::parse_body_specs("(UID FLAGS BODY.PEEK[HEADER.FIELDS (FROM SUBJECT)] BODY.PEEK[TEXT]<0.12288> X-GM-THRID)");
        assert_eq!(specs, [super::BodySpec { peek: true, section: "HEADER.FIELDS (FROM SUBJECT)", range: None }, super::BodySpec { peek: true, section: "TEXT", range: Some((0, 12288)) },]);
        let raw = concat!(
            "Received: from relay.example\r\n",
            "\tby mx.example with ESMTPS\r\n",
            "DKIM-Signature: v=1; a=rsa-sha256;\r\n",
            " b=abcdef\r\n",
            "From: \"Ada\" <ada@example.com>\r\n",
            "Subject: Hello\r\n",
            " World\r\n",
            "Reply-To: <reply@example.com>\r\n",
            "\r\n",
            "First line.\r\nSecond line.\r\n",
        );
        let filtered = super::body_section(raw.as_bytes(), "HEADER.FIELDS (FROM SUBJECT)");
        assert_eq!(String::from_utf8(filtered).unwrap(), "From: \"Ada\" <ada@example.com>\r\nSubject: Hello\r\n World\r\n\r\n");
        let text = super::body_section(raw.as_bytes(), "TEXT");
        assert_eq!(text, b"First line.\r\nSecond line.\r\n");
        let header = super::body_section(raw.as_bytes(), "HEADER");
        assert!(header.ends_with(b"\r\n\r\n"));
        assert!(!header.ends_with(b"First line.\r\nSecond line.\r\n"));
        assert_eq!(super::body_section(raw.as_bytes(), ""), raw.as_bytes());
        assert_eq!(super::body_section(b"From: a@b\n\nLF body\n", "TEXT"), b"LF body\n");
        assert_eq!(super::body_section(b"From: a@b\r\n", "TEXT"), b"");
    }

    #[test]
    fn a_partial_character_does_not_swallow_the_next_literal_or_command() {
        let imap = super::Server::start(vec![(super::ago(60), "Subject: Test\r\n\r\né!\r\n".into())]);
        let account = crate::Account { provider: crate::Provider::Fastmail, address: "kim@example.org".into() };
        let mut s = crate::Session::open_at(&crate::Server::Plain(imap.address()), &account, crate::Auth::Password(super::PASSWORD.into())).unwrap();
        s.open_box("INBOX", false).unwrap();
        let rows = s.command("UID FETCH 1 (UID BODY.PEEK[TEXT]<0.1> BODY.PEEK[HEADER.FIELDS (SUBJECT)])").unwrap();
        assert_eq!(rows[0].literals, [vec![0xc3], b"Subject: Test\r\n\r\n".to_vec()]);
        assert!(s.flags_between(1, 1).unwrap()[0].1.is_empty());
        s.command("UID FETCH 1 (BODY.PEEK[TEXT]<0.1> BODY[HEADER])").unwrap();
        assert_eq!(s.flags_between(1, 1).unwrap()[0].1, ["\\Seen"]);
    }
}
