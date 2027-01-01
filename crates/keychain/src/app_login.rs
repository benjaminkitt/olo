//! One saved sign-in for a native OTalk connection. Passwords owns the
//! picker, the permission and the item. An installed app gets no item ID,
//! field selector, ticket or general read operation.

use super::{Incoming, Request, Response, app_ssh};
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    collections::HashSet,
    fmt,
    io::{BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

pub const MAX_LABEL: usize = 256;
pub const MAX_GRANTS: usize = 256;
pub const MAX_PASSWORD: usize = 64 * 1024;

/// A wakeup for native Review Access windows. Always ask Passwords again.
pub fn policy_path() -> std::path::PathBuf {
    super::socket_path().with_added_extension("app-login")
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Owner {
    pub installation: [u8; 16],
    pub epoch: u64,
    pub app_id: String,
    pub app: String,
}

impl Owner {
    pub fn valid(&self) -> bool {
        app_ssh::valid_app(self.installation, self.epoch, &self.app_id, &self.app)
    }

    /// Review and removal include older revisions. Signing in requires
    /// equality of the entire Scope, including the epoch and app name.
    pub fn same_installation(&self, other: &Self) -> bool {
        self.installation == other.installation && self.app_id == other.app_id
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Engine {
    PostgreSql,
    MySql,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Purpose {
    /// SHA-256 of the verified leaf certificate in DER form.
    RemoteDesktop { domain: String, certificate: [u8; 32] },
    /// SQLx must verify the server certificate and hostname on every connection.
    Database { engine: Engine, database: String },
    /// The saved Rex host and the same verified key identity used by AppSsh.
    RexSsh { host_id: String, host_key: [u8; 32] },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub owner: Owner,
    pub hostname: String,
    pub port: u16,
    pub user: String,
    pub purpose: Purpose,
}

pub fn valid_label(value: &str) -> bool {
    (1..=MAX_LABEL).contains(&value.len()) && value.trim() == value && !value.contains(app_ssh::hidden)
}

impl Scope {
    pub fn valid(&self) -> bool {
        if !self.owner.valid() || !valid_label(&self.user) || !app_ssh::hostname(&self.hostname) || self.port == 0 {
            return false;
        }
        match &self.purpose {
            Purpose::RemoteDesktop { domain, certificate } => *certificate != [0; 32] && (domain.is_empty() || valid_label(domain)) && !domain.contains('\\') && !self.user.contains('\\'),
            Purpose::Database { database, .. } => valid_label(database),
            Purpose::RexSsh { host_id, host_key } => *host_key != [0; 32] && app_ssh::valid_endpoint(&self.user, &self.hostname, self.port, host_id),
        }
    }

    pub fn account(&self) -> String {
        match &self.purpose {
            Purpose::RemoteDesktop { domain, .. } if !domain.is_empty() => format!("{domain}\\{}", self.user),
            _ => self.user.clone(),
        }
    }

    pub fn destination(&self) -> String {
        if self.hostname.contains(':') { format!("[{}]:{}", self.hostname, self.port) } else { format!("{}:{}", self.hostname, self.port) }
    }
}

/// A protected Review Access row. The ID can only remove this permission.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub id: [u8; 16],
    pub scope: Scope,
    pub login: String,
}

impl Grant {
    pub fn valid(&self) -> bool {
        self.id != [0; 16] && self.scope.valid() && valid_label(&self.login)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Query {
    Use { scope: Scope },
    Review { owner: Owner },
    Revoke { owner: Owner, grant: [u8; 16] },
}

impl Query {
    pub fn valid(&self) -> bool {
        match self {
            Self::Use { scope } => scope.valid(),
            Self::Review { owner } => owner.valid(),
            Self::Revoke { owner, grant } => owner.valid() && *grant != [0; 16],
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Reply {
    #[serde(skip)]
    Selected {
        credential: Credential,
    },
    Review {
        grants: Vec<Grant>,
    },
    Revoked,
    NoMatch,
    Canceled,
    Stale,
}

impl Reply {
    fn answers(&self, query: &Query) -> bool {
        match (self, query) {
            (Self::Selected { credential }, Query::Use { scope }) => credential.scope() == scope,
            (Self::NoMatch, Query::Use { .. }) | (Self::Revoked, Query::Revoke { .. }) => true,
            (Self::Review { grants }, Query::Review { owner }) => {
                let mut ids = HashSet::new();
                grants.len() <= MAX_GRANTS && grants.iter().all(|g| g.valid() && g.scope.owner.same_installation(owner) && ids.insert(g.id))
            }
            (Self::Canceled | Self::Stale, _) => true,
            _ => false,
        }
    }
}

// Keep app names, accounts, endpoints and login labels out of diagnostics.
// Credential itself cannot be printed or serialized.
macro_rules! redacted {
    ($($ty:ident),*) => {$(
        impl fmt::Debug for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(stringify!($ty))
            }
        }
    )*};
}

redacted!(Owner, Scope, Purpose, Grant, Query, Reply);

pub(super) fn request<'de, D: Deserializer<'de>>(de: D) -> Result<Query, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Fields {
        query: Query,
    }
    let query = Fields::deserialize(de)?.query;
    if !query.valid() {
        return Err(serde::de::Error::custom("invalid app sign-in request"));
    }
    Ok(query)
}

pub(super) fn response<'de, D: Deserializer<'de>>(de: D) -> Result<Reply, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Fields {
        reply: Reply,
    }
    Ok(Fields::deserialize(de)?.reply)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Locked,
    Canceled,
    Declined,
    NoMatch,
    Unavailable,
    Invalid,
    Stale,
}

// Stop the watcher in Passwords even if a cancellation handle still exists.
struct Channel(UnixStream);

impl Drop for Channel {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

struct Delivery {
    password: Zeroizing<String>,
    channel: Option<(Channel, Instant)>,
}

/// Copies of the enclosing Response share one delivery. The native worker
/// must recheck its live target and installation immediately before use.
#[derive(Clone)]
pub struct Credential(Arc<Pending>);

struct Pending {
    scope: Scope,
    delivery: Mutex<Option<Delivery>>,
}

impl Credential {
    /// Passwords calls this after confirming the current item and permission.
    pub fn new(scope: Scope, password: String) -> Option<Self> {
        Self::delivery(scope, password, None)
    }

    fn delivery(scope: Scope, password: String, stream: Option<Channel>) -> Option<Self> {
        let password = Zeroizing::new(password);
        if !scope.valid() || !(1..=MAX_PASSWORD).contains(&password.len()) || password.contains('\0') {
            return None;
        }
        let channel = stream.map(|stream| (stream, Instant::now() + Duration::from_secs(15)));
        Some(Self(Arc::new(Pending { scope, delivery: Mutex::new(Some(Delivery { password, channel })) })))
    }

    pub fn scope(&self) -> &Scope {
        &self.0.scope
    }

    fn take(&self) -> Result<Delivery, Error> {
        self.0.delivery.lock().map_err(|_| Error::Stale)?.take().ok_or(Error::Stale)
    }

    pub fn into_password(self) -> Result<Zeroizing<String>, Error> {
        let Delivery { password, channel } = self.take()?;
        let (caller, expires) = channel.ok_or(Error::Invalid)?;
        if Instant::now() >= expires || !caller.live() {
            return Err(Error::Stale);
        }
        Ok(password)
    }
}

impl Channel {
    fn live(&self) -> bool {
        use std::os::fd::AsRawFd;
        // After the approved body, any further data or a shutdown means
        // the connection no longer authorizes this handoff.
        let mut fd = libc::pollfd { fd: self.0.as_raw_fd(), events: libc::POLLIN | libc::POLLRDHUP, revents: 0 };
        // SAFETY: one valid descriptor, no wait.
        unsafe { libc::poll(&mut fd, 1, 0) == 0 }
    }
}

// An app login can only cross this socket. A zero byte distinguishes success
// from the ordinary JSON statuses. The following u16 bounds a JSON header
// containing the scope and byte count. The body never enters serde.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selected {
    scope: Scope,
    bytes: usize,
}

const MAX_HEADER: usize = 8192;

fn send_selected(mut stream: &UnixStream, credential: &Credential) -> std::io::Result<()> {
    let Ok(Delivery { password, channel: None }) = credential.take() else { return Err(std::io::ErrorKind::InvalidData.into()) };
    let header = serde_json::to_vec(&Selected { scope: credential.scope().clone(), bytes: password.len() })?;
    if header.len() > MAX_HEADER {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    stream.write_all(&[0])?;
    stream.write_all(&(header.len() as u16).to_be_bytes())?;
    stream.write_all(&header)?;
    stream.write_all(password.as_bytes())
}

pub(super) fn deliver(incoming: Incoming, response: Response) {
    if let Request::AppLogin { query } = &incoming.request
        && let Response::AppLogin { reply } = &response
        && reply.answers(query)
        && incoming.app_login_peer()
    {
        if let Reply::Selected { credential } = reply {
            if send_selected(&incoming.stream, credential).is_err() {
                let _ = incoming.stream.shutdown(Shutdown::Both);
            }
        } else {
            incoming.send(&response);
        }
    } else if matches!(response, Response::Locked | Response::NotSetUp) {
        incoming.send(&response);
    } else {
        incoming.send(&Response::Declined);
    }
}

fn read_error(error: std::io::Error) -> Error {
    use std::io::ErrorKind;
    // A socket read timeout on Linux reports WouldBlock. Closing the
    // chooser or stopping the caller instead leaves an orderly EOF.
    match error.kind() {
        ErrorKind::WouldBlock | ErrorKind::TimedOut => Error::Unavailable,
        _ => Error::Canceled,
    }
}

fn selected(mut channel: Channel, query: &Query) -> Result<Reply, Error> {
    let Query::Use { scope } = query else { return Err(Error::Invalid) };
    let mut size = [0; 2];
    channel.0.read_exact(&mut size).map_err(read_error)?;
    let n = u16::from_be_bytes(size) as usize;
    if !(1..=MAX_HEADER).contains(&n) {
        return Err(Error::Invalid);
    }
    let mut header = vec![0; n];
    channel.0.read_exact(&mut header).map_err(read_error)?;
    let answer: Selected = serde_json::from_slice(&header).map_err(|_| Error::Invalid)?;
    if answer.scope != *scope {
        return Err(Error::Stale);
    }
    if !(1..=MAX_PASSWORD).contains(&answer.bytes) {
        return Err(Error::Invalid);
    }
    let mut body = Zeroizing::new(vec![0; answer.bytes]);
    channel.0.read_exact(&mut body).map_err(read_error)?;
    if !channel.live() {
        return Err(Error::Stale);
    }
    let text = std::str::from_utf8(&body).map_err(|_| Error::Invalid)?;
    let credential = Credential::delivery(answer.scope, text.to_owned(), Some(channel)).ok_or(Error::Invalid)?;
    Ok(Reply::Selected { credential })
}

fn receive(mut channel: Channel, query: &Query) -> Result<Reply, Error> {
    let mut first = [0];
    channel.0.read_exact(&mut first).map_err(read_error)?;
    channel.0.set_read_timeout(Some(Duration::from_secs(5))).map_err(|_| Error::Unavailable)?;
    if first == [0] {
        return selected(channel, query);
    }

    let mut line = vec![first[0]];
    let mut reader = BufReader::new(&channel.0).take(1024 * 1024);
    reader.read_until(b'\n', &mut line).map_err(read_error)?;
    if line.last() != Some(&b'\n') {
        return Err(Error::Invalid);
    }
    match serde_json::from_slice::<Response>(&line).map_err(|_| Error::Invalid)? {
        Response::Locked => Err(Error::Locked),
        Response::Declined => Err(Error::Declined),
        Response::NotSetUp => Err(Error::Unavailable),
        Response::AppLogin { ref reply } if reply.answers(query) => match reply {
            Reply::Canceled => Err(Error::Canceled),
            Reply::NoMatch => Err(Error::NoMatch),
            Reply::Stale => Err(Error::Stale),
            other => Ok(other.clone()),
        },
        _ => Err(Error::Invalid),
    }
}

fn exchange(query: Query, keep: impl FnOnce(UnixStream)) -> Result<Reply, Error> {
    if !query.valid() {
        return Err(Error::Invalid);
    }
    if std::env::var_os("OLO_SCREEN").is_some() {
        return Err(Error::Unavailable);
    }
    let request = Request::AppLogin { query };
    let channel = Channel(super::open(&request).map_err(|_| Error::Unavailable)?);
    ask(channel, &request, keep)
}

fn ask(channel: Channel, request: &Request, keep: impl FnOnce(UnixStream)) -> Result<Reply, Error> {
    let Request::AppLogin { query } = request else { return Err(Error::Invalid) };
    keep(channel.0.try_clone().map_err(|_| Error::Unavailable)?);
    super::write_request(&channel.0, request).map_err(|error| match error {
        // Stop shuts down both directions. A peer that merely stopped
        // reading can also cause EPIPE, with the reply side still open.
        super::CallError::Io(e) if e.kind() == std::io::ErrorKind::BrokenPipe && !channel.live() => Error::Canceled,
        super::CallError::Protocol(_) => Error::Invalid,
        _ => Error::Unavailable,
    })?;
    receive(channel, query)
}

/// Call on the native worker for this verified destination. Register the
/// socket before sending. Drop the extra handle normally on success.
/// Shutting it down cancels even a selected login, until final use.
pub fn use_once(scope: Scope, keep: impl FnOnce(UnixStream)) -> Result<Credential, Error> {
    match exchange(Query::Use { scope }, keep)? {
        Reply::Selected { credential } => Ok(credential),
        _ => Err(Error::Invalid),
    }
}

/// Only for the installation's protected Review Access window.
pub fn review(owner: Owner, keep: impl FnOnce(UnixStream)) -> Result<Vec<Grant>, Error> {
    match exchange(Query::Review { owner }, keep)? {
        Reply::Review { grants } => Ok(grants),
        _ => Err(Error::Invalid),
    }
}

pub fn revoke(owner: Owner, grant: [u8; 16], keep: impl FnOnce(UnixStream)) -> Result<(), Error> {
    match exchange(Query::Revoke { owner, grant }, keep)? {
        Reply::Revoked => Ok(()),
        _ => Err(Error::Invalid),
    }
}

#[cfg(test)]
mod tests;
