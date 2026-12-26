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

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub use sessions::Session;
pub use users::User;

/// What the greeter asks of the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Who can log in ([`Event::Users`]).
    Users,
    /// The desktops a session may be ([`Event::Sessions`]).
    Sessions,
    /// Log `user` in: every way in that person has is tried at once.
    Begin { user: String },
    /// The answer to the password worker's question (None: given up).
    Answer { text: Option<String> },
    /// Authenticated: start session `session` (a [`Session::id`]).
    Start { session: String },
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
        kind: PromptKind,
        text: String,
    },
    /// A way in gave up or was refused ("Sorry, that didn't work").
    Failed {
        by: Way,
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
    },
    /// Their session is starting: the greeter goes.
    Started,
    /// Something went wrong outside the person's answers.
    Error {
        reason: String,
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
    Answer { text: Option<String> },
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

    /// The greeter's and the workers' words, as a line of JSON each.
    #[test]
    fn words_are_a_line_of_json() {
        let r = Request::Begin { user: "ben".into() };
        let line = serde_json::to_string(&r).unwrap();
        assert_eq!(line, r#"{"type":"begin","user":"ben"}"#);
        assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), r);
        let e = Event::Prompt { by: Way::Password, kind: PromptKind::Secret, text: "Password:".into() };
        assert_eq!(serde_json::from_str::<Event>(&serde_json::to_string(&e).unwrap()).unwrap(), e);
        let w = ToWorker::Start { command: vec!["olo-session".into(), "--tty-udev".into()], env: vec![("XDG_SESSION_DESKTOP".into(), "olo".into())] };
        assert_eq!(serde_json::from_str::<ToWorker>(&serde_json::to_string(&w).unwrap()).unwrap(), w);
        assert_eq!(Way::Password.service(), "olo-login");
    }

    /// The daemon and the greeter may be of different builds: a daemon runs
    /// until the computer restarts, and starts the greeter installed since.
    /// An earlier build's daemon doesn't say whether the password was wrong.
    /// The greeter has to see that nothing was said: read as "not wrong",
    /// every wrong password would show as some other refusal.
    #[test]
    fn a_refusal_from_an_earlier_daemon_doesnt_say_whether_it_was_the_password() {
        let failed = |wrong| Event::Failed { by: Way::Password, reason: "Authentication failure".into(), wrong };
        let earlier = r#"{"type":"failed","by":"password","reason":"Authentication failure"}"#;
        assert_eq!(serde_json::from_str::<Event>(earlier).unwrap(), failed(None));
        assert_eq!(serde_json::from_str::<Event>(&serde_json::to_string(&failed(Some(true))).unwrap()).unwrap(), failed(Some(true)));
    }
}
