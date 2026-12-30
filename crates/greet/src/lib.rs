//! Olo's login screen, in GDM's place: what its parts say to each other.
//!
//! * `olo-login --daemon` (root, the display manager) owns the seat. It
//!   starts the greeter's session (app_server and `olo-greeter`, as the
//!   greeter's own user) and answers it on a socket
//!   ([`socket_path`]: [`Request`] in, [`Event`] out, a JSON object a
//!   line).
//! * For each login it starts a worker (`olo-login --worker password
//!   USER`), with its own PAM conversation ([`pam::Pam`]), and relays its
//!   prompts. Only the password logs in: it's what opens the person's
//!   keyring (pam_olo_keyring); a face or a fingerprint left it locked.
//!   They unlock the lock screen once the person is in.
//! * That worker opens the person's PAM and logind session, becomes
//!   them and starts their desktop's session. When it ends, the daemon
//!   shows the greeter again.
//!
//! The worker and the daemon speak [`ToWorker`] and [`FromWorker`] over
//! the worker's standard input and output.
//!
//! Before sign-in a device connected over Remote Desktop can use the
//! login screen: the person's own service reaches it through the daemon
//! ([`remote`]).

pub mod pam;
pub mod remote;
pub mod sessions;
pub mod users;

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    io::{self, Read, Write},
    path::PathBuf,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use zeroize::{Zeroize, Zeroizing};

pub use sessions::Session;
pub use users::User;

/// A typed reply can wait in a queue or be discarded when the login
/// changes. Wipe it on every path and keep it out of diagnostics.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AnswerText(Zeroizing<String>);

impl From<&str> for AnswerText {
    fn from(text: &str) -> Self {
        Self(Zeroizing::new(text.to_owned()))
    }
}

impl std::fmt::Debug for AnswerText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

/// The receiver allows one newline after this many bytes of JSON.
const LIMIT: usize = 1024 * 1024;

/// Count the serialized bytes before writing any of them. An escaped
/// answer can be longer than the text in the field. Neither pass keeps
/// a second copy of the password in a JSON string.
pub fn write_line(out: &mut impl Write, message: &impl Serialize) -> io::Result<()> {
    struct Room(usize);
    impl Write for Room {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self.0.checked_sub(bytes.len()).ok_or(io::ErrorKind::FileTooLarge)?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Room(LIMIT), message)?;
    serde_json::to_writer(&mut *out, message)?;
    out.write_all(b"\n")?;
    out.flush()
}

impl AnswerText {
    /// Decode the original JSON token. Even a rejected answer must leave
    /// no decoded prefix behind. Each escape takes at least as many bytes
    /// on the wire as the character does in UTF-8, so the buffer never grows.
    fn decode(token: &serde_json::value::RawValue) -> Option<Self> {
        fn unit(chars: &mut std::str::Chars<'_>) -> Option<u16> {
            let mut value = 0;
            for _ in 0..4 {
                value = (value << 4) | chars.next()?.to_digit(16)? as u16;
            }
            Some(value)
        }

        let raw = token.get().strip_prefix('"')?.strip_suffix('"')?;
        let mut answer = Zeroizing::new(String::with_capacity(raw.len()));
        let mut chars = raw.chars();
        while let Some(c) = chars.next() {
            if c != '\\' {
                answer.push(c);
                continue;
            }
            answer.push(match chars.next()? {
                c @ ('"' | '\\' | '/') => c,
                'b' => '\x08',
                'f' => '\x0c',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'u' => {
                    let first = unit(&mut chars)?;
                    if (0xd800..=0xdbff).contains(&first) {
                        if chars.next()? != '\\' || chars.next()? != 'u' {
                            return None;
                        }
                        char::decode_utf16([first, unit(&mut chars)?]).next()?.ok()?
                    } else {
                        char::from_u32(first.into())?
                    }
                }
                _ => return None,
            });
        }
        Some(Self(answer))
    }
}

/// Both receivers take the same answer. Only the daemon needs its login number.
pub trait LoginMessage: DeserializeOwned {
    fn answer(text: Option<AnswerText>, login: Option<u64>) -> Self;
}

impl LoginMessage for Request {
    fn answer(text: Option<AnswerText>, login: Option<u64>) -> Self {
        Self::Answer { text, login }
    }
}

impl LoginMessage for ToWorker {
    fn answer(text: Option<AnswerText>, _: Option<u64>) -> Self {
        Self::Answer { text }
    }
}

fn decode<T: LoginMessage>(frame: &[u8]) -> Option<T> {
    // An internally tagged enum can buffer fields before it sees "type".
    // Borrow the raw token even when "text" comes first. Asking serde_json
    // for a decoded string would put escaped answers in its scratch buffer.
    #[derive(Deserialize)]
    struct Header<'a> {
        #[serde(rename = "type", borrow)]
        kind: std::borrow::Cow<'a, str>,
        #[serde(borrow)]
        text: Option<&'a serde_json::value::RawValue>,
        login: Option<u64>,
    }

    if !frame.trim_ascii_start().starts_with(b"{") {
        return None;
    }
    let frame = std::str::from_utf8(frame).ok()?;
    let header: Header<'_> = serde_json::from_str(frame).ok()?;
    if header.kind != "answer" {
        // Only answers carry text. Never deserialize a mistagged answer
        // again as a different request.
        if header.text.is_some() {
            return None;
        }
        return serde_json::from_str(frame).ok();
    }
    let text = match header.text {
        Some(raw) => Some(AnswerText::decode(raw)?),
        None => None,
    };
    Some(T::answer(text, header.login))
}

/// Read requests from the greeter or instructions from the daemon. A complete
/// last object can end at EOF. A line over 1 MiB ends the conversation so no
/// part of an oversized answer can be mistaken for a separate message.
pub fn messages<T: LoginMessage>(mut input: impl Read) -> impl Iterator<Item = T> {
    const BLOCK: usize = 4096;

    // Wipe the old allocation even when resizing with part of an answer in it.
    fn buffer(size: usize, keep: &[u8]) -> Zeroizing<Vec<u8>> {
        let mut buf = Zeroizing::new(vec![0; size]);
        buf[..keep.len()].copy_from_slice(keep);
        buf
    }

    let mut pending = Some(buffer(BLOCK, &[]));
    let mut used = 0;
    std::iter::from_fn(move || {
        let mut buf = pending.take()?;
        let mut scanned = 0;
        loop {
            if let Some(i) = buf[scanned..used].iter().position(|&b| b == b'\n') {
                let end = scanned + i + 1;
                let message = decode(&buf[..end]);
                if buf.len() > BLOCK {
                    buf = buffer(BLOCK, &buf[end..used]);
                } else {
                    buf.copy_within(end..used, 0);
                    buf[used - end..used].zeroize();
                }
                used -= end;
                scanned = 0;
                if message.is_some() {
                    pending = Some(buf);
                    return message;
                }
                continue;
            }
            if used > LIMIT {
                return None;
            }
            if used == buf.len() {
                // Allow the newline immediately after a full frame.
                buf = buffer((used * 2).min(LIMIT + 1), &buf);
            }
            // Read at most one block ahead so the next frame fits in the
            // usual buffer even after a large message.
            scanned = used;
            let end = (used + BLOCK).min(buf.len());
            match input.read(&mut buf[used..end]) {
                Ok(0) => return decode(&buf[..used]),
                Ok(n) => used += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
    })
}

/// What the greeter asks of the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Who can log in ([`Event::Users`]).
    Users,
    /// The desktops a session may be ([`Event::Sessions`]).
    Sessions,
    /// Log `user` in: every way in that person has is tried at once.
    Begin {
        user: String,
        /// The greeter numbers each attempt on this connection. Older
        /// greeters omit the number and receive unnumbered replies.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        login: Option<u64>,
    },
    /// The answer to the password worker's question (None: given up).
    Answer {
        text: Option<AnswerText>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        login: Option<u64>,
    },
    /// Authenticated: start session `session` (a [`Session::id`]).
    Start {
        session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        login: Option<u64>,
    },
    /// Stop logging in (another person chosen, Escape).
    Cancel,
    /// Restart, power off or sleep the computer.
    Power { action: Power },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Power {
    Restart,
    PowerOff,
    Suspend,
}

/// What the daemon tells the greeter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Users {
        users: Vec<User>,
    },
    Sessions {
        sessions: Vec<Session>,
    },
    /// A way in says something: a question for the password field (a
    /// secret one or not), or words to show ("Place your finger on the
    /// reader").
    Prompt {
        by: Way,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        login: Option<u64>,
        kind: PromptKind,
        text: String,
    },
    /// A way in gave up or was refused ("Sorry, that didn't work").
    Failed {
        by: Way,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        login: Option<u64>,
        reason: String,
        /// Whether the answers were wrong, and not the account refused
        /// after right ones or PAM failing. None: a daemon of an earlier
        /// build, which doesn't say (it runs until the computer restarts,
        /// while the greeter it starts is the one installed since).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wrong: Option<bool>,
    },
    /// The person is in: [`Request::Start`] starts their session.
    Authenticated {
        by: Way,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        login: Option<u64>,
    },
    /// Their session is starting: the greeter goes.
    Started,
    /// Something went wrong outside the person's answers.
    Error {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        login: Option<u64>,
        /// The last session asked for didn't start, and this is why, in
        /// the system's words, for the greeter to put under its own.
        /// None: anything else, or a daemon of an earlier build. (A
        /// greeter of one shows `reason`, which says it all.)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<String>,
    },
    /// A device connected over Remote Desktop is at the login screen
    /// (None: it has gone). While it is, [`Event::Users`] lists the
    /// enrolled person alone and [`Event::Sessions`] Olo's session alone
    /// ([`sessions::OLO`]); both are sent again, whole, when it goes.
    Remote {
        device: Option<remote::RemoteDevice>,
    },
}

impl Event {
    /// Replies to the current attempt carry the number from [`Request::Begin`].
    /// A daemon started before an upgrade can still omit it.
    pub fn login(&self) -> Option<u64> {
        match self {
            Self::Prompt { login, .. } | Self::Failed { login, .. } | Self::Authenticated { login, .. } | Self::Error { login, .. } => *login,
            // Once a session starts, the greeter must quit even if another
            // person was selected while the daemon handled Start.
            Self::Started | Self::Users { .. } | Self::Sessions { .. } | Self::Remote { .. } => None,
        }
    }
}

/// A way in: the password, typed (the one that opens the person's
/// keyring).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Way {
    Password,
}

impl Way {
    /// Its PAM service, as `data/pam` installs it.
    pub fn service(self) -> &'static str {
        match self {
            Way::Password => "olo-login",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptKind {
    /// A question whose answer isn't shown (a password).
    Secret,
    /// A question whose answer is shown.
    Visible,
    /// Words to show.
    Info,
    /// Words saying something went wrong.
    Error,
}

/// What the daemon tells a worker (a line of JSON on its input).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToWorker {
    /// The answer to its question (None: give up).
    Answer { text: Option<AnswerText> },
    /// Start the person's session: `command` with `env` added (the
    /// session's own: XDG_SESSION_DESKTOP and the rest).
    Start { command: Vec<String>, env: Vec<(String, String)> },
}

/// What a worker tells the daemon (a line of JSON on its output).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromWorker {
    Prompt {
        kind: PromptKind,
        text: String,
        /// The login has said that the account is locked (pam_faillock, in
        /// this or an earlier message), before it asked anything hidden.
        /// (Written only then: a daemon of an earlier build passes over it.)
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        locked: bool,
    },
    Authenticated,
    Failed {
        reason: String,
        /// The answers were wrong ([`pam::Pam::wrong_answer`]), and not
        /// the account refused after a right one or PAM failing. (False
        /// where a worker doesn't say; a daemon of an earlier build
        /// passes over it.)
        #[serde(default)]
        wrong: bool,
        /// Its session didn't start: why ([`Event::Error`]'s `cause`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<String>,
    },
    /// The session started (its process).
    Started {
        pid: i32,
    },
    /// The session ended (the person logged out).
    Ended,
}

/// `why` without the number Rust ends a system error's words with ("No
/// such file or directory (os error 2)"): for a person to read.
pub fn without_code(why: &str) -> &str {
    let cut = why.strip_suffix(')').and_then(|w| w.rsplit_once(" (os error "));
    cut.filter(|(_, code)| code.parse::<i32>().is_ok()).map_or(why, |(words, _)| words)
}

/// Where the daemon listens for the greeter: `OLO_LOGIN_SOCKET` (given
/// to the greeter's session), else the system's place for it.
pub fn socket_path() -> PathBuf {
    std::env::var_os("OLO_LOGIN_SOCKET").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/run/olo-login/greeter.sock"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Count answer-sized byte buffers on this test thread. A round trip
    // alone misses a second copy in the JSON parser's scratch space.
    struct CountBuffers;

    thread_local! {
        static BUFFERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[global_allocator]
    static COUNT: CountBuffers = CountBuffers;

    // SAFETY: System handles every allocation and release with the original layout.
    unsafe impl std::alloc::GlobalAlloc for CountBuffers {
        unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
            if layout.align() == 1 && layout.size() >= 2048 {
                let _ = BUFFERS.try_with(|n| n.set(n.get().wrapping_add(1)));
            }
            unsafe { std::alloc::System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
            unsafe { std::alloc::System.dealloc(ptr, layout) }
        }
    }

    #[test]
    fn an_escaped_answer_uses_one_buffer_per_receiver() {
        let prefix = "x".repeat(2048);
        let escaped = r#"\"\\\/\b\f\n\r\t\u00e9\uD83D\uDE03日"#;
        let value = format!("{prefix}\"\\/\x08\x0c\n\r\té😃日");
        let text = Some(AnswerText::from(value.as_str()));
        let line = format!(r#" "te\u0078t" : "{prefix}{escaped}" "#);
        for frame in [format!(r#"{{"login":7,{line},"type":"answer"}}"#), format!(r#"{{"type":"ans\u0077er",{line},"login":7}}"#)] {
            let wire = format!("  {frame} \r\n");
            let mut requests = messages::<Request>(wire.as_bytes());
            let mut workers = messages::<ToWorker>(wire.as_bytes());
            let before = BUFFERS.get();
            let request = requests.next().unwrap();
            let between = BUFFERS.get();
            let worker = workers.next().unwrap();
            let after = BUFFERS.get();
            assert_eq!(request, Request::Answer { text: text.clone(), login: Some(7) });
            assert_eq!(worker, ToWorker::Answer { text: text.clone() });
            assert_eq!([between - before, after - between], [1, 1]);
            assert!(!format!("{request:?} {worker:?}").contains(&prefix));
            let mut sent = Vec::new();
            write_line(&mut sent, &request).unwrap();
            assert_eq!(messages::<Request>(&sent[..]).next(), Some(request));
            assert_eq!(messages::<ToWorker>(&sent[..]).next(), Some(worker));
        }
    }

    #[test]
    fn an_invalid_escape_never_submits_a_partial_answer() {
        let prefix = "x".repeat(2048);
        for bad in [r#"\q"#, r#"\u00zz"#, r#"\u123"#, r#"\uDC00"#, r#"\uD800"#, r#"\uD800\u1234"#, "\t"] {
            let line = format!("{{\"text\":\"{prefix}\\n{bad}\",\"type\":\"answer\"}}\n{{\"type\":\"answer\",\"text\":null}}\n");
            let mut requests = messages::<Request>(line.as_bytes());
            let mut workers = messages::<ToWorker>(line.as_bytes());
            let before = BUFFERS.get();
            let request = requests.next();
            let between = BUFFERS.get();
            let worker = workers.next();
            let after = BUFFERS.get();
            assert_eq!(request, Some(Request::Answer { text: None, login: None }), "{bad:?}");
            assert_eq!(worker, Some(ToWorker::Answer { text: None }), "{bad:?}");
            assert_eq!((requests.next(), workers.next()), (None, None), "{bad:?}");
            assert!(between - before <= 1 && after - between <= 1, "{bad:?}");
        }
    }

    #[test]
    fn an_answer_with_the_wrong_tag_or_invalid_utf8_cannot_change_a_login() {
        let requests = b"{\"text\":\"a\\nb\",\"type\":\"cancel\"}\n{\"type\":\"cancel\",\"unused\":\"\xff\"}\n{\"type\":\"users\"}\n";
        assert_eq!(messages::<Request>(&requests[..]).collect::<Vec<_>>(), [Request::Users]);
        let worker = b"{\"type\":\"start\",\"text\":\"a\\nb\",\"command\":[],\"env\":[]}\n{\"type\":\"answer\",\"text\":null}\n";
        assert_eq!(messages::<ToWorker>(&worker[..]).collect::<Vec<_>>(), [ToWorker::Answer { text: None }]);
    }

    #[test]
    fn the_sender_refuses_an_oversized_serialized_answer_before_writing() {
        let mut sent = Vec::new();
        let oversized = Request::Answer { text: Some("\n".repeat(512 * 1024).as_str().into()), login: Some(1) };
        assert!(write_line(&mut sent, &oversized).is_err());
        assert!(sent.is_empty());
        write_line(&mut sent, &Request::Cancel).unwrap();
        assert_eq!(messages::<Request>(&sent[..]).collect::<Vec<_>>(), [Request::Cancel]);
    }

    #[test]
    fn the_last_complete_answer_needs_no_newline() {
        let wire = br#"{"text":"ok","type":"answer"}"#;
        assert_eq!(messages::<Request>(&wire[..]).collect::<Vec<_>>(), [Request::Answer { text: Some("ok".into()), login: None }]);
        assert_eq!(messages::<ToWorker>(&wire[..]).collect::<Vec<_>>(), [ToWorker::Answer { text: Some("ok".into()) }]);
    }

    #[test]
    fn an_oversized_answer_ends_the_stream() {
        let mut wire = br#"{"type":"answer","text":"untruncated"}"#.to_vec();
        wire.resize(1024 * 1024, b' ');
        wire.push(b'\n');
        assert!(matches!(messages::<ToWorker>(&wire[..]).next(), Some(ToWorker::Answer { text: Some(_) })));
        wire.insert(0, b' ');
        assert!(messages::<Request>(&wire[..]).next().is_none());
        let mut endless = std::io::repeat(b'x').take(2 * 1024 * 1024);
        assert!(messages::<ToWorker>(&mut endless).next().is_none());
        assert!(endless.limit() > 0);
    }

    #[test]
    fn login_answers_stay_out_of_debug_output() {
        let line = r#"{"type":"answer","text":"test answer"}"#;
        let request: Request = serde_json::from_str(line).unwrap();
        let worker: ToWorker = serde_json::from_str(line).unwrap();
        assert_eq!(serde_json::to_string(&request).unwrap(), line);
        assert_eq!(serde_json::to_string(&worker).unwrap(), line);
        assert!(!format!("{request:?} {worker:?}").contains("test answer"));
    }

    /// The greeter's and the workers' words, as a line of JSON each.
    #[test]
    fn words_are_a_line_of_json() {
        let r = Request::Begin { user: "ben".into(), login: None };
        let line = serde_json::to_string(&r).unwrap();
        assert_eq!(line, r#"{"type":"begin","user":"ben"}"#);
        assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), r);
        let e = Event::Prompt { login: None, by: Way::Password, kind: PromptKind::Secret, text: "Password:".into() };
        assert_eq!(serde_json::from_str::<Event>(&serde_json::to_string(&e).unwrap()).unwrap(), e);
        let w = ToWorker::Start { command: vec!["olo-session".into(), "--tty-udev".into()], env: vec![("XDG_SESSION_DESKTOP".into(), "olo".into())] };
        // A long answer spans reads. The next line may already be in the pipe.
        let answer = ToWorker::Answer { text: Some("a\"\n".repeat(2048).as_str().into()) };
        let mut pipe = Vec::new();
        write_line(&mut pipe, &answer).unwrap();
        write_line(&mut pipe, &w).unwrap();
        assert_eq!(messages::<ToWorker>(&pipe[..]).collect::<Vec<_>>(), [answer, w]);
        assert_eq!(Way::Password.service(), "olo-login");
    }

    /// The daemon and the greeter may be of different builds: a daemon runs
    /// until the computer restarts, and starts the greeter installed since.
    /// An earlier build's daemon doesn't say whether the password was wrong.
    /// The greeter has to see that nothing was said: read as "not wrong",
    /// every wrong password would show as some other refusal.
    #[test]
    fn a_refusal_from_an_earlier_daemon_doesnt_say_whether_it_was_the_password() {
        let failed = |wrong| Event::Failed { login: None, by: Way::Password, reason: "Authentication failure".into(), wrong };
        let earlier = r#"{"type":"failed","by":"password","reason":"Authentication failure"}"#;
        assert_eq!(serde_json::from_str::<Event>(earlier).unwrap(), failed(None));
        assert_eq!(serde_json::from_str::<Event>(&serde_json::to_string(&failed(Some(true))).unwrap()).unwrap(), failed(Some(true)));
    }
}
