//! Explicit listener and destination pairs. Only the client owning a
//! listener can use a connection ref, and the ref never names a local target.

mod lifetime;
pub use lifetime::Lifetime;
use lifetime::Timer;

use super::*;
use std::{
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::{Duration, Instant, SystemTime},
};
use tokio::net::{UnixListener, UnixStream};

const DIAL: &str = "com.superlogical.tunnel.dial";
const LISTEN: &str = "com.superlogical.tunnel.listen";
const LIMIT: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Address {
    Loopback(u16),
    Socket(PathBuf),
}

impl Address {
    fn read(text: &str, listening: bool) -> Result<Self, String> {
        let text = text.trim();
        if text.starts_with('/') {
            if text.len() > 107 || text.contains(['\0', '\n', '\r']) || text.split('/').any(|p| matches!(p, "." | "..")) || text.ends_with('/') {
                return Err("Choose an absolute Unix socket path of at most 107 bytes.".into());
            }
            return Ok(Self::Socket(text.into()));
        }
        let port = text.strip_prefix("127.0.0.1:").unwrap_or(text);
        if let Ok(port) = port.parse::<u16>()
            && (port != 0 || listening)
        {
            return Ok(Self::Loopback(port));
        }
        Err("Enter a loopback port or an absolute Unix socket path.".into())
    }

    pub fn label(&self) -> String {
        match self {
            Self::Socket(path) => path.display().to_string(),
            Self::Loopback(port) => format!("127.0.0.1:{port}"),
        }
    }

    fn options(&self, listening: bool) -> serde_json::Value {
        match self {
            Self::Socket(path) => json!({"path": path}),
            Self::Loopback(port) if listening => json!({"address": "127.0.0.1", "port":port}),
            Self::Loopback(port) => json!({"host": "127.0.0.1", "port":port}),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    reverse: bool,
    bind: Address,
    target: Address,
    lifetime: Option<Lifetime>,
}

impl Request {
    pub fn read(reverse: bool, bind: &str, target: &str) -> Result<Self, String> {
        let bind = Address::read(bind, true)?;
        if matches!(bind, Address::Loopback(1..=1023)) {
            return Err("Choose a listener port above 1023 or use 0 for a free port.".into());
        }
        Ok(Self { reverse, bind, target: Address::read(target, false)?, lifetime: None })
    }

    pub fn with_lifetime(mut self, limit: Lifetime) -> Result<Self, String> {
        if matches!(limit, Lifetime::After(0) | Lifetime::Idle(0)) {
            return Err("Choose a positive time for this forward.".into());
        }
        self.lifetime = Some(limit);
        Ok(self)
    }

    pub fn lifetime(&self) -> Option<Lifetime> {
        self.lifetime
    }

    pub fn ordinary(&self) -> Option<(u16, u16)> {
        // Timed ports share the same expiry logic as reverse and Unix listeners.
        if self.lifetime.is_some() {
            return None;
        }
        match (&self.bind, &self.target) {
            (Address::Loopback(port), Address::Loopback(target)) if !self.reverse => Some((*port, *target)),
            _ => None,
        }
    }

    pub fn reverse(&self) -> bool {
        self.reverse
    }
    pub fn bind(&self) -> &Address {
        &self.bind
    }
    pub fn target(&self) -> &Address {
        &self.target
    }
    fn flavor(&self) -> &'static str {
        if self.reverse { LISTEN } else { DIAL }
    }

    fn options(&self) -> serde_json::Value {
        if self.reverse {
            let mut options = self.bind.options(true);
            options["client_target"] = json!(self.target.label());
            options
        } else {
            let mut options = self.target.options(false);
            options["client_address"] = json!(self.bind.label());
            options
        }
    }

    async fn available(&self, control: &ControlClient) -> Result<(), RexError> {
        let socket = matches!(self.bind, Address::Socket(_)) || matches!(self.target, Address::Socket(_));
        if socket && control.api_revision() < crate::revision::UNIX_TUNNEL {
            return Err(RexError::Protocol("Unix socket forwards need Rex API 28 or later.".into()));
        }
        let catalog = control.block_creator_list().await?.payload;
        if !catalog.creators.iter().any(|c| {
            c.name == "com.superlogical.tunnel"
                && c.availability.as_ref().is_none_or(|a| a.is_ready())
                && c.flavors.iter().any(|f| f.flavor == self.flavor())
                && (!self.reverse || c.api.events.contains_key("connection_requested"))
        }) {
            return Err(RexError::Protocol("This server doesn’t offer the selected forward.".into()));
        }
        Ok(())
    }
}

enum Listener {
    Port(TcpListener),
    Socket(UnixListener, BoundSocket),
}

struct BoundSocket {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

static BOUND: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<(u64, u64)>>> = std::sync::LazyLock::new(Default::default);

impl Drop for BoundSocket {
    fn drop(&mut self) {
        if let Ok(info) = self.path.symlink_metadata()
            && info.dev() == self.dev
            && info.ino() == self.ino
        {
            let _ = std::fs::remove_file(&self.path);
        }
        BOUND.lock().unwrap_or_else(|e| e.into_inner()).remove(&(self.dev, self.ino));
    }
}

fn private_parent(path: &Path) -> Result<(), RexError> {
    let parent = std::fs::metadata(path.parent().unwrap_or(Path::new("/")))?;
    if parent.uid() != unsafe { libc::geteuid() } || parent.mode() & 0o077 != 0 {
        return Err(RexError::InvalidEndpoint("Create this socket in a folder only your account can open.".into()));
    }
    Ok(())
}

impl Listener {
    async fn bind(address: &mut Address) -> Result<Self, RexError> {
        match address {
            Address::Loopback(port) => {
                let listener = TcpListener::bind(("127.0.0.1", *port)).await?;
                *port = listener.local_addr()?.port();
                Ok(Self::Port(listener))
            }
            Address::Socket(path) => {
                private_parent(path)?;
                let listener = UnixListener::bind(&*path)?;
                let stat = path.symlink_metadata()?;
                BOUND.lock().unwrap_or_else(|e| e.into_inner()).insert((stat.dev(), stat.ino()));
                Ok(Self::Socket(listener, BoundSocket { path: path.clone(), dev: stat.dev(), ino: stat.ino() }))
            }
        }
    }

    async fn accept(&self) -> Result<RexStream, RexError> {
        match self {
            Self::Port(listener) => Ok(RexStream::Tcp(listener.accept().await?.0)),
            Self::Socket(listener, _guard) => Ok(RexStream::Unix(listener.accept().await?.0)),
        }
    }
}

async fn local(address: &Address, agent: Option<&Path>) -> Result<RexStream, RexError> {
    match address {
        Address::Loopback(port) => Ok(RexStream::Tcp(TcpStream::connect(("127.0.0.1", *port)).await?)),
        Address::Socket(path) => {
            let target = path.symlink_metadata()?;
            if !target.file_type().is_socket() || target.uid() != unsafe { libc::geteuid() } {
                return Err(RexError::InvalidEndpoint("Choose a Unix socket owned by your account.".into()));
            }
            let agents = [crate::ssh::resolve_agent_socket(agent), crate::ssh::resolve_agent_socket(None), Some(olo_xdg::ssh_agent_socket())];
            if agents.into_iter().flatten().filter_map(|p| p.metadata().ok()).any(|a| a.dev() == target.dev() && a.ino() == target.ino()) {
                return Err(RexError::InvalidEndpoint("Use the host’s SSH agent setting to share your agent.".into()));
            }
            Ok(RexStream::Unix(UnixStream::connect(path).await?))
        }
    }
}

#[derive(Clone)]
struct Link {
    control: ControlClient,
    endpoint: RexEndpoint,
    owned_at: u64,
}

// Pin an explicit SSH or HTTP login without putting a login name or
// a transport URL in the application's upgrade state.
fn account_id(endpoint: &RexEndpoint) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let user = match endpoint {
        RexEndpoint::Ssh { target, .. } => target.user.as_deref(),
        _ => endpoint.account(),
    }?;
    let mut id = [0; 32];
    id.copy_from_slice(&Sha256::digest(user.as_bytes()));
    Some(id)
}

/// Only the approved endpoints and non-secret block identity survive an
/// in-place application upgrade. The new connection supplies its own
/// transport, tickets and agent selection.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Saved {
    session: String,
    block: String,
    owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<[u8; 32]>,
    reverse: bool,
    bind: String,
    target: String,
    socket: Option<(u32, u64, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<lifetime::Saved>,
}

impl std::fmt::Debug for Saved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Saved").field("reverse", &self.reverse).finish_non_exhaustive()
    }
}

impl Saved {
    pub fn session(&self) -> &str {
        &self.session
    }
    pub fn block(&self) -> &str {
        &self.block
    }

    pub async fn restore(&self, control: ControlClient, endpoint: RexEndpoint, agent: Option<PathBuf>) -> Result<Handle, RexError> {
        if self.account != account_id(&endpoint) {
            return Err(RexError::InvalidEndpoint("This forward belongs to another account.".into()));
        }
        let mut request = Request::read(self.reverse, &self.bind, &self.target).map_err(RexError::Protocol)?;
        let timer = self.limit.as_ref().map(|saved| saved.restore(Instant::now(), SystemTime::now())).transpose()?.map(Arc::new);
        request.lifetime = timer.as_ref().map(|timer| timer.lifetime);
        if request.ordinary().is_some() || matches!(request.bind, Address::Loopback(0)) {
            return Err(RexError::Protocol("The saved listener address is incomplete.".into()));
        }
        request.available(&control).await?;
        verify(&control, &self.session, &self.block, self.owner.as_deref(), request.flavor(), &self.target, Some(&self.bind)).await?.require()?;
        if timer.as_ref().is_some_and(|t| t.elapsed(Instant::now())) {
            return Err(RexError::Closed("This forward expired. Check the host for a remaining listener.".into()));
        }
        let listener = if self.reverse {
            None
        } else {
            if let Address::Socket(path) = &request.bind
                && let Some((pid, dev, ino)) = self.socket
            {
                // exec closes the old descriptor but can leave its directory
                // entry behind. Never replace another process's socket.
                if pid == std::process::id()
                    && !BOUND.lock().unwrap_or_else(|e| e.into_inner()).contains(&(dev, ino))
                    && let Ok(info) = path.symlink_metadata()
                    && info.file_type().is_socket()
                    && (info.dev(), info.ino()) == (dev, ino)
                {
                    private_parent(path)?;
                    std::fs::remove_file(path)?;
                }
            }
            Some(Listener::bind(&mut request.bind).await?)
        };
        let owned_at = control.session_own_block(&self.session, &self.block).await?.seq;
        Ok(run(request, listener, Link { control, endpoint, owned_at }, self.session.clone(), self.block.clone(), agent, timer))
    }
}

#[derive(Default)]
struct Shutdown {
    released: AtomicBool,
    confirmed: AtomicBool,
}

#[derive(Clone)]
pub struct Handle {
    session: String,
    block: String,
    request: Request,
    link: tokio::sync::watch::Sender<Link>,
    refs: mpsc::Sender<(ControlClient, String)>,
    active: Arc<AtomicU64>,
    shutdown: Arc<Shutdown>,
    socket: Option<(u32, u64, u64)>,
    timer: Option<Arc<Timer>>,
}

impl Handle {
    pub fn save(&self) -> Option<Saved> {
        if self.is_released() || self.refs.is_closed() {
            return None;
        }
        let link = self.link.borrow();
        let owner = link.control.client_id().map(str::to_owned);
        Some(Saved {
            session: self.session.clone(),
            block: self.block.clone(),
            owner,
            account: account_id(&link.endpoint),
            reverse: self.request.reverse,
            bind: self.request.bind.label(),
            target: self.request.target.label(),
            socket: self.socket,
            limit: self.timer.as_ref().map(|timer| timer.save(Instant::now(), SystemTime::now())),
        })
    }

    /// The result of an automatic close, available once the relay loop has ended.
    pub fn expiry_confirmed(&self) -> Option<bool> {
        self.timer.as_ref()?.closed()
    }

    pub fn request(&self) -> &Request {
        &self.request
    }
    pub fn stopped(&self) -> impl Future<Output = ()> + Send + 'static {
        let sender = self.refs.clone();
        async move { sender.closed().await }
    }

    /// Waiting must not keep the listener alive. Ending the local relay
    /// alone does not confirm that Rex closed a remote listening socket.
    pub fn stop_confirmed(&self) -> impl Future<Output = bool> + Send + 'static {
        let done = self.stopped();
        let shutdown = self.shutdown.clone();
        async move {
            done.await;
            shutdown.confirmed.load(Ordering::Acquire)
        }
    }

    pub fn block(&self) -> &str {
        &self.block
    }
    pub fn active(&self) -> u64 {
        self.active.load(Ordering::Relaxed)
    }
    pub fn connected(&self, control: &ControlClient) -> bool {
        self.link.borrow().control.same_connection(control)
    }

    pub fn is_released(&self) -> bool {
        self.shutdown.released.load(Ordering::Acquire)
    }

    /// A later server event revoked ownership. Stop local traffic without
    /// closing a block now owned by another client.
    pub fn release(&self, control: &ControlClient, seq: u64) -> bool {
        let link = self.link.borrow();
        if !link.control.same_connection(control) || seq != 0 && seq <= link.owned_at {
            return false;
        }
        self.shutdown.released.store(true, Ordering::Release);
        drop(link);
        self.link.send_modify(|_| {});
        true
    }

    pub fn incoming(&self, control: &ControlClient, client: &str, reference: &str) -> bool {
        self.request.reverse && self.connected(control) && control.client_id() == Some(client) && valid_ref(reference) && self.refs.try_send((control.clone(), reference.to_owned())).is_ok()
    }

    pub async fn resume(&self, control: ControlClient, endpoint: RexEndpoint) -> Result<(), RexError> {
        let previous = self.link.borrow().clone();
        if account_id(&previous.endpoint) != account_id(&endpoint) {
            return Err(RexError::InvalidEndpoint("This forward belongs to another account.".into()));
        }
        self.request.available(&control).await?;
        let old = previous.control.client_id();
        let verified = verify(&control, &self.session, &self.block, old, self.request.flavor(), &self.request.target.label(), Some(&self.request.bind.label())).await?;
        if let Verification::Revoked(error) = verified {
            // The disconnect may have hidden the event that revoked the listener.
            // Leave the remote block alone and guard against a newer connection.
            if previous.control.is_closed() && !control.is_closed() {
                self.release(&previous.control, 0);
            }
            return Err(error);
        }
        if self.is_released() || self.refs.is_closed() || self.timer.as_ref().is_some_and(|t| t.elapsed(Instant::now())) {
            return Err(RexError::Closed("The forward has stopped.".into()));
        }
        let owned_at = control.session_own_block(&self.session, &self.block).await?.seq;
        self.link.send(Link { control, endpoint, owned_at }).map_err(|_| RexError::Closed("The forward has stopped.".into()))
    }
}

fn valid_ref(reference: &str) -> bool {
    reference.strip_prefix("conn:").is_some_and(|id| !id.is_empty() && id.len() <= 256 && !id.chars().any(|c| c.is_whitespace() || c.is_control()))
}

pub async fn verify_dial(control: &ControlClient, session: &str, block: &str, previous: Option<&str>, target: &str, address: &str) -> Result<(), RexError> {
    verify(control, session, block, previous, DIAL, target, Some(address)).await?.require()
}

enum Verification {
    Current,
    Revoked(RexError),
}

impl Verification {
    fn require(self) -> Result<(), RexError> {
        match self {
            Self::Current => Ok(()),
            Self::Revoked(error) => Err(error),
        }
    }
}

/// Lose the listener only when Rex confirms a change. If the request
/// failed, keep it suspended for the next connection.
async fn verify(control: &ControlClient, session: &str, block: &str, previous: Option<&str>, flavor: &str, target: &str, address: Option<&str>) -> Result<Verification, RexError> {
    use Verification::Revoked;

    let listed = match control.session_list_blocks(session).await {
        Ok(reply) => reply.payload,
        Err(RexError::Api(api)) if api.status == 404 && api.code == "session_not_found" => return Ok(Revoked(RexError::Api(api))),
        Err(error) => return Err(error),
    };
    let Some(record) = listed.blocks.iter().find(|b| b.block_id.as_deref() == Some(block)) else {
        return Ok(Revoked(RexError::Api(crate::error::ApiError { code: "not_found".into(), status: 404, message: "The forward is no longer on this server.".into() })));
    };
    if record.flavor != flavor || record.creator_name != "com.superlogical.tunnel" || record.owner.as_deref().is_some_and(|owner| Some(owner) != previous && Some(owner) != control.client_id()) {
        return Ok(Revoked(RexError::Protocol("Another client owns this block or it is no longer the selected forward.".into())));
    }
    let info = control.tunnel_info(session, block).await?.payload;
    let matches = if flavor == DIAL {
        info.target.as_deref() == Some(target) && info.client_address.as_deref() == address
    } else {
        info.client_target.as_deref() == Some(target) && info.address.as_deref() == address
    };
    if !matches || info.ssh_agent {
        return Ok(Revoked(RexError::Protocol("The forward now connects different endpoints.".into())));
    }
    Ok(Verification::Current)
}

pub async fn open(request: Request, control: ControlClient, endpoint: RexEndpoint, session: String, agent: Option<PathBuf>) -> Result<Handle, RexError> {
    open_if(request, control, endpoint, session, agent, || Ok(())).await
}

/// A caller may cancel while the server checks the creator. Recheck
/// immediately before binding a socket or creating a remote block.
pub async fn open_if(
    mut request: Request,
    control: ControlClient,
    endpoint: RexEndpoint,
    session: String,
    agent: Option<PathBuf>,
    begin: impl FnOnce() -> Result<(), String>,
) -> Result<Handle, RexError> {
    request.available(&control).await?;
    begin().map_err(RexError::Closed)?;
    let listener = if request.reverse { None } else { Some(Listener::bind(&mut request.bind).await?) };
    let created = control.session_new_block(&session, request.flavor(), Some(request.options()), None).await?.payload;
    let block = created["block_id"].as_str().ok_or_else(|| RexError::Protocol("Rex did not return a forward ID.".into()))?.to_owned();
    let activate = async {
        let owned_at = control.session_own_block(&session, &block).await?.seq;
        if request.reverse {
            let info = control.tunnel_info(&session, &block).await?.payload;
            let actual = Address::read(info.address.as_deref().unwrap_or_default(), false).map_err(RexError::Protocol)?;
            if info.ssh_agent || actual != request.bind && !matches!((&request.bind, &actual), (Address::Loopback(0), Address::Loopback(_))) {
                return Err(RexError::Protocol("The server opened a different listener.".into()));
            }
            request.bind = actual;
        }
        Ok::<_, RexError>(owned_at)
    }
    .await;
    let owned_at = match activate {
        Ok(seq) => seq,
        Err(error) => {
            let _ = control.block_close(&session, &block).await;
            return Err(error);
        }
    };
    let timer = request.lifetime.map(|limit| Arc::new(Timer::start(limit, Instant::now())));
    Ok(run(request, listener, Link { control, endpoint, owned_at }, session, block, agent, timer))
}

fn run(request: Request, listener: Option<Listener>, current: Link, session: String, block: String, agent: Option<PathBuf>, timer: Option<Arc<Timer>>) -> Handle {
    let socket = match &listener {
        Some(Listener::Socket(_, guard)) => Some((std::process::id(), guard.dev, guard.ino)),
        _ => None,
    };
    let (link, mut links) = tokio::sync::watch::channel(current);
    let (refs, mut incoming) = mpsc::channel::<(ControlClient, String)>(LIMIT);
    let active = Arc::new(AtomicU64::new(0));
    let shutdown = Arc::new(Shutdown::default());
    let handle = Handle { session: session.clone(), block: block.clone(), request: request.clone(), link, refs, active: active.clone(), shutdown: shutdown.clone(), socket, timer: timer.clone() };
    tokio::spawn(async move {
        let mut relays = tokio::task::JoinSet::new();
        let mut current = links.borrow_and_update().clone();
        let mut connected = true;
        let mut expired = false;
        loop {
            // A release before this task first ran is already marked seen by borrow_and_update.
            if shutdown.released.load(Ordering::Acquire) {
                break;
            }
            let deadline = timer.as_ref().and_then(|timer| timer.deadline(!relays.is_empty(), Instant::now()));
            let (stream, reference) = tokio::select! {
                biased;
                _ = async { tokio::time::sleep_until(deadline.unwrap().into()).await }, if deadline.is_some() => {
                    expired = true;
                    break;
                }
                result = links.changed() => {
                    if result.is_err() || shutdown.released.load(Ordering::Acquire) { break; }
                    relays.shutdown().await;
                    active.store(0, Ordering::Relaxed);
                    current = links.borrow_and_update().clone();
                    connected = true;
                    continue;
                }
                _ = current.control.disconnected(), if connected => {
                    connected = false;
                    relays.shutdown().await;
                    active.store(0, Ordering::Relaxed);
                    continue;
                }
                _ = relays.join_next(), if !relays.is_empty() => {
                    active.fetch_sub(1, Ordering::Relaxed);
                    continue;
                }
                event = incoming.recv(), if request.reverse => {
                    let Some((sender, reference)) = event else { break };
                    if !current.control.same_connection(&sender) { continue; }
                    (None, reference)
                }
                stream = async { listener.as_ref().unwrap().accept().await }, if !request.reverse => {
                    let Ok(stream) = stream else { break };
                    (Some(stream), format!("conn:{}", uuid::Uuid::new_v4()))
                }
            };
            // Acceptance can wake just before the timer in the same turn.
            // An idle deadline must not be cleared by a late connection.
            if deadline.is_some_and(|due| Instant::now() >= due) {
                expired = true;
                break;
            }
            if !connected || relays.len() >= LIMIT {
                continue;
            }
            let (sid, bid, link, target, agent) = (session.clone(), block.clone(), current.clone(), request.target.clone(), agent.clone());
            active.fetch_add(1, Ordering::Relaxed);
            relays.spawn(async move {
                let opened = tokio::time::timeout(std::time::Duration::from_secs(29), async {
                    let ticket = link.control.data_connect(&sid, &bid, &reference, DATA_BYTES_SUBPROTOCOL).await?.payload.ticket;
                    let remote = open_bytes_stream(&link.endpoint, &ticket).await?;
                    let here = match stream {
                        Some(stream) => stream,
                        None => local(&target, agent.as_deref()).await?,
                    };
                    Ok::<_, RexError>((here, remote))
                })
                .await
                .map_err(|_| RexError::Timeout)??;
                relay_stream_with_bytes_ws(opened.0, opened.1).await
            });
        }
        drop(listener);
        relays.shutdown().await;
        active.store(0, Ordering::Relaxed);
        let mut confirmed = false;
        if connected && !shutdown.released.load(Ordering::Acquire) {
            let close = current.control.block_close(&session, &block);
            confirmed = matches!(tokio::time::timeout(Duration::from_secs(10), close).await, Ok(Ok(_)));
        }
        shutdown.confirmed.store(confirmed, Ordering::Release);
        if expired && let Some(timer) = timer {
            timer.finish(confirmed);
        }
    });
    handle
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_forward_cannot_switch_the_login_or_ssh_user() {
        let account = |address| account_id(&RexEndpoint::parse_login(address, Default::default(), None).unwrap());
        assert_eq!(account("ssh://alice@box"), account("https://alice@box"));
        assert_ne!(account("ssh://alice@box"), account("ssh://other@box"));
        assert_ne!(account("ssh://alice@box"), account("ssh://box"));
    }

    #[test]
    fn explicit_endpoints_cannot_request_public_or_agent_listeners() {
        for address in ["", "0.0.0.0:8000", "localhost:80", "443", "../agent.sock", "/tmp/../agent", "/tmp/\0a.sock"] {
            assert!(Request::read(true, address, "5173").is_err(), "{address}");
        }
        assert!(Request::read(false, "0", "0").is_err());
        assert_eq!(Request::read(false, "0", "5173").unwrap().ordinary(), Some((0, 5173)));
        let local = Request::read(false, "0", "/tmp/web.sock").unwrap();
        assert_eq!(local.options(), json!({"path":"/tmp/web.sock","client_address":"127.0.0.1:0"}));
        let remote = Request::read(true, "0", "/tmp/web.sock").unwrap();
        assert_eq!(remote.options(), json!({"address":"127.0.0.1","port":0,"client_target":"/tmp/web.sock"}));
        assert!(valid_ref("conn:1"));
        for bad in ["", "conn:", "conn:a\nb", "other:1"] {
            assert!(!valid_ref(bad));
        }
    }

    #[tokio::test]
    async fn unix_listener_cleanup_does_not_remove_a_replacement() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = crate::script_dir();
        std::fs::set_permissions(scratch.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = scratch.path().join("private.sock");
        let mut socket = Address::Socket(path.clone());
        let listener = Listener::bind(&mut socket).await.unwrap();
        assert!(Listener::bind(&mut socket).await.is_err());
        let mut peer = UnixStream::connect(&path).await.unwrap();
        let mut endpoint = listener.accept().await.unwrap();
        peer.write_all(b"approved").await.unwrap();
        let mut data = [0u8; 8];
        endpoint.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"approved");
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"replacement").unwrap();
        drop(listener);
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
    }
}
