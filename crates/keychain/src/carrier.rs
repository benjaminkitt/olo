//! Who carries a request for a host. Every OTalk app runs the same
//! program, so its file name can't say which app asks. Here Passwords
//! tells the shipped OTalk Rex app from the others, and reads which host
//! is behind an `op` command that Rex started.

use std::{
    fs::File,
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{app_ssh::hidden, shared};

/// Whether the file `exe` is one of these programs of this installation.
/// A program can still run after an upgrade replaced its file.
fn beside(exe: Option<&Path>, names: &[&str]) -> bool {
    let (Some(exe), Ok(this)) = (exe, std::env::current_exe()) else { return false };
    let name = exe.file_name().and_then(|name| name.to_str()).map(|name| name.trim_end_matches(" (deleted)"));
    exe.parent() == this.parent() && name.is_some_and(|name| names.contains(&name))
}

const OTALK: &[&str] = &["olo-otalk", "otalk"];

/// The lock that the shipped OTalk Rex app holds until it quits. The
/// kernel tells Passwords which process holds it.
///
/// Claim it once in a process and open its file nowhere else. Closing
/// any descriptor of that file releases the lock.
pub struct Shipped {
    _lock: File,
}

impl Shipped {
    /// The caller has checked that `app` is the folder of an installed
    /// Rex app built on the shipped one. Only the folder in the desktop's
    /// own profile can have the lock. This blocks until an earlier process
    /// of the app lets go of it or exits.
    pub fn claim(app: &Path) -> io::Result<Self> {
        let path = lock_path(&shipped_app())?;
        if lock_path(app)? != path {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let file = open_lock(&path, true)?;
        loop {
            // SAFETY: F_SETLKW reads the initialized record on this open file.
            if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLKW, &record()) } == 0 {
                return Ok(Self { _lock: file });
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

fn shipped_app() -> PathBuf {
    olo_xdg::data_dir().join("otalk/rex")
}

/// The lock is named for the folder itself, by whatever path it was
/// reached. A folder put in its place has another lock.
fn lock_path(app: &Path) -> io::Result<PathBuf> {
    let folder = std::fs::metadata(app)?;
    if !folder.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    Ok(crate::socket_path().with_extension(format!("rex-{:x}-{:x}", folder.dev(), folder.ino())))
}

fn open_lock(path: &Path, create: bool) -> io::Result<File> {
    let file = File::options().read(true).write(create).create(create).truncate(false).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    let info = file.metadata()?;
    // SAFETY: getuid can't fail.
    if !info.is_file() || info.nlink() != 1 || info.uid() != unsafe { libc::getuid() } {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

fn record() -> libc::flock {
    // SAFETY: zero initializes every field. Length 0 covers the whole file.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as _;
    lock
}

/// Whether the process `pid`, which runs the file `exe`, is the shipped
/// OTalk Rex app. A personal OTalk app, another profile, a program in
/// another folder and anything on an Agent Screen are not.
pub fn shipped(exe: Option<&Path>, pid: i32) -> bool {
    if !beside(exe, OTALK) || shared::this_screen().is_some() || shared::on_a_screen(pid) {
        return false;
    }
    let Ok(file) = lock_path(&shipped_app()).and_then(|path| open_lock(&path, false)) else { return false };
    let mut lock = record();
    // SAFETY: F_GETLK fills this record with the conflicting lock, if any.
    let asked = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut lock) };
    asked == 0 && i32::from(lock.l_type) == libc::F_WRLCK && lock.l_pid == pid
}

/// Rex gives the host's name to the `olo-op` it starts in this variable.
pub const HOST_LABEL: &str = "OLO_REX_REMOTE_HOST";
/// And which host that is in this one, as the JSON of [`OpOrigin`].
pub const HOST_ORIGIN: &str = "OLO_REX_OP_HOST";

/// Rex fills this from its own record of the connection that the request
/// came in on. Nothing that the host sends goes into it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpOrigin {
    /// Missing if Rex can't say which connection the request came in on.
    pub host: Option<OpHost>,
    /// The OTalk app that Rex runs in.
    pub app: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum OpHost {
    /// The Rex server of this computer.
    Local,
    /// A saved SSH host, with a digest of the key it proved.
    Ssh { id: String, user: String, hostname: String, port: u16, key: [u8; 32] },
    /// A host that proved no SSH key, as one connection to it. Each
    /// connection has a random ID of its own, so nothing that answers at
    /// the address later can have this one.
    Connection { id: [u8; 16] },
}

impl OpHost {
    fn valid(&self) -> bool {
        let plain = |text: &str| (1..=256).contains(&text.len()) && !text.contains(|c: char| c.is_whitespace() || hidden(c));
        match self {
            Self::Local => true,
            Self::Ssh { id, user, hostname, port, key } => !id.is_empty() && plain(user) && plain(hostname) && *port != 0 && *key != [0; 32],
            Self::Connection { id } => *id != [0; 16],
        }
    }

    /// The address as the question for SSH keys shows it.
    pub fn address(&self) -> Option<String> {
        let Self::Ssh { user, hostname, port, .. } = self else { return None };
        Some(match (*port, hostname.contains(':')) {
            (22, _) => format!("{user}@{hostname}"),
            (port, true) => format!("{user}@[{hostname}]:{port}"),
            (port, false) => format!("{user}@{hostname}:{port}"),
        })
    }
}

/// A process, told from a later one with the same number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Process {
    pub pid: i32,
    pub started: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Carrier {
    /// Olo Rex Client, as the standalone program or the shipped OTalk app.
    Rex,
    /// Rex in a personal OTalk app, for as long as that process runs.
    App { name: Option<String>, process: Process },
    /// No Rex of this installation. Its word about the host proves nothing.
    Other(String),
}

/// A host's `op` command, as the kernel and Rex describe it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostOp {
    /// The host's name in Rex.
    pub label: String,
    /// Which host or connection it is. If nothing verifies that, an
    /// approval must not outlive this command.
    pub host: Option<OpHost>,
    pub carrier: Carrier,
    pub process: Process,
}

/// The host behind the process `pid`, which runs the file `exe`. None for
/// a command that says it belongs to this computer.
pub fn host_op(exe: Option<&Path>, pid: i32) -> Option<HostOp> {
    let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let variable = |name: &str| environ.split(|b| *b == 0).find_map(|kv| kv.strip_prefix(name.as_bytes())?.strip_prefix(b"="));
    let (label, origin) = (variable(HOST_LABEL), variable(HOST_ORIGIN));
    if label.is_none() && origin.is_none() {
        return None;
    }
    let label = String::from_utf8_lossy(label.unwrap_or_default()).trim().chars().filter(|c| !hidden(*c)).take(128).collect();
    let (process, parent) = process_of(pid)?;
    let program = std::fs::read_link(format!("/proc/{parent}/exe")).ok();
    let program = program.as_deref();
    let started = process_of(parent).map(|(parent, _)| parent);
    // A process keeps its parent until the parent exits. If this one still
    // has it, the program read above is the one that started the command.
    let known = beside(exe, &["olo-op"]) && process_of(pid) == Some((process, parent));
    let origin: OpOrigin = origin.and_then(|json| serde_json::from_slice(json).ok()).unwrap_or_default();
    let carrier = match started {
        _ if known && (beside(program, &["olo-rex"]) || shipped(program, parent)) => Carrier::Rex,
        Some(process) if known && beside(program, OTALK) => {
            let name = origin.app.filter(|app| (1..=256).contains(&app.len()) && app.trim() == app && !app.contains(hidden));
            Carrier::App { name, process }
        }
        _ => Carrier::Other(std::fs::read_to_string(format!("/proc/{parent}/comm")).unwrap_or_default().trim().chars().filter(|c| !hidden(*c)).collect()),
    };
    let host = origin.host.filter(|host| host.valid() && !matches!(carrier, Carrier::Other(_)));
    Some(HostOp { label, host, carrier, process })
}

/// The process `pid` and its parent's number.
fn process_of(pid: i32) -> Option<(Process, i32)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name can hold spaces and parentheses. The state follows
    // it, then the parent. The start time is the 20th field from there.
    let fields: Vec<&str> = stat[stat.rfind(')')? + 1..].split_whitespace().collect();
    Some((Process { pid, started: fields.get(19)?.parse().ok()? }, fields.get(1)?.parse().ok()?))
}

#[cfg(test)]
mod tests;
