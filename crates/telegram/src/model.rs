//! Telegram's chats and messages as plain data: what the app draws, the
//! demo account makes and the disk cache keeps. Nothing here talks to
//! Telegram; `net` makes these from grammers' types.

use serde::{Deserialize, Serialize};

/// A chat, by the Bot API's dialog id: users positive, basic groups
/// negative, channels and supergroups -100… (unique across kinds).
pub type ChatId = i64;
/// A message, within its chat.
pub type MsgId = i32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ChatKind {
    #[default]
    User,
    Bot,
    /// Saved Messages: the account's own chat.
    Saved,
    Group,
    /// A broadcast channel.
    Channel,
    /// A supergroup whose messages are in topics.
    Forum,
}

impl ChatKind {
    /// Messages in it show who sent them.
    pub fn many(self) -> bool {
        matches!(self, ChatKind::Group | ChatKind::Forum)
    }
}

/// One row of the chat list.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Chat {
    pub id: ChatId,
    pub kind: ChatKind,
    pub title: String,
    pub username: Option<String>,
    /// The picture's id (a key for its file) when it has one.
    pub photo: Option<i64>,
    pub unread: u32,
    /// Unread messages that mention us.
    pub mentions: u32,
    /// Marked unread by hand.
    pub marked: bool,
    pub pinned: bool,
    pub archived: bool,
    pub muted: bool,
    pub verified: bool,
    pub contact: bool,
    /// Someone who isn't a contact wrote and we never have: in Unknown
    /// Senders, not notified, not counted unread (until we write back).
    #[serde(default)]
    pub unknown: bool,
    pub last: Option<Preview>,
    pub draft: Option<String>,
    /// Where it sorts (the latest message's or draft's time).
    pub order: i64,
    /// Our messages up to this one have been read.
    pub read_outbox: MsgId,
    /// Theirs up to this one we have read.
    pub read_inbox: MsgId,
    pub members: Option<u32>,
    /// A person's last seen ("online", "last seen 5 minutes ago"), as
    /// Unix seconds or a word (`Seen`).
    pub seen: Option<Seen>,
    /// Pinned in the list's order (a lower one first).
    pub pin_order: u32,
}

/// Telegram's own service notifications (login codes, notices): never
/// an unknown sender.
pub const SERVICE_NOTIFICATIONS: ChatId = 777000;

/// Whether a person's chat is from an unknown sender, by who they are
/// and whether we've written to them (`written`).
pub fn stranger(id: ChatId, kind: ChatKind, contact: bool, verified: bool, written: bool) -> bool {
    kind == ChatKind::User && !contact && !verified && !written && id != SERVICE_NOTIFICATIONS
}

impl Chat {
    /// The latest of its messages we've seen is ours and they've read it.
    pub fn last_read(&self) -> bool {
        self.last.as_ref().is_some_and(|l| l.out && l.id <= self.read_outbox)
    }
}

/// When a person was last online.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Seen {
    Online,
    At(i64),
    Recently,
    LastWeek,
    LastMonth,
    LongAgo,
}

impl Seen {
    /// "online", "last seen 5 minutes ago", for a chat's header.
    pub fn describe(&self, now: i64) -> String {
        match self {
            Seen::Online => "online".into(),
            Seen::At(t) => {
                let ago = (now - t).max(0);
                match ago {
                    0..60 => "last seen just now".into(),
                    60..3600 => plural(ago / 60, "minute", "last seen", "ago"),
                    3600..86400 => plural(ago / 3600, "hour", "last seen", "ago"),
                    _ => plural(ago / 86400, "day", "last seen", "ago"),
                }
            }
            Seen::Recently => "last seen recently".into(),
            Seen::LastWeek => "last seen within a week".into(),
            Seen::LastMonth => "last seen within a month".into(),
            Seen::LongAgo => "last seen a long time ago".into(),
        }
    }
}

fn plural(n: i64, unit: &str, before: &str, after: &str) -> String {
    format!("{before} {n} {unit}{} {after}", if n == 1 { "" } else { "s" })
}

/// A chat's latest message, as its row shows it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Preview {
    pub id: MsgId,
    /// Who sent it, in a group ("You" for us).
    pub from: Option<String>,
    pub text: String,
    pub date: i64,
    pub out: bool,
}

impl Preview {
    pub fn of(m: &Message) -> Preview {
        Preview { id: m.id, from: m.from.as_ref().map(|f| f.name.clone()), text: m.summary(), date: m.date, out: m.out }
    }
}

/// Who sent a message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sender {
    pub id: i64,
    pub name: String,
    pub photo: Option<i64>,
}

/// A message's link to the one it answers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReplyTo {
    pub id: MsgId,
    pub from: Option<String>,
    /// What it says (a summary), once known.
    pub text: Option<String>,
}

/// Formatting and links within a message's text, in bytes of it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entity {
    pub start: usize,
    pub end: usize,
    pub kind: EntityKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum EntityKind {
    Bold,
    Italic,
    Underline,
    Strike,
    Spoiler,
    Code,
    Pre(String),
    /// A link written out in the text.
    Url,
    /// Text that links somewhere else.
    TextUrl(String),
    /// @username.
    Mention,
    /// A person named without a username.
    MentionName(i64),
    Hashtag,
    Cashtag,
    BotCommand,
    Email,
    Phone,
    Quote,
    CustomEmoji(i64),
}

impl EntityKind {
    /// Clicking it goes somewhere.
    pub fn is_link(&self) -> bool {
        matches!(
            self,
            EntityKind::Url | EntityKind::TextUrl(_) | EntityKind::Mention | EntityKind::MentionName(_) | EntityKind::Email | EntityKind::Phone | EntityKind::Hashtag | EntityKind::BotCommand
        )
    }
}

/// What a message carries besides its text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Media {
    Photo { w: u32, h: u32, thumb: Option<Vec<u8>> },
    Video { w: u32, h: u32, duration: f32, round: bool, gif: bool, name: Option<String>, size: u64 },
    Voice { duration: f32, waveform: Vec<u8>, size: u64 },
    Audio { title: Option<String>, performer: Option<String>, duration: f32, name: Option<String>, size: u64 },
    File { name: String, size: u64, mime: String },
    Sticker { emoji: String, animated: bool, w: u32, h: u32 },
    Contact { name: String, phone: String },
    Location { lat: f64, lon: f64, title: Option<String>, address: Option<String> },
    Poll { question: String, answers: Vec<(String, u32)>, voters: u32, closed: bool, quiz: bool },
    WebPage { url: String, site: Option<String>, title: Option<String>, description: Option<String>, photo: bool },
    Dice { emoji: String, value: i32 },
    Other(String),
}

impl Media {
    /// How it's named in a chat's row or a reply's quote.
    pub fn label(&self) -> String {
        match self {
            Media::Photo { .. } => "Photo".into(),
            Media::Video { round: true, .. } => "Video message".into(),
            Media::Video { gif: true, .. } => "GIF".into(),
            Media::Video { .. } => "Video".into(),
            Media::Voice { duration, .. } => format!("Voice message ({})", clock(*duration)),
            Media::Audio { title, performer, .. } => match (performer, title) {
                (Some(p), Some(t)) => format!("{p} – {t}"),
                (_, Some(t)) => t.clone(),
                _ => "Audio".into(),
            },
            Media::File { name, .. } => name.clone(),
            Media::Sticker { emoji, .. } => format!("{emoji} Sticker"),
            Media::Contact { name, .. } => format!("Contact: {name}"),
            Media::Location { title: Some(t), .. } => format!("Location: {t}"),
            Media::Location { .. } => "Location".into(),
            Media::Poll { question, .. } => format!("Poll: {question}"),
            Media::WebPage { title: Some(t), .. } => t.clone(),
            Media::WebPage { url, .. } => url.clone(),
            Media::Dice { emoji, .. } => emoji.clone(),
            Media::Other(what) => what.clone(),
        }
    }

    /// Shown as a picture (with its own downloaded thumbnail).
    pub fn visual(&self) -> bool {
        matches!(self, Media::Photo { .. } | Media::Video { .. } | Media::Sticker { .. })
    }

    /// Its size in pixels, for pictures.
    pub fn pixels(&self) -> Option<(u32, u32)> {
        match *self {
            Media::Photo { w, h, .. } | Media::Video { w, h, .. } | Media::Sticker { w, h, .. } if w > 0 && h > 0 => Some((w, h)),
            _ => None,
        }
    }

    /// The bytes to download for all of it.
    pub fn size(&self) -> Option<u64> {
        match *self {
            Media::Video { size, .. } | Media::Voice { size, .. } | Media::Audio { size, .. } | Media::File { size, .. } => Some(size),
            _ => None,
        }
    }
}

/// "1:05" for 65 seconds (hours when there are some).
pub fn clock(seconds: f32) -> String {
    let s = seconds.max(0.0).round() as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// "2.4 MB".
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if n < 1000 {
        return format!("{n} bytes");
    }
    let mut v = n as f64 / 1000.0;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if v < 10.0 { format!("{v:.1} {}", UNITS[u]) } else { format!("{v:.0} {}", UNITS[u]) }
}

/// One kind of reaction on a message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Reaction {
    pub emoji: String,
    pub count: u32,
    /// One of them is ours.
    pub mine: bool,
    /// Telegram custom-emoji document id when this reaction is a custom emoji
    /// (displayed with a fallback symbol, but sent back to MTProto as
    /// `ReactionCustomEmoji { document_id }`).
    #[serde(default)]
    pub custom_id: Option<i64>,
}

/// A reaction selected by the user to send to Telegram: either a standard
/// Unicode emoji or a custom emoji identified by its MTProto document id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReactionChoice {
    Emoji(String),
    CustomEmoji(i64),
}

impl ReactionChoice {
    pub fn from_reaction(r: &Reaction) -> Self {
        match r.custom_id {
            Some(id) => Self::CustomEmoji(id),
            None => Self::Emoji(r.emoji.clone()),
        }
    }

    pub fn matches(&self, r: &Reaction) -> bool {
        match (self, r.custom_id) {
            (Self::CustomEmoji(a), Some(b)) => *a == b,
            (Self::Emoji(a), None) => same_reaction_emoji(a, &r.emoji),
            _ => false,
        }
    }

    pub fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::CustomEmoji(a), Self::CustomEmoji(b)) => a == b,
            (Self::Emoji(a), Self::Emoji(b)) => same_reaction_emoji(a, b),
            _ => false,
        }
    }

    pub fn normalized(&self) -> Self {
        match self {
            Self::Emoji(e) => {
                let n = normalize_reaction_emoji(e);
                Self::Emoji(if n.is_empty() { e.clone() } else { n })
            }
            Self::CustomEmoji(id) => Self::CustomEmoji(*id),
        }
    }
}

/// Strip U+FE0F (emoji variation selector-16) so standard emoji strings
/// (e.g. `"❤️"`, `"⚡️"`) match Telegram MTProto's `ReactionEmoji`
/// emoticons (e.g. `"❤"`, `"⚡"`).
pub fn normalize_reaction_emoji(emoji: &str) -> String {
    emoji.chars().filter(|&c| c != '\u{fe0f}').collect()
}

/// Whether two reaction emoji strings denote the same reaction ignoring
/// U+FE0F variation selectors.
pub fn same_reaction_emoji(a: &str, b: &str) -> bool {
    a.chars().filter(|&c| c != '\u{fe0f}').eq(b.chars().filter(|&c| c != '\u{fe0f}'))
}

/// A message being sent, until Telegram has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Pending {
    Sending,
    Failed,
}

/// Telegram keeps this identity when a reaction changes, and assigns
/// a different one if the sender edits the message to replace the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AttachmentId {
    Photo(i64),
    Document(i64),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: MsgId,
    pub chat: ChatId,
    pub from: Option<Sender>,
    pub date: i64,
    pub edited: Option<i64>,
    pub out: bool,
    pub text: String,
    pub entities: Vec<Entity>,
    pub reply_to: Option<ReplyTo>,
    /// Forwarded from (a name).
    pub forwarded: Option<String>,
    pub media: Option<Media>,
    #[serde(default)]
    pub attachment: Option<AttachmentId>,
    pub reactions: Vec<Reaction>,
    /// Telegram supplied totals but may have omitted our own selections.
    #[serde(default)]
    pub partial_reactions: bool,
    pub views: Option<u32>,
    /// Comments or replies in its thread.
    pub replies: Option<u32>,
    /// The forum topic it's in.
    pub topic: Option<MsgId>,
    /// What a service message says ("Ann joined the group").
    pub service: Option<String>,
    /// Whether Telegram reports that reactions are allowed on this service message.
    #[serde(default)]
    pub reactions_are_possible: bool,
    pub pinned: bool,
    pub mentioned: bool,
    /// Messages sent together as an album share this.
    pub album: Option<i64>,
    pub via_bot: Option<String>,
    /// Ours, not yet in Telegram: its local id and state.
    pub pending: Option<(u64, Pending)>,
}

/// Whether `chat` is a Telegram channel or supergroup peer (`PeerKind::Channel`),
/// where MTProto's `channels.deleteMessages` always deletes for everyone.
pub fn is_channel_peer(chat: ChatId) -> bool {
    grammers_session::types::PeerId::from_bot_api_dialog_id(chat).is_some_and(|p| p.kind() == grammers_session::types::PeerKind::Channel)
}

/// Effective deletion scope for a message in `chat`: returns `true` when
/// executing `Cmd::Delete` removes the message for everyone in the chat
/// (broadcast channels, supergroups/forums, or our own messages in 1:1 and
/// legacy group chats), and `false` when it only deletes locally for us
/// (incoming messages in 1:1 / legacy groups, or Saved Messages).
pub fn deletes_for_everyone(chat: ChatId, kind: Option<ChatKind>, outgoing: bool) -> bool {
    if kind == Some(ChatKind::Saved) {
        return false;
    }
    kind == Some(ChatKind::Channel) || is_channel_peer(chat) || outgoing
}

impl Message {
    /// Whether Telegram allows adding or toggling reactions on this message.
    pub fn can_react(&self) -> bool {
        self.pending.is_none() && (self.service.is_none() || self.reactions_are_possible)
    }

    /// One line for a chat's row, a quote or a notification.
    pub fn summary(&self) -> String {
        if let Some(s) = &self.service {
            return s.clone();
        }
        let text = self.text.split_whitespace().collect::<Vec<_>>().join(" ");
        match (&self.media, text.is_empty()) {
            (Some(m), true) => m.label(),
            (Some(Media::WebPage { .. }) | None, false) => text,
            (Some(m), false) => match m {
                Media::Photo { .. } | Media::Video { .. } => format!("{}: {text}", m.label()),
                _ => text,
            },
            (None, true) => String::new(),
        }
    }

    /// Mentions us (or replies to us).
    pub fn mentions_us(&self) -> bool {
        self.mentioned
    }
}

/// A folder of the chat list, as the account keeps them (Telegram's
/// dialog filters).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Folder {
    pub id: i32,
    pub title: String,
    pub emoticon: Option<String>,
    pub contacts: bool,
    pub non_contacts: bool,
    pub groups: bool,
    pub channels: bool,
    pub bots: bool,
    pub exclude_muted: bool,
    pub exclude_read: bool,
    pub exclude_archived: bool,
    pub include: Vec<ChatId>,
    pub exclude: Vec<ChatId>,
    /// Pinned in this folder, in order.
    pub pinned: Vec<ChatId>,
}

impl Folder {
    /// The folder shows `chat`.
    pub fn admits(&self, chat: &Chat) -> bool {
        if self.pinned.contains(&chat.id) || self.include.contains(&chat.id) {
            return true;
        }
        if self.exclude.contains(&chat.id) {
            return false;
        }
        if self.exclude_muted && chat.muted {
            return false;
        }
        if self.exclude_read && chat.unread == 0 && !chat.marked && chat.mentions == 0 {
            return false;
        }
        if self.exclude_archived && chat.archived {
            return false;
        }
        // Unknown senders are in a list of their own.
        if chat.unknown {
            return false;
        }
        match chat.kind {
            ChatKind::User | ChatKind::Saved => {
                if chat.contact {
                    self.contacts
                } else {
                    self.non_contacts
                }
            }
            ChatKind::Bot => self.bots,
            ChatKind::Group | ChatKind::Forum => self.groups,
            ChatKind::Channel => self.channels,
        }
    }
}

/// A forum's topic.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Topic {
    pub id: MsgId,
    pub title: String,
    pub emoji: Option<String>,
    /// Its icon's colour (0xRRGGBB).
    pub color: u32,
    pub unread: u32,
    pub date: i64,
    pub closed: bool,
    pub pinned: bool,
    pub last: Option<Preview>,
}

/// Someone in the account's contacts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Contact {
    pub id: ChatId,
    pub name: String,
    pub phone: Option<String>,
    pub username: Option<String>,
    pub photo: Option<i64>,
    pub seen: Option<Seen>,
}

/// Who is signed in.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Me {
    pub id: i64,
    pub name: String,
    pub phone: Option<String>,
    pub username: Option<String>,
    pub photo: Option<i64>,
}

/// What someone in a chat is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Doing {
    Typing,
    RecordingVoice,
    RecordingVideo,
    SendingPhoto,
    SendingFile,
    ChoosingSticker,
    Stopped,
}

impl Doing {
    pub fn describe(self) -> &'static str {
        match self {
            Doing::Typing => "typing",
            Doing::RecordingVoice => "recording a voice message",
            Doing::RecordingVideo => "recording a video",
            Doing::SendingPhoto => "sending a photo",
            Doing::SendingFile => "sending a file",
            Doing::ChoosingSticker => "choosing a sticker",
            Doing::Stopped => "",
        }
    }
}

/// UTF-16 offsets (Telegram's) to byte offsets into `text`.
pub fn utf16_to_bytes(text: &str, offset: usize, length: usize) -> (usize, usize) {
    let (mut units, mut start, mut end) = (0usize, None, None);
    for (i, ch) in text.char_indices() {
        if start.is_none() && units >= offset {
            start = Some(i);
        }
        if end.is_none() && units >= offset + length {
            end = Some(i);
            break;
        }
        units += ch.len_utf16();
    }
    let start = start.unwrap_or(text.len());
    (start, end.unwrap_or(text.len()).max(start))
}

/// Byte offsets into `text` to UTF-16 ones (offset, length).
pub fn bytes_to_utf16(text: &str, start: usize, end: usize) -> (i32, i32) {
    let units = |s: &str| s.encode_utf16().count() as i32;
    let (start, end) = (start.min(text.len()), end.min(text.len()));
    let o = units(&text[..start]);
    (o, units(&text[start..end.max(start)]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_offsets() {
        // "😀" is two UTF-16 units and four bytes.
        let t = "a😀 bold";
        assert_eq!(utf16_to_bytes(t, 4, 4), (6, 10));
        assert_eq!(&t[6..10], "bold");
        assert_eq!(bytes_to_utf16(t, 6, 10), (4, 4));
        assert_eq!(utf16_to_bytes(t, 1, 2), (1, 5));
        assert_eq!(utf16_to_bytes(t, 40, 2), (t.len(), t.len()));
    }

    #[test]
    fn folders_admit() {
        let f = Folder { groups: true, exclude_muted: true, include: vec![7], ..Folder::default() };
        let g = Chat { id: 1, kind: ChatKind::Group, ..Chat::default() };
        assert!(f.admits(&g));
        assert!(!f.admits(&Chat { muted: true, ..g.clone() }));
        assert!(!f.admits(&Chat { id: 2, kind: ChatKind::User, ..Chat::default() }));
        assert!(f.admits(&Chat { id: 7, kind: ChatKind::User, ..Chat::default() }));
    }

    #[test]
    fn summaries() {
        let m = Message { text: "  hello\n there ".into(), ..Message::default() };
        assert_eq!(m.summary(), "hello there");
        let p = Message { media: Some(Media::Photo { w: 1, h: 1, thumb: None }), text: "look".into(), ..Message::default() };
        assert_eq!(p.summary(), "Photo: look");
        let v = Message { media: Some(Media::Voice { duration: 65.0, waveform: vec![], size: 0 }), ..Message::default() };
        assert_eq!(v.summary(), "Voice message (1:05)");
        assert_eq!(bytes(2_400_000), "2.4 MB");
        assert_eq!(clock(3725.0), "1:02:05");
    }

    #[test]
    fn reaction_emoji_normalizes_variation_selector() {
        assert_eq!(normalize_reaction_emoji("❤️"), "❤");
        assert_eq!(normalize_reaction_emoji("👍"), "👍");
        assert_eq!(normalize_reaction_emoji("❤️‍🔥"), "❤‍🔥");
        assert!(same_reaction_emoji("❤", "❤️"));
        assert!(same_reaction_emoji("⚡️", "⚡"));
        assert!(!same_reaction_emoji("👍", "❤️"));
    }

    #[test]
    fn delete_scope_matches_channel_supergroup_saved_and_dm_rules() {
        let channel_id = -1_001_234_567_890;
        let basic_group_id = -42_000;
        let dm_id = 123_456;

        // Broadcast channel always deletes for everyone, outgoing or not.
        assert!(deletes_for_everyone(channel_id, Some(ChatKind::Channel), true));
        assert!(deletes_for_everyone(channel_id, Some(ChatKind::Channel), false));

        // Supergroup / forum uses PeerKind::Channel -> always deletes for everyone.
        assert!(deletes_for_everyone(channel_id, Some(ChatKind::Group), false));
        assert!(deletes_for_everyone(channel_id, Some(ChatKind::Forum), false));
        assert!(deletes_for_everyone(channel_id, None, false));

        // Saved Messages only deletes locally for us.
        assert!(!deletes_for_everyone(dm_id, Some(ChatKind::Saved), true));

        // 1:1 DM and legacy basic group delete for everyone only when outgoing.
        assert!(deletes_for_everyone(dm_id, Some(ChatKind::User), true));
        assert!(!deletes_for_everyone(dm_id, Some(ChatKind::User), false));
        assert!(deletes_for_everyone(basic_group_id, Some(ChatKind::Group), true));
        assert!(!deletes_for_everyone(basic_group_id, Some(ChatKind::Group), false));
    }

    #[test]
    fn can_react_honors_service_reactions_are_possible() {
        let regular = Message { id: 1, text: "hi".into(), ..Message::default() };
        assert!(regular.can_react());

        let pending = Message { id: 2, text: "sending".into(), pending: Some((1, Pending::Sending)), ..Message::default() };
        assert!(!pending.can_react());

        let svc_off = Message { id: 3, service: Some("Ann joined".into()), reactions_are_possible: false, ..Message::default() };
        assert!(!svc_off.can_react());

        let svc_on = Message { id: 4, service: Some("Ann pinned a message".into()), reactions_are_possible: true, ..Message::default() };
        assert!(svc_on.can_react());
    }
}
