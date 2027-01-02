//! Opening the Rex client from another program of the desktop.
//!
//! There are two clients: the standalone one (`olo-rex`) and the Rex app
//! that ships with OTalk (run by `olo-otalk`). They do the same work, so
//! a program asks for Rex here and names neither. Each hands a second
//! launch to the copy that already runs. One command line therefore
//! starts a client or reaches it, and nothing here has to know which.
//! Both can run at once, and each connects to the saved hosts on its own.
//!
//! No [`Request`] runs a command, types into a terminal or connects a
//! host. The notification service relies on that.

use std::{
    ffi::OsString,
    fmt, fs, io,
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

use olo_xdg::experimental::{is_otalk_id, otalk_enabled, otalk_program};
use serde::Deserialize;

pub use crate::serving::Client;
use crate::{Ask, HostRow, Light, Page, Profile, Tell, serving};

const STANDALONE: &str = "olo-rex";

/// Marks a host's name as its key (`KEY_AUTHORITY` in `apps/rex`).
const KEY: &str = "id:";

/// A client that hasn't refused a request by now has taken it.
const REFUSES_WITHIN: Duration = Duration::from_millis(1500);

/// A client that hasn't said by now how its hosts stand is stuck. It has
/// the answer in memory.
const ANSWERS_WITHIN: Duration = Duration::from_secs(1);

/// What to open. A client can show a session or a pane only while it is
/// connected to the host, and the other client may not be: see [`open_in`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// The client itself, in front.
    Client,
    /// A host as `rex://HOST/…` names it: by its label, or `id:KEY`. (A
    /// key on its own could be another host's label.)
    Host { host: String },
    /// A session, by its host's key and its own ID.
    Session { host: String, session: String },
    /// A pane, by its session and its block's ID.
    Pane { host: String, session: String, block: String },
    /// A folder of this computer, in a new session.
    Folder(PathBuf),
    /// A `rex://` link that the client takes itself. Tracker has those
    /// that name a file or a folder.
    Link(String),
}

impl Request {
    /// The request that these `olo-rex` arguments make: `--show`,
    /// `--focus-host HOST`, `--session HOST SESSION` or `--focus-block
    /// HOST SESSION BLOCK`. Any other option, a missing word or an extra
    /// one is None. A program can therefore pass on words that came from
    /// somewhere else, such as a notification's.
    pub fn from_args(args: &[String]) -> Option<Self> {
        let word = |word: &String| (!word.is_empty() && !word.starts_with('-') && !word.contains('\0')).then(|| word.clone());
        let (option, words) = args.split_first()?;
        Some(match (option.as_str(), words) {
            ("--show", []) => Self::Client,
            // (Rex's own notifications give the key alone.)
            ("--focus-host", [host]) => Self::Host { host: word(host).map(|key| if key.starts_with(KEY) { key } else { keyed(&key) })? },
            ("--session", [host, session]) => Self::Session { host: word(host)?, session: word(session)? },
            ("--focus-block", [host, session, block]) => Self::Pane { host: word(host)?, session: word(session)?, block: word(block)? },
            _ => return None,
        })
    }

    fn standalone(&self) -> Result<Vec<OsString>, Error> {
        let words = match self {
            Self::Client => vec!["--show"],
            Self::Host { host } => vec!["--focus-host", host],
            Self::Session { host, session } => vec!["--session", host, session],
            Self::Pane { host, session, block } => vec!["--focus-block", host, session, block],
            Self::Folder(dir) => vec!["--dir", folder(dir)?],
            Self::Link(link) => match link.as_str() {
                "rex://settings" => vec!["--settings"],
                "rex://diagnostics" => vec!["--diagnostics"],
                "rex://pairing" => vec!["--qr"],
                _ => return Err(Error::Unsupported),
            },
        };
        Ok(words.into_iter().map(OsString::from).collect())
    }

    /// The link or the folder that the OTalk client opens for this.
    fn otalk(&self) -> Result<String, Error> {
        Ok(match self {
            Self::Client => "rex://show".to_owned(),
            Self::Host { host } => place(&[("host", host)]),
            Self::Session { host, session } => place(&[("host", &keyed(host)), ("session", session)]),
            Self::Pane { host, session, block } => place(&[("host", &keyed(host)), ("session", session), ("block", block)]),
            Self::Folder(dir) => folder(dir)?.to_owned(),
            Self::Link(link) if link.starts_with("rex://") => link.clone(),
            Self::Link(_) => return Err(Error::Unsupported),
        })
    }
}

/// A host by its key, and by nothing else.
fn keyed(key: &str) -> String {
    format!("{KEY}{key}")
}

/// Both clients read a folder's path as text.
fn folder(dir: &Path) -> Result<&str, Error> {
    dir.to_str().filter(|_| dir.is_absolute()).ok_or(Error::Unsupported)
}

/// The link the OTalk client shows a place by. Its parser is in
/// `apps/rex/src/files/activation.rs`.
fn place(fields: &[(&str, &String)]) -> String {
    let mut link = "rex://show".to_owned();
    for (i, (name, value)) in fields.iter().enumerate() {
        link.push(if i == 0 { '?' } else { '&' });
        link.push_str(name);
        link.push('=');
        for byte in value.bytes() {
            match byte {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => link.push(byte.into()),
                _ => link.push_str(&format!("%{byte:02X}")),
            }
        }
    }
    link
}

/// Why nothing opened.
#[derive(Debug)]
pub enum Error {
    /// The client can't start here. From [`open`], neither can.
    Missing,
    /// The request is the OTalk client's, and OTalk is off.
    OtalkOff,
    /// The client has no way to take this link or folder.
    Unsupported,
    /// The system didn't run the program.
    Start(io::Error),
    /// The program refused. It wrote why to the journal.
    Failed,
    /// Only the person can open the client this window came from: see
    /// [`opened_by`].
    OtherProfile,
}

impl Error {
    /// What to tell the person, in English. The kit's `words::tr` has it
    /// in their language.
    pub fn message(&self) -> &'static str {
        match self {
            Self::Missing => {
                /* words */
                "Olo Rex Client isn’t installed."
            }
            Self::OtalkOff => {
                /* words */
                "Enable OTalk in Preferences ▸ Experimental first."
            }
            Self::Start(_) => {
                /* words */
                "Olo Rex Client couldn’t start."
            }
            Self::Unsupported | Self::Failed => {
                /* words */
                "Olo Rex Client couldn’t open this."
            }
            Self::OtherProfile => {
                /* words */
                "Reopen Olo Rex Client (otalk) with the same profile to reconnect this window."
            }
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.message())?;
        if let Self::Start(why) = self { write!(f, " {why}") } else { Ok(()) }
    }
}

impl std::error::Error for Error {}

/// Open `request` in a running client that is connected to its host, else
/// in the one that [`available`] picks, and say which that was. On a
/// worker, never on a window's thread: this waits until the client has
/// taken the request, three and a half seconds at most.
pub fn open(request: &Request) -> Result<Client, Error> {
    let client = connected(request).or_else(available).ok_or(Error::Missing)?;
    send(client, request)?;
    Ok(client)
}

/// Open `request` in `client` and no other. The two clients share the
/// desktop's saved hosts, but each connects to them on its own. A session
/// or a pane that one client has shown goes back to that one: the other
/// may not be connected to its host. On a worker, as [`open`].
pub fn open_in(client: Client, request: &Request) -> Result<(), Error> {
    if client == Client::Otalk && !otalk_enabled() {
        return Err(Error::OtalkOff);
    }
    if !can_start(client) {
        return Err(Error::Missing);
    }
    send(client, request)
}

/// Open `request` for a window with the names `names` ([`opened_by`]).
/// A window that a client opened talks to that client alone, so no other
/// one would do. On a worker, as [`open`].
pub fn open_for(names: Profile, base: &Path, request: &Request) -> Result<(), Error> {
    match opened_by(names, base) {
        Some(client) => open_in(client, request),
        None if names == Profile::Desktop => open(request).map(drop),
        None => Err(Error::OtherProfile),
    }
}

/// The client [`open`] uses if none is connected to the request's host:
/// the one that serves the desktop, else the one used last, else the OTalk
/// one, else the standalone one. One that can't start is passed over.
/// None: neither can.
pub fn available() -> Option<Client> {
    let order = [serving::current().map(|now| now.client), serving::last_used(), Some(Client::Otalk), Some(Client::Standalone)];
    // (With no other client here, OTalk's installs itself as it opens.)
    order.into_iter().flatten().find(|&client| can_start(client)).or_else(|| (otalk_enabled() && program(Client::Otalk).is_some() && app() == App::New).then_some(Client::Otalk))
}

/// The running client that is connected to the host `request` is on. If
/// both are, the one that serves the desktop. None: neither is, no client
/// runs, or the request is on no host.
fn connected(request: &Request) -> Option<Client> {
    let host = match request {
        Request::Host { host } => host.clone(),
        Request::Session { host, .. } | Request::Pane { host, .. } => keyed(host),
        Request::Client | Request::Folder(_) | Request::Link(_) => return None,
    };
    let clients = match serving::current()?.client {
        Client::Standalone => [Client::Standalone, Client::Otalk],
        Client::Otalk => [Client::Otalk, Client::Standalone],
    };
    clients.into_iter().find(|&client| is_connected(client, &host) && can_start(client))
}

/// Whether `client` runs and is connected to `host`. It says how each of
/// its hosts stands on its own manage socket as soon as it is asked.
fn is_connected(client: Client, host: &str) -> bool {
    let base = crate::socket_path();
    let (tell, told) = mpsc::channel();
    let heard = move |said: Tell| {
        if let Tell::Hosts(hosts) = said {
            let _ = tell.send(hosts);
        }
    };
    let Some(asked) = own(client, &base).and_then(|names| crate::Client::connect_at(&names.endpoint(&base), heard, || {})) else { return false };
    let named = |row: &HostRow| match host.strip_prefix(KEY) {
        Some(key) => row.key == key,
        // (An old bookmark has a key without the mark.)
        None => row.name.eq_ignore_ascii_case(host) || row.key == host,
    };
    asked.say(&Ask::Show(vec![Page::Hosts])) && told.recv_timeout(ANSWERS_WITHIN).is_ok_and(|hosts| hosts.rows.iter().any(|row| row.light == Light::On && named(row)))
}

/// Whether `client` can open anything here. The OTalk one can't while
/// OTalk is off, nor while its app is disabled or not installed. This
/// reads the disk, so a window asks on a worker.
pub fn can_start(client: Client) -> bool {
    program(client).is_some() && (client == Client::Standalone || otalk_enabled() && app() == App::Ready)
}

/// The client that opened a window of another program, by the names it
/// gave the window: its own, beside the ordinary one at `base`. None: the
/// desktop opened the window, or a client did that can't be started from
/// here. That is an OTalk one in another profile, or a personal app. This
/// reads the disk, so a window asks as it starts.
pub fn opened_by(names: Profile, base: &Path) -> Option<Client> {
    [Client::Standalone, Client::Otalk].into_iter().find(|&client| names != Profile::Desktop && own(client, base) == Some(names))
}

/// The names `client` answers at beside the ordinary one at `base`, also
/// while the other client serves the desktop. None: OTalk has no profile
/// here yet.
fn own(client: Client, base: &Path) -> Option<Profile> {
    let scope = match client {
        Client::Standalone => Profile::standalone().to_owned(),
        // (`HostedRex::prepare` in `apps/rex` has this folder.)
        Client::Otalk => profile().canonicalize().ok()?.join("rex/terminal"),
    };
    Some(Profile::for_endpoint(Some(&scope), base))
}

fn program(client: Client) -> Option<PathBuf> {
    olo_xdg::find_program(match client {
        Client::Standalone => STANDALONE,
        Client::Otalk => otalk_program(),
    })
}

fn send(client: Client, request: &Request) -> Result<(), Error> {
    let args = match client {
        Client::Standalone => request.standalone()?,
        // (`bundled` installs the app on the way.)
        Client::Otalk => [if app() == App::New { "bundled" } else { "open" }, "rex", &request.otalk()?].map(OsString::from).into(),
    };
    let mut argv = vec![program(client).ok_or(Error::Missing)?.into_os_string()];
    argv.extend(args);
    match olo_xdg::open::spawn_watched(&argv, REFUSES_WITHIN) {
        Ok(Some(status)) if !status.success() => Err(Error::Failed),
        Ok(_) => Ok(()),
        Err(why) => Err(Error::Start(why)),
    }
}

/// How the shipped app stands in the desktop's own OTalk profile.
#[derive(PartialEq, Eq)]
enum App {
    /// Nobody has opened it yet.
    New,
    Ready,
    /// Disabled or removed there.
    Off,
}

fn profile() -> PathBuf {
    olo_xdg::data_dir().join("otalk")
}

fn app() -> App {
    // (Of the receipt `otalk-package` keeps.)
    #[derive(Deserialize)]
    struct Receipt {
        installed: bool,
        enabled: bool,
    }
    match fs::read(profile().join("rex/active.json")) {
        Ok(text) if serde_json::from_slice::<Receipt>(&text).is_ok_and(|app| app.installed && app.enabled) => App::Ready,
        Err(e) if e.kind() == io::ErrorKind::NotFound => App::New,
        _ => App::Off,
    }
}

/// The desktop entry that `client` posts its notifications under. None:
/// OTalk has no profile on this desktop, so its client has posted none.
pub fn entry(client: Client) -> Option<String> {
    match client {
        Client::Standalone => Some(STANDALONE.to_owned()),
        Client::Otalk => otalk_entry(),
    }
}

/// Which client posts its notifications under this desktop entry. A
/// personal OTalk app, a preview and an app of another profile have IDs
/// of their own and aren't a client here, whatever they're called. This
/// reads a name that any program can give. It doesn't say who gave it.
pub fn entry_client(desktop_entry: &str) -> Option<Client> {
    let asked = desktop_entry.trim_end_matches(".desktop");
    let client = if is_otalk_id(asked) { Client::Otalk } else { Client::Standalone };
    (entry(client)? == asked).then_some(client)
}

/// The ID that `instance` in `apps/otalk/src/launcher.rs` gives the
/// shipped app in the desktop's own profile, opened neither safely nor
/// privately.
fn otalk_entry() -> Option<String> {
    let digest = |bytes: &[u8]| blake3::hash(bytes).to_hex()[..24].to_owned();
    let root = profile().canonicalize().ok()?;
    let key = digest(root.as_os_str().as_encoded_bytes());
    Some(format!("olo.otalk.{}", digest(format!("{key}:rex:false:false").as_bytes())))
}

#[cfg(test)]
mod tests;
