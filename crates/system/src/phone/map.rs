//! The Message Access Profile (MAP 1.4), the client's side: what a phone
//! has in its inbox ([`Mas::listing`]), one message whole
//! ([`Mas::message`]), one sent ([`Mas::send`]), one marked read, and
//! being told of each as it comes: the client asks
//! ([`Mas::notify`]) and the phone then connects back to a server of the
//! client's own, the Message Notification Server, and sends it events
//! ([`Event`], read with [`event`]). Messages travel as bMessages
//! ([`BMessage`]). Written from the specification, and from what an
//! iPhone was seen to do (BlueFerry's protocol notes): an SMS and an
//! iMessage both come as `SMS_GSM`; a listing has the text in `subject`;
//! the sent folder is empty; a message is sent with an empty originator,
//! a recipient's `TEL` or `EMAIL`, and `TYPE:SMS_GSM` whichever way the
//! phone then sends it.

use std::io::{Read, Write};

use super::obex::{self, Client, Headers, Params, id};

/// The Message Access Server's OBEX target, and the Notification
/// Server's.
pub const MAS: [u8; 16] = [0xbb, 0x58, 0x2b, 0x40, 0x42, 0x0c, 0x11, 0xdb, 0xb0, 0xde, 0x08, 0x00, 0x20, 0x0c, 0x9a, 0x66];
pub const MNS: [u8; 16] = [0xbb, 0x58, 0x2b, 0x41, 0x42, 0x0c, 0x11, 0xdb, 0xb0, 0xde, 0x08, 0x00, 0x20, 0x0c, 0x9a, 0x66];

/// Their Bluetooth service classes (what a profile is asked of BlueZ by).
pub const MAS_UUID: &str = "00001132-0000-1000-8000-00805f9b34fb";
pub const MNS_UUID: &str = "00001133-0000-1000-8000-00805f9b34fb";

pub mod kind {
    pub const LISTING: &str = "x-bt/MAP-msg-listing";
    pub const MESSAGE: &str = "x-bt/message";
    pub const NOTIFY: &str = "x-bt/MAP-NotificationRegistration";
    pub const STATUS: &str = "x-bt/messageStatus";
    pub const EVENT: &str = "x-bt/MAP-event-report";
}

/// Application parameters' tags (MAP 1.4, 6.3.1).
pub mod tag {
    pub const MAX_LIST_COUNT: u8 = 0x01;
    pub const ATTACHMENT: u8 = 0x0A;
    pub const TRANSPARENT: u8 = 0x0B;
    pub const RETRY: u8 = 0x0C;
    pub const NOTIFICATION_STATUS: u8 = 0x0E;
    pub const MAS_INSTANCE: u8 = 0x0F;
    pub const SUBJECT_LENGTH: u8 = 0x13;
    pub const CHARSET: u8 = 0x14;
    pub const STATUS_INDICATOR: u8 = 0x17;
    pub const STATUS_VALUE: u8 = 0x18;
    pub const DATABASE_IDENTIFIER: u8 = 0x1A;
}

/// A message as a listing has it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Listed {
    /// The phone's handle for it (hexadecimal digits).
    pub handle: String,
    /// The conversation, when this message server identifies it.
    pub conversation_id: Option<[u8; 16]>,
    /// Its first words (on an iPhone, the text itself).
    pub subject: String,
    /// An MMS subject can be separate from the body and its recipients.
    pub mms: bool,
    /// When, as the phone says it: `YYYYMMDDTHHMMSS`, with `Z` or an
    /// offset when it knows the zone (an iPhone often doesn't say).
    pub datetime: String,
    pub sender_name: String,
    /// A telephone number or an address.
    pub sender: String,
    /// Who an outgoing (`sent` / `outbox`) message was sent to.
    pub recipient_name: String,
    /// A recipient telephone number or address (or `;`-separated list).
    pub recipient: String,
    pub read: bool,
    pub sent: bool,
}

// MAP escapes a semicolon in an address or name with a backslash.
// Keep blank positions until addresses have been paired with names.
fn party_field(value: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut part = String::new();
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ';' => {
                parts.push(part.trim().to_owned());
                part.clear();
            }
            '\\' if matches!(chars.peek(), Some(';' | '\\')) => part.push(chars.next().unwrap()),
            _ => part.push(c),
        }
    }
    parts.push(part.trim().to_owned());
    parts
}

impl Listed {
    /// Even a short subject can accompany an abbreviated group
    /// envelope. A conversation ID alone supplies no addresses.
    pub fn may_have_more_recipients(&self) -> bool {
        self.mms || self.conversation_id.is_some()
    }

    /// Each recipient's address and optional name, in listing order.
    /// A shorter list of names doesn't say whose names were omitted.
    pub fn recipients(&self) -> Vec<(String, String)> {
        let addresses = party_field(&self.recipient);
        let names = party_field(&self.recipient_name);
        let paired = addresses.len() == names.len();
        addresses.into_iter().enumerate().filter(|(_, address)| !address.is_empty()).map(|(i, address)| (address, if paired { names[i].clone() } else { String::new() })).collect()
    }
}

/// Whether a MAP folder path (`"TELECOM/MSG/SENT"`, `"sent"`, `"outbox"`, …)
/// names an outgoing folder.
pub fn folder_is_sent(folder: &str) -> bool {
    let f = folder.trim().trim_end_matches('/').to_ascii_lowercase();
    matches!(f.as_str(), "sent" | "outbox") || f.ends_with("/sent") || f.ends_with("/outbox")
}

/// A handle is the phone's word for a message: up to 16 hexadecimal
/// digits. Anything else isn't one (and is never sent back as one).
pub fn is_handle(h: &str) -> bool {
    (1..=16).contains(&h.len()) && h.bytes().all(|b| b.is_ascii_hexdigit())
}

fn attributes(e: &quick_xml::events::BytesStart) -> Vec<(String, String)> {
    e.attributes()
        .flatten()
        .map(|a| {
            let key = a.key.local_name();
            let key: &str = key.as_ref();
            (key.to_ascii_lowercase(), a.normalized_value(quick_xml::XmlVersion::Implicit1_0).map(|v| v.into_owned()).unwrap_or_default())
        })
        .collect()
}

/// The elements called `name` in `xml`, each as its attributes. What
/// isn't XML reads as far as it is.
fn elements(xml: &[u8], name: &str) -> Vec<Vec<(String, String)>> {
    use quick_xml::events::Event as X;
    let text = String::from_utf8_lossy(xml);
    let mut reader = quick_xml::Reader::from_str(&text);
    let mut out = Vec::new();
    loop {
        match reader.read_event() {
            Ok(X::Start(e) | X::Empty(e)) => {
                let local = e.local_name();
                let local: &str = local.as_ref();
                if local.eq_ignore_ascii_case(name) {
                    out.push(attributes(&e));
                }
            }
            Ok(X::Eof) | Err(_) => return out,
            _ => {}
        }
    }
}

/// A listing's messages, the newest first as the phone gives them.
pub fn listing(xml: &[u8]) -> Vec<Listed> {
    elements(xml, "msg")
        .into_iter()
        .map(|a| {
            let get = |k: &str| a.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap_or_default();
            Listed {
                handle: get("handle"),
                conversation_id: {
                    let id = get("conversation_id");
                    if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) { u128::from_str_radix(&id, 16).ok().map(u128::to_be_bytes) } else { None }
                },
                subject: get("subject"),
                mms: get("type").eq_ignore_ascii_case("MMS"),
                datetime: get("datetime"),
                sender_name: get("sender_name"),
                sender: get("sender_addressing"),
                recipient_name: get("recipient_name"),
                recipient: get("recipient_addressing"),
                read: get("read") == "yes",
                sent: get("sent") == "yes",
            }
        })
        .filter(|m| is_handle(&m.handle))
        .collect()
}

/// What the phone tells its client's Notification Server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A message came (its handle, to fetch it by).
    New { handle: String, folder: String },
    /// One was read, deleted or moved on the phone; one sent got through
    /// or didn't; the phone's memory filled: `kind` is the phone's word
    /// ("ReadStatusChanged", "MessageDeleted", "SendingSuccess", "MessageShift", …).
    Other { kind: String, handle: String, folder: String },
}

/// The events in a report (one, as phones send them).
pub fn event(xml: &[u8]) -> Vec<Event> {
    elements(xml, "event")
        .into_iter()
        .filter_map(|a| {
            let get = |k: &str| a.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap_or_default();
            let (kind, handle, folder) = (get("type"), get("handle"), get("folder"));
            match kind.as_str() {
                "NewMessage" if is_handle(&handle) => Some(Event::New { handle, folder }),
                // (A new message with no handle to fetch it by is nothing.)
                "NewMessage" | "" => None,
                _ => Some(Event::Other { kind, handle, folder }),
            }
        })
        .collect()
}

/// A message whole, as it travels.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BMessage {
    pub read: bool,
    /// "SMS_GSM", "MMS", "EMAIL", ….
    pub kind: String,
    pub folder: String,
    /// Who sent it: a name, and a telephone number or an address.
    pub from_name: String,
    pub from: String,
    /// Who it's to (their numbers or addresses, and optional names from vCards).
    pub to: Vec<String>,
    pub to_names: Vec<String>,
    pub text: String,
}

/// A vCard's name, and its telephone number or its address.
fn vcard_who(lines: &[&str]) -> (String, String) {
    let (mut name, mut full, mut tel, mut email) = (String::new(), String::new(), String::new(), String::new());
    for line in lines {
        let Some((key, value)) = line.split_once(':') else { continue };
        // A vCard can group a number with its label, as in item1.TEL.
        let key = key.split(';').next().unwrap_or_default();
        let field = match key.split_once('.') {
            Some((group, field)) if !group.is_empty() && group.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') => field,
            _ => key,
        };
        let value = value.trim();
        match field.to_ascii_uppercase().as_str() {
            "FN" => full = value.to_owned(),
            // (Family;Given;…: as it reads.)
            "N" => name = value.split(';').filter(|p| !p.is_empty()).rev().collect::<Vec<_>>().join(" "),
            "TEL" if tel.is_empty() => tel = value.to_owned(),
            "EMAIL" if email.is_empty() => email = value.to_owned(),
            _ => {}
        }
    }
    (if full.is_empty() { name } else { full }, if tel.is_empty() { email } else { tel })
}

impl BMessage {
    /// Read one. `None`: not a bMessage.
    pub fn parse(bytes: &[u8]) -> Option<BMessage> {
        let text = String::from_utf8_lossy(bytes);
        let text = text.as_ref();
        text.trim_start().get(..10).filter(|s| s.eq_ignore_ascii_case("BEGIN:BMSG"))?;
        // The message's own text first: it is what its length says, or,
        // where that is wrong, up to the last END:MSG.
        let body_at = text.find("BEGIN:MSG")?;
        let after = &text[body_at + "BEGIN:MSG".len()..];
        let after = after.strip_prefix("\r\n").or_else(|| after.strip_prefix('\n')).unwrap_or(after);
        let end = after.rfind("END:MSG")?;
        let mut body = &after[..end];
        body = body.strip_suffix("\r\n").or_else(|| body.strip_suffix('\n')).unwrap_or(body);
        // (A line of the text that would read as the end is escaped.)
        let body = body.replace("/END\\:MSG", "END:MSG").replace("\r\n", "\n");

        let mut m = BMessage { text: body, ..Default::default() };
        let head = &text[..body_at];
        let lines: Vec<&str> = head.lines().map(str::trim).collect();
        let (mut depth, mut card): (usize, Vec<&str>) = (0, Vec::new());
        let mut in_envelope = false;
        for line in &lines {
            let upper = line.to_ascii_uppercase();
            match upper.as_str() {
                "BEGIN:BENV" => in_envelope = true,
                "BEGIN:VCARD" => {
                    depth += 1;
                    card.clear();
                }
                "END:VCARD" => {
                    depth = depth.saturating_sub(1);
                    let (name, who) = vcard_who(&card);
                    if in_envelope {
                        if !who.is_empty() {
                            m.to.push(who);
                            m.to_names.push(name);
                        }
                    } else {
                        (m.from_name, m.from) = (name, who);
                    }
                }
                _ if depth > 0 => card.push(line),
                _ => {
                    if let Some(v) = upper.strip_prefix("STATUS:") {
                        m.read = v == "READ";
                    } else if let Some(v) = upper.strip_prefix("TYPE:") {
                        m.kind = v.to_owned();
                    } else if let Some(v) = line.get(7..).filter(|_| upper.starts_with("FOLDER:")) {
                        m.folder = v.to_owned();
                    }
                }
            }
        }
        Some(m)
    }

    /// A message to send to `to` (telephone numbers or addresses), as an
    /// iPhone takes it. `None` if a recipient isn't one: a recipient is
    /// structure in a bMessage, and what would break out of its line (a
    /// line end, a vCard's own separators) is refused, never escaped.
    pub fn outgoing(to: &[&str], text: &str) -> Option<Vec<u8>> {
        if to.is_empty() || text.is_empty() {
            return None;
        }
        let mut cards = String::new();
        for who in to {
            let who = who.trim();
            let email = who.contains('@');
            let fine = if email {
                who.len() <= 254 && who.bytes().all(|b| b.is_ascii_alphanumeric() || b"@._+-".contains(&b)) && who.split('@').count() == 2 && !who.starts_with('@') && !who.ends_with('@')
            } else {
                (3..=20).contains(&who.len()) && who.bytes().enumerate().all(|(i, b)| b.is_ascii_digit() || (i == 0 && b == b'+')) && who.bytes().any(|b| b.is_ascii_digit())
            };
            if !fine {
                return None;
            }
            cards += &format!("BEGIN:VCARD\r\nVERSION:2.1\r\n{}:{who}\r\nEND:VCARD\r\n", if email { "EMAIL" } else { "TEL" });
        }
        // The text, its line ends as the format has them, and a line
        // that would read as its end escaped.
        let body: String = text.replace("\r\n", "\n").split('\n').map(|l| if l.trim_end().eq_ignore_ascii_case("END:MSG") { "/END\\:MSG" } else { l }).collect::<Vec<_>>().join("\r\n");
        let msg = format!("BEGIN:MSG\r\n{body}\r\nEND:MSG\r\n");
        Some(
            format!(
                "BEGIN:BMSG\r\nVERSION:1.0\r\nSTATUS:READ\r\nTYPE:SMS_GSM\r\nFOLDER:telecom/msg/outbox\r\nBEGIN:VCARD\r\nVERSION:2.1\r\nN:\r\nEND:VCARD\r\nBEGIN:BENV\r\n{cards}BEGIN:BBODY\r\nCHARSET:UTF-8\r\nLENGTH:{}\r\n{msg}END:BBODY\r\nEND:BENV\r\nEND:BMSG\r\n",
                msg.len()
            )
            .into_bytes(),
        )
    }
}

/// A session with the phone's Message Access Server, in its messages'
/// folder.
pub struct Mas<L: Read + Write> {
    obex: Client<L>,
    database: Option<[u8; 16]>,
}

impl<L: Read + Write> Mas<L> {
    /// Open it on `link` (a channel to the phone's MAS). Refused
    /// (`obex::Error::Refused(FORBIDDEN)`): the phone's owner hasn't
    /// turned on Show Notifications for this computer yet.
    pub fn open(link: L) -> obex::Result<Mas<L>> {
        let mut obex = Client::connect(link, &MAS)?;
        obex.set_path(None)?;
        obex.set_path(Some("telecom"))?;
        obex.set_path(Some("msg"))?;
        Ok(Mas { obex, database: None })
    }

    /// The nonzero identifier the phone supplied for these handles.
    /// MAP 1.4.3 §3.1.14 encodes it as up to 32 hexadecimal digits.
    pub fn database(&self) -> Option<[u8; 16]> {
        self.database
    }

    /// The newest `most` messages of `folder` ("inbox").
    pub fn listing(&mut self, folder: &str, most: u16) -> obex::Result<Vec<Listed>> {
        let params = Params::new().two(tag::MAX_LIST_COUNT, most).byte(tag::SUBJECT_LENGTH, 255);
        let (body, headers) = self.obex.get(kind::LISTING, Some(folder), &params)?;
        if let Some(bytes) = headers.get_bytes(id::APP_PARAMS) {
            let params = Params::decode(bytes);
            let mut ids = params.0.iter().filter(|(key, _)| *key == tag::DATABASE_IDENTIFIER);
            if let Some((_, raw)) = ids.next()
                && ids.next().is_none()
                && (1..=32).contains(&raw.len())
                && raw.iter().all(u8::is_ascii_hexdigit)
                && let Ok(text) = std::str::from_utf8(raw)
                && let Ok(value) = u128::from_str_radix(text, 16)
                && value != 0
            {
                let id = value.to_be_bytes();
                if self.database.is_some_and(|old| old != id) {
                    // Reopen instead of mixing the inbox and sent folders
                    // from either side of a change.
                    return Err(obex::Error::Malformed("the phone changed its message database"));
                }
                self.database = Some(id);
            }
        }
        Ok(listing(&body))
    }

    /// One message, whole.
    pub fn message(&mut self, handle: &str) -> obex::Result<BMessage> {
        self.read_message(handle, false)
    }

    /// An empty envelope leaves the subject and addressing from
    /// the listing available. It supplies no new reply address.
    pub fn listed_message(&mut self, row: &Listed) -> obex::Result<BMessage> {
        self.read_message(&row.handle, row.may_have_more_recipients())
    }

    fn read_message(&mut self, handle: &str, allow_empty: bool) -> obex::Result<BMessage> {
        if !is_handle(handle) {
            return Err(obex::Error::Malformed("a handle that isn't one"));
        }
        // (No attachments; its text as UTF-8.)
        let params = Params::new().byte(tag::ATTACHMENT, 0).byte(tag::CHARSET, 1);
        let (body, _) = self.obex.get(kind::MESSAGE, Some(handle), &params)?;
        if allow_empty && body.is_empty() {
            return Ok(BMessage::default());
        }
        BMessage::parse(&body).ok_or(obex::Error::Malformed("a message that isn't a bMessage"))
    }

    /// Ask to be told of messages as they come (the phone then connects
    /// to this computer's Notification Server), or to stop being.
    pub fn notify(&mut self, on: bool) -> obex::Result<()> {
        let params = Params::new().byte(tag::NOTIFICATION_STATUS, u8::from(on));
        // (A body there must be: a filler byte, as the profile has it.)
        self.obex.put(kind::NOTIFY, None, &params, &[0x30]).map(|_| ())
    }

    /// Mark a message read (on the phone too).
    pub fn mark_read(&mut self, handle: &str) -> obex::Result<()> {
        if !is_handle(handle) {
            return Err(obex::Error::Malformed("a handle that isn't one"));
        }
        let params = Params::new().byte(tag::STATUS_INDICATOR, 0).byte(tag::STATUS_VALUE, 1);
        self.obex.put(kind::STATUS, Some(handle), &params, &[0x30]).map(|_| ())
    }

    /// Send a message (made with [`BMessage::outgoing`]); the phone's
    /// handle for it, if it says.
    pub fn send(&mut self, bmessage: &[u8]) -> obex::Result<Option<String>> {
        // (Kept in the phone's sent folder; tried again by it; UTF-8.)
        let params = Params::new().byte(tag::TRANSPARENT, 0).byte(tag::RETRY, 1).byte(tag::CHARSET, 1);
        let answer = self.obex.put(kind::MESSAGE, Some("outbox"), &params, bmessage)?;
        Ok(answer.get_text(id::NAME).filter(|h| is_handle(h)).map(str::to_owned))
    }

    pub fn close(self) -> L {
        self.obex.disconnect()
    }

    pub fn link(&self) -> &L {
        self.obex.link()
    }
}

/// Serve one session of this computer's Notification Server on `link`
/// (a channel the phone opened): `told` hears each event as it comes.
/// Returns when the phone ends the session or the link goes.
pub fn serve_notifications<L: Read + Write>(link: L, mut told: impl FnMut(Event)) -> obex::Result<()> {
    use super::obex::{Asked, Server, code};
    let mut server = Server::new(link);
    loop {
        match server.next()? {
            Asked::Connect { target } if target.as_deref() == Some(&MNS[..]) => server.accept(Some(&MNS), 1)?,
            Asked::Connect { .. } => server.refuse(code::SERVICE_UNAVAILABLE)?,
            Asked::Put { headers, body } if headers.kind().as_deref() == Some(&kind::EVENT.to_ascii_lowercase()[..]) => {
                server.done(&Headers::new())?;
                for e in event(&body) {
                    told(e);
                }
            }
            Asked::Put { .. } | Asked::SetPath { .. } => server.refuse(code::BAD_REQUEST)?,
            Asked::Get { .. } => server.refuse(code::NOT_IMPLEMENTED)?,
            Asked::Disconnect => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listing_and_an_event_as_the_specification_writes_them() {
        // (MAP 1.4, 3.1.6.2's example, shortened; and one that isn't a
        // message at all.)
        let xml = br#"<MAP-msg-listing version = "1.0">
            <msg handle = "20000100001" subject = "Hello &amp; welcome" datetime = "20100804T125700" sender_name = "Jamie" sender_addressing = "+1-987-6543210" recipient_addressing = "+1-0123-456789" type = "SMS_GSM" size = "256" attachment_size = "0" priority = "no" read = "yes" sent = "no" protected = "no"/>
            <msg handle = "20000100002" subject = "Your Acme code is 482913" datetime = "20261116T221500-0800" sender_addressing = "22395" type = "SMS_GSM" read = "no"/>
            <msg handle = "../../etc" subject = "not a handle"/>
        </MAP-msg-listing>"#;
        let l = listing(xml);
        assert_eq!(l.len(), 2);
        assert_eq!(
            (l[0].handle.as_str(), l[0].subject.as_str(), l[0].sender_name.as_str(), l[0].sender.as_str(), l[0].recipient.as_str(), l[0].read),
            ("20000100001", "Hello & welcome", "Jamie", "+1-987-6543210", "+1-0123-456789", true)
        );
        assert_eq!((l[1].subject.as_str(), l[1].datetime.as_str(), l[1].read, l[1].sent), ("Your Acme code is 482913", "20261116T221500-0800", false, false));
        assert_eq!(listing(b"<MAP-msg-listing version=\"1.0\"/>"), []);
        assert_eq!(listing(b"not xml <msg"), []);

        let chats = listing(
            br#"<MAP-msg-listing version="1.1">
            <msg handle="EA" type="IM" conversation_id="0000000000000000000000000000Ff09"
                 recipient_addressing="im:one\;two; ;+12025550111" recipient_name="One\; Two;;Maple"/>
            <msg handle="EB" type="MMS" conversation_id="FF09" recipient_addressing="+12025550112;+12025550111" recipient_name="Maple"/>
            <msg handle="EC" conversation_id="0000000000000000000000000000000G" recipient_addressing="im:one\;two"/>
        </MAP-msg-listing>"#,
        );
        assert_eq!(chats[0].conversation_id, Some(0xff09_u128.to_be_bytes()));
        assert_eq!(chats[0].recipients(), [("im:one;two".to_owned(), "One; Two".to_owned()), ("+12025550111".to_owned(), "Maple".to_owned())]);
        assert_eq!(chats[1].conversation_id, None);
        assert!(chats[1].recipients().iter().all(|(_, name)| name.is_empty()));
        assert_eq!(chats[2].conversation_id, None);
        assert_eq!(chats[2].recipients(), [("im:one;two".to_owned(), String::new())]);

        let report = br#"<MAP-event-report version = "1.0"><event type = "NewMessage" handle = "12345678" folder = "TELECOM/MSG/INBOX" old_folder = "" msg_type = "SMS_GSM" /></MAP-event-report>"#;
        assert_eq!(event(report), [Event::New { handle: "12345678".into(), folder: "TELECOM/MSG/INBOX".into() }]);
        let read = br#"<MAP-event-report version="1.1"><event type="ReadStatusChanged" handle="12345678" folder="TELECOM/MSG/INBOX" read_status="yes"/></MAP-event-report>"#;
        assert_eq!(event(read), [Event::Other { kind: "ReadStatusChanged".into(), handle: "12345678".into(), folder: "TELECOM/MSG/INBOX".into() }]);
        assert_eq!(event(br#"<MAP-event-report><event type="NewMessage" handle="x y"/></MAP-event-report>"#), []);
        assert!(folder_is_sent("TELECOM/MSG/SENT") && folder_is_sent("telecom/msg/outbox") && folder_is_sent("sent"));
        assert!(!folder_is_sent("TELECOM/MSG/INBOX") && !folder_is_sent(""));
    }

    #[test]
    fn grouped_vcard_properties_keep_the_sender_and_each_recipient() {
        let message = concat!(
            "BEGIN:BMSG\r\nVERSION:1.0\r\nSTATUS:UNREAD\r\nTYPE:MMS\r\nFOLDER:telecom/msg/inbox\r\n",
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Maple\r\nitem1.tel;TYPE=CELL:+12025550111\r\nEND:VCARD\r\n",
            "BEGIN:BENV\r\nBEGIN:VCARD\r\nVERSION:3.0\r\nFN:Aster\r\nTEL:+12025550113\r\nEND:VCARD\r\n",
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Cedar\r\nitem1.TEL;TYPE=CELL:+12025550112\r\nitem1.X-ABLabel:Mobile\r\nEND:VCARD\r\n",
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Elm\r\nitem2.EMAIL;TYPE=INTERNET:elm@example.org\r\nEND:VCARD\r\n",
            "BEGIN:BBODY\r\nCHARSET:UTF-8\r\nLENGTH:34\r\nBEGIN:MSG\r\nAt the river\r\nEND:MSG\r\nEND:BBODY\r\nEND:BENV\r\nEND:BMSG\r\n",
        );
        let parsed = BMessage::parse(message.as_bytes()).unwrap();
        assert_eq!((parsed.from_name.as_str(), parsed.from.as_str()), ("Maple", "+12025550111"));
        assert_eq!(parsed.to, ["+12025550113", "+12025550112", "elm@example.org"]);
        assert_eq!(parsed.to_names, ["Aster", "Cedar", "Elm"]);
    }

    #[test]
    fn a_message_read_and_one_made() {
        // (MAP 1.4, 3.1.3's example, as an SMS.)
        let b = "BEGIN:BMSG\r\nVERSION:1.0\r\nSTATUS:UNREAD\r\nTYPE:SMS_GSM\r\nFOLDER:TELECOM/MSG/INBOX\r\nBEGIN:VCARD\r\nVERSION:2.1\r\nN:Kovac;Mira\r\nTEL:+15550142\r\nEND:VCARD\r\nBEGIN:BENV\r\nBEGIN:VCARD\r\nVERSION:2.1\r\nN:\r\nTEL:+15550100\r\nEND:VCARD\r\nBEGIN:BBODY\r\nCHARSET:UTF-8\r\nLENGTH:57\r\nBEGIN:MSG\r\nAre you still coming?\r\nBring the seedlings \u{1F331}\r\nEND:MSG\r\nEND:BBODY\r\nEND:BENV\r\nEND:BMSG\r\n";
        let m = BMessage::parse(b.as_bytes()).unwrap();
        assert_eq!((m.read, m.kind.as_str(), m.folder.as_str()), (false, "SMS_GSM", "TELECOM/MSG/INBOX"));
        assert_eq!((m.from_name.as_str(), m.from.as_str(), m.to.as_slice()), ("Mira Kovac", "+15550142", &["+15550100".to_owned()][..]));
        assert_eq!(m.text, "Are you still coming?\nBring the seedlings \u{1F331}");
        // From an address (an iMessage from an Apple ID), and its name in FN.
        let b = "BEGIN:BMSG\nVERSION:1.0\nSTATUS:READ\nTYPE:SMS_GSM\nFOLDER:telecom/msg/inbox\nBEGIN:VCARD\nVERSION:3.0\nFN:Tomas Lind\nN:Lind;Tomas\nEMAIL;TYPE=INTERNET:tomas@example.org\nEND:VCARD\nBEGIN:BENV\nBEGIN:BBODY\nLENGTH:9\nBEGIN:MSG\nok\nEND:MSG\nEND:BBODY\nEND:BENV\nEND:BMSG\n";
        let m = BMessage::parse(b.as_bytes()).unwrap();
        assert_eq!((m.read, m.from_name.as_str(), m.from.as_str(), m.text.as_str()), (true, "Tomas Lind", "tomas@example.org", "ok"));
        assert_eq!(BMessage::parse(b"hello"), None);
        assert_eq!(BMessage::parse(b"BEGIN:BMSG\r\nVERSION:1.0\r\n"), None);

        // One made reads back as it was meant, its length exact.
        let out = BMessage::outgoing(&["+15550142", "tomas@example.org"], "See you at ten.\nEND:MSG\nReally.").unwrap();
        let text = String::from_utf8(out.clone()).unwrap();
        assert!(text.contains("TYPE:SMS_GSM\r\n") && text.contains("BEGIN:VCARD\r\nVERSION:2.1\r\nN:\r\nEND:VCARD\r\nBEGIN:BENV\r\n"));
        assert!(text.contains("TEL:+15550142\r\n") && text.contains("EMAIL:tomas@example.org\r\n"));
        let said: usize = text.split("LENGTH:").nth(1).unwrap().lines().next().unwrap().parse().unwrap();
        let (from, to) = (text.find("BEGIN:MSG").unwrap(), text.rfind("END:MSG\r\n").unwrap() + 9);
        assert_eq!(said, to - from);
        let back = BMessage::parse(&out).unwrap();
        assert_eq!((back.text.as_str(), back.to.len(), back.from.as_str()), ("See you at ten.\nEND:MSG\nReally.", 2, ""));
        // A recipient is structure: what would break out of it is refused.
        for bad in ["+1555\r\nTEL:+1666", "mira\r\n@example.org", "a@b@c", "@example.org", "12", "+", "tel:+15550142", "+1555;0142", ""] {
            assert_eq!(BMessage::outgoing(&[bad], "hi"), None, "{bad:?}");
        }
        assert_eq!(BMessage::outgoing(&[], "hi"), None);
        assert_eq!(BMessage::outgoing(&["+15550142"], ""), None);
    }

    #[test]
    fn handles_are_hexadecimal_and_nothing_else() {
        assert!(is_handle("20000100001") && is_handle("00A1B2c3"));
        for bad in ["", "12345678901234567", "../x", "12 34", "outbox", "１２３"] {
            assert!(!is_handle(bad), "{bad:?}");
        }
    }
}
