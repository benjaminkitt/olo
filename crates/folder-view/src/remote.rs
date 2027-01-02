//! The files of a remote host, as the views reach them by `rex://HOST/PATH`
//! paths (Olo Rex's hosts) or `armada://HOST/~/PATH` ones (the home of an
//! Olo Agent Armada host): listed, looked at, a folder made, renamed,
//! written, read to a local copy. A view never speaks to a host itself; the
//! app that holds it gives it a [`Remote`] for each scheme it reaches
//! ([`set`]: Tracker's speaks to Olo Rex, the Armada app's to its hosts'
//! daemons), and a path of a scheme the app has none for is said to be out
//! of reach.

use std::{
    path::PathBuf,
    sync::{OnceLock, atomic::AtomicBool},
};

use olo_files::progress::CancelWake;
use olo_kit_base::tracker::{RemoteScheme, RexPath};

use crate::fs::Entry;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostState {
    Connected,
    Connecting,
    Reconnecting,
    Disconnected,
    Error(String),
    RexNotRunning,
    Unknown,
}

impl HostState {
    pub fn from_wire(state: &str, err: Option<String>) -> Self {
        match state {
            "connected" => HostState::Connected,
            "connecting" => HostState::Connecting,
            "reconnecting" => HostState::Reconnecting,
            "disconnected" => HostState::Disconnected,
            "error" => HostState::Error(err.unwrap_or_else(|| "connection error".into())),
            _ => HostState::Unknown,
        }
    }

    pub fn is_connected(&self) -> bool {
        *self == HostState::Connected
    }

    /// Not connected yet, or not at the moment: nothing has failed.
    pub fn is_connecting(&self) -> bool {
        matches!(self, HostState::Connecting | HostState::Reconnecting)
    }
}

#[derive(Debug, Clone)]
pub struct HostInfo {
    pub label: String,
    /// The host in its file addresses. Rex supplies id:KEY where
    /// the label is shared or names this computer.
    pub authority: String,
    pub state: HostState,
}

#[derive(Debug, Clone)]
pub struct ListResult {
    pub host: String,
    pub resolved: String,
    pub free_bytes: Option<u64>,
    /// Names the host couldn't send without changing which file they name.
    pub omitted_names: u64,
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone)]
pub struct StatResult {
    pub host: String,
    pub resolved: String,
    pub exists: bool,
    pub entry: Option<Entry>,
    /// The link target as written on the host, when the helper reports it.
    pub link_target: Option<String>,
    pub endpoint_id: Option<String>,
    pub dev: Option<u64>,
    pub ino: Option<u64>,
    pub size: Option<u64>,
    pub mtime_secs: Option<i64>,
    pub mtime_nanos: Option<u32>,
    pub ctime_secs: Option<i64>,
    pub ctime_nanos: Option<u32>,
    /// `lstat` (non-following) identity fields identifying the directory entry
    /// itself (including valid and dangling symlinks) for verified removal.
    pub lstat_dev: Option<u64>,
    pub lstat_ino: Option<u64>,
    pub lstat_size: Option<u64>,
    pub lstat_mtime_secs: Option<i64>,
    pub lstat_mtime_nanos: Option<u32>,
    pub lstat_ctime_secs: Option<i64>,
    pub lstat_ctime_nanos: Option<u32>,
}

/// A remote host's files, for the views (what Tracker's `rex.rs` answers).
pub trait Remote: Send + Sync + 'static {
    /// The hosts there are, and how each is.
    fn hosts(&self) -> Result<Vec<HostInfo>, String>;
    fn host_state(&self, host: &str) -> HostState;
    fn list(&self, rex: &RexPath, hidden: bool) -> Result<ListResult, String>;
    /// [`Remote::list`], given up as soon as `cancel` is set (`wake` wakes
    /// what it waits on).
    fn list_cancellable(&self, rex: &RexPath, hidden: bool, cancel: &AtomicBool, wake: Option<&CancelWake>) -> Result<ListResult, String>;
    fn stat(&self, rex: &RexPath) -> Result<StatResult, String>;
    fn stat_cancellable(&self, rex: &RexPath, cancel: &AtomicBool, wake: Option<&CancelWake>) -> Result<StatResult, String>;
    /// A new folder (`unique`: at a free name if that one is taken): where
    /// it was made, and its item.
    fn mkdir(&self, rex: &RexPath, unique: bool) -> Result<(RexPath, Option<Entry>), String>;
    fn rename(&self, from: &RexPath, to: &RexPath, unique: bool) -> Result<RexPath, String>;
    fn write_file(&self, rex: &RexPath, unique: bool, bytes: &[u8]) -> Result<RexPath, String>;
    /// The file copied to this computer, to open: where the copy is.
    fn read_to_cache(&self, rex: &RexPath) -> Result<PathBuf, String>;
}

static REX: OnceLock<Box<dyn Remote>> = OnceLock::new();
static ARMADA: OnceLock<Box<dyn Remote>> = OnceLock::new();

/// The app's way to the remote hosts of `scheme`, given once as it starts.
pub fn set(scheme: RemoteScheme, remote: impl Remote) {
    let _ = match scheme {
        RemoteScheme::Rex => &REX,
        RemoteScheme::Armada => &ARMADA,
    }
    .set(Box::new(remote));
}

/// Whether this app can reach the hosts of Olo Rex Client.
pub(crate) fn has_rex() -> bool {
    REX.get().is_some()
}

/// What to tell the user when only the Armada address arrived, without a way to reach it.
pub fn armada_address_error() -> &'static str {
    olo_kit_base::words::tr("This address works only in Olo Agent Armada. Open the file or folder there.")
}

fn remote(scheme: RemoteScheme) -> Result<&'static dyn Remote, String> {
    let got = match scheme {
        RemoteScheme::Rex => &REX,
        RemoteScheme::Armada => &ARMADA,
    };
    got.get().map(|r| &**r).ok_or_else(|| match scheme {
        RemoteScheme::Rex => "Remote hosts can’t be reached from here.".to_owned(),
        RemoteScheme::Armada => armada_address_error().to_owned(),
    })
}

/// Olo Rex's hosts (the `rex://` root lists them).
pub fn hosts() -> Result<Vec<HostInfo>, String> {
    remote(RemoteScheme::Rex)?.hosts()
}

/// How the host of `rex` stands.
pub fn host_state(rex: &RexPath) -> HostState {
    remote(rex.scheme).map_or(HostState::Unknown, |r| r.host_state(&rex.host))
}

pub fn list(rex: &RexPath, hidden: bool) -> Result<ListResult, String> {
    remote(rex.scheme)?.list(rex, hidden)
}

pub fn list_cancellable(rex: &RexPath, hidden: bool, cancel: &AtomicBool, wake: Option<&CancelWake>) -> Result<ListResult, String> {
    remote(rex.scheme)?.list_cancellable(rex, hidden, cancel, wake)
}

pub fn stat(rex: &RexPath) -> Result<StatResult, String> {
    remote(rex.scheme)?.stat(rex)
}

pub fn stat_cancellable(rex: &RexPath, cancel: &AtomicBool, wake: Option<&CancelWake>) -> Result<StatResult, String> {
    remote(rex.scheme)?.stat_cancellable(rex, cancel, wake)
}

pub fn mkdir(rex: &RexPath, unique: bool) -> Result<(RexPath, Option<Entry>), String> {
    remote(rex.scheme)?.mkdir(rex, unique)
}

pub fn rename(from: &RexPath, to: &RexPath, unique: bool) -> Result<RexPath, String> {
    remote(from.scheme)?.rename(from, to, unique)
}

pub fn write_file(rex: &RexPath, unique: bool, bytes: &[u8]) -> Result<RexPath, String> {
    remote(rex.scheme)?.write_file(rex, unique, bytes)
}

pub fn read_to_cache(rex: &RexPath) -> Result<PathBuf, String> {
    remote(rex.scheme)?.read_to_cache(rex)
}
