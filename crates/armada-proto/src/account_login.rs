//! A private terminal. Only the opening line contains JSON. No stream
//! message belongs in an RPC, push, saved state or transcript.
use crate::{CliKind, UserIdentity};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    sync::{Arc, Mutex, Weak, mpsc},
};
use zeroize::Zeroizing;

pub const HEADER: &str = "ACCOUNT_LOGIN";
/// The original terminal protocol, used unless the host advertises a newer one.
pub const VERSION: u8 = 1;
/// NoAccount can carry one of the first three reasons. An app of this
/// version takes any other for a broken connection.
pub const WITH_REASON: u8 = 2;
/// NoAccount can carry any reason. The app shows one it doesn't know as no
/// known reason, so a later host can add reasons without a new version.
/// From this version on an app can also be asked `Renew` and told `Replaced`.
pub const ANY_REASON: u8 = 3;

/// The version an app opens with: the newest that it and the host know.
/// A host that advertises none knows the first.
pub fn spoken(supported: Option<u8>) -> u8 {
    supported.unwrap_or(VERSION).clamp(VERSION, ANY_REASON)
}

/// Why no account was added, on the private NoAccount frame. No provider
/// output goes in it. Each app has its own words for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Failure {
    TimedOut = 1,
    Stopped = 2,
    /// The program is missing or couldn't be started.
    CouldNotStart = 3,
    /// Account Pool couldn't be reached, or couldn't make the private folder.
    NotReady = 4,
    /// Another change to this program's accounts is in progress.
    Busy = 5,
    /// The program ended before it signed in.
    Unfinished = 6,
    /// The program ended well, but left no sign-in where Account Pool looks.
    NoSignIn = 7,
    /// The sign-in has a form that Account Pool doesn't know.
    Unreadable = 8,
    /// The sign-in doesn't say whose it is.
    Unnamed = 9,
    /// The sign-in's files name two accounts or two organizations.
    Mixed = 10,
    /// An API key, or an account of a kind that Account Pool doesn't take.
    OtherKind = 11,
    /// Token Manager has the same sign-in.
    InTokenManager = 12,
    /// The host's accounts changed during the sign-in.
    Changed = 13,
    /// Account Pool never answered the save, which can still have happened.
    NoAnswer = 14,
}

impl Failure {
    const ALL: [Self; 14] = [
        Self::TimedOut,
        Self::Stopped,
        Self::CouldNotStart,
        Self::NotReady,
        Self::Busy,
        Self::Unfinished,
        Self::NoSignIn,
        Self::Unreadable,
        Self::Unnamed,
        Self::Mixed,
        Self::OtherKind,
        Self::InTokenManager,
        Self::Changed,
        Self::NoAnswer,
    ];

    /// None: the host gave no reason, or one that this version doesn't know.
    pub fn read(bytes: &[u8]) -> Option<Self> {
        Self::ALL.into_iter().find(|why| bytes == [*why as u8])
    }

    /// What NoAccount carries to an app that opened with `version`: this
    /// reason, the nearest one the app knows, or none.
    pub fn told(self, version: u8) -> Option<u8> {
        let why = match (version, self) {
            (ANY_REASON.., _) | (WITH_REASON, Self::TimedOut | Self::Stopped | Self::CouldNotStart) => self,
            (WITH_REASON, Self::NotReady) => Self::CouldNotStart,
            _ => return None,
        };
        Some(why as u8)
    }
}

pub const MAX_HEADER: usize = 4096;
pub const MAX_BYTES: usize = 8192;
pub const KEY_BYTES: usize = 32;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Open {
    pub version: u8,
    pub user: UserIdentity,
    pub ticket: String,
    pub program: CliKind,
}

impl Open {
    /// Both remote bridges supply the identity they authenticated.
    pub fn forwarded(line: &[u8], user: &UserIdentity) -> Option<Self> {
        if !matches!(&user.auth_level, crate::AuthLevel::VerifiedKey { fingerprint } if !fingerprint.is_empty()) { return None }
        let mut open = serde_json::from_slice::<Self>(line).ok()?;
        open.user = user.clone();
        Some(open)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Kind {
    Start = 1, Attach, Input, Size, Close, Cancel, Confirm, Decline, Retry,
    Key, Output, Exited, NoAccount, SaveFailed, Standby, AlreadyActive, InUse, Added,
    /// The account is the active one and no program uses it. Asks, as Standby does of an
    /// account on standby, whether to replace its saved sign-in.
    Renew,
    /// The person agreed to one of those two questions, and the new sign-in is saved in place
    /// of the old one. An app of an earlier version is told `Added`.
    Replaced,
}

impl Kind {
    fn accepts(self, n: usize) -> bool {
        match self {
            Self::Key | Self::Attach => n == KEY_BYTES,
            Self::Input | Self::Output => (1..=MAX_BYTES).contains(&n),
            Self::Size => n == 4,
            Self::NoAccount => n <= 1,
            _ => n == 0,
        }
    }

    pub fn send(self, mut to: impl Write, bytes: &[u8]) -> io::Result<()> {
        if !self.accepts(bytes.len()) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let [hi, lo] = (bytes.len() as u16).to_be_bytes();
        to.write_all(&[self as u8, hi, lo])?;
        to.write_all(bytes)
    }

    pub fn read(mut from: impl Read) -> io::Result<(Self, Zeroizing<Vec<u8>>)> {
        use Kind::*;
        let mut header = [0; 3];
        from.read_exact(&mut header)?;
        let [tag, hi, lo] = header;
        let n = u16::from_be_bytes([hi, lo]) as usize;
        let kind = [Start, Attach, Input, Size, Close, Cancel, Confirm, Decline, Retry,
            Key, Output, Exited, NoAccount, SaveFailed, Standby, AlreadyActive, InUse, Added, Renew, Replaced]
            .into_iter().find(|k| *k as u8 == tag && k.accepts(n)).ok_or(io::ErrorKind::InvalidData)?;
        let mut bytes = Zeroizing::new(vec![0; n]);
        from.read_exact(&mut bytes)?;
        Ok((kind, bytes))
    }
}

type Bytes = Zeroizing<Vec<u8>>;
type Pending = Mutex<VecDeque<(Kind, Bytes)>>;
const WRITE_LIMIT: usize = 16;

/// The app and the daemon each keep up to sixteen frames for a blocked
/// writer. A burst of keys can share a frame up to the wire limit.
pub struct WriteQueue {
    pending: Weak<Pending>,
    wake: mpsc::SyncSender<()>,
}

pub struct Writes {
    pending: Arc<Pending>,
    ready: mpsc::Receiver<()>,
}

pub fn write_queue() -> (WriteQueue, Writes) {
    let pending = Arc::new(Mutex::new(VecDeque::new()));
    let (wake, ready) = mpsc::sync_channel(1);
    (WriteQueue { pending: Arc::downgrade(&pending), wake }, Writes { pending, ready })
}

/// Join consecutive keystrokes without leaving an unwiped copy behind
/// if the original buffer is too small.
pub fn append_input(last: &mut Bytes, more: &[u8]) -> bool {
    if more.is_empty() || last.len() + more.len() > MAX_BYTES {
        return false;
    }
    if last.capacity() < last.len() + more.len() {
        let mut grown = Zeroizing::new(Vec::with_capacity(MAX_BYTES));
        grown.extend_from_slice(last);
        *last = grown;
    }
    last.extend_from_slice(more);
    true
}

impl WriteQueue {
    /// Never wait for I/O. Refuse a full queue or a writer that has gone.
    pub fn push(&self, kind: Kind, data: Bytes) -> bool {
        if !kind.accepts(data.len()) {
            return false;
        }
        let Some(pending) = self.pending.upgrade() else { return false };
        let mut frames = pending.lock().unwrap();
        if kind == Kind::Input
            && let Some((Kind::Input, last)) = frames.back_mut()
            && append_input(last, &data)
        {
            return true;
        }
        if frames.len() >= WRITE_LIMIT {
            return false;
        }
        if frames.is_empty() && matches!(self.wake.try_send(()), Err(mpsc::TrySendError::Disconnected(()))) {
            return false;
        }
        frames.push_back((kind, data));
        true
    }
}

impl Iterator for Writes {
    type Item = (Kind, Bytes);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(frame) = self.pending.lock().unwrap().pop_front() {
                return Some(frame);
            }
            self.ready.recv().ok()?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_terminal_input_keeps_resizes_in_order_and_stops_at_the_wire_budget() {
        let (send, writes) = write_queue();
        for byte in b"one" {
            assert!(send.push(Kind::Input, Zeroizing::new(vec![*byte])));
        }
        assert!(send.push(Kind::Size, Zeroizing::new(vec![0, 80, 0, 24])));
        for byte in b"two" {
            assert!(send.push(Kind::Input, Zeroizing::new(vec![*byte])));
        }
        drop(send);
        let mut sent = Vec::new();
        for (kind, bytes) in writes {
            kind.send(&mut sent, &bytes).unwrap();
        }
        let mut received = &sent[..];
        for (kind, data) in [(Kind::Input, b"one".as_slice()), (Kind::Size, &[0, 80, 0, 24]), (Kind::Input, b"two")] {
            let (got, bytes) = Kind::read(&mut received).unwrap();
            assert_eq!((got, bytes.as_slice()), (kind, data));
        }
        assert!(received.is_empty());

        let (send, mut writes) = write_queue();
        for _ in 0..16 {
            assert!(send.push(Kind::Input, Zeroizing::new(vec![0; MAX_BYTES])));
        }
        assert!(!send.push(Kind::Input, Zeroizing::new(vec![1])));
        assert!(writes.next().is_some());
        drop(writes);
        assert!(!send.push(Kind::Input, Zeroizing::new(vec![2])));
    }
}

#[test]
fn bridges_bind_their_user_and_a_bad_frame_cannot_become_input() {
    use crate::AuthLevel;
    let user = |name: &str| UserIdentity { handle: name.into(), email: String::new(), display_name: name.into(), auth_level: AuthLevel::VerifiedKey { fingerprint: format!("fictional {name}") } };
    let open = Open { version: VERSION, ticket: "made up".into(), user: user("sam"), program: CliKind::Claude };
    let bytes = serde_json::to_vec(&open).unwrap();
    let forwarded = Open::forwarded(&bytes, &user("ana")).unwrap();
    assert_eq!(forwarded.user, user("ana"));
    let mut claimed = user("ana");
    claimed.auth_level = AuthLevel::ClaimedHandle { handle: "ana".into(), email: String::new() };
    assert!(Open::forwarded(&bytes, &claimed).is_none());
    let mut update = open;
    update.version = WITH_REASON;
    assert_eq!(Open::forwarded(&serde_json::to_vec(&update).unwrap(), &user("ana")).unwrap().version, WITH_REASON);
    for header in [[Kind::Input as u8, 255, 255], [Kind::Confirm as u8, 0, 1], [Kind::NoAccount as u8, 0, 2], [0, 0, 0]] {
        assert!(matches!(Kind::read(header.as_slice()), Err(e) if e.kind() == io::ErrorKind::InvalidData));
    }
}
