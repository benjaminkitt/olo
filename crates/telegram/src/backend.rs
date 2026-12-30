//! The app's side of Telegram: it sends [`Cmd`]s and hears [`Event`]s.
//! A [`Backend`] runs on threads of its own (a tokio runtime talking
//! MTProto, or the demo account), so nothing the app asks for ever
//! waits on the network: answers stream back as events, each list in
//! pages as they come.

use std::{path::PathBuf, sync::Arc};

use crate::model::*;

/// What the app asks for.
#[derive(Clone, Debug)]
pub enum Cmd {
    /// The chat list (cached first, then Telegram's), and the folders.
    Chats,
    /// A chat's latest messages (or a topic's), and its topics if it's a
    /// forum.
    Open {
        chat: ChatId,
        topic: Option<MsgId>,
    },
    /// The page of messages before `before`.
    Older {
        chat: ChatId,
        topic: Option<MsgId>,
        before: MsgId,
    },
    Send(Outgoing),
    Edit {
        chat: ChatId,
        id: MsgId,
        text: String,
        entities: Vec<Entity>,
    },
    Delete {
        chat: ChatId,
        ids: Vec<MsgId>,
        everyone: bool,
    },
    Forward {
        from: ChatId,
        ids: Vec<MsgId>,
        to: ChatId,
    },
    /// Our chosen reactions on a message (empty removes them).
    React {
        chat: ChatId,
        id: MsgId,
        reactions: Vec<ReactionChoice>,
        /// Monotonic client sequence so the UI knows when the latest queued
        /// toggle on `(chat, id)` has finished (whether it succeeded or failed).
        seq: u64,
    },
    /// We've read everything up to `up_to`.
    Read {
        chat: ChatId,
        up_to: MsgId,
    },
    /// Mark the chat unread, or not.
    MarkUnread {
        chat: ChatId,
        on: bool,
    },
    /// We're typing in it (sent at most every few seconds).
    Typing {
        chat: ChatId,
        topic: Option<MsgId>,
        doing: Doing,
    },
    Draft {
        chat: ChatId,
        text: String,
    },
    PinChat {
        chat: ChatId,
        on: bool,
    },
    Archive {
        chat: ChatId,
        on: bool,
    },
    /// The chat goes from the list, as Telegram's own apps delete one: a
    /// person's history deleted (for us), a group or channel left.
    DeleteChat {
        chat: ChatId,
    },
    Mute {
        chat: ChatId,
        on: bool,
    },
    PinMessage {
        chat: ChatId,
        id: MsgId,
        on: bool,
    },
    /// A picture: a chat's or person's (`Pic::Avatar`), or a message's
    /// thumbnail; or a message's whole file (`Pic::File`), into the cache.
    Fetch(Pic),
    /// Save a message's file as `to` (downloading it if need be).
    SaveFile {
        chat: ChatId,
        id: MsgId,
        attachment: Option<AttachmentId>,
        to: PathBuf,
    },
    /// Chats, people and messages matching `query`.
    Search {
        query: String,
    },
    /// A message's place in its chat, to jump to it.
    Around {
        chat: ChatId,
        id: MsgId,
    },
    Contacts,
    /// Open a chat with a person or a public chat by username.
    Resolve {
        username: String,
    },
    SignOut,
}

/// A message to send.
#[derive(Clone, Debug, Default)]
pub struct Outgoing {
    pub chat: ChatId,
    pub topic: Option<MsgId>,
    pub text: String,
    pub entities: Vec<Entity>,
    pub reply_to: Option<MsgId>,
    /// Files sent with it (pictures as photos unless `as_files`).
    pub files: Vec<PathBuf>,
    /// Hold each pasted picture until the upload finishes or is dropped.
    pub pasted: Vec<std::sync::Arc<tempfile::TempPath>>,
    pub as_files: bool,
    /// A voice message: the Ogg Opus file and its waveform.
    pub voice: Option<(PathBuf, f32, Vec<u8>)>,
    /// Ours, to match it to its pending bubble.
    pub local: u64,
}

/// A picture or file to fetch.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Pic {
    /// A chat's or a person's picture (small).
    Avatar(ChatId),
    /// A message's picture (a photo's, a video's first frame, a
    /// sticker), as large as a bubble shows it.
    Thumb(ChatId, MsgId, Option<AttachmentId>),
    /// A message's whole file.
    File(ChatId, MsgId, Option<AttachmentId>),
}

/// How the connection is.
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// No API ID in Preferences ▸ Integrations yet.
    NotSetUp,
    /// No one is signed in.
    SignedOut,
    Connecting,
    /// Catching up on what happened while away.
    Updating,
    Online,
    /// Lost, trying again in a moment (why).
    Offline(String),
    /// Telegram asked us to wait this many seconds.
    Waiting(u32),
}

/// What the backend says.
#[derive(Clone, Debug)]
pub enum Event {
    Status(Status),
    Me(Me),
    /// A page of the chat list; `done` once it's all here (`cached` while
    /// it's what was kept from last time).
    Chats {
        chats: Vec<Chat>,
        done: bool,
        cached: bool,
    },
    /// One chat changed (a message came, it was read, renamed, …).
    Chat(Chat),
    ChatGone(ChatId),
    Folders(Vec<Folder>),
    /// Last run's page, while the latest page is still on its way.
    CachedMessages {
        chat: ChatId,
        msgs: Vec<Message>,
    },
    /// This read ended without a replacement page.
    HistoryEnded {
        chat: ChatId,
        topic: Option<MsgId>,
        older: bool,
    },
    /// A page of messages, newest last; `more`: older ones are left.
    /// `before` is the page asked for (None: the latest).
    Messages {
        chat: ChatId,
        topic: Option<MsgId>,
        msgs: Vec<Message>,
        more: bool,
        before: Option<MsgId>,
    },
    /// A page round a message (`Cmd::Around`).
    Around {
        chat: ChatId,
        id: MsgId,
        msgs: Vec<Message>,
        more: bool,
    },
    /// A new message (theirs, or ours sent from elsewhere).
    New(Message),
    /// Ours, now in Telegram.
    Sent {
        local: u64,
        msg: Message,
    },
    /// A simultaneous update already delivered or removed the sent message.
    SendConfirmed {
        local: u64,
    },
    SendFailed {
        local: u64,
        chat: ChatId,
        why: String,
    },
    Edited(Message),
    /// A `Cmd::React` with sequence `seq` finished on the backend (succeeded
    /// or failed).
    ReactFinished {
        chat: ChatId,
        id: MsgId,
        seq: u64,
    },
    Deleted {
        chat: Option<ChatId>,
        ids: Vec<MsgId>,
    },
    /// Read up to `up_to`: ours by them (`outbox`) or theirs by us.
    Read {
        chat: ChatId,
        outbox: bool,
        up_to: MsgId,
    },
    Doing {
        chat: ChatId,
        topic: Option<MsgId>,
        who: String,
        doing: Doing,
    },
    Topics {
        chat: ChatId,
        topics: Vec<Topic>,
    },
    /// A picture or file is in the cache, at `path`.
    Fetched {
        pic: Pic,
        path: PathBuf,
    },
    /// How far a download or upload is (0–1).
    Progress {
        pic: Option<Pic>,
        local: Option<u64>,
        done: f32,
    },
    FetchFailed {
        pic: Pic,
        why: String,
    },
    Saved {
        to: PathBuf,
    },
    Results {
        query: String,
        chats: Vec<Chat>,
        msgs: Vec<Message>,
    },
    Contacts(Vec<Contact>),
    /// `Resolve`'s answer.
    Resolved {
        username: String,
        chat: Option<Chat>,
    },
    /// The person's changes (archived, read, muted, pinned) not yet in
    /// Telegram: `pending` of the `total` made since all were last sent;
    /// `waiting`: Telegram asked us to wait that many seconds. They're
    /// kept on disk until sent, across quitting.
    Sync {
        pending: usize,
        total: usize,
        waiting: Option<u32>,
    },
    /// Something went wrong that the person should hear about.
    Error(String),
}

pub type Sink = Arc<dyn Fn(Event) + Send + Sync>;

/// A running backend: send it commands.
#[derive(Clone)]
pub struct Backend {
    to: tokio::sync::mpsc::UnboundedSender<Cmd>,
}

impl Backend {
    pub fn send(&self, cmd: Cmd) {
        let _ = self.to.send(cmd);
    }

    /// Start the backend: the demo account when `OLO_TELEGRAM_DEMO` is
    /// set, else the account signed in (or the status that says why
    /// there's none). Events go to `sink`, on the backend's threads.
    pub fn start(sink: impl Fn(Event) + Send + Sync + 'static) -> Backend {
        let (to, from) = tokio::sync::mpsc::unbounded_channel();
        // A page, a download and the connection status can arrive on
        // different threads. Sign-out ends this login's event stream.
        let subscriber = olo_sync::Mutex::new(Some(sink));
        let sink: Sink = Arc::new(move |event| {
            let mut subscriber = subscriber.lock().unwrap();
            if let Some(send) = subscriber.as_ref() {
                let last = matches!(event, Event::Status(Status::SignedOut));
                send(event);
                if last {
                    subscriber.take();
                }
            }
        });
        if std::env::var_os("OLO_TELEGRAM_DEMO").is_some() {
            crate::demo::spawn(from, sink);
        } else {
            crate::net::spawn(from, sink);
        }
        Backend { to }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signing_out_ends_one_backends_events_but_a_reconnect_gets_its_own_chats() {
        use std::{
            sync::mpsc,
            time::{Duration, Instant},
        };

        crate::account::in_private_account(|_| {
            assert_eq!(std::env::var("OLO_TELEGRAM_DEMO").as_deref(), Ok("1"));
            let run = |sign_out: bool| {
                let (tx, rx) = mpsc::channel();
                let backend = Backend::start(move |e| tx.send(e).unwrap());
                backend.send(Cmd::Chats);
                if sign_out {
                    backend.send(Cmd::SignOut);
                    // A last page is in flight when Telegram confirms sign-out.
                    backend.send(Cmd::Chats);
                }
                drop(backend);
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut online = false;
                let mut saw_chats = false;
                let mut ended = false;
                loop {
                    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                        Ok(_) if ended => panic!("the signed-out backend delivered another event"),
                        Ok(Event::Status(Status::Online)) => online = true,
                        Ok(Event::Chats { chats, .. }) => saw_chats |= !chats.is_empty(),
                        Ok(Event::Status(Status::SignedOut)) => ended = true,
                        Ok(_) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => panic!("the demo backend did not finish"),
                    }
                }
                assert!(online && saw_chats);
                assert_eq!(ended, sign_out);
            };
            run(true);
            run(false);
        });
    }
}
