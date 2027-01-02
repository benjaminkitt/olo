//! Opening the Rex client from another program of the desktop.
//!
//! There are two clients: the standalone one (`olo-rex`) and the Rex app
//! that ships with OTalk (run by `olo-otalk`). They do the same work, so
//! a program asks for Rex here and names neither. Each hands a second
//! launch to the copy that already runs. One command line therefore
//! starts a client or reaches it, and nothing here has to know which.
//!
//! Only one of the two runs at a time ([`crate::serving`]), and a request
//! goes to that one. A client that another program starts beside it all the
//! same passes the request on, and ends.
//!
//! No [`Request`] runs a command, types into a terminal or connects a
//! host. The notification service relies on that.

use std::{
    ffi::OsString,
    fmt, fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use olo_xdg::experimental::{is_otalk_id, otalk_enabled, otalk_program};
use serde::Deserialize;

pub use crate::serving::Client;
use crate::{Profile, serving};

const STANDALONE: &str = "olo-rex";

/// Both clients take this.
const QUICK_TERMINAL: &str = "--quick-terminal";

/// Marks a host's name as its key (`KEY_AUTHORITY` in `apps/rex`).
const KEY: &str = "id:";

/// A client that hasn't refused a request by now has taken it.
const REFUSES_WITHIN: Duration = Duration::from_millis(1500);

/// What to open. A client can show a session or a pane only while it is
/// connected to the host.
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
    /// Quick Terminal, shown or put away as its shortcut does.
    QuickTerminal,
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

    /// The arguments that `client` takes for this, from its own program or
    /// at its launch socket. Other programs call [`open`], which knows them.
    pub fn args(&self, client: Client) -> Result<Vec<String>, Error> {
        match client {
            Client::Standalone => self.standalone(),
            Client::Otalk => self.otalk().map(|arg| vec![arg]),
        }
    }

    fn standalone(&self) -> Result<Vec<String>, Error> {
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
            Self::QuickTerminal => vec![QUICK_TERMINAL],
        };
        Ok(words.into_iter().map(str::to_owned).collect())
    }

    /// The link, the folder or the option that the OTalk client takes for
    /// this.
    fn otalk(&self) -> Result<String, Error> {
        Ok(match self {
            Self::Client => "rex://show".to_owned(),
            Self::Host { host } => place(&[("host", host)]),
            Self::Session { host, session } => place(&[("host", &keyed(host)), ("session", session)]),
            Self::Pane { host, session, block } => place(&[("host", &keyed(host)), ("session", session), ("block", block)]),
            Self::Folder(dir) => folder(dir)?.to_owned(),
            Self::Link(link) if link.starts_with("rex://") => link.clone(),
            Self::Link(_) => return Err(Error::Unsupported),
            Self::QuickTerminal => QUICK_TERMINAL.to_owned(),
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
    /// Neither client can start here.
    Missing,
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

/// Open `request` in the client that [`available`] picks, and say which
/// that was. On a worker, never on a window's thread: this waits until the
/// client has taken the request, a second and a half at most.
pub fn open(request: &Request) -> Result<Client, Error> {
    let client = available().ok_or(Error::Missing)?;
    send(client, request)?;
    Ok(client)
}

/// Open `request` for a window with the names `names`: in the client that
/// [`open`] picks, whichever of the two opened the window. A window of
/// another OTalk profile or a personal app talks to that client alone, so
/// no other one would do. On a worker, as [`open`].
pub fn open_for(names: Profile, base: &Path, request: &Request) -> Result<(), Error> {
    if names != Profile::Desktop && opened_by(names, base).is_none() {
        return Err(Error::OtherProfile);
    }
    open(request).map(drop)
}

/// Where the client of a window with the names `names` answers now, beside
/// the ordinary name at `base`. A person can quit the client that opened
/// the window and open the other one, and the window goes on with that one.
/// This reads the disk.
pub fn endpoint(names: Profile, base: &Path) -> PathBuf {
    let running = || own(serving::current()?.client, base);
    opened_by(names, base).and_then(|_| running()).unwrap_or(names).endpoint(base)
}

/// The client [`open`] uses: the one that runs, else the one used last,
/// else the OTalk one, else the standalone one. One that can't start is
/// passed over. None: neither can.
pub fn available() -> Option<Client> {
    let order = [serving::current().map(|now| now.client), serving::last_used(), Some(Client::Otalk), Some(Client::Standalone)];
    // (With no other client here, OTalk's installs itself as it opens.)
    order.into_iter().flatten().find(|&client| can_start(client)).or_else(|| (otalk_enabled() && program(Client::Otalk).is_some() && app() == App::New).then_some(Client::Otalk))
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

/// The names `client` answers at beside the ordinary one at `base`. None:
/// OTalk has no profile here yet.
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
    let mut args = request.args(client)?;
    if client == Client::Otalk {
        // (`bundled` installs the app on the way.)
        args.splice(..0, [if app() == App::New { "bundled" } else { "open" }, "rex"].map(str::to_owned));
    }
    let mut argv = vec![program(client).ok_or(Error::Missing)?.into_os_string()];
    argv.extend(args.into_iter().map(OsString::from));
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
