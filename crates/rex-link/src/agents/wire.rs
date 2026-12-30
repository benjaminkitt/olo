//! What is said between the agents service on a host
//! (`olo-rex-link agent serve`) and those that ask it: the `olo agent`
//! command there, and the Olo desktop following it. One JSON object a
//! line, over the service's Unix socket.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::model::NativeSubagent;
use super::state::SubagentLiveState;

/// The protocol's number. A service that is asked by a later one hands
/// over: it writes down what it knows and ends, and the asker starts
/// its own build's (after an upgrade of Olo put a new helper on the
/// host, its service takes over at the first command, the children
/// untouched).
pub const PROTO: u32 = 1;

/// What is asked of the service.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Request {
    pub proto: u32,
    /// The helper stamps its release when it sends this request. A
    /// forwarded request must never supply the helper's own identity.
    /// Older helpers and development builds send no release tag.
    #[serde(default, skip_serializing)]
    pub release_tag: Option<String>,
    /// `start`, `list`, `status`, `read`, `watch`, `send`, `approve`,
    /// `stop`, `prune`, `focus` (the `olo agent` commands); `follow`
    /// (the desktop's: everything, then each change), `adopt` (children
    /// an earlier Olo's desktop kept), `policy` (which child a pane or a
    /// process is, and what it may ask of the desktop), `ping`,
    /// `retire`.
    pub op: String,
    /// The command's arguments as typed (`olo agent OP ARG…`)…
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// …or its structured form (`rex do olo.agent.OP --args '{…}'`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub obj: Option<Value>,
    /// Where it was asked from: the folder, and the Rex pane and session
    /// (`REX_BLOCK`, `REX_SESSION`) of the asking shell.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub block: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session: String,
    /// The asking process, as the service saw it connect (`SO_PEERCRED`):
    /// the service's own, never read from what was sent.
    #[serde(skip)]
    pub peer: Option<i32>,
    /// What a child with `--desktop inherit` takes of the asking shell's
    /// environment (`SSH_AUTH_SOCK`, `BROWSER`, the desktop commands'
    /// folder on `PATH`): what the desktop gave its parent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inherit: Vec<(String, String)>,
    /// True when the client is executing `send --wait`: lets the service refuse
    /// `--wait` from a minder without appending `--wait` to `args` (which
    /// earlier `PROTO == 1` services reject as an unknown `send` option).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wait: bool,
    /// Optional lower bound for standing-prompt catch-up in `watch`: prompts
    /// with `seq <= standing_after` are excluded, while prompts strictly after
    /// `standing_after` (even if evicted from the ring) remain eligible. Passed
    /// by `watch --follow` (without `--since`) and `send --wait` / `run` as an
    /// optional JSON field so held older `PROTO == 1` services ignore it cleanly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standing_after: Option<u64>,
    /// Whom a `watch`'s standing-prompt catch-up is kept for, where its
    /// arguments name nobody (`--watcher ID`): the one wait a `send
    /// --wait` or a `run` makes for a turn's end, under a label of its
    /// own, so it never shares a tab's `win:WIN` watermark with a `watch
    /// --follow` going on in the same tab (what one was told the other
    /// was not: a code review's Neon 8 and Astra 17, 2026-11-28), and a
    /// wait from outside Rex has an identity at all. Validated as
    /// `--watcher` is; optional on the wire (an earlier service ignores
    /// it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watcher: Option<String>,
    /// What the asker understands of the service's answers, by name
    /// ([`CAP_STANDING`], [`CAP_RECEIPT`], [`CAP_ESCALATION`]). Standing
    /// prompts are caught up for every watcher the service can tell by its
    /// pane, its child or its label, whatever it says here (as the build
    /// before caught up its own askers, which said nothing: round 2); a
    /// `watch --follow` is kept from prompts older than its own start by its
    /// `standing_after`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caps: Vec<String>,
}

/// [`Request::caps`]: the asker understands standing-prompt catch-up: a
/// `watch --since CURSOR` may be answered with a prompt that still stands
/// from before `CURSOR`, once for each watcher. Every asker of this build
/// says it; the service catches up every watcher it can tell all the same,
/// one that says nothing too (round 2: a gate on this word took catch-up
/// from a plain `watch --since` in a pane, which the build before had
/// given it), so it is the asker's word of what it reads, and gates nothing.
pub const CAP_STANDING: &str = "standing";

/// [`Request::caps`]: the asker says when a delivery has reached it.
/// An answer that hands over what a watermark then keeps from being
/// told again (a standing prompt caught up, from before the watch's
/// cursor: told once to each watcher) has `receipt: TOKEN` in its data;
/// once the asker has read that answer's whole line it writes
/// `ack TOKEN` ([`RECEIPT_ACK`]) on the same connection. Until then the
/// watermark is the service's alone (never on disk), and an answer never
/// read whole (the connection gone during the write, the asker killed,
/// no word within a few seconds) is put back to be told again (a code
/// review's 3 and 15, 2026-11-28: one cut off mid-write was told to
/// nobody, its retry finding it already seen). An asker that doesn't
/// say it is answered as before: seen as the answer is written.
pub const CAP_RECEIPT: &str = "receipt";

/// What an asker writes for a delivery's receipt ([`CAP_RECEIPT`]):
/// `ack TOKEN`, a line.
pub const RECEIPT_ACK: &str = "ack";

/// Only the desktop and its helper use this framing. A watch starts
/// with this marker and a space before the JSON so that a helper
/// expecting plain JSON cannot submit it when the connection closes.
pub const WATCH_RELAY: &str = "watch-receipt-v1";
pub const WATCH_RECEIVED: &[u8] = b"received\n";
pub const WATCH_HELLO_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);
pub const WATCH_REQUEST_MAX: usize = 8 << 20;
pub const WATCH_REPLY_MAX: usize = 16 << 20;

/// The receipt token stays on the host. The desktop confirms a
/// complete answer on the same channel, only when the service held it.
#[derive(Debug, Serialize, Deserialize)]
pub struct WatchDelivery {
    pub held: bool,
    pub answer: Response,
}

/// What the service writes the moment it has read a request and is
/// about to do what it asks, before the answer: an empty line. An asker
/// whose connection ends before it knows nothing was done (it asks the
/// next service, whatever it asked); one whose connection ends after it
/// and before the answer doesn't know what was, and says so rather than
/// ask twice for something that mustn't happen twice.
pub const TAKEN: &str = "";

/// The service's answer to everything but `follow`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stdout: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stderr: String,
    /// The command's status (0 where `ok`).
    #[serde(default)]
    pub code: i32,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub data: Value,
}

impl Response {
    pub fn ok(stdout: String, data: Value) -> Self {
        Self { ok: true, stdout, stderr: String::new(), code: 0, data }
    }

    /// A refusal or failure: `what` is the command's name (`olo agent
    /// WHAT: …`), 1 a failure, 2 a mistake in what was asked, 69 what
    /// can't be done from here.
    pub fn err(what: &str, msg: impl AsRef<str>, code: i32) -> Self {
        Self { ok: false, stdout: String::new(), stderr: format!("olo agent {what}: {}\n", msg.as_ref()), code, data: Value::Null }
    }
}

/// A child as the service tells it to one that follows: what is kept
/// of it, and how it stands now.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentView {
    #[serde(flatten)]
    pub entry: NativeSubagent,
    pub state: SubagentLiveState,
    #[serde(default)]
    pub summary: Option<String>,
    /// Rex shows a quiet Codex prompt as busy while the host sees an
    /// open turn. A new child also starts in Working, with no such evidence.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub codex_turn: bool,
}

/// [`Request::caps`] of a `follow`: the follower is sent [`Told`] lines
/// too, beside the frames: each escalation, once, as it is written.
pub const CAP_ESCALATION: &str = "escalation";

/// [`Request::caps`] of a `follow` of everything (the desktop's): the
/// follower is told the tabs agents made themselves too
/// ([`SubagentRegistry::tabs`](super::SubagentRegistry::tabs)), each as
/// a record with [`NativeSubagent::tab`](super::NativeSubagent::tab)
/// set, and knows one from a child: it draws it under its parent and
/// asks nothing of its record (what its pane may do of the desktop is
/// asked of the service, as for any pane that is no child's). A follower
/// that doesn't say so is told none: one of before would take a tab for
/// a child.
pub const CAP_TABS: &str = "tabs";

/// A line a follower is sent beside the [`Frame`]s where it asked for
/// them ([`CAP_ESCALATION`]): a line of its own, tagged as frames are,
/// that a follower of before (which reads frames alone, and passes over
/// a line that isn't one) is never sent and could pass over all the same.
/// Not a kind of `Frame`: what reads frames knows every kind of them.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Told {
    /// An escalation (`olo agent escalate`: a minder's word for the parent
    /// of what it couldn't judge, or a child's own), the moment it is
    /// written: the event whole, its `seq` the cursor to watch on from,
    /// its `parent_window_id` and `ancestor_windows` whose it is to see
    /// (Astra R2 #3, 2026-11-28: a shared minder's escalation of a worker's
    /// open approval reached no follower, Rex showed nothing, and the
    /// worker's own approval stayed kept back as the minder's).
    Escalation { event: Box<super::SubagentEvent> },
    /// Escalations after `after` were let go of before they could be told
    /// (the follower fell behind further than the service keeps them in
    /// memory, and the event log's ring has moved on past some of them):
    /// what is left of them is a `watch --on escalation --since AFTER` away.
    /// Never silence where something was missed (Astra, round 1).
    Gap { after: u64 },
}

/// In a service's folder ([`Paths::dir`]): the file of the helper whose
/// service last began to serve (its whole path). While a hold is there
/// (`~/.local/state/olo/host-upgrade.hold`), a service that has ended by
/// itself is started again as that build, whichever build asks next: the
/// hold holds the build, running or not (it held only one that ran, and a
/// later build's asker started its own in the ended one's place).
pub const SERVING_BUILD: &str = "serving-build";

/// What a follower is sent: everything once, then each change.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Frame {
    /// Every child the service knows, the exited it keeps too.
    Snapshot { proto: u32, cursor: u64, agents: Vec<AgentView> },
    /// A child started, changed or exited.
    Agent { agent: Box<AgentView> },
    /// A child's record was removed (`prune`).
    Gone { id: String },
}

/// Where a service keeps its things, for the Rex server at `server`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    /// Its folder under the account's state.
    pub dir: PathBuf,
    pub registry: PathBuf,
    pub events: PathBuf,
    /// Held by the one service that runs.
    pub lock: PathBuf,
    pub log: PathBuf,
    /// Where it listens.
    pub socket: PathBuf,
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3))
}

/// The account's own runtime folder, whatever the environment says: a
/// command in a Rex pane and one run over SSH (which may have no
/// `XDG_RUNTIME_DIR`) must find the same socket.
fn runtime_dir(uid: u32) -> Option<PathBuf> {
    let dir = PathBuf::from(format!("/run/user/{uid}"));
    dir.is_dir().then_some(dir)
}

/// Where the service keeps what it knows: under the home, and nowhere
/// `XDG_STATE_HOME` says. The socket is the account's (its runtime
/// folder), and what is kept must be found from the same root by
/// everyone who finds the socket: a test session with a state folder of
/// its own and the account's runtime folder started a service on the
/// live socket over an empty folder, and four agents hours into their
/// work were nobody's children for two minutes (2026-11-26).
fn state_home(home: &Path) -> PathBuf {
    home.join(".local/state")
}

/// The account's own home as the system has it (its line in
/// /etc/passwd). None where the system keeps its accounts elsewhere.
fn account_home(uid: u32) -> Option<PathBuf> {
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        let (_name, _x, id, _gid, _gecos, home) = (fields.next()?, fields.next()?, fields.next()?, fields.next()?, fields.next()?, fields.next()?);
        (id.parse::<u32>().ok()? == uid && !home.is_empty()).then(|| PathBuf::from(home))
    })
}

/// True when `val` selects an isolated test/sandbox agents directory, matching
/// [`Paths::of`]'s own rule (only an absolute `OLO_REX_AGENTS_DIR` path redirects
/// state away from the live account service).
pub fn is_isolated_agents_dir(val: Option<&std::ffi::OsStr>) -> bool {
    val.map(Path::new).is_some_and(Path::is_absolute)
}

impl Paths {
    /// For the Rex server whose socket is `server`, in the account
    /// whose home is `home` and number is `uid`. `OLO_REX_AGENTS_DIR`
    /// puts all of it in one folder (Olo's own tests).
    pub fn of(server: &Path, home: &Path, uid: u32) -> Self {
        let key = format!("{:016x}", fnv(server.as_os_str().as_encoded_bytes()));
        if let Some(dir) = std::env::var_os("OLO_REX_AGENTS_DIR").filter(|v| is_isolated_agents_dir(Some(v.as_os_str()))).map(PathBuf::from) {
            let dir = dir.join(&key);
            return Self { registry: dir.join("registry.json"), events: dir.join("events.jsonl"), lock: dir.join("lock"), log: dir.join("service.log"), socket: dir.join("sock"), dir };
        }
        let dir = state_home(home).join("olo/rex-agents").join(&key);
        // (A home that isn't the account's own, a sandbox's or a test's,
        // has a socket of its own beside the account's: whoever is given
        // another home never reaches, nor starts, the account's service.)
        let theirs = account_home(uid).is_none_or(|own| own == home);
        let name = if theirs { format!("{key}.sock") } else { format!("{key}-{:016x}.sock", fnv(home.as_os_str().as_encoded_bytes())) };
        let socket = match runtime_dir(uid) {
            Some(rt) => rt.join("olo-rex-agents").join(name),
            None => dir.join("sock"),
        };
        Self { registry: dir.join("registry.json"), events: dir.join("events.jsonl"), lock: dir.join("lock"), log: dir.join("service.log"), socket, dir }
    }
}

/// The local Rex server's socket: `REX_SERVER_SOCKET` where set, else
/// the first that is there of the places Rex puts it.
pub fn server_socket(home: &Path, uid: u32) -> Option<PathBuf> {
    if let Some(named) = std::env::var_os("REX_SERVER_SOCKET").filter(|s| !s.is_empty()) {
        let named = named.to_string_lossy().into_owned();
        return Some(PathBuf::from(named.strip_prefix("unix://").unwrap_or(&named)));
    }
    let mut places = vec![PathBuf::from(format!("/run/user/{uid}/rex/server.sock"))];
    if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute()) {
        places.push(rt.join("rex/server.sock"));
        places.push(rt.join("rex/rex.sock"));
    }
    places.push(home.join(".local/state/rex/server.sock"));
    places.push(home.join(".local/state/rex/rex.sock"));
    places.push(PathBuf::from("/run/rex/server.sock"));
    places.into_iter().find(|p| {
        use std::os::unix::fs::FileTypeExt as _;
        std::fs::metadata(p).is_ok_and(|m| m.file_type().is_socket())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a service keeps is found from the home, the same by
    /// everyone who finds its socket (never from `XDG_STATE_HOME`); and
    /// a home that isn't the account's own has a socket of its own, so
    /// nobody given another home reaches or starts the account's service.
    #[test]
    fn the_socket_and_what_is_kept_are_found_from_the_same_home() {
        use std::os::unix::fs::MetadataExt as _;
        if std::env::var_os("OLO_REX_AGENTS_DIR").is_some() {
            return;
        }
        let uid = std::fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(0);
        let server = Path::new("/run/user/1/rex/server.sock");
        let Some(own) = account_home(uid) else { return };
        let mine = Paths::of(server, &own, uid);
        assert_eq!(mine.dir.parent().unwrap(), own.join(".local/state/olo/rex-agents"), "under the home, whatever XDG_STATE_HOME says");
        let key = mine.dir.file_name().unwrap().to_string_lossy().into_owned();
        let other = Paths::of(server, Path::new("/var/tmp/another-home"), uid);
        assert_eq!(other.dir, Path::new("/var/tmp/another-home/.local/state/olo/rex-agents").join(&key));
        if mine.socket.parent() != Some(mine.dir.as_path()) {
            // (Where there is a runtime folder: the account's is named by the key alone.)
            assert_eq!(mine.socket.file_name().unwrap().to_string_lossy(), format!("{key}.sock"));
            assert_ne!(other.socket, mine.socket, "another home's is another socket");
            assert!(other.socket.file_name().unwrap().to_string_lossy().starts_with(&format!("{key}-")));
        }
    }

    #[test]
    fn a_request_and_an_answer_are_one_line_each() {
        let req = Request { proto: PROTO, op: "send".into(), args: vec!["sa-1".into(), "two\nlines".into()], cwd: "/w".into(), block: "block:1".into(), ..Default::default() };
        let line = serde_json::to_string(&req).unwrap();
        assert!(!line.contains('\n'), "{line}");
        let back: Request = serde_json::from_str(&line).unwrap();
        assert_eq!(back.args[1], "two\nlines");
        assert_eq!(back.block, "block:1");
        // (What an older asker leaves out is nothing.)
        let bare: Request = serde_json::from_str(r#"{"proto":1,"op":"list"}"#).unwrap();
        assert!(bare.args.is_empty() && bare.obj.is_none() && bare.inherit.is_empty());
        let no = Response::err("stop", "no such child", 1);
        assert_eq!(no.stderr, "olo agent stop: no such child\n");
        assert_eq!(serde_json::from_str::<Response>(&serde_json::to_string(&no).unwrap()).unwrap().code, 1);
    }

    #[test]
    fn a_server_has_a_folder_and_a_socket_of_its_own() {
        let (a, b) = (Paths::of(Path::new("/run/user/1000/rex/server.sock"), Path::new("/home/a"), 4_000_000_000), Paths::of(Path::new("/var/tmp/x/rex.sock"), Path::new("/home/a"), 4_000_000_000));
        assert_ne!(a.dir, b.dir);
        assert_ne!(a.socket, b.socket);
        // (No runtime folder for that account: beside the registry.)
        assert_eq!(a.socket, a.dir.join("sock"));
        assert!(a.registry.starts_with(&a.dir) && a.events.starts_with(&a.dir) && a.lock.starts_with(&a.dir));
        // (The same for whoever asks, in a pane or over SSH.)
        assert_eq!(a, Paths::of(Path::new("/run/user/1000/rex/server.sock"), Path::new("/home/a"), 4_000_000_000));
    }
}
