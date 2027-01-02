//! Client transport & native Rust SSH runner for `Olo Agent Armada`:
//!
//! - Local host (`address == "local"`): connects directly to `olo-armadad`'s
//!   Unix socket (`~/.local/state/olo-armada/armadad.sock`).
//! - Remote host: authenticates via native Rust SSH (`russh`) using SSH Agent
//!   (`SSH_AUTH_SOCK`, Olo Passwords' SSH agent, or 1Password agent), an `op://`
//!   in-memory key reference, or a local SSH private key file (`~/.ssh/id_ed25519`),
//!   then launches `olo-armadad quic-bridge` and opens a post-quantum
//!   **CNSA 2.0 QUIC** session (ML-DSA-87 SHA-384 pinned). If direct UDP is
//!   firewalled or the host enforces loopback-only QUIC, it falls back
//!   automatically to multiplexed SSH channels (`olo-armadad stdio-bridge`).

use std::io::{BufRead, BufReader, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use olo_armada_proto::{AuthLevel, CallerContext, ENV_SOCK, PROTOCOL_VERSION, QUIC_ALPN, Request, ResponseData, RpcEnvelope, RpcReply, SOCKET_NAME, ServerPush, UserIdentity, op_cli};
use russh::keys::HashAlg;
#[cfg(unix)]
use russh::keys::agent::{AgentIdentity, client::AgentClient};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};

use crate::config::{HostEntry, LocalUserConfig, SshAuth};

/// Information about the SSH key that succeeded during authentication.
#[derive(Clone, Debug)]
pub struct AuthenticatedKeyInfo {
    /// OpenSSH `authorized_keys` public key line (`ssh-ed25519 AAAA...`), when available.
    pub openssh_pubkey: Option<String>,
    /// SHA-256 fingerprint (`SHA256:...`).
    pub fingerprint: String,
}

/// Output captured from a remote SSH command execution.
#[derive(Clone, Debug)]
pub struct ExecOutput {
    pub exit_code: u32,
    pub stdout: String,
    pub stderr: String,
}

/// How long the app waits for the daemon's answer on this computer, beyond what the
/// daemon may hold it (`Request::held_before_answer`, a pin's run asked for now).
pub(crate) const ANSWER_WAIT: Duration = Duration::from_secs(30);

/// How long a request's answer over SSH is waited for, its channel and the bridge on the
/// host started, beyond what the daemon may hold it.
const SSH_ANSWER_WAIT: Duration = Duration::from_secs(35);

/// The dial, Hello, presence and initial listing share this deadline.
pub(crate) const CONNECT_WAIT: Duration = Duration::from_secs(75);
/// How long each step of a probe waits ([`ArmadaConn::probe`]): SSH's ping, then the daemon.
const PROBE_WAIT: Duration = Duration::from_secs(5);

pub(crate) fn remaining(deadline: Instant) -> Result<Duration, String> {
    deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()).ok_or_else(|| olo_kit::en!("the host didn’t answer").to_owned())
}

async fn until<T>(deadline: Option<Instant>, work: impl Future<Output = Result<T, String>>) -> Result<T, String> {
    match deadline {
        Some(end) => tokio::time::timeout_at(end.into(), work).await.map_err(|_| olo_kit::en!("the host didn’t answer").to_owned())?,
        None => work.await,
    }
}

/// A dial can reuse the key already unlocked for this host choice. A late
/// reply from another dial must never change whether this one can retry.
#[derive(Default)]
pub(crate) struct SignIn {
    target: Option<(String, String, SshAuth)>,
    key: std::sync::OnceLock<Arc<russh::keys::PrivateKey>>,
    needs_person: AtomicBool,
    pub(super) background: AtomicBool,
    cancelled: AtomicBool,
    wake: tokio::sync::Notify,
    socket: std::sync::Mutex<Option<std::os::unix::net::UnixStream>>,
    listing: std::sync::OnceLock<std::sync::Weak<NavigationLine>>,
    opening: std::sync::OnceLock<std::sync::Weak<Heard>>,
}

impl SignIn {
    pub(crate) fn matches(&self, host: &HostEntry) -> bool {
        self.target.as_ref().is_some_and(|(id, address, auth)| *id == host.id && *address == host.address && *auth == host.effective_ssh_auth())
    }

    pub(crate) fn next(&self, host: &HostEntry) -> Self {
        Self { target: Some((host.id.clone(), host.address.clone(), host.effective_ssh_auth())), key: if self.matches(host) { self.key.clone() } else { Default::default() }, ..Self::default() }
    }

    // Each dial has one worker. Wake the part it is waiting for, without
    // waiting for that worker on the window thread.
    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.wake.notify_one();
        if let Some(line) = self.listing.get().and_then(std::sync::Weak::upgrade) {
            line.cancel();
        }
        if let Some(stream) = self.socket.lock().unwrap().take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        if let Some(heard) = self.opening.get().and_then(std::sync::Weak::upgrade) {
            heard.end();
        }
    }

    pub(super) fn listing(&self, line: &Arc<NavigationLine>) -> Result<(), String> {
        let _ = self.listing.set(Arc::downgrade(line));
        self.check()
    }

    pub(super) fn check(&self) -> Result<(), String> {
        if self.cancelled.load(Ordering::Acquire) { Err(String::new()) } else { Ok(()) }
    }

    fn watch(&self, stream: &std::os::unix::net::UnixStream) -> Result<Watching<'_>, String> {
        let watched = stream.try_clone().map_err(|e| e.to_string())?;
        let mut socket = self.socket.lock().unwrap();
        self.check()?;
        *socket = Some(watched);
        Ok(Watching(self))
    }

    pub(crate) fn needs_person(&self) -> bool {
        self.needs_person.load(Ordering::Acquire)
    }
}

struct Watching<'a>(&'a SignIn);

impl Drop for Watching<'_> {
    fn drop(&mut self) {
        self.0.socket.lock().unwrap().take();
    }
}

async fn during_dial<T>(dial: Option<&SignIn>, work: impl Future<Output = Result<T, String>>) -> Result<T, String> {
    let Some(dial) = dial else { return work.await };
    dial.check()?;
    tokio::select! {
        _ = dial.wake.notified() => Err(String::new()),
        result = work => result,
    }
}

/// Per-connection permit gate capping concurrent SSH stdio pin-picture fetches
/// to 2 channels so one slow SSH host cannot starve another SSH host.
#[derive(Default)]
pub(crate) struct SshPictureGate {
    state: std::sync::Mutex<SshPictureGateState>,
    cv: std::sync::Condvar,
}

#[derive(Default)]
struct SshPictureGateState {
    active: usize,
    #[cfg(test)]
    waiters: usize,
}

impl SshPictureGate {
    pub(crate) fn acquire_slot(&self, limit: usize, stop: Option<&AtomicBool>) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
                if state.active < limit {
                    self.cv.notify_one();
                }
                return false;
            }
            if state.active < limit {
                state.active += 1;
                return true;
            }
            #[cfg(test)]
            {
                state.waiters += 1;
                self.cv.notify_all();
            }
            state =
                if stop.is_some() { self.cv.wait_timeout(state, crate::transfers::STOP_HEARD).unwrap_or_else(|e| e.into_inner()).0 } else { self.cv.wait(state).unwrap_or_else(|e| e.into_inner()) };
            #[cfg(test)]
            {
                state.waiters = state.waiters.saturating_sub(1);
            }
        }
    }

    pub(crate) fn release_slot(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.active = state.active.saturating_sub(1);
        self.cv.notify_one();
    }

    #[cfg(test)]
    pub(crate) fn wait_for_waiters(&self, want: usize, timeout: Duration) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (state, _) = self.cv.wait_timeout_while(state, timeout, |s| s.waiters < want).unwrap_or_else(|e| e.into_inner());
        state.waiters >= want
    }
}

// Clones for separate visits share the numbering, daemon wire level, and the host's
// navigation pipes. Only the live host owns them. Each pipe keeps a connection.
pub struct Calls {
    retired: AtomicBool,
    sequence: AtomicU64,
    daemon_wire: AtomicU32,
    line: std::sync::OnceLock<std::sync::Weak<NavigationLine>>,
    /// The key that the host proved as this connection was made ([`ArmadaConn::host_identity`]).
    host_key: Arc<std::sync::OnceLock<String>>,
    // A slow detach on one host must not hold up another host's grid.
    pub(super) terminal_commands: crate::terminal_work::Lane,
    pub(super) legacy_jobs: crate::terminal_work::Lane,
    ssh_picture_gate: Arc<SshPictureGate>,
    #[cfg(test)]
    reply_limit: std::sync::OnceLock<usize>,
    #[cfg(test)]
    quic_elapsed: std::sync::OnceLock<Duration>,
}

impl Calls {
    pub(super) fn job_visit(&self) -> u64 {
        self.sequence.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn retire(&self) {
        self.retired.store(true, Ordering::Release);
    }

    pub(crate) fn retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }
}

impl Default for Calls {
    fn default() -> Self {
        Self {
            retired: AtomicBool::new(false),
            sequence: AtomicU64::new(1),
            daemon_wire: AtomicU32::new(0),
            line: Default::default(),
            host_key: Default::default(),
            terminal_commands: Default::default(),
            legacy_jobs: Default::default(),
            ssh_picture_gate: Arc::new(SshPictureGate::default()),
            #[cfg(test)]
            reply_limit: Default::default(),
            #[cfg(test)]
            quic_elapsed: Default::default(),
        }
    }
}

mod navigation_line;
pub(super) use navigation_line::NavigationLine;

/// Live connection handle usable from the client's worker thread.
#[derive(Clone)]
pub enum ArmadaConn {
    #[cfg(unix)]
    LocalUnix {
        sock_path: PathBuf,
        user: UserIdentity,
        next_id: Arc<Calls>,
        /// [`ANSWER_WAIT`]; a test's own, shorter.
        wait: Duration,
    },
    RemoteQuic {
        rt: Arc<tokio::runtime::Runtime>,
        conn: quinn::Connection,
        /// The SSH connection the bridge was started over: commands run as the account
        /// there go down it too ([`HostShell`]).
        ssh: Arc<russh::client::Handle<SshClientHandler>>,
        token: String,
        user: UserIdentity,
        next_id: Arc<Calls>,
        /// Its bridge was started with the person in its flags, the host's daemon older
        /// than `bridge` ([`ArmadaConn::person_on_command_line`]).
        older: bool,
    },
    RemoteSshStdio {
        rt: Arc<tokio::runtime::Runtime>,
        ssh: Arc<russh::client::Handle<SshClientHandler>>,
        user: UserIdentity,
        key_fp: Option<String>,
        next_id: Arc<Calls>,
        /// The host's daemon is older than `bridge`, as the first bridge started found:
        /// its bridges are started with the person in their flags.
        older: Arc<AtomicBool>,
        /// TCP connect round trip measured when opening the SSH session.
        rtt: Duration,
    },
}

/// Parse `[ssh://][user@]host[:port]` into `(user, host, port)`.
pub fn parse_ssh_address(addr: &str) -> (String, String, u16) {
    let trimmed = addr.trim();
    let without_scheme = trimmed.strip_prefix("ssh://").unwrap_or(trimmed).trim_end_matches('/');
    let (user, host_port) = match without_scheme.split_once('@') {
        Some((u, hp)) if !u.trim().is_empty() => (u.trim().to_owned(), hp.trim()),
        _ => (olo_armada_proto::DEFAULT_HOST_USER.to_owned(), without_scheme),
    };
    if let Some(rest) = host_port.strip_prefix('[')
        && let Some((v6, after)) = rest.split_once(']')
    {
        let port = after.strip_prefix(':').and_then(|p| p.parse::<u16>().ok()).unwrap_or(22);
        return (user, v6.to_owned(), port);
    }
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (h.to_owned(), p.parse().unwrap_or(22)),
        _ => (host_port.to_owned(), 22),
    };
    (user, host, port)
}

/// Derive a clean short display label from an SSH address (e.g. `sam@build.example:22` -> `build`).
pub fn default_host_label(address: &str) -> String {
    let trimmed = address.trim();
    if trimmed.eq_ignore_ascii_case("local") {
        return crate::config::THIS_COMPUTER.into();
    }
    let (_, host, _) = parse_ssh_address(trimmed);
    if host.is_empty() {
        return trimmed.to_owned();
    }
    let is_numeric = host.contains(':') || host.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    if is_numeric { host } else { host.split('.').next().unwrap_or(&host).to_owned() }
}

/// Expand leading `~/` against `$HOME`.
pub fn expand_tilde(path: &str) -> PathBuf {
    let trimmed = path.trim();
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(trimmed)
}

/// Candidate SSH agent socket paths in priority order:
/// `SSH_AUTH_SOCK` -> Olo Passwords' SSH agent -> 1Password Linux/macOS agent sockets.
#[cfg(unix)]
pub fn discover_agent_sockets() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if p.exists() && !out.contains(&p) {
            out.push(p);
        }
    };
    if let Ok(env_sock) = std::env::var("SSH_AUTH_SOCK")
        && !env_sock.is_empty()
    {
        push_unique(PathBuf::from(env_sock));
    }
    push_unique(olo_xdg::ssh_agent_socket());
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        let h = PathBuf::from(&home);
        push_unique(h.join(".1password/agent.sock"));
        push_unique(h.join("Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock"));
    }
    out
}

/// Default local SSH identity files tried in `SshAuth::Auto` mode.
pub fn default_identity_files() -> Vec<PathBuf> {
    let Ok(home) = std::env::var("HOME") else { return Vec::new() };
    if home.is_empty() {
        return Vec::new();
    }
    let ssh_dir = PathBuf::from(home).join(".ssh");
    ["id_ed25519", "id_ecdsa", "id_rsa"].into_iter().map(|n| ssh_dir.join(n)).filter(|p| p.is_file()).collect()
}

/// Format an `ssh_key::PublicKey` as a single-line OpenSSH `authorized_keys` entry.
fn pubkey_openssh_line(pk: &russh::keys::PublicKey) -> Option<String> {
    pk.to_openssh().ok()
}

impl ArmadaConn {
    /// Human label for the active transport (`Local Socket`, `CNSA 2.0 QUIC`, `SSH Tunnel`).
    pub fn transport_label(&self) -> &'static str {
        match self {
            #[cfg(unix)]
            Self::LocalUnix { .. } => "Local Socket",
            Self::RemoteQuic { .. } => "CNSA 2.0 QUIC",
            Self::RemoteSshStdio { .. } => "SSH Tunnel",
        }
    }

    /// Verify the host for Set Up without collecting the user's notices.
    pub(super) fn verify_setup(host: &HostEntry, local_user: &LocalUserConfig) -> Result<(Self, olo_armada_proto::DaemonStatus), String> {
        let sign_in = SignIn::default();
        let deadline = Instant::now() + CONNECT_WAIT;
        let conn = Self::connect_until(host, local_user, &sign_in, deadline)?;
        let status = conn.status_until(&sign_in, deadline)?;
        conn.set_daemon_wire(status.wire);
        Ok((conn, status))
    }

    pub(super) fn status_until(&self, sign_in: &SignIn, deadline: Instant) -> Result<olo_armada_proto::DaemonStatus, String> {
        let ResponseData::DaemonStatus(status) = self.read_until(Request::DaemonStatus, sign_in, deadline)? else { return Err("expected daemon status".into()) };
        if status.protocol_version != PROTOCOL_VERSION {
            return Err(format!("expected protocol {}, got {}", PROTOCOL_VERSION, status.protocol_version));
        }
        Ok(status)
    }

    #[cfg(test)]
    pub fn connect(host: &HostEntry, local_user: &LocalUserConfig) -> Result<(Self, ResponseData), String> {
        let sign_in = SignIn::default();
        let deadline = Instant::now() + CONNECT_WAIT;
        let conn = Self::connect_until(host, local_user, &sign_in, deadline)?;
        let hello = conn.hello(&sign_in, deadline)?;
        if let ResponseData::Hello { ref status, .. } = hello {
            conn.set_daemon_wire(status.wire);
        }
        Ok((conn, hello))
    }

    pub(super) fn hello(&self, dial: &SignIn, deadline: Instant) -> Result<ResponseData, String> {
        let request = Request::Hello { protocol_version: PROTOCOL_VERSION, client_name: "olo-armada".into(), user: self.user().clone() };
        self.read_until(request, dial, deadline)
    }

    pub(super) fn read_until(&self, request: Request, dial: &SignIn, deadline: Instant) -> Result<ResponseData, String> {
        let reply = if let Some(line) = self.navigation_line() {
            dial.check()?;
            remaining(deadline)?;
            line.call_until(request, deadline)?
        } else {
            self.call_reply_until(request, Some(deadline), Some(dial))?
        };
        if !reply.ok {
            return Err(reply.error.unwrap_or_else(|| olo_kit::en!("daemon error").into()));
        }
        Ok(reply.data.unwrap_or(ResponseData::Ok))
    }

    pub(super) fn connect_until(host: &HostEntry, local_user: &LocalUserConfig, sign_in: &SignIn, deadline: Instant) -> Result<Self, String> {
        #[cfg(test)]
        test_roads::may_connect(host, "ArmadaConn::connect");
        sign_in.check()?;
        if host.is_local() {
            #[cfg(unix)]
            {
                let sock_path = match &host.socket_path {
                    Some(sock) => PathBuf::from(sock),
                    // (The account's daemon: a test's host names a socket of its own, never
                    // this, whatever its environment names.)
                    None => crate::config::account_file(std::env::var(ENV_SOCK).ok().filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(|| {
                        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
                        PathBuf::from(home).join(".local/state/olo-armada").join(SOCKET_NAME)
                    })),
                };
                // (The daemon reads the uid from the socket. Older daemons compared this
                // one with their own, so it is the real one.)
                // SAFETY: getuid has no preconditions.
                let uid = unsafe { libc::getuid() };
                let user = UserIdentity { handle: local_user.handle.clone(), email: local_user.email.clone(), display_name: local_user.display_name.clone(), auth_level: AuthLevel::LocalPeer { uid } };
                return Ok(Self::LocalUnix { sock_path, user, next_id: Arc::default(), wait: ANSWER_WAIT });
            }
            #[cfg(not(unix))]
            return Err("local unix socket not supported on this OS".into());
        }

        let (ssh_user, ssh_host, ssh_port) = parse_ssh_address(&host.address);
        let auth = host.effective_ssh_auth();

        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).build().map_err(|e| e.to_string())?;

        enum Connected {
            Quic { conn: quinn::Connection, ssh: Arc<russh::client::Handle<SshClientHandler>>, token: String, user: UserIdentity },
            SshStdio { ssh: Arc<russh::client::Handle<SshClientHandler>>, user: UserIdentity, key_fp: Option<String>, rtt: Duration },
        }
        // (Whether the host's daemon is older than `bridge`: found by the first bridge
        // started, QUIC's or the SSH fallback's, and kept for this connection alone.)
        let older = AtomicBool::new(false);
        let calls = Arc::<Calls>::default();

        // (The person's SSH keys reach the host's terminals by the keys channel, not by an
        // agent forwarded: `keys_channel.rs`.)
        let connected = rt.block_on(during_dial(
            Some(sign_in),
            until(Some(deadline), async {
                let (handle, key_info, rtt, peer) = connect_and_auth_ssh_timed(&ssh_user, &ssh_host, ssh_port, &auth, None, sign_in, &calls.host_key).await?;
                let ssh = Arc::new(handle);
                // Try primary CNSA 2.0 QUIC bridge first; if UDP is firewalled or bound loopback-only
                // on a remote host, fall back transparently to SSH-multiplexed `stdio-bridge`.
                // (A host QUIC didn't reach a little while ago isn't tried again each time:
                // four seconds of every connection, and of each try at connecting again, went
                // on waiting for UDP that a firewall drops. A try the network changed under
                // says nothing of the host's firewall, and neither does one at a host QUIC
                // has reached: `quic_failed`.)
                let place = format!("{ssh_host}:{ssh_port}");
                let network = network_generation();
                let tried = if quic_lately_failed(&place, network) {
                    Err("it didn’t pass a little while ago".to_owned())
                } else {
                    let tried = try_bootstrap_quic(ssh.clone(), peer, local_user, &key_info, &older).await;
                    match &tried {
                        Ok(_) => quic_reached(&place),
                        Err(why) => quic_failed(&place, why, network, network_generation()),
                    }
                    tried
                };
                match tried {
                    Ok((conn, token, user)) => Ok::<Connected, String>(Connected::Quic { conn, ssh, token, user }),
                    Err(quic_err) => {
                        tracing::info!("QUIC bootstrap unavailable ({quic_err}); falling back to the SSH bridge");
                        let auth_level = AuthLevel::VerifiedKey { fingerprint: key_info.fingerprint.clone() };
                        let user = UserIdentity { handle: local_user.handle.clone(), email: local_user.email.clone(), display_name: local_user.display_name.clone(), auth_level };
                        Ok(Connected::SshStdio { ssh, user, key_fp: Some(key_info.fingerprint), rtt })
                    }
                }
            }),
        ));
        let connected = match connected {
            Ok(connected) => connected,
            Err(why) => {
                // The system resolver can still be finishing a lookup after its timeout.
                rt.shutdown_background();
                return Err(why);
            }
        };

        Ok(match connected {
            Connected::Quic { conn, ssh, token, user } => Self::RemoteQuic { rt: Arc::new(rt), conn, ssh, token, user, next_id: calls, older: older.into_inner() },
            Connected::SshStdio { ssh, user, key_fp, rtt } => Self::RemoteSshStdio { rt: Arc::new(rt), ssh, user, key_fp, next_id: calls, older: Arc::new(older), rtt },
        })
    }

    /// Whether the host still answers over this connection, asked when the network
    /// changed: `Err` says which step didn't, for the log. A route change can leave QUIC
    /// working while SSH, which keeps the bridge open and carries shell commands, still
    /// uses the old address.
    pub(crate) fn probe(self: &Arc<Self>) -> Result<(), String> {
        let (rt, ssh) = match &**self {
            Self::RemoteQuic { rt, ssh, .. } | Self::RemoteSshStdio { rt, ssh, .. } => (rt, ssh),
            #[cfg(unix)]
            Self::LocalUnix { .. } => return self.call_reply_until(Request::DaemonStatus, Some(Instant::now() + PROBE_WAIT), None).map(|_| ()),
        };
        // Even sending the ping can stall on the old route. Reconnect this
        // window without closing the handle under a transfer still using it.
        let ping = rt.block_on(ssh.probe_alive(PROBE_WAIT));
        self.probed(ping)
    }

    /// A probe's verdict once SSH's ping came out as `ping`. SSH gone is the host lost.
    /// Over QUIC, where SSH carries only keepalives, so is a ping left unanswered. A ping
    /// that wasn't sent yet (a key exchange under way) says nothing of the host, and on
    /// SSH's own road an answer can wait behind what the connection is loading. There the
    /// daemon decides, which answers over the same session. It is asked on a stream or a
    /// command of its own, never on the terminal's line: behind an attach still loading,
    /// the question waited its five seconds out and a working connection was dropped.
    ///
    /// A host that refuses the channel to ask on ([`ssh_probe`]) answered over the session,
    /// which so lives: the host is kept. A bridge that says its daemon is unreachable
    /// answered for a daemon that didn't: the host is lost. Any other reply is the daemon's
    /// own, a refusal too.
    fn probed(self: &Arc<Self>, ping: russh::client::PingProbe) -> Result<(), String> {
        use russh::client::PingProbe;
        let over_quic = matches!(**self, Self::RemoteQuic { .. });
        match ping {
            PingProbe::Alive | PingProbe::NotTransmitted => {}
            PingProbe::TimedOut if !over_quic => {}
            PingProbe::TimedOut | PingProbe::Disconnected => return Err(format!("SSH ping {ping:?}")),
        }
        let deadline = Instant::now() + PROBE_WAIT;
        let asked = match &**self {
            Self::RemoteSshStdio { rt, ssh, user, key_fp, next_id, older, .. } => {
                let id = next_id.sequence.fetch_add(1, Ordering::Relaxed);
                let env = RpcEnvelope { id, caller: CallerContext { user: Some(user.clone()), ..Default::default() }, request: Request::DaemonStatus };
                env.line().map_err(|e| e.to_string()).and_then(|body| rt.block_on(ssh_probe(ssh, user, key_fp.as_deref(), older, &body, deadline)))
            }
            _ => self.call_reply_until(Request::DaemonStatus, Some(deadline), None).map(Some),
        };
        match asked {
            Ok(None) => Ok(()),
            Ok(Some(reply)) if !reply.ok && reply.error_code.as_deref() == Some("daemon_unreachable") => {
                Err(format!("the host's daemon didn't answer its bridge after SSH ping {ping:?}: {}", reply.error.unwrap_or_default()))
            }
            Ok(Some(_)) => Ok(()),
            Err(why) => Err(format!("no daemon status after SSH ping {ping:?}: {why}")),
        }
    }

    /// How commands are run as the host's account: here for this computer's own, over
    /// the connection's SSH for a far one. (Under test, this computer's answers what the
    /// test gave: `test_roads::shell`.)
    #[cfg_attr(test, track_caller)]
    pub fn shell(&self) -> HostShell {
        match self {
            #[cfg(all(unix, not(test)))]
            Self::LocalUnix { .. } => HostShell::Local,
            #[cfg(all(unix, test))]
            Self::LocalUnix { sock_path, .. } => test_roads::shell(sock_path),
            Self::RemoteQuic { ssh, .. } | Self::RemoteSshStdio { ssh, .. } => HostShell::Ssh(ssh.clone()),
        }
    }

    /// Whether this connection's bridges on the host were started with the person's name,
    /// email and key fingerprint on their command lines, where every account there reads
    /// them: its daemon is older than `bridge`, which is told them in its first line of
    /// input. Said in the sidebar, with its Update….
    pub fn person_on_command_line(&self) -> bool {
        match self {
            #[cfg(unix)]
            Self::LocalUnix { .. } => false,
            Self::RemoteQuic { older, .. } => *older,
            Self::RemoteSshStdio { older, .. } => older.load(Ordering::Relaxed),
        }
    }

    /// What Passwords knows this connection's host by (`olo_keychain::SshOrigin::key`): the
    /// key that the host proved as the connection was made, or the socket of a daemon on
    /// this computer, which has no key to prove. None where no check passed.
    pub(crate) fn host_identity(&self) -> Option<String> {
        match self {
            #[cfg(unix)]
            Self::LocalUnix { sock_path, .. } => Some(format!("unix:{}", sock_path.display())),
            Self::RemoteQuic { next_id, .. } | Self::RemoteSshStdio { next_id, .. } => next_id.host_key.get().cloned(),
        }
    }

    /// Execute one synchronous RPC call against the connected `olo-armadad`.
    pub fn call(&self, request: Request) -> Result<ResponseData, String> {
        let reply = self.call_reply(request)?;
        if !reply.ok {
            return Err(reply.error.unwrap_or_else(|| olo_kit::en!("daemon error").into()));
        }
        Ok(reply.data.unwrap_or(ResponseData::Ok))
    }

    /// Execute one synchronous RPC call with an explicit client-side deadline across
    /// every transport (including dedicated QUIC streams).
    pub(crate) fn call_within(&self, request: Request, wait: Duration) -> Result<ResponseData, String> {
        let reply = self.call_reply_within(request, wait)?;
        if !reply.ok {
            return Err(reply.error.unwrap_or_else(|| olo_kit::en!("daemon error").into()));
        }
        Ok(reply.data.unwrap_or(ResponseData::Ok))
    }

    /// Negotiated wire level advertised by the connected daemon (`0` until known).
    pub(crate) fn daemon_wire(&self) -> u32 {
        self.calls().daemon_wire.load(Ordering::Acquire)
    }

    /// Record the wire level advertised by the connected daemon's `DaemonStatus`.
    pub(crate) fn set_daemon_wire(&self, wire: u32) {
        self.calls().daemon_wire.store(wire, Ordering::Release);
    }

    /// Whether `request` is a fast, bounded in-memory or local-SQLite RPC safe
    /// to multiplex over the persistent `NavigationLine` pipes instead of opening
    /// a one-shot socket, QUIC stream, or SSH bridge process. Long-held,
    /// streaming, external-CLI, external-service, subprocess, disk-mutating,
    /// mount-probing, callback-waiting, PTY-waiting, or lifecycle requests stay
    /// on dedicated one-shot calls.
    fn use_navigation_line(request: &Request) -> bool {
        if !request.held_before_answer().is_zero() {
            return false;
        }
        matches!(
            request,
            Request::TreeList
                | Request::TreeGet { .. }
                | Request::AgentList { include_screens: false, .. }
                | Request::AgentRead { .. }
                | Request::AgentAckDrain { .. }
                | Request::AgentSetWaitState { .. }
                | Request::AgentSetStatusNote { .. }
                | Request::AgentSetAssist { .. }
                | Request::AgentSetAdvanced { .. }
                | Request::AgentSetEntry { .. }
                | Request::AgentAutoAnswerHold { .. }
                | Request::InboxList { .. }
                | Request::InboxGet { .. }
                | Request::InboxUnpin { .. }
                | Request::MessageHistory { .. }
                | Request::ReminderAdd { give_now: false, .. }
                | Request::ReminderEdit { .. }
                | Request::ReminderRemove { .. }
                | Request::SendKey { .. }
                | Request::VerbCompact { .. }
                | Request::VerbContext { .. }
                | Request::Last { .. }
                | Request::JobList { .. }
                | Request::JobHistory { .. }
                | Request::JobArchive { .. }
                | Request::JobArchiveEnded { .. }
                | Request::JobShow { .. }
                | Request::JobInput { .. }
                | Request::SlotList
                | Request::LockList
                | Request::SlotConfigure { .. }
                | Request::SlotConfigureTree { .. }
                | Request::SlotRelease { .. }
                | Request::PinList { .. }
                | Request::PinKinds
                | Request::PinFold { .. }
                | Request::PinPlace { .. }
                | Request::PinUpdating { .. }
                | Request::PinAttention { .. }
                | Request::BoardGet { .. }
                | Request::BoardAdd { .. }
                | Request::BoardRemove { .. }
                | Request::BoardMove { .. }
                | Request::DeliveryList { .. }
                | Request::ActivityList { .. }
                | Request::ActivitySearch { .. }
                | Request::ActivityMark { .. }
                | Request::ActivityDetail { .. }
                | Request::AgentMessages { .. }
                | Request::ProfileGet { .. }
                | Request::ProfileSave { .. }
                | Request::PresenceUpdate { .. }
                | Request::PresenceList
                | Request::PeopleHere { .. }
                | Request::NotificationsDrain { .. }
                | Request::PtyAttach { .. }
                | Request::PtyAttachPacked { .. }
                | Request::PtyDetach { .. }
                | Request::PtyColors { .. }
                | Request::PtyResize { .. }
                | Request::PtyCopyTake { .. }
        )
    }

    /// A request and the daemon's answer to it, whether it did what was asked or refused
    /// (`ok` false, with its words and code). `Err` is for an answer that never came: the
    /// connection, the bridge on the host, the daemon not there to ask.
    pub fn call_reply(&self, request: Request) -> Result<RpcReply, String> {
        if Self::use_navigation_line(&request)
            && let Some(line) = self.navigation_line()
        {
            return line.call_progress(request);
        }
        self.call_reply_until(request, None, None)
    }

    pub(crate) fn call_reply_within(&self, request: Request, wait: Duration) -> Result<RpcReply, String> {
        if Self::use_navigation_line(&request)
            && let Some(line) = self.navigation_line()
        {
            return line.call(request, wait);
        }
        self.call_reply_until(request, Some(Instant::now() + wait), None)
    }

    fn call_reply_until(&self, request: Request, deadline: Option<Instant>, dial: Option<&SignIn>) -> Result<RpcReply, String> {
        let held = request.held_before_answer();
        let daemon_wire = self.daemon_wire();
        match self {
            #[cfg(unix)]
            Self::LocalUnix { sock_path, user, next_id, wait } => {
                let id = next_id.sequence.fetch_add(1, Ordering::Relaxed);
                let env = RpcEnvelope { id, caller: CallerContext { user: Some(user.clone()), ..Default::default() }, request };
                #[cfg(test)]
                test_roads::socket(sock_path, "a call to the daemon");
                let abs_deadline = match deadline {
                    Some(end) => end.min(Instant::now() + *wait + held),
                    None => Instant::now() + *wait + held,
                };
                let line = env.line_for_daemon(olo_armada_proto::WIRE_LEVEL, daemon_wire).map_err(|e| e.to_string())?;
                local_unix_call_by_deadline(sock_path, format!("{line}\n").as_bytes(), abs_deadline, dial)
            }
            Self::RemoteQuic { rt, conn, token, user, next_id, .. } => {
                // A live connection can carry a stream that never answers.
                // Give the whole call the bridge's budget unless the caller
                // set a deadline, including the extra time for a wait or pin run.
                let deadline = deadline.unwrap_or_else(|| {
                    let wait = request.answered_within();
                    #[cfg(test)]
                    let wait = wait.saturating_sub(next_id.quic_elapsed.get().copied().unwrap_or_default());
                    Instant::now() + wait
                });
                let id = next_id.sequence.fetch_add(1, Ordering::Relaxed);
                let env = RpcEnvelope { id, caller: CallerContext { user: Some(user.clone()), ..Default::default() }, request };
                rt.block_on(during_dial(
                    dial,
                    until(Some(deadline), async {
                        use tokio::io::{AsyncBufReadExt as _, BufReader as TokioBufReader};
                        let (mut send, recv) = conn.open_bi().await.map_err(|e| format!("QUIC open_bi: {e}"))?;
                        let body = env.line_for_daemon(olo_armada_proto::WIRE_LEVEL, daemon_wire).map_err(|e| e.to_string())?;
                        send.write_all(format!("AUTH {token} RPC\n{body}\n").as_bytes()).await.map_err(|e| format!("QUIC write: {e}"))?;
                        let _ = send.finish();
                        let mut reader = TokioBufReader::new(recv);
                        let mut line = String::new();
                        reader.read_line(&mut line).await.map_err(|e| format!("QUIC read: {e}"))?;
                        let reply: RpcReply = serde_json::from_str(&line).map_err(|e| format!("decode reply: {e}"))?;
                        Ok(reply)
                    }),
                ))
            }
            Self::RemoteSshStdio { rt, ssh, user, key_fp, next_id, older, .. } => {
                let id = next_id.sequence.fetch_add(1, Ordering::Relaxed);
                let env = RpcEnvelope { id, caller: CallerContext { user: Some(user.clone()), ..Default::default() }, request };
                let body = env.line_for_daemon(olo_armada_proto::WIRE_LEVEL, daemon_wire).map_err(|e| e.to_string())?;
                let out = loop {
                    let flags = older.load(Ordering::Relaxed);
                    let (cmd, mut input) = bridge_start("rpc", user, key_fp.as_deref(), None, flags);
                    input.extend_from_slice(format!("{body}\n").as_bytes());
                    let out = rt.block_on(during_dial(dial, until(deadline, ssh_exec(ssh, "Asking the host's daemon", &cmd, LinePath::Account, Some(&input), SSH_ANSWER_WAIT + held, |_| {}))))?;
                    // (A daemon older than `bridge` refuses it before it reads anything: asked
                    // again with the flags, as every bridge of this connection is from now.)
                    if !flags && olo_armada_proto::bridge::refused_by_older(Some(out.exit_code), &out.stdout, &out.stderr) {
                        older.store(true, Ordering::Relaxed);
                        continue;
                    }
                    break out;
                };
                bridge_reply(&out)
            }
        }
    }

    /// Estimated link round trip for this connection: QUIC's live RTT, SSH's TCP connect
    /// round trip, or 5 ms on this computer.
    pub fn round_trip(&self) -> Duration {
        match self {
            #[cfg(unix)]
            Self::LocalUnix { .. } => Duration::from_millis(5),
            Self::RemoteQuic { conn, .. } => conn.rtt(),
            Self::RemoteSshStdio { rtt, .. } => *rtt,
        }
    }

    /// Whether opening a fresh RPC stream on this connection has to start a remote SSH bridge
    /// process (and so needs a wider setup budget before the first reply arrives).
    pub fn opens_remote_bridge(&self) -> bool {
        matches!(self, Self::RemoteSshStdio { .. })
    }

    /// A line to the daemon for requests that are made one after another by one thread
    /// (snapshots, host checks). Keeps one persistent stream over both SSH and QUIC and
    /// enforces `wait` on all three transports.
    pub fn ordered(self: &Arc<Self>) -> OrderedLink {
        OrderedLink {
            conn: self.clone(),
            #[cfg(unix)]
            local: None,
            channel: None,
            quic: None,
            pending: ReplyLines::default(),
        }
    }

    /// Opens one full-duplex, ordered JSON-lines RPC pipe for pipelined terminal input
    /// ([`RpcPipe`]): each key goes straight onto the wire without waiting for earlier answers,
    /// while replies and stream breaks come back through `on_event`.
    pub fn open_rpc_pipe(self: &Arc<Self>, open_wait: Duration, on_event: impl Fn(PipeEvent) + Send + Sync + 'static) -> Result<RpcPipe, String> {
        self.observed_pipe(open_wait, None, None, on_event, |_| {})
    }

    fn observed_pipe(
        self: &Arc<Self>,
        open_wait: Duration,
        dial: Option<&SignIn>,
        session: Option<(Closing, RpcStart)>,
        on_event: impl Fn(PipeEvent) + Send + Sync + 'static,
        progress: impl Fn(usize) + Send + Sync + 'static,
    ) -> Result<RpcPipe, String> {
        // Charge each byte to the right head, including several replies
        // delivered together and lines split inside a UTF-8 character.
        // Older hosts send each snapshot byte as up to three digits and a
        // comma. Leave room for the rest of the reply and its newline.
        let limit = 4 * olo_rex_vt::MAX_SNAPSHOT_BYTES + (1 << 20);
        #[cfg(test)]
        let limit = self.calls().reply_limit.get().copied().unwrap_or(limit).min(limit);
        let mut line = Vec::new();
        let on_event = Arc::new(on_event);
        let notify = on_event.clone();
        let mut receive = move |bytes: &[u8]| -> Result<(), String> {
            for part in bytes.split_inclusive(|b| *b == b'\n') {
                let needed = line.len() + part.len();
                if needed > limit {
                    return Err("RPC reply line is too long".into());
                }
                // A final growth by doubling could allocate a gigabyte.
                if needed > line.capacity() {
                    let reserve = if line.capacity() > limit / 2 { line.try_reserve_exact(limit - line.len()) } else { line.try_reserve(part.len()) };
                    reserve.map_err(|e| e.to_string())?;
                }
                progress(part.len());
                line.extend_from_slice(part);
                if part.ends_with(b"\n") {
                    let trimmed = line.trim_ascii();
                    if !trimmed.is_empty() {
                        let reply = serde_json::from_slice(trimmed).map_err(|e| format!("decode reply: {e}"))?;
                        notify(PipeEvent::Reply(Box::new(reply)));
                    }
                    line.clear();
                    if line.capacity() > 1 << 20 {
                        line.shrink_to_fit();
                    }
                }
            }
            Ok(())
        };
        match &**self {
            #[cfg(unix)]
            Self::LocalUnix { sock_path, .. } => {
                #[cfg(test)]
                test_roads::socket(sock_path, "pipelined terminal input");
                let stream = connect_unix_by_deadline(sock_path, Instant::now() + open_wait, dial.map(LocalStop::Dial))?;
                stream.set_nonblocking(false).map_err(|e| e.to_string())?;
                stream.set_write_timeout(Some(ANSWER_WAIT)).map_err(|e| e.to_string())?;
                let read_stream = stream.try_clone().map_err(|e| e.to_string())?;
                let shut_w = Arc::new(stream.try_clone().map_err(|e| e.to_string())?);
                let shut_drop = shut_w.clone();
                let (tx, rx) = std::sync::mpsc::channel::<String>();
                std::thread::Builder::new()
                    .name("armada-pty-pipe-w".into())
                    .spawn(move || {
                        let mut stream = stream;
                        while let Ok(line) = rx.recv() {
                            if stream.write_all(line.as_bytes()).is_err() || stream.flush().is_err() {
                                let _ = shut_w.shutdown(std::net::Shutdown::Both);
                                break;
                            }
                        }
                    })
                    .map_err(|e| e.to_string())?;
                std::thread::Builder::new()
                    .name("armada-pty-pipe-r".into())
                    .spawn(move || {
                        use std::io::Read;
                        let mut reader = read_stream;
                        let mut buf = vec![0; 64 << 10];
                        let why = loop {
                            match reader.read(&mut buf) {
                                Ok(0) => break "local socket closed".into(),
                                Ok(n) => if let Err(e) = receive(&buf[..n]) { break e },
                                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                                Err(e) => break e.to_string(),
                            }
                        };
                        on_event(PipeEvent::Broken(why));
                    })
                    .map_err(|e| e.to_string())?;
                Ok(RpcPipe {
                    conn: self.clone(),
                    tx: RpcPipeTx::Sync(tx),
                    close: Some(Box::new(move || {
                        let _ = shut_drop.shutdown(std::net::Shutdown::Both);
                    })),
                })
            }
            Self::RemoteQuic { rt, conn, token, .. } => {
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
                let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
                let conn = conn.clone();
                let auth = format!("AUTH {token} RPC\n");
                rt.spawn(async move {
                    let opened = tokio::select! {
                        _ = &mut stop_rx => return,
                        res = tokio::time::timeout(open_wait, async {
                            let (mut send, recv) = conn.open_bi().await.map_err(|e| format!("QUIC open_bi: {e}"))?;
                            send.write_all(auth.as_bytes()).await.map_err(|e| format!("QUIC auth write: {e}"))?;
                            Ok::<_, String>((send, recv))
                        }) => res,
                    };
                    let (mut send, mut recv) = match opened {
                        Ok(Ok(pair)) => pair,
                        Ok(Err(why)) => {
                            on_event(PipeEvent::Broken(why));
                            return;
                        }
                        Err(_) => {
                            on_event(PipeEvent::Broken("QUIC RPC stream open timed out".into()));
                            return;
                        }
                    };
                    let mut buf = vec![0u8; 64 << 10];
                    let mut broken: Option<String> = None;
                    loop {
                        tokio::select! {
                            _ = &mut stop_rx => break,
                            maybe = rx.recv() => match maybe {
                                Some(body) => tokio::select! {
                                    _ = &mut stop_rx => {
                                        // Discard any partial line still waiting for stream credit.
                                        let _ = send.reset(0u32.into());
                                        break;
                                    },
                                    sent = send.write_all(body.as_bytes()) => if let Err(e) = sent {
                                        broken = Some(format!("QUIC write: {e}"));
                                        break;
                                    },
                                },
                                None => break,
                            },
                            read = recv.read(&mut buf) => match read {
                                Ok(Some(n)) => {
                                    if let Err(e) = receive(&buf[..n]) {
                                        broken = Some(e);
                                        break;
                                    }
                                }
                                Ok(None) => {
                                    broken = Some("QUIC RPC stream closed".into());
                                    break;
                                }
                                Err(e) => {
                                    broken = Some(format!("QUIC read: {e}"));
                                    break;
                                }
                            },
                        }
                    }
                    let _ = send.finish();
                    let _ = recv.stop(0u32.into());
                    if let Some(why) = broken {
                        on_event(PipeEvent::Broken(why));
                    }
                });
                Ok(RpcPipe {
                    conn: self.clone(),
                    tx: RpcPipeTx::Async(tx),
                    close: Some(Box::new(move || {
                        let _ = stop_tx.send(());
                    })),
                })
            }
            Self::RemoteSshStdio { rt, ssh, user, key_fp, older, .. } => {
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
                let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
                let ssh = ssh.clone();
                let (session, RpcStart { line, hello }) = match session {
                    Some((channel, start)) => (Some(channel), start),
                    None => (None, rpc_start(user, key_fp.as_deref(), older.load(Ordering::Relaxed))?),
                };
                rt.spawn(async move {
                    let opened = tokio::select! {
                        _ = &mut stop_rx => return,
                        res = tokio::time::timeout(open_wait, async {
                            let ch = match session {
                                Some(ch) => ch,
                                None => Closing::new(ssh.channel_open_session().await.map_err(|e| format!("SSH open channel: {e}"))?),
                            };
                            exec_line(&ch, line).await?;
                            if !hello.is_empty() {
                                ch.data(&hello[..]).await.map_err(|e| format!("SSH write: {e}"))?;
                            }
                            Ok::<_, String>(ch)
                        }) => res,
                    };
                    let mut channel = match opened {
                        Ok(Ok(ch)) => ch,
                        Ok(Err(why)) => {
                            on_event(PipeEvent::Broken(why));
                            return;
                        }
                        Err(_) => {
                            on_event(PipeEvent::Broken("SSH RPC channel open timed out".into()));
                            return;
                        }
                    };
                    let mut broken: Option<String> = None;
                    loop {
                        tokio::select! {
                            _ = &mut stop_rx => break,
                            maybe = rx.recv() => match maybe {
                                // (A write waits for room in the session's queue, which a
                                // pipe let go meanwhile does not wait for.)
                                Some(body) => tokio::select! {
                                    _ = &mut stop_rx => break,
                                    sent = channel.data(body.as_bytes()) => if let Err(e) = sent {
                                        broken = Some(format!("SSH write: {e}"));
                                        break;
                                    },
                                },
                                None => break,
                            },
                            said = channel.wait() => match said {
                                Some(russh::ChannelMsg::Data { data }) => {
                                    if let Err(e) = receive(&data) {
                                        broken = Some(e);
                                        break;
                                    }
                                }
                                Some(russh::ChannelMsg::Eof | russh::ChannelMsg::Close | russh::ChannelMsg::ExitStatus { .. }) | None => {
                                    broken = Some(olo_kit::en!("the bridge on the host ended").to_owned());
                                    break;
                                }
                                Some(_) => {}
                            },
                        }
                    }
                    drop(channel);
                    if let Some(why) = broken {
                        on_event(PipeEvent::Broken(why));
                    }
                });
                Ok(RpcPipe {
                    conn: self.clone(),
                    tx: RpcPipeTx::Async(tx),
                    close: Some(Box::new(move || {
                        let _ = stop_tx.send(());
                    })),
                })
            }
        }
    }

    /// A keys channel opened for `writer` (`olo_armada_proto::keys`): this app's end of
    /// it, a socket that reads the daemon's lines and takes the answers. Shut down, the
    /// channel closes on the host too.
    pub fn open_keys(&self, writer: &str) -> Result<std::os::unix::net::UnixStream, String> {
        let keys = olo_armada_proto::keys::KEYS_HEADER;
        match self {
            #[cfg(unix)]
            Self::LocalUnix { sock_path, .. } => local_stream(sock_path, format!("{keys} {writer}\n")),
            Self::RemoteQuic { rt, conn, token, .. } => quic_stream_with_cancel(rt, conn, format!("AUTH {token} {keys} {writer}\n"), None, QuicClose::FinishSendStopRecv),
            Self::RemoteSshStdio { rt, ssh, user, key_fp, older, .. } => {
                let (cmd, first) = bridge_start("keys", user, key_fp.as_deref(), Some(writer), older.load(Ordering::Relaxed));
                ssh_stream(rt, ssh, "The host's keys", cmd, first, false)
            }
        }
    }

    /// A file's stream (`olo_armada_proto::files`), asking `ask`: this app's end of it,
    /// where the daemon's answers are read and the bytes go. Let go, it ends on the host
    /// too (a file being put is taken away there).
    /// Maximum number of concurrent file transfer streams to open on this connection.
    /// QUIC multiplexes independent streams cheaply; SSH stdio stays serial to avoid
    /// exhausting OpenSSH `MaxSessions`, and local Unix stays serial.
    pub(crate) fn file_upload_concurrency(&self) -> usize {
        match self {
            Self::RemoteQuic { .. } => 6,
            _ => 1,
        }
    }

    /// Per-connection permit gate for multiplexed OpenSSH stdio pin-picture fetches.
    pub(crate) fn ssh_picture_gate(&self) -> Option<Arc<SshPictureGate>> {
        match self {
            Self::RemoteSshStdio { next_id, .. } => Some(next_id.ssh_picture_gate.clone()),
            _ => None,
        }
    }

    pub fn open_files(&self, ask: olo_armada_proto::files::FileAsk) -> Result<std::os::unix::net::UnixStream, String> {
        use olo_armada_proto::files::{FILES_HEADER, FileAsk, FileHeader};
        let close = if matches!(ask, FileAsk::Put { .. } | FileAsk::HomePut { .. }) { QuicClose::DrainReplyOnPeerReset } else { QuicClose::ResetOnLocalEof };
        let user = match self {
            #[cfg(unix)]
            Self::LocalUnix { user, .. } => user,
            Self::RemoteQuic { user, .. } | Self::RemoteSshStdio { user, .. } => user,
        };
        let header = serde_json::to_string(&FileHeader { ask, user: Some(user.clone()) }).map_err(|e| e.to_string())?;
        match self {
            #[cfg(unix)]
            Self::LocalUnix { sock_path, .. } => local_stream(sock_path, format!("{FILES_HEADER} {header}\n")),
            Self::RemoteQuic { rt, conn, token, .. } => quic_stream_with_cancel(rt, conn, format!("AUTH {token} {FILES_HEADER}\n{header}\n"), None, close),
            Self::RemoteSshStdio { rt, ssh, user, key_fp, older, .. } => bridge_stream(rt, ssh, "files", user, key_fp.as_deref(), older, format!("{header}\n").as_bytes()),
        }
    }

    /// Open a `FILES` stream along with an explicit `StreamCancel` handle so
    /// aborting a QUIC file stream resets both directions promptly even while
    /// `copy_buf` is stalled on send-window backpressure or `open_bi` is pending.
    pub(crate) fn open_files_cancellable(&self, ask: olo_armada_proto::files::FileAsk) -> Result<(std::os::unix::net::UnixStream, StreamCancel), String> {
        self.open_files_until(ask, None)
    }

    // The SSH and QUIC bridges open in the background. A local socket
    // can wait here for a place in the daemon's queue or for a write.
    pub(crate) fn open_files_until(&self, ask: olo_armada_proto::files::FileAsk, cancel: Option<crate::transfers::Cancel<'_>>) -> Result<(std::os::unix::net::UnixStream, StreamCancel), String> {
        use olo_armada_proto::files::{FILES_HEADER, FileAsk, FileHeader};
        let close = if matches!(ask, FileAsk::Put { .. } | FileAsk::HomePut { .. }) { QuicClose::DrainReplyOnPeerReset } else { QuicClose::ResetOnLocalEof };
        let user = match self {
            #[cfg(unix)]
            Self::LocalUnix { user, .. } => user,
            Self::RemoteQuic { user, .. } | Self::RemoteSshStdio { user, .. } => user,
        };
        let header = serde_json::to_string(&FileHeader { ask, user: Some(user.clone()) }).map_err(|e| e.to_string())?;
        match self {
            #[cfg(unix)]
            Self::LocalUnix { sock_path, .. } => Ok((local_stream_until(sock_path, format!("{FILES_HEADER} {header}\n"), cancel.map(LocalStop::Save))?, StreamCancel::default())),
            Self::RemoteQuic { rt, conn, token, .. } => {
                let inner = Arc::new((AtomicBool::new(false), tokio::sync::Notify::new()));
                let stream = quic_stream_with_cancel(rt, conn, format!("AUTH {token} {FILES_HEADER}\n{header}\n"), Some(inner.clone()), close)?;
                Ok((stream, StreamCancel { inner: Some(inner) }))
            }
            Self::RemoteSshStdio { rt, ssh, user, key_fp, older, .. } => {
                Ok((bridge_stream(rt, ssh, "files", user, key_fp.as_deref(), older, format!("{header}\n").as_bytes())?, StreamCancel::default()))
            }
        }
    }

    /// A job's log (`olo_armada_proto::job_log`), asking `ask`: this app's end of it, where
    /// the daemon's first line is read and then the log's bytes, as `oa job log` has them on
    /// the host. Let go, it ends on the host too (a log followed stops being read).
    pub fn open_job_log(&self, ask: &olo_armada_proto::job_log::JobLogAsk) -> Result<std::os::unix::net::UnixStream, String> {
        use olo_armada_proto::job_log::JOB_LOG_HEADER;
        let json = serde_json::to_string(ask).map_err(|e| e.to_string())?;
        match self {
            #[cfg(unix)]
            Self::LocalUnix { sock_path, .. } => local_stream(sock_path, format!("{JOB_LOG_HEADER} {json}\n")),
            Self::RemoteQuic { rt, conn, token, .. } => quic_stream(rt, conn, format!("AUTH {token} {JOB_LOG_HEADER}\n{json}\n")),
            Self::RemoteSshStdio { rt, ssh, .. } => ssh_stream(rt, ssh, "The host's job log", job_log_command(), format!("{json}\n").into_bytes(), false),
        }
    }

    /// This app's presence channel ([`olo_armada_proto::presence`]), where the daemon has one
    /// (`DaemonStatus::presence_channel`; an older one's push stream is
    /// [`ArmadaConn::spawn_push_listener`]): the host's pushes passed to `on_push` on a
    /// thread of its own, and `on_end` called once when they stop, as that one's are; and
    /// what this app has in front of it said through what it gives back, while it is held.
    /// Let go, the channel closes and the person's place here goes with it. `replaces`: this
    /// app's channel on its last connection (`ServerPush::Present`), let go at once by the
    /// daemon where its network still held it.
    ///
    /// Not opened, `on_end` is called at once, as a push stream that ends.
    pub fn spawn_presence(&self, replaces: Option<u64>, on_push: impl Fn(ServerPush) + Send + 'static, on_end: impl FnOnce() + Send + 'static) -> Option<PresenceOut> {
        self.spawn_presence_version(replaces, olo_armada_proto::quick::VERSION, on_push, on_end)
    }

    pub(super) fn spawn_presence_version(&self, replaces: Option<u64>, quick: u8, on_push: impl Fn(ServerPush) + Send + 'static, on_end: impl FnOnce() + Send + 'static) -> Option<PresenceOut> {
        let ended = Ended(Some(on_end));
        let (consumed, window) = matches!(self, Self::RemoteQuic { .. }).then(|| tokio::sync::watch::channel(0u64)).unzip();
        let (stream, reader) = match self.open_presence(replaces, quick, window) {
            Ok(both) => both,
            Err(e) => {
                tracing::debug!("presence channel not opened: {e}");
                return None;
            }
        };
        let held = Arc::new(());
        let holding = Arc::downgrade(&held);
        let read = std::thread::Builder::new().name("armada-present".into()).spawn(move || {
            let _ended = ended;
            read_pushes(reader, &holding, "a host's presence channel", consumed, on_push);
        });
        let (tx, rx) = std::sync::mpsc::channel::<olo_armada_proto::presence::PresenceSays>();
        let write = std::thread::Builder::new().name("armada-present-out".into()).spawn(move || say_places(stream, &rx));
        (read.is_ok() && write.is_ok()).then_some(PresenceOut { quick, _held: held, tx })
    }

    /// The host's pushes on this connection, to `on_push` till they stop (`on_end`): on
    /// the presence channel where the daemon has one (`presence`, its status's
    /// `presence_channel`), which makes this app's person present and gives back where the
    /// app says what it has in front of it; else on an older daemon's push stream, as
    /// before, whose apps are listed by nobody, held by what it gives back. Either, let
    /// go, ends, on the host too, and the thread that reads it with it.
    #[must_use = "let go, the presence channel closes and the push stream ends"]
    pub fn listen(&self, presence: bool, replaces: Option<u64>, on_push: impl Fn(ServerPush) + Send + 'static, on_end: impl FnOnce() + Send + 'static) -> (Option<PresenceOut>, Option<PushStream>) {
        if presence {
            return (self.spawn_presence(replaces, on_push, on_end), None);
        }
        (None, self.spawn_push_listener(on_push, on_end))
    }

    /// The host's pushes on this connection heard from now ([`ArmadaConn::listen`]), kept
    /// till its window has the listing and takes them ([`Hearing::take`]): asked before the
    /// listing, so that nothing pushed after it is lost. On a presence channel that makes
    /// its person present (`presence`, and a handle the daemon says), once the daemon says
    /// it is open: what is pushed from then comes to it. (An older daemon's push stream is
    /// asked for first too, but says nothing as it opens: what it pushes is heard from when
    /// the daemon has read the ask, which nothing tells.)
    pub(super) fn hear_until(&self, presence: bool, replaces: Option<u64>, wait: Duration, dial: &SignIn) -> Result<Hearing, String> {
        dial.check()?;
        let heard = Arc::new(Heard::default());
        let _ = dial.opening.set(Arc::downgrade(&heard));
        dial.check()?;
        let (pushed, ended) = (heard.clone(), heard.clone());
        let (out, stream) = self.listen(presence, replaces, move |push| pushed.hear(push), move || ended.end());
        let hearing = Hearing(Arc::new(Held { heard, out: std::sync::Mutex::new(out), _stream: stream }));
        if presence && olo_armada_proto::presence::presents(&self.user().handle) {
            hearing.0.heard.wait_open(wait.min(ANSWER_WAIT))?;
        }
        Ok(hearing)
    }

    pub(super) fn user(&self) -> &UserIdentity {
        match self {
            #[cfg(unix)]
            Self::LocalUnix { user, .. } => user,
            Self::RemoteQuic { user, .. } | Self::RemoteSshStdio { user, .. } => user,
        }
    }

    /// [`ArmadaConn::spawn_presence`]'s channel, opened: its two ends, to write and to read.
    fn open_presence(&self, replaces: Option<u64>, quick: u8, window: Option<tokio::sync::watch::Receiver<u64>>) -> Result<(std::os::unix::net::UnixStream, std::os::unix::net::UnixStream), String> {
        use olo_armada_proto::presence::{PRESENT_HEADER, Presenting};
        let user = match self {
            #[cfg(unix)]
            Self::LocalUnix { user, .. } => user,
            Self::RemoteQuic { user, .. } | Self::RemoteSshStdio { user, .. } => user,
        };
        // (Who is present is the bridge's word, over QUIC and SSH: the app says only which
        // channel of its own this one replaces.)
        // (It draws a pin for its agent, asked: `pin_draw`.)
        let draws = vec![olo_armada_proto::presence::DRAWS_PIN.to_owned()];
        let header = serde_json::to_string(&Presenting {
            quick,
            ports: olo_armada_proto::ports::Support { version: olo_armada_proto::ports::VERSION, ..Default::default() },
            wire: olo_armada_proto::WIRE_LEVEL,
            user: Some(user.clone()),
            via: None,
            replaces,
            draws,
            scoped_pty: true,
        })
        .map_err(|e| e.to_string())?;
        let stream = match self {
            #[cfg(unix)]
            Self::LocalUnix { sock_path, .. } => local_stream(sock_path, format!("{PRESENT_HEADER} {header}\n"))?,
            Self::RemoteQuic { rt, conn, token, .. } => {
                let word = olo_armada_proto::presence::PTY_OUT;
                let hello = format!("AUTH {token} {PRESENT_HEADER} {word}\n{header}\n");
                quic_pump(rt, conn, hello, None, QuicClose::FinishSendStopRecv, window)?
            }
            Self::RemoteSshStdio { rt, ssh, user, key_fp, older, .. } => bridge_stream(rt, ssh, "present", user, key_fp.as_deref(), older, format!("{header}\n").as_bytes())?,
        };
        let reader = stream.try_clone().map_err(|e| e.to_string())?;
        Ok((stream, reader))
    }

    pub(super) fn open_helm(&self) -> Result<std::os::unix::net::UnixStream, String> {
        self.helm_stream(olo_armada_proto::helm::HEADER, "helm")
    }

    pub(super) fn open_helm_preview(&self) -> Result<std::os::unix::net::UnixStream, String> {
        self.helm_stream(olo_armada_proto::helm_preview::HELM_PREVIEW_HEADER, "helm-preview")
    }

    /// Only an explicit refusal to open a session permits the caller to
    /// use the existing pipe. No bridge or attach has run at that point.
    pub(super) fn open_terminal(&self, stop: &crate::terminal_work::Stop) -> Result<Option<(std::os::unix::net::UnixStream, StreamCancel)>, String> {
        let word = olo_armada_proto::helm_preview::HELM_PREVIEW_HEADER;
        let header = serde_json::to_string(self.user()).map_err(|e| e.to_string())?;
        let opened = match self {
            Self::LocalUnix { sock_path, .. } => {
                let dial = Arc::new(SignIn::default());
                let cancel = dial.clone();
                if !stop.arm(move || cancel.cancel()) { return Err(String::new()) }
                let socket = local_stream_until(sock_path, format!("{word} {header}\n"), Some(LocalStop::Dial(&dial)))?;
                (socket, StreamCancel::default())
            }
            Self::RemoteQuic { rt, conn, token, .. } => {
                let cancel = StreamCancel::for_terminal(stop)?;
                let stream = quic_stream_with_cancel(rt, conn, format!("AUTH {token} {word}\n{header}\n"), cancel.inner.clone(), QuicClose::ResetOnLocalEof)?;
                (stream, cancel)
            }
            Self::RemoteSshStdio { rt, ssh, user, key_fp, older, .. } => {
                let (cmd, mut first) = bridge_start("helm-preview", user, key_fp.as_deref(), None, older.load(Ordering::Relaxed));
                first.extend_from_slice(format!("{header}\n").as_bytes());
                let line = carried("A bridge on the host", &cmd, LinePath::Account)?;
                let Some((channel, cancel)) = terminal_session(rt, ssh, stop)? else { return Ok(None) };
                let socket = ssh_socket(rt, async move { Some(channel) }, line, first, false, cancel.clone())?;
                (socket, cancel)
            }
        };
        Ok(Some(opened))
    }

    fn helm_stream(&self, word: &str, mode: &str) -> Result<std::os::unix::net::UnixStream, String> {
        let header = serde_json::to_string(self.user()).map_err(|e| e.to_string())?;
        match self {
            Self::LocalUnix { sock_path, .. } => local_stream(sock_path, format!("{word} {header}\n")),
            Self::RemoteQuic { rt, conn, token, .. } => quic_stream(rt, conn, format!("AUTH {token} {word}\n{header}\n")),
            Self::RemoteSshStdio { rt, ssh, user, key_fp, older, .. } => bridge_stream(rt, ssh, mode, user, key_fp.as_deref(), older, format!("{header}\n").as_bytes()),
        }
    }

    pub fn open_port(&self, ticket: String, id: String, revision: u64) -> Result<std::os::unix::net::UnixStream, String> {
        use olo_armada_proto::ports::{HEADER, Open, VERSION};
        let header = serde_json::to_string(&Open { version: VERSION, ticket, user: self.user().clone(), id, revision }).map_err(|e| e.to_string())?;
        match self {
            Self::LocalUnix { sock_path, .. } => local_stream(sock_path, format!("{HEADER} {header}\n")),
            Self::RemoteQuic { rt, conn, token, .. } => quic_stream_with_cancel(rt, conn, format!("AUTH {token} {HEADER}\n{header}\n"), None, QuicClose::HalfCloseBoth),
            Self::RemoteSshStdio { rt, ssh, user, key_fp, older, .. } => bridge_stream(rt, ssh, "port", user, key_fp.as_deref(), older, format!("{header}\n").as_bytes()),
        }
    }

    pub fn open_login(&self, ticket: String, program: olo_armada_proto::CliKind, supported: Option<u8>) -> Result<std::os::unix::net::UnixStream, String> {
        use olo_armada_proto::account_login::{HEADER, Open, spoken};
        let open = Open { version: spoken(supported), ticket, program, user: self.user().clone() };
        let header = serde_json::to_string(&open).map_err(|e| e.to_string())?;
        match self {
            Self::LocalUnix { sock_path, .. } => local_stream(sock_path, format!("{HEADER} {header}\n")),
            // `ACCOUNT_LOGIN` sends a final `Kind::Cancel` frame right before closing its local
            // socket, so local EOF must finish the QUIC send stream cleanly instead of resetting it.
            Self::RemoteQuic { rt, conn, token, .. } => quic_stream_with_cancel(rt, conn, format!("AUTH {token} {HEADER}\n{header}\n"), None, QuicClose::FinishSendStopRecv),
            Self::RemoteSshStdio { rt, ssh, user, key_fp, older, .. } => bridge_stream(rt, ssh, "login", user, key_fp.as_deref(), older, format!("{header}\n").as_bytes()),
        }
    }

    /// A file manager's stream over the host's home (`olo_armada_proto::folders`): this
    /// app's end of it, where its asks go and the daemon's lines are read. Let go, it ends
    /// on the host too, and what it followed there with it.
    pub fn open_folders(&self) -> Result<std::os::unix::net::UnixStream, String> {
        use olo_armada_proto::folders::{FOLDERS_HEADER, FolderHeader};
        let user = match self {
            #[cfg(unix)]
            Self::LocalUnix { user, .. } => user,
            Self::RemoteQuic { user, .. } | Self::RemoteSshStdio { user, .. } => user,
        };
        let header = serde_json::to_string(&FolderHeader { user: Some(user.clone()) }).map_err(|e| e.to_string())?;
        match self {
            #[cfg(unix)]
            Self::LocalUnix { sock_path, .. } => local_stream(sock_path, format!("{FOLDERS_HEADER} {header}\n")),
            Self::RemoteQuic { rt, conn, token, .. } => quic_stream_with_cancel(rt, conn, format!("AUTH {token} {FOLDERS_HEADER}\n{header}\n"), None, QuicClose::FinishSendStopRecv),
            Self::RemoteSshStdio { rt, ssh, user, key_fp, older, .. } => bridge_stream(rt, ssh, "folders", user, key_fp.as_deref(), older, format!("{header}\n").as_bytes()),
        }
    }

    /// Start streaming [`ServerPush`] messages to `on_push` on a background thread.
    /// What the host tells of as it happens (a terminal's output, an agent's state) is
    /// passed to `on_push`, on a thread of its own, until the host stops telling: its daemon
    /// was restarted or updated in place, the network went, or it let go a client that
    /// fell behind. `on_end` is called then, once: nothing more comes on this connection,
    /// and the caller connects again to hear on. (It ended in silence: after the daemon's
    /// update the app's terminals stood still while its requests went on working.) Or till
    /// the app lets go what this gives back: the stream ends, on the host too, and the
    /// thread with it. (Read on for as long as the host sent, a host left was heard, each
    /// push parsed and thrown away, 2026-12-09.) Over QUIC and SSH it is the bridge the
    /// presence channel's is ([`quic_stream`], [`ssh_stream`]). Not opened, `on_end` is
    /// called at once.
    #[must_use = "let go, the push stream ends"]
    pub fn spawn_push_listener(&self, on_push: impl Fn(ServerPush) + Send + 'static, on_end: impl FnOnce() + Send + 'static) -> Option<PushStream> {
        let ended = Ended(Some(on_end));
        let opened = match self {
            #[cfg(unix)]
            Self::LocalUnix { sock_path, .. } => local_stream(sock_path, "SUBSCRIBE_PUSH\n".into()),
            Self::RemoteQuic { rt, conn, token, .. } => quic_stream(rt, conn, format!("AUTH {token} PUSH\n")),
            Self::RemoteSshStdio { rt, ssh, user, key_fp, older, .. } => bridge_stream(rt, ssh, "push", user, key_fp.as_deref(), older, &[]),
        };
        let (stream, reader) = match opened.and_then(|stream| stream.try_clone().map(|reader| (stream, reader)).map_err(|e| e.to_string())) {
            Ok(both) => both,
            Err(e) => {
                tracing::debug!("push stream not opened: {e}");
                return None;
            }
        };
        let held = Arc::new(());
        let holding = Arc::downgrade(&held);
        let read = std::thread::Builder::new().name("armada-push".into()).spawn(move || {
            let _ended = ended;
            read_pushes(reader, &holding, "a host's push stream", None, on_push);
        });
        read.is_ok().then_some(PushStream { stream, held: Some(held) })
    }
}

/// An older daemon's push stream, as the app holds it ([`ArmadaConn::spawn_push_listener`]):
/// let go, it ends, on the host too, and the thread that reads it with it.
#[must_use = "let go, the stream ends"]
pub struct PushStream {
    stream: std::os::unix::net::UnixStream,
    held: Option<Arc<()>>,
}

impl Drop for PushStream {
    fn drop(&mut self) {
        self.held = None;
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// The host's pushes off `from`, each to `on_push`, till they stop. The log keeps why they
/// did, unless the app let the stream go (nothing is `holding` it): its window says only
/// that it connects again.
fn read_pushes(from: std::os::unix::net::UnixStream, holding: &std::sync::Weak<()>, what: &str, consumed: Option<tokio::sync::watch::Sender<u64>>, on_push: impl Fn(ServerPush)) {
    use olo_armada_proto::presence::RECEIPT_BYTES;
    let mut lines = BufReader::new(from);
    let (mut read, mut reported) = (0u64, 0u64);
    let why = loop {
        let mut line = String::new();
        match lines.read_line(&mut line) {
            Ok(0) => break "it was closed".to_owned(),
            Ok(n) => {
                if let Ok(push) = serde_json::from_str::<ServerPush>(&line) {
                    on_push(push);
                }
                if let Some(consumed) = &consumed {
                    read = read.saturating_add(n as u64);
                    if read - reported >= RECEIPT_BYTES {
                        reported = read;
                        consumed.send_replace(read);
                    }
                }
            }
            Err(e) => break format!("reading it failed: {e}"),
        }
    };
    if holding.strong_count() > 0 {
        tracing::warn!("{what} ended: {why}");
    }
}

/// Calls what it holds when it is dropped (a listener's thread ended, however it ended,
/// or was never started).
struct Ended<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Drop for Ended<F> {
    fn drop(&mut self) {
        if let Some(end) = self.0.take() {
            end();
        }
    }
}

/// Where this app says what it has in front of it, on its presence channel
/// ([`ArmadaConn::spawn_presence`]). Let go, the channel closes.
#[derive(Clone)]
pub struct PresenceOut {
    pub(super) quick: u8,
    /// Let go before `tx`, whose end closes the channel ([`read_pushes`]).
    _held: Arc<()>,
    tx: std::sync::mpsc::Sender<olo_armada_proto::presence::PresenceSays>,
}

#[cfg(test)]
impl PresenceOut {
    pub(super) fn finish_places(&self) {
        self.tx.send(olo_armada_proto::presence::PresenceSays::Unknown).unwrap();
    }
}

impl PresenceOut {
    /// Says `place`, at most one every [`olo_armada_proto::presence::PLACES_PUSHED_EVERY_MS`]:
    /// what comes between, the latest. Never waits.
    pub fn say(&self, place: olo_armada_proto::presence::Place) {
        let _ = self.tx.send(olo_armada_proto::presence::PresenceSays::Place { place });
    }

    /// Only a scoped channel with a positive handshake may announce a visit.
    pub(super) fn visit(&self, version: u8, place: olo_armada_proto::presence::Place, visit: u64, showing: Option<olo_armada_proto::quick::Showing>) {
        if version == olo_armada_proto::quick::VERSION {
            let _ = self.tx.send(olo_armada_proto::presence::PresenceSays::Viewing { place, visit, showing });
        } else {
            self.say(place);
        }
    }

    /// One whose places go to the receiver given with it: what a test reads the app saying
    /// on its presence channel.
    #[cfg(test)]
    pub fn heard() -> (PresenceOut, std::sync::mpsc::Receiver<olo_armada_proto::presence::PresenceSays>) {
        let (tx, rx) = std::sync::mpsc::channel();
        (PresenceOut { quick: 0, _held: Arc::default(), tx }, rx)
    }
}

/// A connection's pushes, heard from before its window lists the host ([`ArmadaConn::hear_until`]):
/// kept, in the order the host sent them, till the window has the listing and takes them
/// ([`Hearing::take`]), and from then each passed on as it comes. (Heard only once the
/// listing was back, a change pushed between the two was never shown: an agent refused a
/// second after its start stood "starting" with no card, 2026-12-09.) Let go
/// ([`Hearing`] dropped: the connection given up, or replaced by another), what comes
/// after is dropped: a host left behind tells this window nothing more.
#[derive(Default)]
struct Heard {
    state: std::sync::Mutex<HeardState>,
    came: std::sync::Condvar,
}

#[derive(Default)]
enum HeardState {
    #[default]
    Keeping,
    Kept {
        pushes: Vec<ServerPush>,
        ended: bool,
    },
    Passing {
        on_push: Box<dyn Fn(ServerPush) + Send>,
        on_end: Option<Box<dyn FnOnce() + Send>>,
    },
    LetGo,
}

impl Heard {
    fn lock(&self) -> std::sync::MutexGuard<'_, HeardState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn hear(&self, push: ServerPush) {
        let mut state = self.lock();
        match &mut *state {
            HeardState::Keeping => *state = HeardState::Kept { pushes: vec![push], ended: false },
            HeardState::Kept { pushes, .. } => pushes.push(push),
            // (Under the lock: one heard as the window takes the rest comes after them.)
            HeardState::Passing { on_push, .. } => on_push(push),
            HeardState::LetGo => {}
        }
        self.came.notify_all();
    }

    fn end(&self) {
        let mut state = self.lock();
        match &mut *state {
            HeardState::Keeping => *state = HeardState::Kept { pushes: Vec::new(), ended: true },
            HeardState::Kept { ended, .. } => *ended = true,
            HeardState::Passing { on_end, .. } => {
                if let Some(end) = on_end.take() {
                    end();
                }
            }
            HeardState::LetGo => {}
        }
        self.came.notify_all();
    }

    /// Waits for the channel's first word, the daemon's `Present`, which it writes once
    /// the host's pushes come to the channel: a listing asked after it misses nothing
    /// pushed. As long as a request's answer is waited for, at most; an end first is the
    /// connection's.
    fn wait_open(&self, most: Duration) -> Result<(), String> {
        let until = std::time::Instant::now() + most;
        let mut state = self.lock();
        loop {
            match &*state {
                HeardState::Kept { pushes, .. } if !pushes.is_empty() => return Ok(()),
                HeardState::Kept { .. } | HeardState::LetGo => return Err(olo_kit::en!("The host closed the line it tells this app what happens on.").into()),
                HeardState::Keeping | HeardState::Passing { .. } => {}
            }
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err(olo_kit::en!("The host didn’t open the line it tells this app what happens on.").into());
            }
            state = self.came.wait_timeout(state, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn take(&self, on_push: impl Fn(ServerPush) + Send + 'static, on_end: impl FnOnce() + Send + 'static) -> Vec<ServerPush> {
        let mut state = self.lock();
        match std::mem::take(&mut *state) {
            HeardState::Kept { pushes, ended: true } => {
                *state = HeardState::Passing { on_push: Box::new(on_push), on_end: None };
                drop(state);
                on_end();
                pushes
            }
            HeardState::Kept { pushes, ended: false } => {
                *state = HeardState::Passing { on_push: Box::new(on_push), on_end: Some(Box::new(on_end)) };
                pushes
            }
            HeardState::Keeping => {
                *state = HeardState::Passing { on_push: Box::new(on_push), on_end: Some(Box::new(on_end)) };
                Vec::new()
            }
            // (Taken twice, or let go: nothing more comes.)
            other => {
                *state = other;
                Vec::new()
            }
        }
    }
}

/// A connection's pushes as its window holds them ([`ArmadaConn::hear_until`]): let go when the
/// last of its clones is, and its presence channel closed, or an older daemon's push
/// stream ended.
#[derive(Clone)]
pub struct Hearing(Arc<Held>);

struct Held {
    heard: Arc<Heard>,
    out: std::sync::Mutex<Option<PresenceOut>>,
    /// An older daemon's push stream: ended with this.
    _stream: Option<PushStream>,
}

impl Drop for Held {
    fn drop(&mut self) {
        *self.heard.lock() = HeardState::LetGo;
    }
}

impl Hearing {
    /// What was heard till now, in the host's order, for the window to apply after the
    /// listing; from now each push goes to `on_push` as it comes, and the end to `on_end`
    /// (at once, where it has ended already).
    pub fn take(&self, on_push: impl Fn(ServerPush) + Send + 'static, on_end: impl FnOnce() + Send + 'static) -> Vec<ServerPush> {
        self.0.heard.take(on_push, on_end)
    }

    /// Where the window says what it has in front of it, on a daemon with a presence
    /// channel: given once.
    pub fn take_out(&self) -> Option<PresenceOut> {
        self.0.out.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// One that hears nothing: a window given a connection made elsewhere (a test's).
    #[cfg(test)]
    pub fn none() -> Hearing {
        Hearing(Arc::new(Held { heard: Arc::default(), out: std::sync::Mutex::new(None), _stream: None }))
    }
}

/// Writes each place `rx` gives on `stream`, the latest of those within the least time
/// between two; at rest, waits on `rx` alone. Ends when the app lets go, closing the
/// channel (its reader ends with it), or when the host does.
fn say_places(mut stream: std::os::unix::net::UnixStream, rx: &std::sync::mpsc::Receiver<olo_armada_proto::presence::PresenceSays>) {
    use olo_armada_proto::presence::{PLACES_PUSHED_EVERY_MS, PresenceSays, SAYS_LINE_MOST};
    let every = Duration::from_millis(PLACES_PUSHED_EVERY_MS);
    let mut last: Option<std::time::Instant> = None;
    let mut bytes = [0; SAYS_LINE_MOST];
    'places: while let Ok(mut line) = rx.recv() {
        // (Within the least time of the last: what else comes till then, the latest.)
        if matches!(line, PresenceSays::Place { .. }) && let Some(due) = last.map(|at| at + every) {
            loop {
                let left = due.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    break;
                }
                match rx.recv_timeout(left) {
                    Ok(newer) => {
                        line = newer;
                        // A visit supersedes any typing update. A later one
                        // must never replace this visit in the queue.
                        if !matches!(line, PresenceSays::Place { .. }) {
                            break;
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                        return;
                    }
                }
            }
        }
        // The daemon counts the newline and closes the channel on overflow.
        // Preserve the visit so it still retires any previous quick answer.
        // Omit whole fields. A prefix could identify another project.
        let len = loop {
            let mut room = &mut bytes[..SAYS_LINE_MOST - 1];
            if serde_json::to_writer(&mut room, &line).is_ok() {
                break SAYS_LINE_MOST - 1 - room.len();
            }
            match &mut line {
                PresenceSays::Viewing { showing, .. } if showing.is_some() => *showing = None,
                PresenceSays::Place { place } | PresenceSays::Viewing { place, .. } if place.agent.is_some() => {
                    place.agent = None;
                    place.typing = None;
                    place.unlocked = false;
                }
                PresenceSays::Place { place } | PresenceSays::Viewing { place, .. } if place.tree_id.is_some() => *place = Default::default(),
                _ => continue 'places,
            }
        };
        bytes[len] = b'\n';
        if stream.write_all(&bytes[..=len]).is_err() {
            break;
        }
        last = Some(std::time::Instant::now());
    }
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

/// How long a host that QUIC didn't reach is connected to without trying it again.
const QUIC_RETRY_AFTER: Duration = Duration::from_secs(600);

/// Where QUIC went and where it didn't, while the app runs.
#[derive(Default)]
struct QuicRoads {
    /// When QUIC last failed to reach each place (`host:port`), why, and on which network
    /// ([`network_generation`]; none for a test that bars the road on every network).
    failed: std::collections::HashMap<String, (std::time::Instant, String, Option<u64>)>,
    /// The places QUIC has reached.
    reached: std::collections::HashSet<String>,
}

fn quic_roads() -> std::sync::MutexGuard<'static, QuicRoads> {
    static ROADS: std::sync::OnceLock<std::sync::Mutex<QuicRoads>> = std::sync::OnceLock::new();
    ROADS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// The network the computer is on, as `olo_net` numbers it: another number after each
/// change of address or route.
fn network_generation() -> u64 {
    #[cfg(target_os = "linux")]
    {
        olo_net::generation()
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

/// Whether QUIC failed to reach `place` a little while ago, on the `network` there is now.
/// A failure on another network is forgotten: its firewall may have been that network's.
fn quic_lately_failed(place: &str, network: u64) -> bool {
    quic_roads().failed.get(place).is_some_and(|(at, _, on)| at.elapsed() < QUIC_RETRY_AFTER && on.is_none_or(|on| on == network))
}

/// QUIC didn't reach `place`, tried on the network `dialed_on`, with `network` there when
/// the try ended. Kept only where it tells of the host's firewall. A try the network
/// changed under is not kept, nor one at a place QUIC has reached while the app runs: one
/// handshake missed as the computer joined a network kept every connection for the next ten
/// minutes on SSH's slower bridge, which only quitting the app put right.
fn quic_failed(place: &str, why: &str, dialed_on: u64, network: u64) {
    let mut roads = quic_roads();
    roads.failed.retain(|_, (at, ..)| at.elapsed() < QUIC_RETRY_AFTER);
    if dialed_on == network && !roads.reached.contains(place) {
        roads.failed.insert(place.to_owned(), (std::time::Instant::now(), why.to_owned(), Some(network)));
    }
}

/// QUIC reached `place`.
fn quic_reached(place: &str) {
    let mut roads = quic_roads();
    roads.failed.remove(place);
    roads.reached.insert(place.to_owned());
}

/// QUIC tried again at `place` on the next connection, as after [`QUIC_RETRY_AFTER`].
#[cfg(test)]
pub(crate) fn quic_forgotten(place: &str) {
    quic_roads().failed.remove(place);
}

/// QUIC not tried at `place` from now, whatever the network and wherever it has reached:
/// for a test that takes SSH's road.
#[cfg(test)]
pub(crate) fn quic_barred(place: &str, why: &str) {
    quic_roads().failed.insert(place.to_owned(), (std::time::Instant::now(), why.to_owned(), None));
}

/// Why QUIC last didn't reach `place`, while that is remembered.
#[cfg(test)]
pub(crate) fn why_quic_failed(place: &str) -> Option<String> {
    quic_roads().failed.get(place).map(|(_, why, _)| why.clone())
}

/// A stream to the daemon's socket that says `first` before anything else.
#[cfg(unix)]
fn local_stream(sock_path: &std::path::Path, first: String) -> Result<std::os::unix::net::UnixStream, String> {
    local_stream_until(sock_path, first, None)
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum LocalStop<'a> {
    Dial(&'a SignIn),
    Save(crate::transfers::Cancel<'a>),
}

#[cfg(unix)]
impl LocalStop<'_> {
    fn cancelled(self) -> bool {
        match self {
            Self::Dial(dial) => dial.cancelled.load(Ordering::Acquire),
            Self::Save(save) => save.is_cancelled(),
        }
    }
}

#[cfg(unix)]
fn local_stream_until(sock_path: &Path, first: String, stop: Option<LocalStop<'_>>) -> Result<std::os::unix::net::UnixStream, String> {
    #[cfg(test)]
    test_roads::socket(sock_path, "a stream from the daemon");
    start_local_stream(sock_path, first.as_bytes(), Instant::now() + ANSWER_WAIT, stop)
}

/// A binary request to a local service. Connect and send within one deadline,
/// then return a blocking stream so the caller can set its own reply timeout.
#[cfg(unix)]
pub(super) fn local_request(sock_path: &Path, first: &[u8], deadline: Instant) -> Result<std::os::unix::net::UnixStream, String> {
    start_local_stream(sock_path, first, deadline, None)
}

#[cfg(unix)]
fn start_local_stream(sock_path: &Path, first: &[u8], deadline: Instant, stop: Option<LocalStop<'_>>) -> Result<std::os::unix::net::UnixStream, String> {
    let mut stream = connect_unix_by_deadline(sock_path, deadline, stop)?;
    let _watch = match stop {
        Some(LocalStop::Dial(d)) => Some(d.watch(&stream)?),
        _ => None,
    };
    write_local(&mut stream, first, deadline, stop)?;
    stream.set_nonblocking(false).map_err(|e| e.to_string())?;
    Ok(stream)
}

/// Interrupt a bridge even if it is still opening or waiting for send credit.
#[derive(Clone, Default)]
pub(crate) struct StreamCancel {
    inner: Option<Arc<(AtomicBool, tokio::sync::Notify)>>,
}

impl StreamCancel {
    fn for_terminal(stop: &crate::terminal_work::Stop) -> Result<Self, String> {
        let cancel = Self { inner: Some(Arc::new((AtomicBool::new(false), tokio::sync::Notify::new()))) };
        let wake = cancel.clone();
        if !stop.arm(move || wake.cancel()) { return Err(String::new()) }
        Ok(cancel)
    }

    pub(crate) fn cancel(&self) {
        if let Some(inner) = &self.inner {
            inner.0.store(true, Ordering::Release);
            inner.1.notify_waiters();
        }
    }
}

/// RAII guard that fires a `StreamCancel` on drop unless explicitly disarmed
/// after clean completion so normal finished streams flush FIN cleanly.
pub(crate) struct CancelOnDrop(Option<StreamCancel>);

impl CancelOnDrop {
    pub(crate) fn arm(cancel: StreamCancel) -> Self {
        Self(Some(cancel))
    }

    pub(crate) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(cancel) = self.0.take() {
            cancel.cancel();
        }
    }
}

#[cfg(unix)]
fn poll_unix_fd(fd: std::os::unix::io::RawFd, events: libc::c_short, abs_deadline: Instant, stop: Option<LocalStop<'_>>) -> Result<(), String> {
    loop {
        if stop.is_some_and(LocalStop::cancelled) {
            return Err(String::new());
        }
        let rem = remaining(abs_deadline)?;
        let wait = if stop.is_some() && events == libc::POLLOUT { rem.min(Duration::from_millis(20)) } else { rem };
        let timeout_ms = i32::try_from(wait.as_millis().max(1)).unwrap_or(i32::MAX);
        let mut pfd = libc::pollfd { fd, events, revents: 0 };
        let n = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if n > 0 {
            let _ = remaining(abs_deadline)?;
            return Ok(());
        }
        if n == 0 {
            let _ = remaining(abs_deadline)?;
            continue;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err.to_string());
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static BACKLOG: std::cell::Cell<Option<std::sync::mpsc::Sender<()>>> = const { std::cell::Cell::new(None) };
}

#[cfg(unix)]
fn connect_unix_by_deadline(sock_path: &Path, abs_deadline: Instant, stop: Option<LocalStop<'_>>) -> Result<std::os::unix::net::UnixStream, String> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd};

    let bytes = sock_path.as_os_str().as_bytes();
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    if bytes.is_empty() || bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return Err(olo_kit::en!("cannot connect to {}: invalid socket path", sock_path.display()));
    }
    for (dst, &src) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *dst = src as libc::c_char;
    }
    let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;

    loop {
        if stop.is_some_and(LocalStop::cancelled) {
            return Err(String::new());
        }
        let _ = remaining(abs_deadline)?;
        let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0) };
        if raw < 0 {
            return Err(olo_kit::en!("cannot connect to {}: {}", sock_path.display(), std::io::Error::last_os_error()));
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let rc = unsafe { libc::connect(fd.as_raw_fd(), (&raw const addr).cast::<libc::sockaddr>(), addr_len) };
        if rc == 0 {
            return Ok(std::os::unix::net::UnixStream::from(fd));
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINPROGRESS) => {
                poll_unix_fd(fd.as_raw_fd(), libc::POLLOUT, abs_deadline, stop)?;
                let mut so_err: libc::c_int = 0;
                let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                let g = unsafe { libc::getsockopt(fd.as_raw_fd(), libc::SOL_SOCKET, libc::SO_ERROR, (&raw mut so_err).cast(), &mut len) };
                if g < 0 {
                    return Err(olo_kit::en!("cannot connect to {}: {}", sock_path.display(), std::io::Error::last_os_error()));
                }
                if so_err != 0 {
                    return Err(olo_kit::en!("cannot connect to {}: {}", sock_path.display(), std::io::Error::from_raw_os_error(so_err)));
                }
                return Ok(std::os::unix::net::UnixStream::from(fd));
            }
            Some(libc::EAGAIN | libc::EINTR) => {
                #[cfg(test)]
                if let Some(started) = BACKLOG.take() { let _ = started.send(()); }
                let rem = remaining(abs_deadline)?;
                std::thread::sleep(rem.min(Duration::from_millis(5)));
            }
            _ => return Err(olo_kit::en!("cannot connect to {}: {}", sock_path.display(), err)),
        }
    }
}

#[cfg(unix)]
fn write_local(stream: &mut std::os::unix::net::UnixStream, body: &[u8], abs_deadline: Instant, stop: Option<LocalStop<'_>>) -> Result<(), String> {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    let mut written = 0;
    while written < body.len() {
        if stop.is_some_and(LocalStop::cancelled) {
            return Err(String::new());
        }
        let _ = remaining(abs_deadline)?;
        match stream.write(&body[written..]) {
            Ok(0) => return Err(std::io::Error::from(std::io::ErrorKind::WriteZero).to_string()),
            Ok(n) => {
                written += n;
                let _ = remaining(abs_deadline)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => poll_unix_fd(fd, libc::POLLOUT, abs_deadline, stop)?,
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

/// Execute one synchronous `LocalUnix` RPC under ONE absolute `Instant` deadline across
/// connect, write, and reading the full reply line (preventing slow-drip peers from
/// restarting `SO_RCVTIMEO` on each partial byte).
#[cfg(unix)]
fn local_unix_call_by_deadline(sock_path: &Path, body: &[u8], abs_deadline: Instant, dial: Option<&SignIn>) -> Result<RpcReply, String> {
    use std::io::Read as _;
    use std::os::unix::io::AsRawFd as _;

    let stop = dial.map(LocalStop::Dial);
    let mut stream = connect_unix_by_deadline(sock_path, abs_deadline, stop)?;
    let _watch = dial.map(|d| d.watch(&stream)).transpose()?;
    let fd = stream.as_raw_fd();

    write_local(&mut stream, body, abs_deadline, stop)?;

    let mut resp = Vec::with_capacity(512);
    let mut chunk = [0u8; 4096];
    loop {
        let _ = remaining(abs_deadline)?;
        match stream.read(&mut chunk) {
            Ok(0) => {
                let _ = remaining(abs_deadline)?;
                break;
            }
            Ok(n) => {
                let slice = &chunk[..n];
                let done = if let Some(pos) = slice.iter().position(|&b| b == b'\n') {
                    resp.extend_from_slice(&slice[..=pos]);
                    true
                } else {
                    resp.extend_from_slice(slice);
                    false
                };
                let _ = remaining(abs_deadline)?;
                if done {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => poll_unix_fd(fd, libc::POLLIN, abs_deadline, stop)?,
            Err(e) => return Err(e.to_string()),
        }
    }
    let resp_line = String::from_utf8(resp).map_err(|e| e.to_string())?;
    let reply: RpcReply = serde_json::from_str(&resp_line).map_err(|e| e.to_string())?;
    Ok(reply)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuicClose {
    /// Port relay: half-close each direction independently (`tokio::join!`).
    HalfCloseBoth,
    /// Command stream carrying a final frame before local close (such as `ACCOUNT_LOGIN`
    /// sending `Kind::Cancel` then shutting down): local EOF finishes the QUIC send stream
    /// cleanly while stopping the unused receive half with `recv.stop(0)`.
    FinishSendStopRecv,
    /// Upload stream (`Put` / `HomePut`) that may receive a delayed `FileAnswer` after peer
    /// `STOP_SENDING`; local EOF resets both halves, while peer send error keeps draining
    /// `from_peer` until either the reply finishes or the local caller closes its socket.
    DrainReplyOnPeerReset,
    /// Download or read-only stream: local EOF resets both QUIC halves immediately so timed-out
    /// readers never leak the pump task or buffers.
    ResetOnLocalEof,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PumpFinish {
    Done,
    ResetBoth,
    FinishSendStopRecv,
}

/// A stream of the QUIC connection that says `header` first, as this app's end of a
/// socket. TCP must keep the reply direction open after the request ends.
fn quic_stream(rt: &tokio::runtime::Runtime, conn: &quinn::Connection, header: String) -> Result<std::os::unix::net::UnixStream, String> {
    quic_stream_with_cancel(rt, conn, header, None, QuicClose::ResetOnLocalEof)
}

async fn wait_stream_cancelled(cancel: &Option<Arc<(AtomicBool, tokio::sync::Notify)>>) {
    match cancel {
        Some(inner) => loop {
            let notified = inner.1.notified();
            if inner.0.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        },
        None => std::future::pending().await,
    }
}

/// A remote write can wait indefinitely for credit. Watch the app's
/// socket for cancellation while leaving its buffered bytes untouched.
async fn app_hung_up(app: &tokio::net::UnixStream) {
    use std::os::fd::AsFd as _;
    use tokio::io::{Interest, Ready, unix::AsyncFd};
    // A caller can finish writing and still need the reply. Wait until
    // it closes its reader too. This separate registration can discard
    // ordinary writable edges without clearing the pump's readiness.
    let Ok(fd) = app.as_fd().try_clone_to_owned() else { return };
    // SAFETY: the watch owns this duplicate and keeps its descriptor
    // open and unchanged until it drops.
    let Ok(watch) = (unsafe { AsyncFd::register_with_interest(fd, Interest::WRITABLE) }) else { return };
    while let Ok(mut edge) = watch.writable().await {
        if edge.ready().is_write_closed() {
            break;
        }
        edge.clear_ready_matching(Ready::WRITABLE);
    }
}

enum RecvToAppOutcome {
    PeerEndedOrErrored,
    LocalWriteFailed,
}

/// Why QUIC ended the stream for `what`, in the log: its reader sees only its end. Nothing is
/// said of a stream either side let go, which is the code 0, nor of a connection this app
/// closed.
fn note_quic_end(what: &str, e: &std::io::Error) {
    use quinn::{ConnectionError, ReadError, WriteError};
    let Some(why) = e.get_ref() else { return };
    let failed = match (why.downcast_ref(), why.downcast_ref()) {
        (Some(ReadError::Reset(code)), _) | (_, Some(WriteError::Stopped(code))) => *code != 0u32.into(),
        (Some(ReadError::ConnectionLost(e)), _) | (_, Some(WriteError::ConnectionLost(e))) => !matches!(e, ConnectionError::LocallyClosed),
        (read, write) => read.is_some() || write.is_some(),
    };
    if failed {
        tracing::warn!("the QUIC stream for {what} ended: {e}");
    }
}

async fn pump_recv_to_app(what: &str, recv_buf: &mut tokio::io::BufReader<&mut quinn::RecvStream>, to_app: &mut tokio::net::unix::OwnedWriteHalf) -> RecvToAppOutcome {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
    loop {
        match recv_buf.fill_buf().await {
            Ok([]) => return RecvToAppOutcome::PeerEndedOrErrored,
            Err(e) => {
                note_quic_end(what, &e);
                return RecvToAppOutcome::PeerEndedOrErrored;
            }
            Ok(chunk) => {
                let len = chunk.len();
                if to_app.write_all(chunk).await.is_err() {
                    return RecvToAppOutcome::LocalWriteFailed;
                }
                recv_buf.consume(len);
            }
        }
    }
}

/// A positive marker is the only permission to open the companion.
/// An older bridge or daemon starts with JSON, still in the buffer.
async fn receive_presence(
    conn: &quinn::Connection,
    token: &str,
    index: u64,
    control: &mut tokio::io::BufReader<&mut quinn::RecvStream>,
    app: &mut tokio::net::unix::OwnedWriteHalf,
    mut consumed: tokio::sync::watch::Receiver<u64>,
) -> std::io::Result<()> {
    use olo_armada_proto::presence::{PTY_OUT, PTY_READY, PTY_WINDOW};
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _};
    if control.fill_buf().await?.first() != Some(&PTY_READY) {
        drop(consumed);
        tokio::io::copy_buf(control, app).await?;
        return Ok(());
    }
    control.consume(1);
    let output = tokio::time::timeout(Duration::from_secs(10), async {
        let (mut send, output) = conn.open_bi().await.map_err(std::io::Error::other)?;
        send.write_all(format!("AUTH {token} {PTY_OUT} {index}\n").as_bytes()).await?;
        let _ = send.finish();
        Ok::<_, std::io::Error>(output)
    })
    .await
    .map_err(|_| std::io::ErrorKind::TimedOut)??;
    let mut output = tokio::io::BufReader::with_capacity(64 << 10, output);
    let mut delivered = 0u64;
    let mut line = Vec::new();
    loop {
        let room = delivered > 0 && delivered.saturating_sub(*consumed.borrow_and_update()) < PTY_WINDOW;
        // A partial terminal record must not hold up a control push.
        // Keep up to 128 KiB, enough for a full 64 KiB PTY read in
        // base64. Stream the rest of any larger record once committed.
        let terminal = tokio::select! {
            biased;
            ready = control.fill_buf() => {
                if ready?.is_empty() { return Ok(()) }
                false
            }
            changed = consumed.changed(), if !room => {
                if changed.is_err() { return Ok(()) }
                continue;
            }
            read = async { (&mut output).take((128 << 10) - line.len() as u64).read_until(b'\n', &mut line).await }, if room => {
                if read? == 0 { return Ok(()) }
                true
            }
        };
        if terminal {
            app.write_all(&line).await?;
            delivered = delivered.saturating_add(line.len() as u64);
            let complete = line.ends_with(b"\n");
            line.clear();
            if complete {
                continue;
            }
        }
        // Only one line at a time goes to the app, including a large
        // project listing. No second copy of the listing is needed.
        let from: &mut (dyn tokio::io::AsyncBufRead + Unpin + Send) = if terminal { &mut output } else { &mut *control };
        loop {
            let bytes = from.fill_buf().await?;
            if bytes.is_empty() {
                return Ok(());
            }
            let end = bytes.iter().position(|b| *b == b'\n');
            let n = end.map_or(bytes.len(), |i| i + 1);
            app.write_all(&bytes[..n]).await?;
            delivered = delivered.saturating_add(n as u64);
            from.consume(n);
            if end.is_some() {
                break;
            }
        }
    }
}

fn quic_stream_with_cancel(
    rt: &tokio::runtime::Runtime,
    conn: &quinn::Connection,
    header: String,
    cancel: Option<Arc<(AtomicBool, tokio::sync::Notify)>>,
    close: QuicClose,
) -> Result<std::os::unix::net::UnixStream, String> {
    quic_pump(rt, conn, header, cancel, close, None)
}

fn quic_pump(
    rt: &tokio::runtime::Runtime,
    conn: &quinn::Connection,
    header: String,
    cancel: Option<Arc<(AtomicBool, tokio::sync::Notify)>>,
    close: QuicClose,
    window: Option<tokio::sync::watch::Receiver<u64>>,
) -> Result<std::os::unix::net::UnixStream, String> {
    let (ours, theirs) = std::os::unix::net::UnixStream::pair().map_err(|e| e.to_string())?;
    theirs.set_nonblocking(true).map_err(|e| e.to_string())?;
    let conn = conn.clone();
    rt.spawn(async move {
        use tokio::io::AsyncWriteExt as _;
        let Ok(theirs) = tokio::net::UnixStream::from_std(theirs) else { return };
        // (The header's one word that names the stream. The token before it is a secret.)
        let what = header.strip_prefix("AUTH ").and_then(|rest| rest.split_whitespace().nth(1)).unwrap_or("a request");
        let note = |copied: &std::io::Result<u64>| {
            if let Err(e) = copied {
                note_quic_end(what, e);
            }
        };
        let opened = tokio::select! {
            biased;
            () = wait_stream_cancelled(&cancel) => return,
            res = conn.open_bi() => res,
            () = app_hung_up(&theirs), if close == QuicClose::ResetOnLocalEof => return,
        };
        let (mut send, mut recv) = match opened {
            Ok(both) => both,
            Err(quinn::ConnectionError::LocallyClosed) => return,
            Err(e) => {
                tracing::warn!("no QUIC stream could be opened for {what}: {e}");
                return;
            }
        };
        let (from_app, mut to_app) = theirs.into_split();
        let mut recv_buf = tokio::io::BufReader::with_capacity(128 << 10, &mut recv);
        let mut app_buf = tokio::io::BufReader::with_capacity(128 << 10, from_app);
        let finish = tokio::select! {
            biased;
            () = wait_stream_cancelled(&cancel) => PumpFinish::ResetBoth,
            outcome = async {
                let written = tokio::select! {
                    biased;
                    result = send.write_all(header.as_bytes()) => result,
                    () = app_hung_up(app_buf.get_ref().as_ref()), if close == QuicClose::ResetOnLocalEof => return PumpFinish::ResetBoth,
                };
                if let Err(e) = written {
                    note_quic_end(what, &e.into());
                    return PumpFinish::ResetBoth;
                }
                match close {
                    QuicClose::HalfCloseBoth => {
                        tokio::join!(
                            async {
                                note(&tokio::io::copy_buf(&mut recv_buf, &mut to_app).await);
                                let _ = to_app.shutdown().await;
                            },
                            async {
                                note(&tokio::io::copy_buf(&mut app_buf, &mut send).await);
                                let _ = send.finish();
                            }
                        );
                        PumpFinish::Done
                    }
                    QuicClose::FinishSendStopRecv => {
                        let index = send.id().index();
                        let mut to_peer = std::pin::pin!(tokio::io::copy_buf(&mut app_buf, &mut send));
                        let recv_res = tokio::select! {
                            biased;
                            res = &mut to_peer => {
                                note(&res);
                                return if res.is_ok() { PumpFinish::FinishSendStopRecv } else { PumpFinish::ResetBoth };
                            }
                            res = async {
                                if let Some(window) = window {
                                    let token = header.split_whitespace().nth(1).expect("QUIC presence token");
                                    if let Err(e) = receive_presence(&conn, token, index, &mut recv_buf, &mut to_app, window).await {
                                        note_quic_end(what, &e);
                                    }
                                    RecvToAppOutcome::PeerEndedOrErrored
                                } else {
                                    pump_recv_to_app(what, &mut recv_buf, &mut to_app).await
                                }
                            } => res,
                        };
                        match recv_res {
                            // Peer output hit a closed local reader (e.g. `EPIPE` on `to_app`
                            // after the client wrote a final `Cancel` frame and shut down):
                            // stop the unused read half immediately, then finish draining
                            // `app_buf -> send` before closing gracefully with `send.finish()`.
                            RecvToAppOutcome::LocalWriteFailed => {
                                let _ = recv_buf.get_mut().stop(0u32.into());
                                if (&mut to_peer).await.is_ok() {
                                    PumpFinish::FinishSendStopRecv
                                } else {
                                    PumpFinish::ResetBoth
                                }
                            }
                            // Peer finished or reset its send half: exit promptly so `to_app`
                            // shuts down and idle two-way callers observe EOF instead of hanging.
                            RecvToAppOutcome::PeerEndedOrErrored => PumpFinish::Done,
                        }
                    }
                    QuicClose::DrainReplyOnPeerReset => {
                        let mut from_peer = std::pin::pin!(tokio::io::copy_buf(&mut recv_buf, &mut to_app));
                        let send_done = tokio::select! {
                            res = &mut from_peer => {
                                note(&res);
                                None
                            }
                            res = tokio::io::copy_buf(&mut app_buf, &mut send) => {
                                note(&res);
                                Some(res)
                            }
                        };
                        match send_done {
                            None => PumpFinish::Done,
                            // `Put`/`HomePut` callers do not half-close their local socket: EOF here
                            // means the caller closed or dropped it, so reset both QUIC halves.
                            Some(Ok(_)) => PumpFinish::ResetBoth,
                            // Peer reset our send half (e.g. `STOP_SENDING` before a delayed refusal):
                            // keep draining `from_peer` while aborting at once if the local caller
                            // closes its socket (EOF on `app_buf`).
                            Some(Err(_)) => {
                                #[cfg(test)]
                                test_rpc::note_drain_reply_peer_reset(conn.stable_id());
                                let caller_closed = async {
                                    let mut sink = [0u8; 64];
                                    while matches!(tokio::io::AsyncReadExt::read(&mut app_buf, &mut sink).await, Ok(n) if n > 0) {}
                                };
                                tokio::select! {
                                    _ = &mut from_peer => PumpFinish::Done,
                                    () = caller_closed => PumpFinish::ResetBoth,
                                }
                            }
                        }
                    }
                    QuicClose::ResetOnLocalEof => {
                        tokio::select! {
                            res = tokio::io::copy_buf(&mut recv_buf, &mut to_app) => {
                                note(&res);
                                PumpFinish::Done
                            }
                            // Local socket closed before peer finished (e.g. read timeout on a
                            // download): reset both QUIC halves immediately so nothing leaks.
                            res = tokio::io::copy_buf(&mut app_buf, &mut send) => {
                                note(&res);
                                PumpFinish::ResetBoth
                            }
                        }
                    }
                }
            } => outcome,
        };
        drop(recv_buf);
        drop(app_buf);
        let finish = if cancel.as_ref().is_some_and(|c| c.0.load(Ordering::Acquire)) { PumpFinish::ResetBoth } else { finish };
        match finish {
            PumpFinish::ResetBoth => {
                let _ = send.reset(0u32.into());
                let _ = recv.stop(0u32.into());
                let _ = to_app.shutdown().await;
            }
            PumpFinish::FinishSendStopRecv => {
                let _ = send.finish();
                let _ = recv.stop(0u32.into());
                let _ = to_app.shutdown().await;
            }
            PumpFinish::Done => {
                if close != QuicClose::HalfCloseBoth {
                    let _ = send.finish();
                    let _ = to_app.shutdown().await;
                }
            }
        }
    });
    Ok(ours)
}

fn terminal_session(
    rt: &tokio::runtime::Runtime,
    ssh: &russh::client::Handle<SshClientHandler>,
    stop: &crate::terminal_work::Stop,
) -> Result<Option<(Closing, StreamCancel)>, String> {
    let cancel = StreamCancel::for_terminal(stop)?;
    let opened = rt.block_on(async {
        tokio::select! {
            biased;
            () = wait_stream_cancelled(&cancel.inner) => Err(String::new()),
            result = tokio::time::timeout(ANSWER_WAIT, ssh.channel_open_session()) => match result {
                Ok(Ok(ch)) => Ok(Some(Closing::new(ch))),
                Ok(Err(russh::Error::ChannelOpenFailure(_))) => Ok(None),
                Ok(Err(e)) => Err(format!("SSH open channel: {e}")),
                Err(_) => Err("SSH RPC channel open timed out".into()),
            },
        }
    })?;
    Ok(opened.map(|ch| (ch, cancel)))
}

/// `cmd` run on the host over SSH, `first` its first input, as this app's end of a socket.
fn ssh_stream(rt: &tokio::runtime::Runtime, ssh: &Arc<russh::client::Handle<SshClientHandler>>, what: &str, cmd: String, first: Vec<u8>, port: bool) -> Result<std::os::unix::net::UnixStream, String> {
    let line = carried(what, &cmd, LinePath::Account)?;
    let ssh = ssh.clone();
    let open = async move { ssh.channel_open_session().await.ok().map(Closing::new) };
    ssh_socket(rt, open, line, first, port, StreamCancel::default())
}

fn ssh_socket(
    rt: &tokio::runtime::Runtime,
    open: impl std::future::Future<Output = Option<Closing>> + Send + 'static,
    line: String,
    first: Vec<u8>,
    port: bool,
    cancel: StreamCancel,
) -> Result<std::os::unix::net::UnixStream, String> {
    let (ours, theirs) = std::os::unix::net::UnixStream::pair().map_err(|e| e.to_string())?;
    theirs.set_nonblocking(true).map_err(|e| e.to_string())?;
    let bridge = async move {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let Ok(theirs) = tokio::net::UnixStream::from_std(theirs) else { return };
        let setup = async {
            let channel = open.await?;
            channel.exec(true, line).await.ok()?;
            if !first.is_empty() {
                channel.data(&first[..]).await.ok()?;
            }
            Some(channel)
        };
        let ready = tokio::select! {
            biased;
            result = setup => result,
            () = app_hung_up(&theirs) => return,
        };
        let Some(mut channel) = ready else { return };
        let (mut from_app, mut to_app) = theirs.into_split();
        let mut buf = vec![0u8; 64 << 10];
        let (mut sent_eof, mut received_eof) = (false, false);
        // Whether the app wrote bytes that went to the host, and whether it then ended its
        // writing: the one end that owes the host what was written last.
        let (mut wrote, mut finished) = (false, false);
        loop {
            tokio::select! {
                said = channel.wait() => match said {
                    Some(russh::ChannelMsg::Data { data }) => {
                        if to_app.write_all(&data).await.is_err() {
                            break;
                        }
                    }
                    Some(russh::ChannelMsg::Eof) if port => {
                        // The remote TCP peer can finish its reply before it
                        // finishes reading the request.
                        let _ = to_app.shutdown().await;
                        received_eof = true;
                    }
                    Some(russh::ChannelMsg::Eof | russh::ChannelMsg::Close) | None => break,
                    Some(_) => {}
                },
                read = from_app.read(&mut buf), if !sent_eof => match read {
                    Ok(0) if port => {
                        if channel.eof().await.is_err() { break; }
                        sent_eof = true;
                    }
                    Ok(0) => {
                        finished = wrote;
                        break;
                    }
                    Err(_) => break,
                    Ok(n) => {
                        let sent = tokio::select! {
                            biased;
                            result = channel.data(&buf[..n]) => result,
                            // After closing our own write half, HUP can also
                            // mean the last bytes are still waiting to drain.
                            () = app_hung_up(from_app.as_ref()), if !received_eof => break,
                        };
                        if sent.is_err() {
                            break;
                        }
                        wrote = true;
                    }
                },
            }
            if sent_eof && received_eof {
                finished = true;
                break;
            }
        }
        // (The app's end first: it does not wait behind the session for a close in order.)
        let _ = to_app.shutdown().await;
        // A stream the app only read, or one that broke or that the host ended, is given
        // up: closed ahead. (Closed in order, a followed log let go beside a stalled
        // channel went on holding one of the host's sessions.)
        if finished {
            channel.end().await;
        }
    };
    rt.spawn(async move {
        tokio::select! {
            biased;
            () = wait_stream_cancelled(&cancel.inner) => {}
            () = bridge => {}
        }
    });
    Ok(ours)
}

/// What a pipelined RPC stream ([`RpcPipe`]) delivers back to its caller.
pub enum PipeEvent {
    /// One reply read from the ordered stream, in the host's order.
    Reply(Box<RpcReply>),
    /// The stream closed, timed out opening, or hit an I/O error.
    Broken(String),
}

enum RpcPipeTx {
    #[cfg(unix)]
    Sync(std::sync::mpsc::Sender<String>),
    Async(tokio::sync::mpsc::UnboundedSender<String>),
}

/// One open, ordered, full-duplex JSON-lines RPC pipe ([`ArmadaConn::open_rpc_pipe`]).
pub struct RpcPipe {
    conn: Arc<ArmadaConn>,
    tx: RpcPipeTx,
    close: Option<Box<dyn FnOnce() + Send>>,
}

impl RpcPipe {
    /// The connection this pipe runs over.
    pub fn conn(&self) -> &Arc<ArmadaConn> {
        &self.conn
    }

    /// Enqueues `request` on the ordered pipe without waiting for earlier answers. Returns
    /// the envelope's `id` so the caller matches replies in order.
    pub fn send(&self, request: Request) -> Result<u64, String> {
        self.send_with_receipt(request, None)
    }

    fn send_with_receipt(&self, request: Request, notice_receipt: Option<Vec<u64>>) -> Result<u64, String> {
        let (user, next_id) = match &*self.conn {
            #[cfg(unix)]
            ArmadaConn::LocalUnix { user, next_id, .. } => (user, next_id),
            ArmadaConn::RemoteQuic { user, next_id, .. } | ArmadaConn::RemoteSshStdio { user, next_id, .. } => (user, next_id),
        };
        let id = next_id.sequence.fetch_add(1, Ordering::Relaxed);
        let env = RpcEnvelope { id, caller: CallerContext { user: Some(user.clone()), notice_receipt, ..Default::default() }, request };
        let mut body = env.line_for_daemon(olo_armada_proto::WIRE_LEVEL, self.conn.daemon_wire()).map_err(|e| e.to_string())?;
        body.push('\n');
        let ok = match &self.tx {
            #[cfg(unix)]
            RpcPipeTx::Sync(tx) => tx.send(body).is_ok(),
            RpcPipeTx::Async(tx) => tx.send(body).is_ok(),
        };
        if ok { Ok(id) } else { Err("RPC pipe closed".to_owned()) }
    }
}

impl Drop for RpcPipe {
    fn drop(&mut self) {
        if let Some(close) = self.close.take() {
            close();
        }
    }
}

/// A snapshot can span thousands of packets. Search each byte once and
/// keep a split UTF-8 character intact until the line is complete.
#[derive(Default)]
struct ReplyLines {
    bytes: Vec<u8>,
    start: usize,
    scanned: usize,
}

impl ReplyLines {
    // A persistent pipe forgets earlier replies. A one-shot SSH command
    // returns its entire output, so it appends directly to the same buffer.
    fn receive(&mut self, data: &[u8]) {
        self.bytes.drain(..self.start);
        self.scanned -= self.start;
        self.start = 0;
        self.bytes.extend_from_slice(data);
    }

    fn next_line(&mut self) -> Option<&[u8]> {
        let Some(at) = self.bytes[self.scanned..].iter().position(|b| *b == b'\n') else {
            self.scanned = self.bytes.len();
            return None;
        };
        self.scanned += at + 1;
        let start = self.start;
        self.start = self.scanned;
        Some(&self.bytes[start..self.start - 1])
    }

    fn report(&mut self, data: &[u8], on_line: &mut impl FnMut(&str)) {
        self.bytes.extend_from_slice(data);
        while let Some(bytes) = self.next_line() {
            let line = String::from_utf8_lossy(bytes);
            if !line.trim().is_empty() {
                on_line(line.trim());
            }
        }
    }

    fn finish(self, on_line: &mut impl FnMut(&str)) -> String {
        let last = String::from_utf8_lossy(&self.bytes[self.start..]);
        if !last.trim().is_empty() {
            on_line(last.trim());
        }
        String::from_utf8(self.bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
    }
}

/// [`ArmadaConn::ordered`].
pub struct OrderedLink {
    conn: Arc<ArmadaConn>,
    /// Persistent local Unix socket connection, once open.
    #[cfg(unix)]
    local: Option<(std::os::unix::net::UnixStream, BufReader<std::os::unix::net::UnixStream>)>,
    /// The SSH fallback's open channel to a bridge on the host, once there is one.
    channel: Option<Closing>,
    /// Persistent bidirectional QUIC RPC stream, once there is one.
    quic: Option<(quinn::SendStream, tokio::io::BufReader<quinn::RecvStream>)>,
    /// What the bridge has said that isn't a whole line yet.
    pending: ReplyLines,
}

impl OrderedLink {
    /// As [`ArmadaConn::call_reply`], enforcing `wait` on all three transports and keeping
    /// one persistent stream open over local Unix, SSH, and QUIC. An answer that doesn't come
    /// within `wait` is an error, and the stream is given up so the next request opens another.
    #[cfg(test)]
    pub fn call_reply(&mut self, request: Request, wait: Duration) -> Result<RpcReply, String> {
        self.ask(request, wait, None)
    }

    pub(super) fn ask(&mut self, request: Request, wait: Duration, dial: Option<&SignIn>) -> Result<RpcReply, String> {
        if let Some(dial) = dial {
            dial.check()?;
        }
        if let Some(line) = self.conn.navigation_line()
            && !matches!(request, Request::ScreenInventory | Request::ScreenList)
        {
            return line.call(request, wait);
        }
        let daemon_wire = self.conn.daemon_wire();
        match &*self.conn {
            #[cfg(unix)]
            ArmadaConn::LocalUnix { sock_path, user, next_id, .. } => {
                use std::os::fd::AsRawFd as _;
                use std::os::unix::net::UnixStream;
                let id = next_id.sequence.fetch_add(1, Ordering::Relaxed);
                let env = RpcEnvelope { id, caller: CallerContext { user: Some(user.clone()), ..Default::default() }, request };
                let line = env.line_for_daemon(olo_armada_proto::WIRE_LEVEL, daemon_wire).map_err(|e| e.to_string())?;
                // Probe any cached idle socket with MSG_PEEK | MSG_DONTWAIT before writing
                // so a daemon restart or unexpected unread data reconnects cleanly.
                if let Some((_, reader)) = &self.local {
                    let buffered = !reader.buffer().is_empty();
                    let alive = if buffered {
                        false
                    } else {
                        let mut byte = 0u8;
                        // SAFETY: nonblocking 1-byte peek on an open stream descriptor owned by `self.local`.
                        let n = unsafe { libc::recv(reader.get_ref().as_raw_fd(), (&raw mut byte).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
                        n < 0 && matches!(std::io::Error::last_os_error().kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted)
                    };
                    if !alive {
                        self.local = None;
                    }
                }
                if self.local.is_none() {
                    #[cfg(test)]
                    test_roads::socket(sock_path, "an ordered call to the daemon");
                    let stream = UnixStream::connect(sock_path).map_err(|e| olo_kit::en!("cannot connect to {}: {}", sock_path.display(), e))?;
                    let read_half = stream.try_clone().map_err(|e| e.to_string())?;
                    self.local = Some((stream, BufReader::new(read_half)));
                }
                let asked = {
                    let (stream, reader) = self.local.as_mut().unwrap();
                    let _watch = dial.map(|d| d.watch(stream)).transpose()?;
                    let _ = stream.set_read_timeout(Some(wait));
                    let _ = stream.set_write_timeout(Some(wait));
                    let _ = reader.get_ref().set_read_timeout(Some(wait));
                    stream.write_all(format!("{line}\n").as_bytes()).map_err(|e| e.to_string()).and_then(|()| stream.flush().map_err(|e| e.to_string())).and_then(|()| {
                        let mut resp_line = String::new();
                        loop {
                            resp_line.clear();
                            let n = reader.read_line(&mut resp_line).map_err(|e| e.to_string())?;
                            if n == 0 {
                                return Err(olo_kit::en!("the daemon closed its socket").to_owned());
                            }
                            if resp_line.trim().is_empty() {
                                continue;
                            }
                            return serde_json::from_str::<RpcReply>(resp_line.trim()).map_err(|e| e.to_string());
                        }
                    })
                };
                if asked.is_err() {
                    self.let_go();
                }
                asked
            }
            ArmadaConn::RemoteQuic { rt, conn, token, user, next_id, .. } => {
                let id = next_id.sequence.fetch_add(1, Ordering::Relaxed);
                let env = RpcEnvelope { id, caller: CallerContext { user: Some(user.clone()), ..Default::default() }, request };
                let body = env.line_for_daemon(olo_armada_proto::WIRE_LEVEL, daemon_wire).map_err(|e| e.to_string())?;
                let quic = &mut self.quic;
                let asked = rt.block_on(during_dial(dial, async {
                    use tokio::io::AsyncBufReadExt as _;
                    let deadline = tokio::time::Instant::now() + wait;
                    tokio::time::timeout_at(deadline, async {
                        if quic.is_none() {
                            let (mut send, recv) = conn.open_bi().await.map_err(|e| format!("QUIC open_bi: {e}"))?;
                            send.write_all(format!("AUTH {token} RPC\n").as_bytes()).await.map_err(|e| format!("QUIC auth write: {e}"))?;
                            *quic = Some((send, tokio::io::BufReader::new(recv)));
                        }
                        let Some((send, reader)) = quic.as_mut() else { return Err("no QUIC stream".to_owned()) };
                        send.write_all(format!("{body}\n").as_bytes()).await.map_err(|e| format!("QUIC write: {e}"))?;
                        let mut line = String::new();
                        loop {
                            line.clear();
                            let n = reader.read_line(&mut line).await.map_err(|e| format!("QUIC read: {e}"))?;
                            if n == 0 {
                                return Err(olo_kit::en!("the bridge on the host ended").to_owned());
                            }
                            if line.trim().is_empty() {
                                continue;
                            }
                            return serde_json::from_str::<RpcReply>(line.trim()).map_err(|e| format!("decode reply: {e}"));
                        }
                    })
                    .await
                    .map_err(|_| olo_kit::en!("the host didn’t answer").to_owned())?
                }));
                if asked.is_err() {
                    self.let_go();
                }
                asked
            }
            ArmadaConn::RemoteSshStdio { rt, ssh, user, key_fp, next_id, older, .. } => {
                let id = next_id.sequence.fetch_add(1, Ordering::Relaxed);
                let env = RpcEnvelope { id, caller: CallerContext { user: Some(user.clone()), ..Default::default() }, request };
                let body = env.line_for_daemon(olo_armada_proto::WIRE_LEVEL, daemon_wire).map_err(|e| e.to_string())?;
                let (channel, pending) = (&mut self.channel, &mut self.pending);
                let asked = rt.block_on(during_dial(dial, async {
                    let deadline = tokio::time::Instant::now() + wait;
                    tokio::time::timeout_at(deadline, async {
                        if channel.is_none() {
                            let RpcStart { line, hello } = rpc_start(user, key_fp.as_deref(), older.load(Ordering::Relaxed))?;
                            let opened = Closing::new(ssh.channel_open_session().await.map_err(|e| format!("SSH open channel: {e}"))?);
                            exec_line(&opened, line).await?;
                            if !hello.is_empty() {
                                opened.data(&hello[..]).await.map_err(|e| format!("SSH write: {e}"))?;
                            }
                            *pending = ReplyLines::default();
                            *channel = Some(opened);
                        }
                        let Some(open) = channel.as_mut() else { return Err("no channel".to_owned()) };
                        open.data(format!("{body}\n").as_bytes()).await.map_err(|e| format!("SSH write: {e}"))?;
                        loop {
                            if let Some(line) = pending.next_line() {
                                if line.trim_ascii().is_empty() {
                                    continue;
                                }
                                return serde_json::from_slice::<RpcReply>(line).map_err(|e| format!("decode reply: {e}"));
                            }
                            match open.wait().await {
                                Some(russh::ChannelMsg::Data { data }) => pending.receive(&data),
                                Some(russh::ChannelMsg::Eof | russh::ChannelMsg::Close | russh::ChannelMsg::ExitStatus { .. }) | None => {
                                    return Err(olo_kit::en!("the bridge on the host ended").to_owned());
                                }
                                Some(_) => {}
                            }
                        }
                    })
                    .await
                    .map_err(|_| olo_kit::en!("the host didn’t answer").to_owned())?
                }));
                if asked.is_err() {
                    self.let_go();
                }
                asked
            }
        }
    }

    /// The persistent SSH channel or QUIC stream let go so the bridge on the host ends and
    /// releases its session slot (`sshd` `MaxSessions`). The channel is closed as it is
    /// dropped ([`Closing`]). (An end of input and a close sent from a task waited for room
    /// in the session's queue: after a call that timed out behind another channel's data,
    /// neither was sent.)
    fn let_go(&mut self) {
        #[cfg(unix)]
        {
            self.local = None;
        }
        self.channel = None;
        if let (Some((mut send, recv)), ArmadaConn::RemoteQuic { rt, .. }) = (self.quic.take(), &*self.conn) {
            rt.spawn(async move {
                let _ = send.finish();
                let _ = recv.into_inner().stop(0u32.into());
            });
        }
        self.pending = ReplyLines::default();
    }
}

impl Drop for OrderedLink {
    fn drop(&mut self) {
        self.let_go();
    }
}

/// A host whose key this computer has never seen: said to the person with its
/// fingerprint, and remembered once they trust it ([`HostKey::trust`]). It travels in the
/// connection's error (errors here are words), marked so the window that shows the error
/// can offer to trust it ([`HostKey::in_error`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostKey {
    pub host: String,
    pub port: u16,
    /// "ED25519", "RSA"…
    pub kind: String,
    /// "SHA256:…"
    pub fingerprint: String,
    /// The OpenSSH identity we saw. A certificate carries the signer
    /// needed to check for revocation again when the person answers.
    pub openssh: String,
}

const HOST_KEY_MARK: &str = "\u{1}unknown-host-key\t";

impl HostKey {
    pub(crate) fn to_error(&self) -> String {
        format!("{HOST_KEY_MARK}{}\t{}\t{}\t{}\t{}", self.host, self.port, self.kind, self.fingerprint, self.openssh)
    }

    /// The unknown key an error is about, if it is one.
    pub fn in_error(error: &str) -> Option<HostKey> {
        let rest = &error[error.find(HOST_KEY_MARK)? + HOST_KEY_MARK.len()..];
        let mut parts = rest.lines().next()?.splitn(5, '\t');
        Some(HostKey { host: parts.next()?.to_owned(), port: parts.next()?.parse().ok()?, kind: parts.next()?.to_owned(), fingerprint: parts.next()?.to_owned(), openssh: parts.next()?.to_owned() })
    }

    /// The key remembered for its host, in the person's own `~/.ssh/known_hosts` (what
    /// `ssh` and Olo Rex Client go by too): the next connection finds it known. The answer
    /// is to a question asked when the host was refused, so the file is read again first,
    /// as it is now. A key known there already is not written a second time. A key the
    /// file now refuses (another key is there for the host, or this one is revoked) is not
    /// written either, and the answer is taken: the connection made next reads the file
    /// and says the refusal. (Before, the key was appended whatever the file had come to
    /// say, and `ssh`, which takes any line that matches, then knew a host by both keys.)
    pub fn trust(&self) -> Result<(), String> {
        self.trust_in(&known_hosts_file()?)
    }

    fn trust_in(&self, file: &std::path::Path) -> Result<(), String> {
        use russh::keys::{Certificate, PublicKey, PublicKeyOrCertificate};
        let identity = Certificate::from_openssh(&self.openssh)
            .map(PublicKeyOrCertificate::from)
            .or_else(|_| PublicKey::from_openssh(&self.openssh).map(PublicKeyOrCertificate::from))
            .map_err(|e| olo_kit::en!("the host’s key couldn’t be read: {}", e))?;
        match russh::keys::known_hosts::check_known_hosts_identity_path(&self.host, self.port, &identity, file) {
            Ok(false) => {}
            Ok(true) | Err(russh::keys::Error::KeyChanged { .. } | russh::keys::Error::KeyRevoked { .. }) => return Ok(()),
            Err(e) => return Err(olo_kit::en!("{}’s identity couldn’t be checked ({}). Nothing was sent to it.", self.host, e)),
        }
        if let Some(dir) = file.parent() {
            use std::os::unix::fs::DirBuilderExt as _;
            let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir);
        }
        russh::keys::known_hosts::learn_known_hosts_path(&self.host, self.port, &identity.public_key(), file).map_err(|e| olo_kit::en!("{} couldn’t be written: {}", file.display(), e))
    }
}

/// Where host keys are known: the person's own `~/.ssh/known_hosts`.
fn known_hosts_file() -> Result<PathBuf, String> {
    #[cfg(test)]
    if let Some(dir) = TEST_KNOWN_HOSTS.lock().unwrap().upgrade() {
        return Ok(dir.join("known_hosts"));
    }
    let home = olo_xdg::home_dir().ok_or_else(|| olo_kit::en!("Armada can’t find your SSH host keys because HOME doesn’t name an absolute path.").to_string())?;
    Ok(crate::config::account_file(home.join(".ssh/known_hosts")))
}

/// A known-hosts file of the tests' own: a test never writes in the person's.
#[cfg(test)]
pub(crate) static TEST_KNOWN_HOSTS: std::sync::Mutex<std::sync::Weak<crate::test_dir::TestDir>> = std::sync::Mutex::new(std::sync::Weak::new());

/// Where a test of the app may connect: a daemon's socket in a test's own folder (a fake
/// daemon's, in a [`crate::test_dir::TestDir`]), and a host over SSH or QUIC only where the
/// test started it itself on this computer ([`test_roads::host_started`]: a container or a
/// VM of the live tests). Any other road panics before it is taken, saying which road and
/// what the test did wrong, and nothing of where it led (no address, no path of the
/// account's, nothing of the environment): no test reaches the account's daemon, a host it
/// names, the person's SSH keys, or the network. (A test window given an SSH host dialled
/// it as it opened; one given `local` dialled `$OLO_ARMADA_SOCK`, the live daemon of the
/// agent running the tests, which refused it at Hello: found-6, found-9.) Nor does a test
/// run a command on this computer as its account: the shell of a host on this computer
/// answers what its test gave ([`test_roads::shell_answers`]), and a test that gave none
/// fails where it asked for it. (A window connecting to a made-up host on this computer
/// asked the account's own Token Manager how it stood, through `/bin/sh`, wherever `olo-pool`
/// wasn't on PATH, and its answer listed the host again under the test's asserts.)
#[cfg(test)]
pub(crate) mod test_roads {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    /// What a test answers for a command asked of its host's account: whether it
    /// succeeded, and what it printed.
    pub(crate) type Answers = Arc<dyn Fn(&str) -> (bool, String) + Send + Sync>;

    type FollowFuture = std::pin::Pin<Box<dyn std::future::Future<Output = (bool, String)> + Send>>;
    type FollowAnswer = Arc<dyn Fn(String) -> FollowFuture + Send + Sync>;

    #[derive(Clone)]
    pub(crate) struct ShellAnswers {
        pub(crate) command: Answers,
        pub(super) follow: Option<FollowAnswer>,
    }

    impl ShellAnswers {
        pub(crate) fn command_only(answer: impl Fn(&str) -> (bool, String) + Send + Sync + 'static) -> Self {
            Self { command: Arc::new(answer), follow: None }
        }
    }

    /// The answers of each test that gave them, by its host's socket.
    static SHELLS: Mutex<Vec<(PathBuf, ShellAnswers)>> = Mutex::new(Vec::new());

    // Each test host forwards SSH on 127.0.0.1. Only the VMs forward QUIC.
    static STARTED: Mutex<BTreeMap<u16, Option<u16>>> = Mutex::new(BTreeMap::new());

    #[must_use]
    pub(crate) struct Started(u16);

    pub(crate) fn host_started(ssh: u16, quic: Option<u16>) -> Started {
        STARTED.lock().unwrap_or_else(|e| e.into_inner()).insert(ssh, quic);
        Started(ssh)
    }

    impl Drop for Started {
        fn drop(&mut self) {
            STARTED.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
        }
    }

    /// `host` connected to by `road`: its socket a test's own, or a host the test started.
    pub(crate) fn may_connect(host: &crate::config::HostEntry, road: &str) {
        if host.is_local() {
            match host.socket_path.as_deref() {
                Some(sock) => socket(Path::new(sock), road),
                None => panic!("a test's host named no socket of its own, so {road} would dial the account's own daemon: give the host a socket in a TestDir"),
            }
        } else {
            let (_, name, port) = super::parse_ssh_address(&host.address);
            self::host(&name, port, road);
        }
    }

    /// The daemon's socket at `path`, reached by `road`.
    pub(crate) fn socket(path: &Path, road: &str) {
        assert!(crate::test_dir::is_a_tests(path), "a test reached a daemon's socket outside a folder of its own, by {road}: give its host a socket in a TestDir (with a fake daemon there to answer)");
    }

    /// A host at `name`:`port`, reached by `road`.
    pub(crate) fn host(name: &str, port: u16, road: &str) {
        let started = name == "127.0.0.1" && STARTED.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&port);
        assert!(started, "a test reached a host it didn't start, by {road}: no test of the app reaches a host over the network; a live test starts its own (TestHost)");
    }

    /// Whether QUIC may go to `addr`: a port forwarded to a host the test started.
    pub(crate) fn quic(addr: std::net::SocketAddr) -> bool {
        addr.ip() == std::net::Ipv4Addr::LOCALHOST && STARTED.lock().unwrap_or_else(|e| e.into_inner()).values().any(|&port| port == Some(addr.port()))
    }

    /// The desktop asked for the person's SSH keys, for a host.
    pub(crate) fn desktop_keys() {
        panic!("a test's host asked this desktop for the person's SSH keys (Olo Passwords, or the desktop's SSH agent): answer it with an agent of the test's own");
    }

    /// Commands asked of the account of the host at `sock`, a test's own socket, answered
    /// by `answer` and never run. Its pool is then the host's, not the desktop's (asked
    /// through that shell, as a far host's is).
    pub(crate) fn shell_answers(sock: &Path, answer: impl Fn(&str) -> (bool, String) + Send + Sync + 'static) {
        socket(sock, "a test's answers for its host's commands");
        SHELLS.lock().unwrap_or_else(|e| e.into_inner()).push((sock.to_owned(), ShellAnswers { command: Arc::new(answer), follow: None }));
    }

    /// A followed command in a fake host can wait for output without blocking its runtime.
    pub(crate) fn shell_follow_answers<F, R>(sock: &Path, answer: impl Fn(&str) -> (bool, String) + Send + Sync + 'static, follow: F)
    where
        F: Fn(String) -> R + Send + Sync + 'static,
        R: std::future::Future<Output = (bool, String)> + Send + 'static,
    {
        socket(sock, "a test's answers for its host's commands");
        SHELLS.lock().unwrap_or_else(|e| e.into_inner()).push((sock.to_owned(), ShellAnswers { command: Arc::new(answer), follow: Some(Arc::new(move |command| Box::pin(follow(command)))) }));
    }

    fn answers(sock: &Path) -> Option<ShellAnswers> {
        SHELLS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(at, _)| at == sock).map(|(_, answer)| answer.clone())
    }

    /// Whether the test of `host`, one on this computer, answers for its account's commands.
    pub(crate) fn answers_shell(host: &crate::config::HostEntry) -> bool {
        host.socket_path.as_deref().is_some_and(|sock| answers(Path::new(sock)).is_some())
    }

    /// The shell of the host at `sock`, on this computer: the answers its test gave. A test
    /// that gave none fails here, saying where in the app it asked.
    #[track_caller]
    pub(crate) fn shell(sock: &Path) -> super::HostShell {
        match answers(sock) {
            Some(answer) => super::HostShell::Test(answer),
            None => refused("a command on this computer, as its account"),
        }
    }

    /// A program of the desktop's, `what`, about to be opened on this computer: the test
    /// fails here, saying where in the app it was asked.
    #[track_caller]
    pub(crate) fn program(what: &str) -> Option<PathBuf> {
        refused(what)
    }

    /// `what` was about to be run on this computer, which no test does: the test fails,
    /// saying where in the app it was asked.
    #[track_caller]
    fn refused(what: &str) -> ! {
        // (The file's name alone: a build may name its sources by their whole path.)
        let at = std::panic::Location::caller();
        let file = Path::new(at.file()).file_name().map_or_else(|| at.file().into(), |name| name.to_string_lossy());
        panic!("a test would have run {what} ({file}:{}): give its host answers of its own (test_roads::shell_answers)", at.line());
    }
}

/// What a connection's host key turned out to be, where it wasn't one known for the host.
#[derive(Clone, Debug)]
enum Unverified {
    Unknown(HostKey),
    /// Another key than the one known for the host: its fingerprint, and the line of the
    /// known-hosts file that has the old one.
    Changed(String, usize, PathBuf),
    /// The fingerprint presented and the line that revokes it or its signer.
    Revoked(String, usize, PathBuf),
    Unreadable(String),
}

/// Adaptive SSH channel window bounds matching Rex (`crates/rex/src/ssh.rs`): keeps a flood
/// on one channel (an older daemon's pushes, or one loud terminal) from filling 2 MiB of TCP
/// buffer ahead of interactive `PtyInput` replies on the shared SSH connection.
pub(crate) const WINDOW_LEAST: u32 = 16 * 1024;
pub(crate) const WINDOW_MOST: u32 = 2 * 1024 * 1024;
pub(crate) const WINDOW_FAR: u32 = 64 * 1024;
/// TCP connect round trip above which a host counts as far (starts with `WINDOW_FAR` and
/// enables SSH zlib compression, as in Rex).
const SSH_FAR: Duration = Duration::from_millis(20);

/// Computes the next SSH channel receive window from the measured link receive `rate`
/// (bytes/sec) and `round_trip`: holds at most max(250 ms, 3 * round_trip) of traffic on the
/// wire, clamped to `[WINDOW_LEAST, WINDOW_MOST]` and `[window / 2, window * 4]` per step.
pub(crate) fn next_window(window: u32, rate: f64, round_trip: Duration) -> u32 {
    let held = Duration::from_millis(250).max(round_trip * 3).as_secs_f64();
    let wanted = (rate * held).clamp(f64::from(window) / 2.0, f64::from(window) * 4.0);
    (wanted as u32).clamp(WINDOW_LEAST, WINDOW_MOST)
}

/// The SSH connection's own callbacks: the host's key is checked against the keys this
/// computer knows (`~/.ssh/known_hosts`) before anything is sent to it. One never seen
/// is refused and said with its fingerprint, for the person to trust; one that changed
/// is refused. (It answered `true` to any key: a sudo password typed in the wizard, and
/// the daemon uploaded, went to whoever answered.) Also adapts the SSH receive window to
/// the link's measured rate and round trip ([`next_window`]).
pub struct SshClientHandler {
    host: String,
    port: u16,
    unverified: Arc<std::sync::Mutex<Option<Unverified>>>,
    /// The host's key once it passed the check. Only that check writes it, and only once.
    host_key: Arc<std::sync::OnceLock<String>>,
    round_trip: Option<Duration>,
    came: (std::time::Instant, u64),
    /// In-process test server's ephemeral host key fingerprint (`test_rpc`), never touching `~/.ssh`.
    #[cfg(test)]
    accept_fingerprint: Option<String>,
}

impl russh::client::Handler for SshClientHandler {
    type Error = russh::Error;

    async fn check_server_key(&mut self, identity: &russh::keys::PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let key = identity.public_key();
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        #[cfg(test)]
        if self.accept_fingerprint.as_deref() == Some(fingerprint.as_str()) {
            return Ok(true);
        }
        let path = match known_hosts_file() {
            Ok(path) => path,
            Err(why) => {
                *self.unverified.lock().unwrap_or_else(|e| e.into_inner()) = Some(Unverified::Unreadable(why));
                return Ok(false);
            }
        };
        let found = match russh::keys::known_hosts::check_known_hosts_identity_path(&self.host, self.port, identity, &path) {
            Ok(true) => {
                if let Some(openssh) = pubkey_openssh_line(&key) {
                    let _ = self.host_key.set(openssh);
                }
                return Ok(true);
            }
            Ok(false) => match identity.certificate().map_or_else(|| pubkey_openssh_line(&key), |cert| cert.to_openssh().ok()) {
                Some(openssh) => {
                    Unverified::Unknown(HostKey { host: self.host.clone(), port: self.port, kind: key.algorithm().to_string().trim_start_matches("ssh-").to_uppercase(), fingerprint, openssh })
                }
                None => Unverified::Unreadable(olo_kit::en!("its key couldn’t be read").into()),
            },
            Err(russh::keys::Error::KeyChanged { line }) => Unverified::Changed(fingerprint, line, path),
            Err(russh::keys::Error::KeyRevoked { line }) => Unverified::Revoked(fingerprint, line, path),
            Err(e) => Unverified::Unreadable(e.to_string()),
        };
        *self.unverified.lock().unwrap_or_else(|e| e.into_inner()) = Some(found);
        Ok(false)
    }

    fn adjust_window(&mut self, _channel: russh::ChannelId, window: u32) -> u32 {
        let now = std::time::Instant::now();
        let round_trip = self.round_trip.unwrap_or(Duration::from_millis(100));
        let over = now.duration_since(self.came.0);
        if over < Duration::from_millis(200).max(round_trip * 2) {
            return window;
        }
        let came = std::mem::replace(&mut self.came, (now, 0)).1;
        if over > Duration::from_secs(2) {
            return window;
        }
        next_window(window, came as f64 / over.as_secs_f64(), round_trip)
    }

    async fn data(&mut self, _channel: russh::ChannelId, data: &[u8], _session: &mut russh::client::Session) -> Result<(), Self::Error> {
        self.came.1 += data.len() as u64;
        Ok(())
    }
}

/// Connect over native Rust SSH and authenticate using the configured [`SshAuth`].
pub async fn connect_and_auth_ssh(
    ssh_user: &str,
    ssh_host: &str,
    ssh_port: u16,
    auth: &SshAuth,
    key_passphrase: Option<&str>,
) -> Result<(russh::client::Handle<SshClientHandler>, AuthenticatedKeyInfo), String> {
    let (handle, info, _, _) = connect_and_auth_ssh_timed(ssh_user, ssh_host, ssh_port, auth, key_passphrase, &SignIn::default(), &Arc::default()).await?;
    Ok((handle, info))
}

/// [`connect_and_auth_ssh`], also returning the TCP connect round trip measured before SSH
/// key exchange (used for initial link RTT and far-host window/compression choices).
/// `host_key` is this connection's own, given the host's key as it passes the check.
async fn connect_and_auth_ssh_timed(
    ssh_user: &str,
    ssh_host: &str,
    ssh_port: u16,
    auth: &SshAuth,
    key_passphrase: Option<&str>,
    sign_in: &SignIn,
    host_key: &Arc<std::sync::OnceLock<String>>,
) -> Result<(russh::client::Handle<SshClientHandler>, AuthenticatedKeyInfo, Duration, IpAddr), String> {
    #[cfg(test)]
    test_roads::host(ssh_host, ssh_port, "SSH");
    let unverified = Arc::new(std::sync::Mutex::new(None));
    let connect_op = async {
        let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((ssh_host, ssh_port)).await.map_err(|e| olo_kit::en!("SSH connect {}:{}: {}", ssh_host, ssh_port, e))?.collect();
        let began = std::time::Instant::now();
        let stream = tokio::net::TcpStream::connect(&addrs[..]).await.map_err(|e| olo_kit::en!("SSH connect {}:{}: {}", ssh_host, ssh_port, e))?;
        let opened_in = began.elapsed();
        let peer = stream.peer_addr().map_err(|e| e.to_string())?.ip();
        let _ = stream.set_nodelay(true);
        let mut ssh_cfg = russh::client::Config {
            inactivity_timeout: Some(Duration::from_secs(120)),
            keepalive_interval: Some(Duration::from_secs(20)),
            nodelay: true,
            ..Default::default()
        };
        if opened_in >= SSH_FAR {
            ssh_cfg.window_size = WINDOW_FAR;
            ssh_cfg.preferred.compression = std::borrow::Cow::Borrowed(&[russh::compression::ZLIB_LEGACY, russh::compression::ZLIB, russh::compression::NONE]);
        }
        let handler = SshClientHandler {
            host: ssh_host.to_owned(),
            port: ssh_port,
            unverified: unverified.clone(),
            host_key: host_key.clone(),
            round_trip: Some(opened_in),
            came: (std::time::Instant::now(), 0),
            #[cfg(test)]
            accept_fingerprint: None,
        };
        let handle = russh::client::connect_stream(Arc::new(ssh_cfg), stream, handler).await.map_err(|e| {
            let refused = unverified.lock().unwrap_or_else(|e| e.into_inner()).take();
            if refused.is_some() {
                sign_in.needs_person.store(true, Ordering::Release);
            }
            match refused {
                Some(Unverified::Unknown(key)) => key.to_error(),
                Some(Unverified::Changed(fingerprint, line, path)) => olo_kit::en!(
                    "{} answered with another key than the one this computer knows for it (now {}; the one known is on line {} of {}). Someone may be between you and the host, or the host was reinstalled. Nothing was sent to it. If it was reinstalled, forget the old key with: ssh-keygen -R {}",
                    ssh_host,
                    fingerprint,
                    line,
                    path.display(),
                    if ssh_port == 22 { ssh_host.to_owned() } else { format!("'[{ssh_host}]:{ssh_port}'") }
                ),
                Some(Unverified::Revoked(fingerprint, line, path)) => olo_kit::en!(
                    "{} answered with a key that is revoked on this computer ({}; revoked on line {} of {}). Nothing was sent to it. The key is refused while that line is there.",
                    ssh_host,
                    fingerprint,
                    line,
                    path.display()
                ),
                Some(Unverified::Unreadable(why)) => olo_kit::en!("{}’s identity couldn’t be checked ({}). Nothing was sent to it.", ssh_host, why),
                None => olo_kit::en!("SSH connect {}:{}: {}", ssh_host, ssh_port, e),
            }
        })?;
        Ok::<_, String>((handle, opened_in, peer))
    };
    let (mut handle, opened_in, peer) = tokio::time::timeout(Duration::from_secs(15), connect_op).await.map_err(|_| olo_kit::en!("timed out connecting to SSH at {}:{}", ssh_host, ssh_port))??;

    let rsa_hash = handle.best_supported_rsa_hash().await.ok().flatten().flatten();

    // An agent can ask the person to sign. After one attempt, wait for the
    // whole connection to succeed before asking that agent again.
    let mut used_agent = false;
    let info = match auth {
        SshAuth::OpRef { reference } => {
            let key = if let Some(key) = sign_in.key.get() {
                key.clone()
            } else {
                sign_in.needs_person.store(true, Ordering::Release);
                let reference = reference.clone();
                let read = tokio::task::spawn_blocking(move || {
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
                    op_cli::read_ssh_private_key_with(&reference, |cmd| {
                        tokio::runtime::Handle::current().block_on(async {
                            let mut op = tokio::process::Command::from(cmd);
                            tokio::time::timeout_at(deadline, op.kill_on_drop(true).output()).await.map_err(std::io::Error::other)?
                        })
                    })
                });
                let pem = zeroize::Zeroizing::new(read.await.map_err(|e| e.to_string())?.map_err(|e| olo_kit::en!("op:// key lookup failed: {}", e))?);
                let key = Arc::new(russh::keys::decode_secret_key(&pem, key_passphrase).map_err(|e| olo_kit::en!("invalid SSH private key from op://: {}", e))?);
                sign_in.key.get_or_init(|| key).clone()
            };
            sign_in.needs_person.store(false, Ordering::Release);
            let pubkey = key.public_key();
            let fp = pubkey.fingerprint(HashAlg::Sha256).to_string();
            let openssh = pubkey_openssh_line(pubkey);
            let hash = if key.algorithm().is_rsa() { rsa_hash } else { None };
            let key_with_alg = russh::keys::PrivateKeyWithHashAlg::new(key, hash);
            let res = handle.authenticate_publickey(ssh_user, key_with_alg).await.map_err(|e| olo_kit::en!("SSH public-key auth failed for {}@{}: {}", ssh_user, ssh_host, e))?;
            if !res.success() {
                // russh also returns Failure when its reply channel closes.
                if handle.is_closed() {
                    return Err(olo_kit::en!("the host didn’t answer").into());
                }
                sign_in.needs_person.store(true, Ordering::Release);
                return Err(olo_kit::en!("SSH server rejected op:// key for {}@{}", ssh_user, ssh_host));
            }
            AuthenticatedKeyInfo { openssh_pubkey: openssh, fingerprint: fp }
        }
        SshAuth::KeyFile { path } => try_auth_key_file(&mut handle, ssh_user, &expand_tilde(path), rsa_hash, key_passphrase, sign_in).await?,
        SshAuth::Agent { .. } | SshAuth::Auto => {
            let only_fp = if let SshAuth::Agent { key_fingerprint } = auth { key_fingerprint.as_deref() } else { None };
            sign_in.needs_person.store(true, Ordering::Release);
            let mut reasons = Vec::new();
            let mut found = None;
            match try_auth_agent(&mut handle, ssh_user, rsa_hash, only_fp).await {
                Ok(info) => {
                    used_agent = true;
                    found = Some(info);
                }
                // The route can disappear while the agent is signing. A key
                // file can't help on that connection either.
                Err(_) if handle.is_closed() => {
                    sign_in.needs_person.store(false, Ordering::Release);
                    return Err(olo_kit::en!("the host didn’t answer").into());
                }
                Err(e) if matches!(auth, SshAuth::Agent { .. }) => return Err(e),
                Err(e) => reasons.push(format!("SSH agent: {e}")),
            }
            if found.is_none() {
                for key_path in tokio::task::spawn_blocking(default_identity_files).await.map_err(|e| e.to_string())? {
                    match try_auth_key_file(&mut handle, ssh_user, &key_path, rsa_hash, key_passphrase, sign_in).await {
                        Ok(info) => {
                            found = Some(info);
                            break;
                        }
                        Err(e) if !sign_in.needs_person() => return Err(e),
                        Err(e) => reasons.push(format!("{}: {e}", key_path.display())),
                    }
                }
            }
            match found {
                Some(info) => info,
                None => return Err(olo_kit::en!("SSH key authentication failed for {}@{} ({})", ssh_user, ssh_host, reasons.join("; "))),
            }
        }
    };
    sign_in.needs_person.store(used_agent, Ordering::Release);
    Ok((handle, info, opened_in, peer))
}

async fn try_auth_key_file(
    handle: &mut russh::client::Handle<SshClientHandler>,
    ssh_user: &str,
    path: &Path,
    rsa_hash: Option<HashAlg>,
    passphrase: Option<&str>,
    sign_in: &SignIn,
) -> Result<AuthenticatedKeyInfo, String> {
    sign_in.needs_person.store(true, Ordering::Release);
    // A home directory can itself be on the network. Keep the dial's timer
    // running while the file system answers.
    let file = path.to_owned();
    let passphrase = passphrase.map(|s| zeroize::Zeroizing::new(s.to_owned()));
    let key = tokio::task::spawn_blocking(move || {
        if !file.is_file() {
            return Err(olo_kit::en!("key file not found at {}", file.display()));
        }
        russh::keys::load_secret_key(&file, passphrase.as_ref().map(|s| s.as_str())).map_err(|e| olo_kit::en!("could not load {}: {}", file.display(), e))
    })
    .await
    .map_err(|e| e.to_string())??;
    let pubkey = key.public_key();
    let fp = pubkey.fingerprint(HashAlg::Sha256).to_string();
    let openssh = pubkey_openssh_line(pubkey);
    let hash = if key.algorithm().is_rsa() { rsa_hash } else { None };
    let key_with_alg = russh::keys::PrivateKeyWithHashAlg::new(Arc::new(key), hash);
    // A transport failure while sending the key is not a refusal.
    sign_in.needs_person.store(false, Ordering::Release);
    let res = handle.authenticate_publickey(ssh_user, key_with_alg).await.map_err(|e| olo_kit::en!("SSH key auth error: {}", e))?;
    if !res.success() {
        if handle.is_closed() {
            return Err(olo_kit::en!("the host didn’t answer").into());
        }
        sign_in.needs_person.store(true, Ordering::Release);
        return Err(olo_kit::en!("server rejected key {}", path.display()));
    }
    Ok(AuthenticatedKeyInfo { openssh_pubkey: openssh, fingerprint: fp })
}

/// Public fingerprints only, using the same sockets as Set Up's SSH sign-in.
pub(crate) fn elevation_agent_keys() -> Result<Vec<String>, String> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
    Ok(runtime.block_on(async {
        let mut found = Vec::new();
        for socket in discover_agent_sockets() {
            let Ok(mut agent) = AgentClient::connect_uds(&socket).await else { continue };
            let Ok(identities) = agent.request_identities().await else { continue };
            for identity in identities {
                let fingerprint = match identity {
                    AgentIdentity::PublicKey { key, .. } => key.fingerprint(HashAlg::Sha256),
                    AgentIdentity::Certificate { certificate, .. } => russh::keys::PublicKey::from(certificate.public_key().clone()).fingerprint(HashAlg::Sha256),
                }
                .to_string();
                if !found.contains(&fingerprint) {
                    found.push(fingerprint);
                }
            }
        }
        found
    }))
}

#[cfg(unix)]
async fn try_auth_agent(handle: &mut russh::client::Handle<SshClientHandler>, ssh_user: &str, rsa_hash: Option<HashAlg>, only_fp: Option<&str>) -> Result<AuthenticatedKeyInfo, String> {
    let sockets = tokio::task::spawn_blocking(discover_agent_sockets).await.map_err(|e| e.to_string())?;
    if sockets.is_empty() {
        return Err(olo_kit::en!("no SSH agent socket found (start Olo Passwords, 1Password SSH agent, or ssh-agent)").into());
    }
    let mut tried = 0usize;
    for sock in sockets {
        let Ok(mut agent) = AgentClient::connect_uds(&sock).await else { continue };
        let Ok(identities) = agent.request_identities().await else { continue };
        for ident in identities {
            let (pk, fp) = match &ident {
                AgentIdentity::PublicKey { key, .. } => (key.clone(), key.fingerprint(HashAlg::Sha256).to_string()),
                AgentIdentity::Certificate { certificate, .. } => {
                    let pk = russh::keys::PublicKey::from(certificate.public_key().clone());
                    let fp = pk.fingerprint(HashAlg::Sha256).to_string();
                    (pk, fp)
                }
            };
            if let Some(want) = only_fp
                && want != fp
            {
                continue;
            }
            tried += 1;
            let ok = match ident {
                AgentIdentity::PublicKey { key, .. } => {
                    let hash = if key.algorithm().is_rsa() { rsa_hash } else { None };
                    handle.authenticate_publickey_with(ssh_user, key, hash, &mut agent).await.map(|r| r.success()).unwrap_or(false)
                }
                AgentIdentity::Certificate { certificate, .. } => {
                    let hash = if certificate.algorithm().is_rsa() { rsa_hash } else { None };
                    handle.authenticate_certificate_with(ssh_user, certificate, hash, &mut agent).await.map(|r| r.success()).unwrap_or(false)
                }
            };
            if ok {
                return Ok(AuthenticatedKeyInfo { openssh_pubkey: pubkey_openssh_line(&pk), fingerprint: fp });
            }
        }
    }
    if tried == 0 { Err(olo_kit::en!("SSH agent has no matching keys loaded").into()) } else { Err(olo_kit::en!("server rejected all {} key(s) offered by SSH agent", tried)) }
}

#[cfg(not(unix))]
async fn try_auth_agent(_handle: &mut russh::client::Handle<SshClientHandler>, _ssh_user: &str, _rsa_hash: Option<HashAlg>, _only_fp: Option<&str>) -> Result<AuthenticatedKeyInfo, String> {
    Err("SSH agent is only supported on Unix platforms".into())
}

/// A session channel on the host that is closed when this goes, however it goes: at the
/// end, on an early return, or with a future given up at a deadline or cancelled. A russh
/// channel that is only dropped stays open on the host, where its command holds one of
/// the sessions sshd allows (`MaxSessions`) until it ends by itself. The close waits for
/// nothing and goes ahead of what the session has queued (`Channel::close_ahead`): the
/// session takes nothing from its ordinary queue while another channel has data the host
/// gives no window for, so a close put there, with room or without, was not sent until
/// that channel drained. So a channel is let go by dropping this, with no end of input
/// sent first, and the host ends the command's input with the channel. What the channel
/// sent last may not arrive: a stream whose app wrote and then ended its writing must
/// deliver it, and ends by [`Closing::end`].
pub(crate) struct Closing(Option<russh::Channel<russh::client::Msg>>);

impl Closing {
    pub(crate) fn new(channel: russh::Channel<russh::client::Msg>) -> Self {
        Self(Some(channel))
    }

    /// The channel closed after everything it has sent: the end of a stream whose last
    /// bytes the host must have. The close goes by the session's ordinary queue, in
    /// order, and this waits for room there, behind another channel's stalled data if
    /// need be. (A close that went ahead when the queue was full overtook the bytes in
    /// it, and the session dropped them.) Once the close is queued the channel is let go
    /// with nothing sent ahead of it. Given up while it waits, or with the session gone,
    /// the channel is closed ahead as any other.
    ///
    /// The channel's reading half is let go before the wait. Nothing reads it by then,
    /// and it holds a hundred messages: with it kept, the host's next one stopped the
    /// session's one task, which then never came to the room this waits for. What the
    /// host sends a half let go is dropped.
    pub(crate) async fn end(self) {
        self.into_writer().end().await;
    }

    fn into_writer(mut self) -> ClosingWriter {
        let channel = self.0.take().expect("held until dropped");
        let (heard, said) = channel.split();
        drop(heard);
        ClosingWriter(Some(said))
    }
}

struct ClosingWriter(Option<russh::ChannelWriteHalf<russh::client::Msg>>);

impl ClosingWriter {
    async fn end(mut self) {
        let queued = match self.0.as_ref() {
            Some(half) => half.close().await.is_ok(),
            None => false,
        };
        if queued {
            self.0 = None;
        }
    }
}

impl Drop for ClosingWriter {
    fn drop(&mut self) {
        if let Some(half) = self.0.take() {
            half.close_ahead();
        }
    }
}

impl std::ops::Deref for Closing {
    type Target = russh::Channel<russh::client::Msg>;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("held until dropped")
    }
}

impl std::ops::DerefMut for Closing {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("held until dropped")
    }
}

impl Drop for Closing {
    fn drop(&mut self) {
        if let Some(channel) = self.0.take() {
            channel.close_ahead();
        }
    }
}

/// Execute a command on an open `russh` session, optionally piping `stdin_bytes`
/// and streaming stdout/stderr lines to `on_line`. (A host that closes the channel without an
/// exit status is read as 0: what a bridge answered is read from its line.)
pub async fn ssh_exec(
    handle: &russh::client::Handle<SshClientHandler>,
    what: &str,
    command: &str,
    path: LinePath,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
    on_line: impl FnMut(&str),
) -> Result<ExecOutput, String> {
    ssh_run(handle, what, command, path, stdin_bytes, timeout, on_line).await.map(|(out, _)| out)
}

/// [`ssh_exec`] for a command that must have run to its end (Set Up's and Deprovision's
/// probes and steps): one whose channel closed with no exit status is an error. Its shell was
/// killed, or the connection went, so what it printed may be cut off and the rest not done.
pub async fn ssh_exec_to_end(
    handle: &russh::client::Handle<SshClientHandler>,
    what: &str,
    command: &str,
    path: LinePath,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
    on_line: impl FnMut(&str),
) -> Result<ExecOutput, String> {
    match ssh_run(handle, what, command, path, stdin_bytes, timeout, on_line).await? {
        (out, true) => Ok(out),
        (_, false) => Err(cut_off()),
    }
}

/// What a command that was cut off is said to have done.
pub(crate) fn cut_off() -> String {
    olo_kit::en!("the command on the host was cut off before it finished").into()
}

const HOST_COMMAND_WAIT: Duration = Duration::from_secs(120);

fn upload_time(bytes: &[u8]) -> Duration {
    Duration::from_secs(bytes.len() as u64 / 20_000)
}

struct CommandDeadline {
    at: tokio::time::Instant,
    limit: tokio::time::Instant,
    idle: Duration,
    total: Duration,
}

impl CommandDeadline {
    fn timed_out(&self) -> String {
        if self.at == self.limit && self.total > self.idle {
            olo_kit::en!("the command didn’t end in {} s", self.total.as_secs())
        } else {
            olo_kit::en!("remote command timed out after {}s", self.idle.as_secs())
        }
    }
}

/// Keep the command timeout for opening the channel and for a stalled
/// write. Each completed chunk can renew the wait, up to the allowance
/// for sending the whole input. Leave at most one timeout for the reply.
///
/// A command can end before it has read all its input, with an error or
/// because it needs no more. The host then closes the channel and the
/// next write fails, with what the command said and its status still in
/// the channel to read. So a failed write comes back beside the channel:
/// it is the answer only where no status is found there.
async fn start_ssh_command(
    handle: &russh::client::Handle<SshClientHandler>,
    what: &str,
    command: &str,
    path: LinePath,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> Result<(Closing, CommandDeadline, Option<String>), String> {
    use tokio::time::{Instant, timeout_at};
    let at = Instant::now() + timeout;
    let extra = stdin_bytes.map_or(Duration::ZERO, upload_time);
    let mut deadline = CommandDeadline { at, limit: at + extra, idle: timeout, total: timeout + extra };
    let line = carried(what, command, path)?;
    let channel = timeout_at(deadline.at, async {
        let channel = Closing::new(handle.channel_open_session().await.map_err(|e| format!("SSH open channel: {e}"))?);
        exec_line(&channel, line).await?;
        Ok::<_, String>(channel)
    })
    .await
    .map_err(|_| deadline.timed_out())??;
    if let Some(bytes) = stdin_bytes {
        for chunk in bytes.chunks(32 * 1024) {
            if let Err(e) = timeout_at(deadline.at, channel.data(chunk)).await.map_err(|_| deadline.timed_out())? {
                return Ok((channel, deadline, Some(format!("SSH stdin write: {e}"))));
            }
            deadline.at = deadline.limit.min(Instant::now() + timeout);
        }
        if let Err(e) = timeout_at(deadline.at, channel.eof()).await.map_err(|_| deadline.timed_out())? {
            return Ok((channel, deadline, Some(format!("SSH stdin eof: {e}"))));
        }
    }
    Ok((channel, deadline, None))
}

/// [`ssh_exec`], and whether the host said how the command ended.
async fn ssh_run(
    handle: &russh::client::Handle<SshClientHandler>,
    what: &str,
    command: &str,
    path: LinePath,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
    mut on_line: impl FnMut(&str),
) -> Result<(ExecOutput, bool), String> {
    let (mut channel, deadline, unsent) = start_ssh_command(handle, what, command, path, stdin_bytes, timeout).await?;
    let mut stdout = ReplyLines::default();
    let mut stderr = ReplyLines::default();
    let mut exit_code: Option<u32> = None;

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline.at {
            return Err(deadline.timed_out());
        }
        match tokio::time::timeout(deadline.at - now, channel.wait()).await {
            Ok(Some(russh::ChannelMsg::Data { data })) => stdout.report(&data, &mut on_line),
            Ok(Some(russh::ChannelMsg::ExtendedData { data, .. })) => stderr.report(&data, &mut on_line),
            Ok(Some(russh::ChannelMsg::ExitStatus { exit_status })) => {
                exit_code = Some(exit_status);
            }
            Ok(None) => break,
            Ok(_) => {}
            Err(_) => return Err(deadline.timed_out()),
        }
    }
    if exit_code.is_none()
        && let Some(why) = unsent
    {
        return Err(why);
    }
    let stdout = stdout.finish(&mut on_line);
    let stderr = stderr.finish(&mut on_line);
    Ok((ExecOutput { exit_code: exit_code.unwrap_or(0), stdout, stderr }, exit_code.is_some()))
}

/// The daemon's reply in what a bridge started for one request said: its first line.
fn bridge_reply(out: &ExecOutput) -> Result<RpcReply, String> {
    let line = out.stdout.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    if line.is_empty() {
        let detail = out.stderr.trim();
        return Err(if detail.is_empty() {
            olo_kit::en!("the host’s bridge returned no reply (is olo-armadad installed and running on this host?)").into()
        } else {
            olo_kit::en!("the host’s bridge: {}", detail)
        });
    }
    serde_json::from_str(line).map_err(|e| format!("decode reply `{line}`: {e}"))
}

/// Asks the daemon a probe's one question over a bridge of its own on SSH's road, and
/// gives its reply: `None` where the host refused the channel to ask on. A host at its
/// limit of sessions (sshd's `MaxSessions`) refuses one more, and that refusal came over
/// this session after the network changed. The reply is the bridge's first whole line: a
/// command can be slow to end, and a probe that waited for its end threw away an answer it
/// held. The channel is closed on every path and waits for nothing ([`Closing`]).
/// `deadline` covers all of it, the second try for a daemon older than `bridge` too.
async fn ssh_probe(ssh: &russh::client::Handle<SshClientHandler>, user: &UserIdentity, key_fp: Option<&str>, older: &AtomicBool, body: &str, deadline: Instant) -> Result<Option<RpcReply>, String> {
    loop {
        let flags = older.load(Ordering::Relaxed);
        let RpcStart { line, hello: mut input } = rpc_start(user, key_fp, flags)?;
        input.extend_from_slice(format!("{body}\n").as_bytes());
        let mut channel = match until(Some(deadline), async { Ok(ssh.channel_open_session().await) }).await? {
            Ok(channel) => Closing::new(channel),
            Err(russh::Error::ChannelOpenFailure(_)) => return Ok(None),
            Err(e) => return Err(format!("SSH open channel: {e}")),
        };
        let said = until(Some(deadline), ssh_probe_reply(&mut channel, line, &input)).await;
        // (Closed now, the reply in hand or not: `Channel::close` waits for room in the
        // session's queue, and a close given up at the deadline was lost.)
        drop(channel);
        match said? {
            Ok(reply) => return Ok(Some(reply)),
            Err(out) if !flags && olo_armada_proto::bridge::refused_by_older(Some(out.exit_code), &out.stdout, &out.stderr) => older.store(true, Ordering::Relaxed),
            Err(out) => return bridge_reply(&out).map(Some),
        }
    }
}

/// [`ssh_probe`]'s question on its `channel`: the reply, or all the command said where it
/// ended without one.
async fn ssh_probe_reply(channel: &mut russh::Channel<russh::client::Msg>, line: String, input: &[u8]) -> Result<Result<RpcReply, ExecOutput>, String> {
    exec_line(channel, line).await?;
    channel.data(input).await.map_err(|e| format!("SSH stdin write: {e}"))?;
    channel.eof().await.map_err(|e| format!("SSH stdin eof: {e}"))?;
    let (mut stdout, mut stderr, mut exit_code) = (ReplyLines::default(), ReplyLines::default(), None);
    while let Some(said) = channel.wait().await {
        match said {
            russh::ChannelMsg::Data { data } => {
                let mut first = None;
                stdout.report(&data, &mut |line: &str| {
                    first.get_or_insert_with(|| line.to_owned());
                });
                if let Some(line) = first {
                    return serde_json::from_str(&line).map(Ok).map_err(|e| format!("decode reply `{line}`: {e}"));
                }
            }
            russh::ChannelMsg::ExtendedData { data, .. } => stderr.report(&data, &mut |_: &str| {}),
            russh::ChannelMsg::ExitStatus { exit_status } => exit_code = Some(exit_status),
            _ => {}
        }
    }
    Ok(Err(ExecOutput { exit_code: exit_code.unwrap_or(0), stdout: stdout.finish(&mut |_: &str| {}), stderr: stderr.finish(&mut |_: &str| {}) }))
}

/// How many lines of a QUIC bridge's log this app's log keeps for each connection, and how
/// many characters of each.
const BRIDGE_LINES_KEPT: usize = 64;
const BRIDGE_LINE_MOST: usize = 512;

async fn try_bootstrap_quic(
    handle: Arc<russh::client::Handle<SshClientHandler>>,
    peer: IpAddr,
    local_user: &LocalUserConfig,
    key_info: &AuthenticatedKeyInfo,
    older: &AtomicBool,
) -> Result<(quinn::Connection, String, UserIdentity), String> {
    /// Why the bridge didn't start: a daemon older than `bridge`, or anything else.
    enum Unstarted {
        Older,
        Failed(String),
    }
    impl From<String> for Unstarted {
        fn from(why: String) -> Self {
            Unstarted::Failed(why)
        }
    }
    impl From<&str> for Unstarted {
        fn from(why: &str) -> Self {
            Unstarted::Failed(why.to_owned())
        }
    }
    let person = UserIdentity {
        handle: local_user.handle.clone(),
        email: local_user.email.clone(),
        display_name: local_user.display_name.clone(),
        auth_level: AuthLevel::VerifiedKey { fingerprint: key_info.fingerprint.clone() },
    };
    let (mut channel, established) = loop {
        let flags = older.load(Ordering::Relaxed);
        let (cmd, hello) = bridge_start("quic", &person, Some(&key_info.fingerprint), None, flags);
        let line = carried("Starting QUIC's bridge on the host", &cmd, LinePath::Account).map_err(|e| format!("the QUIC bridge: {e}"))?;
        let mut channel = Closing::new(handle.channel_open_session().await.map_err(|e| format!("SSH open channel: {e}"))?);
        exec_line(&channel, line).await.map_err(|e| format!("the QUIC bridge: {e}"))?;
        if !hello.is_empty() {
            channel.data(&hello[..]).await.map_err(|e| format!("SSH write to the QUIC bridge: {e}"))?;
        }
        // (Given up on, the bridge's channel is closed: the bridge ends with it at once, and
        // the port it bound is free for the next. Left open, it held it a minute.)
        let established = async {
            let mut stdout_buf = String::new();
            let mut stderr_buf = String::new();
            let mut exit = None;
            let ready: serde_json::Value = loop {
                match tokio::time::timeout(Duration::from_secs(10), channel.wait()).await {
                    Ok(Some(russh::ChannelMsg::Data { data })) => {
                        stdout_buf.push_str(&String::from_utf8_lossy(&data));
                        if let Some(nl) = stdout_buf.find('\n') {
                            let line = stdout_buf[..nl].trim();
                            break serde_json::from_str(line).map_err(|e| format!("invalid QUIC bridge handshake `{line}`: {e}"))?;
                        }
                    }
                    Ok(Some(russh::ChannelMsg::ExtendedData { data, .. })) => {
                        stderr_buf.push_str(&String::from_utf8_lossy(&data));
                    }
                    Ok(Some(russh::ChannelMsg::ExitStatus { exit_status })) => exit = Some(exit_status),
                    // (A daemon older than `bridge` refuses it in its own words, having
                    // read nothing: started again with the flags, below. Any other end is
                    // said as it was.)
                    Ok(None) if !flags && olo_armada_proto::bridge::refused_by_older(exit, &stdout_buf, &stderr_buf) => return Err(Unstarted::Older),
                    Ok(None) => return Err(Unstarted::Failed(format!("the host's QUIC bridge closed early: {}", stderr_buf.trim()))),
                    Err(_) => return Err("timed out waiting for the host's QUIC bridge's handshake".into()),
                    _ => {}
                }
            };

            let port = ready["port"].as_u64().ok_or("missing port in the QUIC bridge’s handshake")? as u16;
            let bound_ip = ready["bind"].as_str().unwrap_or("");
            let cert_sha384 = ready["cert_sha384"].as_str().ok_or("missing cert_sha384")?.to_owned();
            let token = ready["token"].as_str().ok_or("missing token")?.to_owned();
            let auth_level: AuthLevel = serde_json::from_value(ready["auth_level"].clone()).unwrap_or(AuthLevel::VerifiedKey { fingerprint: key_info.fingerprint.clone() });

            let is_local_ssh = peer.is_loopback();
            if (bound_ip == "127.0.0.1" || bound_ip == "::1") && !is_local_ssh {
                return Err(format!("the host's QUIC bridge bound loopback {bound_ip} only").into());
            }

            let mut tls_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(olo_pqc::tls::strict_quic_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .map_err(|e| format!("TLS13 client config: {e}"))?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(Sha384PinVerifier { expected_hex: cert_sha384 }))
                .with_no_client_auth();
            tls_cfg.alpn_protocols = vec![QUIC_ALPN.to_vec()];

            let quic_crypto = olo_pqc::quic::client(tls_cfg).map_err(|e| format!("QUIC client crypto: {e}"))?;
            let mut client_cfg = quinn::ClientConfig::new(Arc::new(quic_crypto));
            let mut transport = quinn::TransportConfig::default();
            transport.keep_alive_interval(Some(Duration::from_secs(10)));
            // Match the server's high-BDP stream/connection windows so remote
            // file downloads, snapshots, and bursts sustain throughput over WAN.
            transport.stream_receive_window(quinn::VarInt::from_u32(8 * 1024 * 1024));
            transport.receive_window(quinn::VarInt::from_u32(32 * 1024 * 1024));
            transport.send_window(32 * 1024 * 1024);
            client_cfg.transport_config(Arc::new(transport));

            // Use the address that actually answered SSH, even on a host with several.
            let addr = std::net::SocketAddr::new(peer, port);
            #[cfg(test)]
            if !test_roads::quic(addr) {
                return Err("under test, QUIC goes only to a port of a host the test started".into());
            }
            let bind_addr: std::net::SocketAddr = if addr.is_ipv6() { "[::]:0".parse().unwrap() } else { "0.0.0.0:0".parse().unwrap() };
            let mut endpoint = quinn::Endpoint::client(bind_addr).map_err(|e| format!("QUIC client bind: {e}"))?;
            endpoint.set_default_client_config(client_cfg);
            // Use a fast 4s UDP handshake timeout so firewalled hosts fail over smoothly to the SSH bridge.
            let connecting = endpoint.connect(addr, "olo-armadad").map_err(|e| format!("QUIC connect: {e}"))?;
            let quic_conn = tokio::time::timeout(Duration::from_secs(4), connecting).await.map_err(|_| format!("QUIC UDP handshake timed out to {addr}"))?.map_err(|e| format!("QUIC handshake: {e}"))?;

            Ok((quic_conn, token, auth_level))
        }
        .await;
        match established {
            Err(Unstarted::Older) => older.store(true, Ordering::Relaxed),
            established => break (channel, established),
        }
    };
    let (quic_conn, token, auth_level) = match established {
        Ok(done) => done,
        Err(why) => {
            return Err(match why {
                Unstarted::Older => "the host's daemon refused its QUIC bridge".to_owned(),
                Unstarted::Failed(why) => why,
            });
        }
    };
    // Keep SSH handle & bridge channel alive for the duration of the QUIC connection, and
    // read what the bridge logs there, why the connection failed among it. (Unread, its
    // hundred and first message would stop every other channel of the SSH session.)
    tokio::spawn(async move {
        let _keep = handle;
        let (mut said, mut left) = (ReplyLines::default(), BRIDGE_LINES_KEPT);
        while let Some(message) = channel.wait().await {
            let russh::ChannelMsg::ExtendedData { data, .. } = message else { continue };
            if left == 0 {
                continue;
            }
            said.receive(&data);
            while let Some(line) = said.next_line().filter(|_| left > 0) {
                left -= 1;
                let line: String = olo_armada_proto::job_log::plain_text(line).trim().chars().take(BRIDGE_LINE_MOST).collect();
                tracing::warn!("the host's QUIC bridge: {line}");
            }
            if said.bytes.len() - said.start > 16 * BRIDGE_LINE_MOST {
                said = ReplyLines::default();
            }
        }
        futures_util_keep().await;
    });

    let user = UserIdentity { handle: local_user.handle.clone(), email: local_user.email.clone(), display_name: local_user.display_name.clone(), auth_level };
    Ok((quic_conn, token, user))
}

/// How the app starts the host's bridge for `mode` (`quic`, or a stdio bridge's: `rpc`,
/// `push`, `present`, `keys`, `files`, `folders`): its command, and what it is given first.
/// Who the person is (and the keys channel's `writer`) goes in that first line
/// (`olo_armada_proto::bridge`), never on the command line, where every account on the
/// host reads it (`ps`), nor in the bridge's environment. To a daemon `older` than
/// `bridge`, which knows only the flags, in them, as before: said in the sidebar
/// ([`ArmadaConn::person_on_command_line`]).
fn bridge_start(mode: &str, user: &UserIdentity, key_fp: Option<&str>, writer: Option<&str>, older: bool) -> (String, Vec<u8>) {
    if older {
        let fp_flag = key_fp.map(|f| format!(" --key-fp '{}'", sh_escape(f))).unwrap_or_default();
        let person = format!(" --user '{}' --email '{}' --name '{}'{fp_flag}", sh_escape(&user.handle), sh_escape(&user.email), sh_escape(&user.display_name));
        let args = match mode {
            "quic" => format!("quic-bridge{person}"),
            "keys" => format!("stdio-bridge --mode keys --writer '{}'", sh_escape(writer.unwrap_or_default())),
            _ => format!("stdio-bridge --mode {}{person}", sh_escape(mode)),
        };
        return (armadad_cmd(&args), Vec::new());
    }
    let hello = olo_armada_proto::bridge::BridgeHello {
        handle: user.handle.clone(),
        email: user.email.clone(),
        name: user.display_name.clone(),
        key_fp: key_fp.map(str::to_owned),
        writer: writer.map(str::to_owned),
    };
    (armadad_cmd(&format!("bridge '{}'", sh_escape(mode))), hello.line().into_bytes())
}

/// A stdio bridge for `mode` started on the host over SSH ([`bridge_start`]), `header` its
/// first input after the hello, as this app's end of a socket ([`ssh_stream`]).
fn bridge_stream(
    rt: &tokio::runtime::Runtime,
    ssh: &Arc<russh::client::Handle<SshClientHandler>>,
    mode: &str,
    user: &UserIdentity,
    key_fp: Option<&str>,
    older: &AtomicBool,
    header: &[u8],
) -> Result<std::os::unix::net::UnixStream, String> {
    let (cmd, mut first) = bridge_start(mode, user, key_fp, None, older.load(Ordering::Relaxed));
    first.extend_from_slice(header);
    // (The road by its name, where a line too long for a shell is refused: [`one_argument`].)
    let what = match mode {
        "files" => "The host's files",
        "present" => "Presence on the host",
        "folders" => "The host's folders",
        "port" => "Port forwarding",
        "push" => "The host's notices",
        _ => "A bridge on the host",
    };
    ssh_stream(rt, ssh, what, cmd, first, mode == "port")
}

/// A job's log's bridge, over SSH ([`ArmadaConn::open_job_log`]): nothing of the person on
/// its command line, its ask on its input; the channel serves whoever the host's account is.
fn job_log_command() -> String {
    armadad_cmd("stdio-bridge --mode joblog")
}

/// `olo-armadad ARGS` (already quoted for a shell) as the host's shell runs it: the
/// account's own, else the host's.
pub fn armadad_cmd(args: &str) -> String {
    format!(
        "if [ -x \"$HOME/.local/bin/olo-armadad\" ]; then exec \"$HOME/.local/bin/olo-armadad\" {args}; \
         elif [ -x /usr/local/bin/olo-armadad ]; then exec /usr/local/bin/olo-armadad {args}; \
         else exec olo-armadad {args}; fi"
    )
}

async fn futures_util_keep() {
    tokio::time::sleep(Duration::from_secs(86400 * 365)).await;
}

pub fn sh_escape(s: &str) -> String {
    s.replace('\'', "'\\''")
}

/// The folders a system keeps its programs in: first on the PATH of every probe and step Set Up
/// and Deprovision run, here and over SSH ([`LinePath::SystemFirst`]), before whatever the
/// account's own start files made of it (Fedora's `~/.bashrc` puts `~/.local/bin` first).
/// So a `sudo`, `podman` or `base64` a tool left in the account's home isn't the one run by
/// accident. It is no wall: whatever runs as the account can still stand in for any of them (a
/// function named `sudo` in its `~/.bashrc`, another login shell), and in login mode the agents
/// are that account ([`crate::host_setup::LOGIN_MODE_AGENTS_ARE_YOU`]). `/run/wrappers/bin` is
/// NixOS's, where its sudo is and no other; a host without it finds nothing there.
pub(crate) const SYSTEM_PATH: &str = "/run/wrappers/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// The longest line the app starts a shell with, here or on a host: Linux takes one argument
/// of 128 KiB at most, its NUL counted (`MAX_ARG_STRLEN`), and a line is one, to `sh -c` here
/// and to the account's shell over SSH ([`by_sh`]'s, whose quoted word is one again to
/// `/bin/sh`). The longest any gives today is Set Up's probe, 16,835 bytes as carried
/// (ARMADA-HOST-9 S-3).
pub(crate) const LINE_MOST: usize = 128 * 1024 - 1;

/// `line` where a shell can be given it in one argument ([`LINE_MOST`]); else why not, in
/// words naming `what` it is for and never its words, before anything is sent or started.
pub(crate) fn one_argument(what: &str, line: String) -> Result<String, String> {
    if line.len() > LINE_MOST {
        return Err(olo_kit::en!("{}: its command is {} bytes, more than a shell takes in one piece ({} at most), so nothing was run.", what, line.len(), LINE_MOST));
    }
    Ok(line)
}

/// The PATH [`by_sh`]'s `/bin/sh` runs a line with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinePath {
    /// The account's own, as its shell made it: every road of the app's, so a line finds the
    /// `olo-armadad` (or `sh`, or Token Manager's program) it found before it was carried.
    Account,
    /// The system's folders first ([`SYSTEM_PATH`]), the account's after them, `base64` too:
    /// Set Up's and Deprovision's, and no other's.
    SystemFirst,
}

/// The line SSH hands the account's own shell for `cmd`, which every shell reads alike (sh,
/// bash, zsh, fish, tcsh: one word in single quotes, with no quote, backslash, `!` or line in
/// it): `/bin/sh` with `path`'s PATH, then `cmd`, carried in base64 so that no shell but sh
/// reads a character of it. Where the base64 can't be read back (a host without the program),
/// nothing runs, and the exit is 127. Else what `cmd` writes, its exit and what it is given on
/// its input are its own: the shells between add nothing.
pub(crate) fn by_sh(cmd: &str, path: LinePath) -> String {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(cmd);
    let first = match path {
        LinePath::Account => String::new(),
        LinePath::SystemFirst => format!("PATH={SYSTEM_PATH}${{PATH:+:$PATH}}; export PATH; "),
    };
    format!("exec /bin/sh -c '{first}olo_armada_cmd=$(printf %s {b64} | base64 -d) || exit 127; eval \"$olo_armada_cmd\"'")
}

struct RpcStart {
    line: String,
    hello: Vec<u8>,
}

fn rpc_start(user: &UserIdentity, key_fp: Option<&str>, older: bool) -> Result<RpcStart, String> {
    let (cmd, hello) = bridge_start("rpc", user, key_fp, None, older);
    let line = carried("Asking the host's daemon", &cmd, LinePath::Account)?;
    Ok(RpcStart { line, hello })
}

/// Send the line prepared by [`carried`] before opening the channel.
pub(crate) async fn exec_line(channel: &russh::Channel<russh::client::Msg>, line: impl Into<Vec<u8>>) -> Result<(), String> {
    channel.exec(true, line).await.map_err(|e| format!("SSH exec: {e}"))
}

/// Prepare the complete line for the account's shell before opening
/// an SSH channel. An older bridge carries the person's name and email,
/// so an error can name the operation but must keep the line private.
pub(crate) fn carried(what: &str, line: &str, path: LinePath) -> Result<String, String> {
    one_argument(what, by_sh(line, path))
}

#[derive(Debug)]
struct Sha384PinVerifier {
    expected_hex: String,
}

impl ServerCertVerifier for Sha384PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let actual = olo_pqc::tls::sha384_hex(end_entity.as_ref());
        if actual == self.expected_hex {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!("ML-DSA-87 cert pin mismatch: expected {}, got {actual}", self.expected_hex)))
        }
    }

    fn verify_tls12_signature(&self, _m: &[u8], _c: &CertificateDer<'_>, _d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 forbidden under CNSA 2.0".into()))
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &olo_pqc::tls::strict_provider().signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        olo_pqc::tls::strict_provider().signature_verification_algorithms.supported_schemes()
    }
}

/// How commands are run as a host's account, outside the daemon: what puts Token
/// Manager's own program there and asks it (`olo_pool_ui::remote`, as Olo Rex Client does
/// over its SSH connections).
#[derive(Clone)]
pub enum HostShell {
    /// This computer's own account. (Never under test, where `ArmadaConn::shell` gives a
    /// test's answers instead.)
    #[cfg_attr(test, allow(dead_code))]
    Local,
    /// A far host's, over the connection's SSH.
    Ssh(Arc<russh::client::Handle<SshClientHandler>>),
    /// A test's host on this computer: what its test answers, nothing run.
    #[cfg(test)]
    Test(test_roads::ShellAnswers),
}

/// Cancellation of a followed command, including when it has no output.
#[derive(Default)]
pub(crate) struct FollowStop {
    stopped: AtomicBool,
    wake: tokio::sync::Notify,
}

impl FollowStop {
    pub(crate) fn cancel(&self) {
        self.stopped.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
}

async fn wait_for_follow_stop(stop: Option<&FollowStop>) {
    match stop {
        Some(stop) if stop.is_stopped() => {}
        Some(stop) => stop.wake.notified().await,
        None => std::future::pending::<()>().await,
    }
}

trait FollowWriter: Send + Sync + 'static {
    fn cancel(self) -> impl std::future::Future<Output = ()> + Send;
}

trait FollowChannel: Send + Sync + 'static {
    type Writer: FollowWriter;
    fn start(&self, command: &str) -> impl std::future::Future<Output = Result<(), String>> + Send;
    fn wait(&mut self) -> impl std::future::Future<Output = Option<russh::ChannelMsg>> + Send;
    fn into_writer(self) -> Self::Writer;
}

impl FollowChannel for Closing {
    type Writer = ClosingWriter;

    async fn start(&self, command: &str) -> Result<(), String> {
        exec_line(self, command.as_bytes()).await?;
        let _ = self.eof().await;
        Ok(())
    }

    async fn wait(&mut self) -> Option<russh::ChannelMsg> {
        self.0.as_mut().expect("held until dropped").wait().await
    }

    fn into_writer(self) -> Self::Writer {
        Closing::into_writer(self)
    }
}

impl FollowWriter for ClosingWriter {
    async fn cancel(mut self) {
        if let Some(half) = self.0.take() {
            half.signal_and_close_ahead(russh::Sig::KILL).await;
        }
    }
}

async fn follow_ssh_channel(mut channel: impl FollowChannel, command: &str, chunk: &mut (dyn FnMut(&[u8]) -> bool + Send), stop: Option<&FollowStop>) -> olo_pool_ui::remote::Followed {
    use olo_pool_ui::remote::Followed;
    let (result, callback_stopped) = tokio::select! {
        biased;
        _ = wait_for_follow_stop(stop) => (Followed::Ended, false),
        result = async {
            if channel.start(command).await.is_err() {
                return (Followed::NotBegun, false);
            }
            while let Some(msg) = channel.wait().await {
                if let russh::ChannelMsg::Data { data } = msg
                    && !chunk(&data)
                {
                    return (Followed::Ended, true);
                }
            }
            (Followed::Ended, false)
        } => result,
    };
    if stop.is_some_and(|stop| stop.is_stopped() || callback_stopped) {
        // Releasing the reader frees the SSH driver if it is waiting to deliver
        // input to a full channel. Keep the writer until both requests are queued,
        // ahead of any sibling channel waiting for window.
        let writer = channel.into_writer();
        let cleanup = tokio::spawn(async move {
            writer.cancel().await;
        });
        let _ = tokio::time::timeout(Duration::from_secs(1), cleanup).await;
    }
    result
}

/// The runtime the work done through a [`HostShell`] runs on: one for the app, asleep
/// while nothing is asked.
pub fn shell_runtime() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).thread_name("armada-host-shell").build().expect("a runtime for host commands"))
}

impl olo_pool_ui::remote::Reach for HostShell {
    async fn command(&self, command: &str, input: Option<&[u8]>) -> Result<(bool, String), String> {
        // (As long as a command may take: a program's worth of bytes sent included.)
        let within = HOST_COMMAND_WAIT + upload_time(input.unwrap_or_default());
        self.command_within(command, input, within).await
    }

    async fn follow(&self, command: &str, chunk: &mut (dyn FnMut(&[u8]) -> bool + Send)) -> olo_pool_ui::remote::Followed {
        self.follow_command(command, chunk, None).await
    }
}

impl HostShell {
    async fn command_within(&self, command: &str, input: Option<&[u8]>, within: Duration) -> Result<(bool, String), String> {
        let deadline = tokio::time::Instant::now() + within;
        let timed_out = |_| olo_kit::en!("the command didn’t end in {} s", within.as_secs());
        match self {
            HostShell::Local => {
                use tokio::io::AsyncWriteExt as _;
                // (Both its outputs as one, in the order it wrote them.)
                let mut child = tokio::process::Command::new("/bin/sh")
                    .arg("-c")
                    .arg(one_argument("A command here", format!("exec 2>&1; {command}"))?)
                    .stdin(if input.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() })
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(|e| format!("sh: {e}"))?;
                let stdin = child.stdin.take();
                let upload = async move {
                    if let (Some(bytes), Some(mut stdin)) = (input, stdin) {
                        // A command may close its input early and still succeed.
                        let _ = stdin.write_all(bytes).await;
                    }
                };
                let (_, out) = tokio::time::timeout_at(deadline, async { tokio::join!(upload, child.wait_with_output()) }).await.map_err(timed_out)?;
                let out = out.map_err(|e| e.to_string())?;
                Ok((out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned()))
            }
            HostShell::Ssh(ssh) => {
                let (mut said, mut status) = (Vec::new(), None);
                let unsent = tokio::time::timeout_at(deadline, async {
                    let idle = within.min(HOST_COMMAND_WAIT);
                    let (mut channel, _, unsent) = start_ssh_command(ssh, "A command on the host", command, LinePath::Account, Some(input.unwrap_or_default()), idle).await?;
                    while let Some(msg) = channel.wait().await {
                        match msg {
                            russh::ChannelMsg::Data { data } | russh::ChannelMsg::ExtendedData { data, .. } => said.extend_from_slice(&data),
                            russh::ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
                            _ => {}
                        }
                    }
                    Ok::<_, String>(unsent)
                })
                .await
                .map_err(timed_out)??;
                // (No status: it ended by a signal, or the connection did.)
                if status.is_none()
                    && let Some(why) = unsent
                {
                    return Err(why);
                }
                Ok((status == Some(0), String::from_utf8_lossy(&said).into_owned()))
            }
            #[cfg(test)]
            HostShell::Test(answer) => Ok((answer.command)(command)),
        }
    }

    pub(crate) async fn follow_until(&self, command: &str, stop: &FollowStop, chunk: &mut (dyn FnMut(&[u8]) -> bool + Send)) -> olo_pool_ui::remote::Followed {
        self.follow_command(command, chunk, Some(stop)).await
    }

    async fn follow_command(&self, command: &str, chunk: &mut (dyn FnMut(&[u8]) -> bool + Send), stop: Option<&FollowStop>) -> olo_pool_ui::remote::Followed {
        use olo_pool_ui::remote::Followed;
        if stop.is_some_and(FollowStop::is_stopped) {
            return Followed::NotBegun;
        }
        match self {
            HostShell::Local => {
                use tokio::io::AsyncReadExt as _;
                let Ok(command) = one_argument("A command here", command.to_owned()) else { return Followed::NotBegun };
                let mut cmd = tokio::process::Command::new("/bin/sh");
                cmd.arg("-c").arg(command).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).kill_on_drop(true);
                if stop.is_some() {
                    cmd.process_group(0);
                }
                if stop.is_some_and(FollowStop::is_stopped) {
                    return Followed::NotBegun;
                }
                let Ok(mut child) = cmd.spawn() else { return Followed::NotBegun };
                let Some(mut out) = child.stdout.take() else { return Followed::NotBegun };
                let result = tokio::select! {
                    biased;
                    _ = wait_for_follow_stop(stop) => Followed::Ended,
                    result = async {
                        let mut buf = vec![0u8; 64 << 10];
                        loop {
                            match out.read(&mut buf).await {
                                Ok(0) => return Followed::Ended,
                                Ok(n) => {
                                    if !chunk(&buf[..n]) {
                                        return Followed::Ended;
                                    }
                                }
                                Err(_) => return Followed::Broke,
                            }
                        }
                    } => result,
                };
                if stop.is_some_and(FollowStop::is_stopped) {
                    if let Some(pid) = child.id() {
                        // SAFETY: a cancellable command starts its own process group,
                        // and the child has not been reaped, so its group ID is still pinned.
                        unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
                    }
                    let _ = child.wait().await;
                }
                result
            }
            HostShell::Ssh(ssh) => {
                let Ok(line) = carried("A command on the host", command, LinePath::Account) else { return Followed::NotBegun };
                let opened = tokio::select! {
                    biased;
                    _ = wait_for_follow_stop(stop) => return Followed::NotBegun,
                    opened = ssh.channel_open_session() => opened,
                };
                let Ok(channel) = opened else { return Followed::NotBegun };
                follow_ssh_channel(Closing::new(channel), &line, chunk, stop).await
            }
            #[cfg(test)]
            HostShell::Test(answer) => {
                let (_, said) = tokio::select! {
                    biased;
                    _ = wait_for_follow_stop(stop) => return Followed::Ended,
                    said = async {
                        match &answer.follow {
                            Some(follow) => follow(command.to_owned()).await,
                            None => (answer.command)(command),
                        }
                    } => said,
                };
                chunk(said.as_bytes());
                Followed::Ended
            }
        }
    }
}

/// Whether a call that failed (`said`: the transport's words for it) met a host that
/// didn't answer in time, rather than a connection that went: for the status line's
/// words, which say which in a person’s ("build-box didn’t answer"), the transport’s
/// own in its tip. (A local socket's read that waited its 30 s is "Resource temporarily
/// unavailable (os error 11)"; QUIC's idle end, an SSH command's, a bridge's handshake
/// each say "timed out" or "didn't answer"; anything else is the connection gone.)
pub fn unanswered(said: &str) -> bool {
    ["os error 11", "timed out", "didn't answer", "didn’t answer", "didn’t end in"].iter().any(|w| said.contains(w))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_account_causes_require_a_supported_login_version() {
        use olo_armada_proto::{
            account_login::{HEADER, Open},
            provider_accounts::Snapshot,
        };
        use std::{
            io::{BufRead, BufReader},
            os::unix::net::UnixListener,
        };
        let dir = crate::test_dir::TestDir::new("login-version");
        let path = dir.join("daemon.sock");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let conn = crate::activity_tab::tests::file_control_conn(path);
        for (advertised, expected) in [(None, 1), (Some(1), 1), (Some(2), 2), (Some(3), 3), (Some(4), 3)] {
            let mut listing = serde_json::json!({"revision": 1, "programs": []});
            if let Some(v) = advertised {
                listing["login_version"] = v.into();
            }
            let listing: Snapshot = serde_json::from_value(listing).unwrap();
            let _stream = conn.open_login("fixture".into(), olo_armada_proto::CliKind::Claude, listing.login_version).unwrap();
            let (peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(std::time::Duration::from_secs(3))).unwrap();
            let mut line = String::new();
            BufReader::new(peer).read_line(&mut line).unwrap();
            let (header, open) = line.split_once(' ').unwrap();
            assert_eq!(header, HEADER);
            assert_eq!(serde_json::from_str::<Open>(open).unwrap().version, expected);
        }
    }

    /// A probe counted every ping but an answered one as the host lost: one not sent yet,
    /// during a key exchange, and one whose answer waited behind what SSH's road was
    /// loading. Each dropped a connection that worked.
    #[test]
    fn a_probe_loses_the_host_only_when_ssh_or_the_daemon_is_gone() {
        use russh::client::PingProbe::{Alive, Disconnected, NotTransmitted, TimedOut};
        use std::sync::atomic::Ordering::SeqCst;
        for road in ["quic", "ssh"] {
            let host = test_rpc::MockRpcController::new();
            let conn = if road == "quic" { test_rpc::quic_conn(host.clone()) } else { test_rpc::ssh_conn(host.clone()) };
            let asked = || host.envelopes.load(SeqCst);
            assert_eq!(conn.probed(Alive), Ok(()), "{road}");
            assert_eq!(conn.probed(NotTransmitted), Ok(()), "{road}: a ping not sent yet lost the host");
            assert_eq!(asked(), 2, "{road}: the daemon was not asked");
            // Over QUIC nothing else travels by SSH, so its silence is the host's. On SSH's
            // road the daemon's answer comes over the same session and settles it.
            assert_eq!(conn.probed(TimedOut).is_ok(), road == "ssh", "{road}: a ping unanswered");
            assert_eq!(asked(), if road == "ssh" { 3 } else { 2 }, "{road}");
            assert!(conn.probed(Disconnected).is_err(), "{road}: SSH gone kept the host");
            assert_eq!(asked(), if road == "ssh" { 3 } else { 2 }, "{road}: the daemon was asked over a session that is gone");
            // A bridge that can't reach its daemon says so itself. That is no answer of the
            // daemon's, whatever the ping said.
            host.set_refusal(Some("daemon_unreachable"));
            assert!(conn.probed(Alive).is_err(), "{road}: a bridge with no daemon behind it kept the host");
            assert!(conn.probed(NotTransmitted).is_err(), "{road}: a bridge with no daemon behind it kept the host");
            assert!(road == "quic" || conn.probed(TimedOut).is_err(), "{road}: a bridge with no daemon behind it kept the host");
            // A daemon that refuses is one that answers.
            host.set_refusal(Some("not_found"));
            assert_eq!(conn.probed(Alive), Ok(()), "{road}: a daemon's own refusal lost the host");
        }
    }

    /// A bridge that had answered and was slow to end lost the host: the probe waited for
    /// the command's end and threw away the answer it held.
    #[test]
    fn a_probe_takes_the_reply_and_does_not_wait_for_the_command_to_end() {
        use std::sync::atomic::Ordering::SeqCst;
        let host = test_rpc::MockRpcController::new();
        let conn = test_rpc::ssh_conn(host.clone());
        host.set_keep_commands_open(true);
        assert_eq!(conn.probed(russh::client::PingProbe::Alive), Ok(()));
        // The app closes the channel itself: a command still running holds none of the
        // host's sessions for it.
        host.wait_until("the probe's channel to close", ANSWER_WAIT, |h| h.channels_closed.load(SeqCst) == 1);
    }

    /// A daemon call given up, at its deadline or with its dial cancelled, dropped its
    /// channel still open. The bridge on the host, waiting on its daemon, went on holding
    /// one of the host's sessions.
    #[test]
    fn a_daemon_call_given_up_closes_its_channel() {
        use std::sync::atomic::Ordering::SeqCst;
        let host = test_rpc::MockRpcController::new();
        let conn = test_rpc::ssh_conn(host.clone());
        let opened = host.sessions.lock().unwrap().len();
        host.set_hold_replies(true);
        host.set_keep_commands_open(true);
        let dial = Arc::new(SignIn::default());
        let call = std::thread::spawn({
            let (conn, dial) = (conn.clone(), dial.clone());
            move || conn.call_reply_until(Request::DaemonStatus, None, Some(&dial))
        });
        host.wait_until("the call's question", ANSWER_WAIT, |h| h.channel_eofs.load(SeqCst) == 1);
        // (Cancelled, the call's future is dropped where it waits, as at a deadline.)
        dial.cancel();
        assert!(call.join().unwrap().is_err());
        host.set_hold_replies(false);
        // A probe is answered after everything the app sent before it.
        assert_eq!(conn.probed(russh::client::PingProbe::Alive), Ok(()));
        assert!(host.sessions.lock().unwrap()[opened].closed, "the call's channel stayed open on the host");
    }

    /// Another channel on `conn`'s session, with more data than the host gives window for.
    /// The session keeps the rest, and while it does it takes nothing from its ordinary
    /// queue, which holds ten messages. `fillers` more messages wait there: ten fill it,
    /// nine leave one place, and with none it has room, where what is put waits all the
    /// same. The session stays stalled while the channel given back is kept, or until the
    /// host closes it, by its place among the host's sessions (given back too).
    fn a_stalled_session(host: &test_rpc::MockRpcController, conn: &ArmadaConn, fillers: usize) -> (russh::Channel<russh::client::Msg>, usize) {
        let ArmadaConn::RemoteSshStdio { rt, ssh, .. } = conn else { unreachable!() };
        let other = rt.block_on(ssh.channel_open_session()).unwrap();
        let at = host.sessions.lock().unwrap().len() - 1;
        host.set_starve_windows(true);
        rt.block_on(async {
            ssh.data(other.id(), vec![0u8; 4 << 20]).await.unwrap();
            for _ in 0..fillers {
                ssh.data(other.id(), vec![0u8]).await.unwrap();
            }
        });
        (other, at)
    }

    #[test]
    fn a_cancelled_terminal_closes_its_channel_with_the_ssh_queue_full() {
        use std::io::{BufRead as _, Write as _};
        let host = test_rpc::MockRpcController::new();
        let conn = test_rpc::ssh_conn(host.clone());
        let at = host.sessions.lock().unwrap().len();
        let stop = crate::terminal_work::Stop::default();
        let (mut app, cancel) = conn.open_terminal(&stop).unwrap().unwrap();
        app.set_read_timeout(Some(ANSWER_WAIT)).unwrap();
        let mut input = std::io::BufReader::new(app.try_clone().unwrap());
        app.write_all(&envelope_line(1)).unwrap();
        assert!(input.read_line(&mut String::new()).unwrap() > 0);
        let (_stalled, sibling) = a_stalled_session(&host, &conn, 10);
        app.write_all(&envelope_line(2)).unwrap();
        cancel.cancel();
        host.wait_until("the terminal to close without waiting for the sibling", ANSWER_WAIT, |h| h.sessions.lock().unwrap()[at].closed);
        assert!(!host.sessions.lock().unwrap()[sibling].closed);
        host.close_session(sibling);
        conn.call(Request::DaemonStatus).unwrap();
        assert_eq!(host.envelopes.load(Ordering::SeqCst), 2, "a buffered request escaped after cancellation");
    }

    fn cancelled_setup_closes_beside_stalled_session(fillers: usize) {
        use olo_pool_ui::remote::Followed;
        let host = test_rpc::MockRpcController::new();
        let conn = test_rpc::ssh_conn(host.clone());
        host.set_keep_commands_open(true);
        let at = host.sessions.lock().unwrap().len();
        let stop = Arc::new(FollowStop::default());
        let (finished, done) = std::sync::mpsc::channel();
        let worker = std::thread::spawn({
            let (shell, stop) = (conn.shell(), stop.clone());
            move || {
                let result = shell_runtime().block_on(shell.follow_until("true", &stop, &mut |_| true));
                let _ = finished.send(result);
            }
        });
        host.wait_until("the setup command to begin", ANSWER_WAIT, |h| h.channel_eofs.load(Ordering::SeqCst) == 1);
        let (_stalled, sibling) = a_stalled_session(&host, &conn, fillers);
        stop.cancel();
        host.wait_until("the cancelled setup channel to close while its sibling is stalled", ANSWER_WAIT, |h| h.sessions.lock().unwrap()[at].closed);
        {
            let sessions = host.sessions.lock().unwrap();
            assert!(sessions[at].killed_before_close, "the channel closed before the host received KILL");
            assert!(!sessions[sibling].closed, "the sibling was released during cancellation");
        }
        assert!(matches!(done.recv_timeout(ANSWER_WAIT), Ok(Followed::Ended)));
        worker.join().unwrap();
        host.close_session(sibling);
    }

    #[test]
    fn issue209_cancelled_setup_signals_and_closes_with_room() {
        cancelled_setup_closes_beside_stalled_session(0);
    }

    #[test]
    fn issue209_cancelled_setup_signals_and_closes_with_full_queue() {
        cancelled_setup_closes_beside_stalled_session(10);
    }

    /// An envelope as a line of a stream, which the test's host answers with a line.
    fn envelope_line(id: u64) -> Vec<u8> {
        let mut line = RpcEnvelope { id, caller: CallerContext::default(), request: Request::DaemonStatus }.line().unwrap();
        line.push('\n');
        line.into_bytes()
    }

    /// A stream whose app wrote and then ended closed without waiting, and with the
    /// session's ordinary queue full that close went ahead of it. The app's last bytes
    /// were still in the queue's last place, and the session dropped them.
    #[test]
    fn a_stream_ended_delivers_what_the_app_wrote_last_though_the_session_has_one_slot_left() {
        use std::io::{BufRead as _, Read as _, Write as _};
        use std::sync::atomic::Ordering::SeqCst;
        let host = test_rpc::MockRpcController::new();
        let conn = test_rpc::ssh_conn(host.clone());
        let ArmadaConn::RemoteSshStdio { rt, ssh, .. } = &*conn else { unreachable!() };
        let (at, heard) = (host.sessions.lock().unwrap().len(), host.envelopes.load(SeqCst));
        let mut app = ssh_stream(rt, ssh, "A test's stream", "true".into(), Vec::new(), false).unwrap();
        // (A hang guard on every read of the app's end.)
        app.set_read_timeout(Some(ANSWER_WAIT)).unwrap();
        let mut answers = std::io::BufReader::new(app.try_clone().unwrap());
        app.write_all(&envelope_line(1)).unwrap();
        let mut answer = String::new();
        answers.read_line(&mut answer).expect("the stream's first answer");
        assert!(!answer.is_empty(), "the stream ended before its first answer");
        let (_stalled, sibling) = a_stalled_session(&host, &conn, 9);
        // The app's last bytes take the queue's last place, and the app ends its writing.
        app.write_all(&envelope_line(2)).unwrap();
        app.shutdown(std::net::Shutdown::Write).unwrap();
        // (The stream shuts the app's end as it leaves its loop, before it closes.)
        let mut rest = Vec::new();
        answers.read_to_end(&mut rest).expect("the stream never ended the app's side");
        // The host goes on talking on the stream, more than its channel holds unread. (Kept
        // unread while the close waited, the channel stopped the session's one task at the
        // hundred and first, before it came to the other channel's end below.)
        host.say_on_session(at, 150);
        // The host lets the other channel go and the queue drains.
        host.close_session(sibling);
        host.wait_until("the stream's last envelope to reach the host", ANSWER_WAIT, |h| h.envelopes.load(SeqCst) == heard + 2);
        host.wait_until("the stream's channel to close on the host", ANSWER_WAIT, |h| h.sessions.lock().unwrap()[at].closed);
    }

    #[test]
    fn ssh_port_keeps_sending_after_the_host_finishes_its_reply() {
        use std::io::{BufRead as _, Read as _, Write as _};
        use std::sync::atomic::Ordering::SeqCst;
        let host = test_rpc::MockRpcController::new();
        let conn = test_rpc::ssh_conn(host.clone());
        let ArmadaConn::RemoteSshStdio { rt, ssh, .. } = &*conn else { unreachable!() };
        let mut app = ssh_stream(rt, ssh, "A forwarded port", "true".into(), Vec::new(), true).unwrap();
        app.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        app.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        app.write_all(&envelope_line(1)).unwrap();
        let mut answers = std::io::BufReader::new(app.try_clone().unwrap());
        assert!(answers.read_line(&mut String::new()).unwrap() > 0);
        let session = host.sessions.lock().unwrap()[0].clone();
        host.set_hold_replies(true);
        rt.block_on(session.handle.eof(session.id)).unwrap();
        assert_eq!(answers.read(&mut [0]).unwrap(), 0);
        app.write_all(&envelope_line(2)).expect("the host closed only its writing half");
        app.shutdown(std::net::Shutdown::Write).unwrap();
        host.wait_until("the final request after the host's EOF", Duration::from_secs(5), |h| h.envelopes.load(SeqCst) == 2 && h.channel_eofs.load(SeqCst) == 1);
    }

    /// A stream the app only read (a followed job log, an older daemon's news) closed in
    /// order when it was let go. Beside another channel's stalled data that close was not
    /// taken, and the command on the host went on holding one of its sessions.
    #[test]
    fn a_stream_only_read_and_let_go_closes_while_another_stalls_the_session() {
        use std::io::BufRead as _;
        let host = test_rpc::MockRpcController::new();
        let conn = test_rpc::ssh_conn(host.clone());
        let ArmadaConn::RemoteSshStdio { rt, ssh, .. } = &*conn else { unreachable!() };
        let at = host.sessions.lock().unwrap().len();
        // (Its header is its one question. The app reads the answer and writes nothing.)
        let app = ssh_stream(rt, ssh, "A test's stream", "true".into(), envelope_line(1), false).unwrap();
        app.set_read_timeout(Some(ANSWER_WAIT)).unwrap();
        let mut answers = std::io::BufReader::new(app);
        let mut answer = String::new();
        answers.read_line(&mut answer).expect("the stream's first answer");
        assert!(!answer.is_empty(), "the stream ended before its first answer");
        let _stalled = a_stalled_session(&host, &conn, 0);
        assert!(!host.sessions.lock().unwrap()[at].closed, "the stream's channel closed before the app let it go");
        drop(answers);
        host.wait_until("the stream's channel to close on the host", ANSWER_WAIT, |h| h.sessions.lock().unwrap()[at].closed);
    }

    /// A pipe let go sent the end of its input and its close by the session's ordinary
    /// queue. Beside another channel's stalled data the session takes nothing from that
    /// queue, full or not, and the bridge went on holding one of the host's sessions.
    #[test]
    fn an_idle_pipe_let_go_closes_its_channel_while_another_stalls_the_session() {
        for full in [false, true] {
            let host = test_rpc::MockRpcController::new();
            let conn = test_rpc::ssh_conn(host.clone());
            let at = host.sessions.lock().unwrap().len();
            let (said, answers) = std::sync::mpsc::channel();
            let pipe = conn
                .open_rpc_pipe(ANSWER_WAIT, move |event| {
                    let _ = said.send(matches!(event, PipeEvent::Reply(_)));
                })
                .unwrap();
            pipe.send(Request::DaemonStatus).unwrap();
            assert_eq!(answers.recv_timeout(ANSWER_WAIT), Ok(true), "the pipe's first answer");
            let _stalled = a_stalled_session(&host, &conn, if full { 10 } else { 0 });
            drop(pipe);
            let what = if full { "the pipe's channel to close on the host, the queue full" } else { "the pipe's channel to close on the host, the queue with room" };
            host.wait_until(what, ANSWER_WAIT, |h| h.sessions.lock().unwrap()[at].closed);
        }
    }

    /// An ordered call that timed out let its channel go from a task that sent the end of
    /// input and the close by the session's ordinary queue. The call had timed out because
    /// another channel's stalled data kept the session from that queue, so neither was sent.
    #[test]
    fn an_ordered_call_given_up_closes_its_channel_while_another_stalls_the_session() {
        for full in [false, true] {
            let host = test_rpc::MockRpcController::new();
            let conn = test_rpc::ssh_conn(host.clone());
            let at = host.sessions.lock().unwrap().len();
            let mut link = conn.ordered();
            link.call_reply(Request::DaemonStatus, ANSWER_WAIT).unwrap();
            let _stalled = a_stalled_session(&host, &conn, if full { 10 } else { 0 });
            // (The call's own wait: its question is not taken and the call gives up.)
            assert!(link.call_reply(Request::DaemonStatus, Duration::from_millis(250)).is_err());
            let what = if full { "the call's channel to close on the host, the queue full" } else { "the call's channel to close on the host, the queue with room" };
            host.wait_until(what, ANSWER_WAIT, |h| h.sessions.lock().unwrap()[at].closed);
        }
    }

    /// A probe that had its reply waited for room in the session's queue to close its
    /// channel, and gave up at its deadline. Behind another channel's data the room did
    /// not come, and the bridge went on holding one of the host's sessions.
    #[test]
    fn a_probe_closes_its_channel_though_the_session_has_no_room() {
        use std::sync::atomic::Ordering::SeqCst;
        let host = test_rpc::MockRpcController::new();
        let conn = test_rpc::ssh_conn(host.clone());
        let ArmadaConn::RemoteSshStdio { rt, ssh, .. } = &*conn else { unreachable!() };
        // Another channel on the session, for data the host gives no window to.
        let other = rt.block_on(ssh.channel_open_session()).unwrap();
        let opened = host.sessions.lock().unwrap().len();
        host.set_hold_replies(true);
        host.set_keep_commands_open(true);
        let probe = std::thread::spawn({
            let conn = conn.clone();
            move || conn.probed(russh::client::PingProbe::Alive)
        });
        host.wait_until("the probe's question", ANSWER_WAIT, |h| h.channel_eofs.load(SeqCst) == 1);
        // More than the host gives window for: the session keeps the rest, and while it
        // does it takes nothing from its queue, which ten more messages fill.
        host.set_starve_windows(true);
        rt.block_on(async {
            ssh.data(other.id(), vec![0u8; 4 << 20]).await.unwrap();
            for _ in 0..10 {
                ssh.data(other.id(), vec![0u8]).await.unwrap();
            }
        });
        host.set_hold_replies(false);
        assert_eq!(probe.join().unwrap(), Ok(()));
        // The host ends the other channel and the queue drains. One more question to the
        // daemon is answered after everything the app sent before it.
        host.set_keep_commands_open(false);
        host.close_session(opened - 1);
        conn.call_reply_until(Request::DaemonStatus, Some(Instant::now() + ANSWER_WAIT), None).unwrap();
        assert!(host.sessions.lock().unwrap()[opened].closed, "the probe's channel stayed open on the host");
    }

    /// One QUIC handshake missed while the computer joined a network kept every connection
    /// to that host on SSH's bridge for ten minutes, until the app was quit.
    #[test]
    fn a_quic_failure_is_held_against_a_host_only_on_the_network_it_happened_on() {
        // A firewall that drops UDP: skipped on this network, tried again on the next.
        quic_failed("firewalled.test:22", "timed out", 7, 7);
        assert!(quic_lately_failed("firewalled.test:22", 7));
        assert!(!quic_lately_failed("firewalled.test:22", 8), "a failure on the last network was held against the host on this one");
        // The network changed while the handshake was out: it says nothing of the host.
        quic_failed("moving.test:22", "timed out", 7, 8);
        assert!(!quic_lately_failed("moving.test:22", 8), "a try the network changed under was remembered");
        // A host QUIC has reached while the app runs has no such firewall.
        quic_reached("reached.test:22");
        quic_failed("reached.test:22", "timed out", 7, 7);
        assert!(!quic_lately_failed("reached.test:22", 7), "one missed handshake kept a host QUIC had reached on SSH");
        // QUIC through again clears what was held.
        quic_reached("firewalled.test:22");
        assert!(!quic_lately_failed("firewalled.test:22", 7));
    }

    #[derive(Debug, PartialEq, Eq)]
    enum FollowRequest {
        Busy,
        Signal,
        Close,
    }

    struct TestFollowChannel {
        requests: tokio::sync::mpsc::Sender<FollowRequest>,
        started: Arc<tokio::sync::Notify>,
        data: Option<russh::ChannelMsg>,
        inbound: Option<tokio::sync::mpsc::Receiver<russh::ChannelMsg>>,
    }

    impl FollowChannel for TestFollowChannel {
        type Writer = tokio::sync::mpsc::Sender<FollowRequest>;

        async fn start(&self, _: &str) -> Result<(), String> {
            self.started.notify_one();
            Ok(())
        }

        async fn wait(&mut self) -> Option<russh::ChannelMsg> {
            match self.data.take() {
                Some(data) => Some(data),
                None => match &mut self.inbound {
                    Some(inbound) => inbound.recv().await,
                    None => std::future::pending().await,
                },
            }
        }

        fn into_writer(self) -> Self::Writer {
            let Self { requests, inbound, .. } = self;
            drop(inbound);
            requests
        }
    }

    impl FollowWriter for tokio::sync::mpsc::Sender<FollowRequest> {
        async fn cancel(self) {
            let _ = self.send(FollowRequest::Signal).await;
            let _ = self.send(FollowRequest::Close).await;
        }
    }

    #[tokio::test]
    async fn issue209_ssh_cancelled_output_signals_before_closing() {
        let (requests, mut heard) = tokio::sync::mpsc::channel(4);
        let channel = TestFollowChannel { requests, started: Arc::default(), data: Some(russh::ChannelMsg::Data { data: b"progress".to_vec().into() }), inbound: None };
        let stop = FollowStop::default();
        follow_ssh_channel(
            channel,
            "fixture",
            &mut |_| {
                stop.cancel();
                false
            },
            Some(&stop),
        )
        .await;
        assert_eq!(heard.recv().await, Some(FollowRequest::Signal));
        assert_eq!(heard.recv().await, Some(FollowRequest::Close));
        assert_eq!(heard.recv().await, None);
    }

    #[tokio::test]
    async fn issue209_ssh_cleanup_survives_congested_sends() {
        for signal_blocked in [true, false] {
            let (requests, mut heard) = tokio::sync::mpsc::channel(1);
            if signal_blocked {
                requests.send(FollowRequest::Busy).await.unwrap();
            }
            let started = Arc::new(tokio::sync::Notify::new());
            let channel = TestFollowChannel { requests, started: started.clone(), data: None, inbound: None };
            let stop = Arc::new(FollowStop::default());
            let worker_stop = stop.clone();
            let worker = tokio::spawn(async move { follow_ssh_channel(channel, "fixture", &mut |_| true, Some(&worker_stop)).await });
            let wait = Duration::from_secs(60);
            tokio::time::timeout(wait, started.notified()).await.expect("the silent channel did not start");
            stop.cancel();
            // Leave the channel's outbound queue full until the setup worker has returned.
            tokio::time::timeout(wait, worker).await.expect("the cancelled worker waited for its congested channel").unwrap();
            if signal_blocked {
                assert_eq!(heard.recv().await, Some(FollowRequest::Busy));
            }
            assert_eq!(tokio::time::timeout(wait, heard.recv()).await.unwrap(), Some(FollowRequest::Signal), "signal was lost while the queue was full");
            assert_eq!(tokio::time::timeout(wait, heard.recv()).await.unwrap(), Some(FollowRequest::Close), "close was lost while the queue was full");
            assert_eq!(tokio::time::timeout(wait, heard.recv()).await.unwrap(), None);
        }
    }

    #[tokio::test]
    async fn issue209_ssh_cleanup_releases_bidirectional_backpressure() {
        let (requests, mut heard) = tokio::sync::mpsc::channel(1);
        requests.send(FollowRequest::Busy).await.unwrap();
        let (incoming, inbound) = tokio::sync::mpsc::channel(1);
        incoming.send(russh::ChannelMsg::Data { data: b"queued".to_vec().into() }).await.unwrap();
        let channel = TestFollowChannel { requests, started: Arc::default(), data: Some(russh::ChannelMsg::Data { data: b"progress".to_vec().into() }), inbound: Some(inbound) };
        let began = Arc::new(tokio::sync::Notify::new());
        let sending = began.clone();
        // Like the SSH client driver, forward inbound data before taking the next outbound request.
        let driver = tokio::spawn(async move {
            sending.notify_one();
            let _ = incoming.send(russh::ChannelMsg::Data { data: b"extra".to_vec().into() }).await;
            assert_eq!(heard.recv().await, Some(FollowRequest::Busy));
            assert_eq!(heard.recv().await, Some(FollowRequest::Signal));
            assert_eq!(heard.recv().await, Some(FollowRequest::Close));
        });
        let wait = Duration::from_secs(60);
        tokio::time::timeout(wait, began.notified()).await.unwrap();
        let stop = FollowStop::default();
        follow_ssh_channel(
            channel,
            "fixture",
            &mut |_| {
                stop.cancel();
                false
            },
            Some(&stop),
        )
        .await;
        tokio::time::timeout(wait, driver).await.expect("the SSH cleanup left both queues blocked").unwrap();
    }

    fn test_host_key() -> HostKey {
        HostKey {
            host: "ssh.example".into(),
            port: 22,
            kind: "ED25519".into(),
            fingerprint: String::new(),
            openssh: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ".into(),
        }
    }

    #[tokio::test]
    async fn an_unavailable_home_never_uses_a_projects_host_keys() {
        const TEST: &str = "transport::tests::an_unavailable_home_never_uses_a_projects_host_keys";
        for value in [None, Some(""), Some("relative")] {
            let mut folder = None;
            if olo_kit::lint::own_program_with(TEST, |child| {
                let dir = folder.insert(crate::test_dir::TestDir::new("no-ssh-home"));
                // Keep the same scratch parent in both programs so the child
                // recognizes its private working folder after clearing HOME.
                child.env_clear().current_dir(&**dir).env("TMPDIR", dir.parent().unwrap());
                if let Some(home) = value {
                    child.env("HOME", home);
                }
            })
            .is_some()
            {
                continue;
            }
            let key = test_host_key();
            let home = std::env::var_os("HOME").unwrap_or_default();
            assert!(home.is_empty() || home == "relative");
            let path = std::env::current_dir().unwrap().join(home).join(".ssh/known_hosts");
            assert!(crate::test_dir::is_a_tests(&path));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, format!("{} {}\n", key.host, key.openssh)).unwrap();
            let identity = russh::keys::PublicKey::from_openssh(&key.openssh).unwrap().into();
            let mut handler = SshClientHandler {
                host: key.host.clone(),
                port: key.port,
                unverified: Default::default(),
                host_key: Default::default(),
                round_trip: None,
                came: (std::time::Instant::now(), 0),
                accept_fingerprint: None,
            };
            assert!(!russh::client::Handler::check_server_key(&mut handler, &identity).await.unwrap());
            assert!(matches!(handler.unverified.lock().unwrap().take(), Some(Unverified::Unreadable(_))));
            std::fs::remove_file(&path).unwrap();
            assert!(key.trust().is_err());
            assert!(!path.exists());
            return;
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_unsaved_host_key_is_not_reported_as_remembered() {
        const TEST: &str = "transport::tests::an_unsaved_host_key_is_not_reported_as_remembered";
        let mut folder = None;
        if olo_kit::lint::own_program_with(TEST, |child| {
            let dir = folder.insert(crate::test_dir::TestDir::new("ssh-full"));
            child.env_clear().current_dir(&**dir).env("HOME", &**dir).env("TMPDIR", dir.parent().unwrap());
        })
        .is_some()
        {
            return;
        }
        let file = std::env::current_dir().unwrap().join("known_hosts");
        assert!(crate::test_dir::is_a_tests(&file));
        std::fs::write(&file, "").unwrap();
        // SAFETY: this child runs this one test. Opening the file succeeds,
        // but flushing the buffered key fails with EFBIG.
        unsafe {
            assert_ne!(libc::signal(libc::SIGXFSZ, libc::SIG_IGN), libc::SIG_ERR);
            assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &libc::rlimit { rlim_cur: 0, rlim_max: 0 }), 0);
        }
        assert!(test_host_key().trust_in(&file).is_err());
        assert_eq!(std::fs::metadata(file).unwrap().len(), 0);
    }

    #[tokio::test]
    async fn revoked_or_unreadable_host_keys_need_no_trust_decision() {
        use russh::keys::{
            PrivateKey, PublicKeyOrCertificate,
            ssh_key::{certificate, private::Ed25519Keypair},
        };

        const TEST: &str = "transport::tests::revoked_or_unreadable_host_keys_need_no_trust_decision";
        let mut folder = None;
        if olo_kit::lint::own_program_with(TEST, |child| {
            let home = folder.insert(crate::test_dir::TestDir::new("host-policy"));
            child.env_clear().current_dir(&**home).env("HOME", &**home).env("TMPDIR", home.parent().unwrap());
        })
        .is_some()
        {
            return;
        }
        let home = std::env::current_dir().unwrap();
        let path = known_hosts_file().unwrap();
        assert_eq!(path, home.join(".ssh/known_hosts"));
        std::fs::create_dir(path.parent().unwrap()).unwrap();
        let host = "ssh.example";
        let signer = PrivateKey::from(Ed25519Keypair::from_seed(&[1; 32]));
        let leaf = PrivateKey::from(Ed25519Keypair::from_seed(&[2; 32]));
        let mut cert = certificate::Builder::new(vec![3; 32], leaf.public_key(), 0, u64::MAX).unwrap();
        cert.cert_type(certificate::CertType::Host).unwrap();
        cert.valid_principal(host).unwrap();
        let cert = PublicKeyOrCertificate::from(cert.sign(&signer).unwrap());
        let raw = PublicKeyOrCertificate::from(leaf.public_key().clone());
        let mut handler = SshClientHandler {
            host: host.into(),
            port: 22,
            unverified: Default::default(),
            host_key: Default::default(),
            round_trip: None,
            came: (std::time::Instant::now(), 0),
            accept_fingerprint: None,
        };
        let leaf = leaf.public_key().to_openssh().unwrap();
        let signer = signer.public_key().to_openssh().unwrap();
        assert!(!russh::client::Handler::check_server_key(&mut handler, &cert).await.unwrap());
        let Some(Unverified::Unknown(offer)) = handler.unverified.lock().unwrap().take() else { panic!("no trust question") };
        let answer = HostKey::in_error(&offer.to_error()).unwrap();
        let revoked = format!("@revoked {host} {signer}\n");
        std::fs::write(&path, &revoked).unwrap();
        answer.trust().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), revoked, "Trust saved a host after its signer was revoked");
        std::fs::write(&path, "").unwrap();
        answer.trust().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), format!("{host} {leaf}"));
        for (records, identity, line) in [(format!("@revoked {host} {leaf}\n"), &raw, 1), (format!("{host} {leaf}\n@revoked {host} {signer}\n"), &cert, 2)] {
            std::fs::write(&path, records).unwrap();
            assert!(!russh::client::Handler::check_server_key(&mut handler, identity).await.unwrap());
            let why = handler.unverified.lock().unwrap().take();
            let fingerprint = identity.public_key().fingerprint(HashAlg::Sha256).to_string();
            assert!(matches!(why, Some(Unverified::Revoked(ref fp, at, ref file)) if *fp == fingerprint && at == line && file == &path), "{why:?}");
        }
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("known_hosts", &path).unwrap();
        assert!(!russh::client::Handler::check_server_key(&mut handler, &raw).await.unwrap());
        let why = handler.unverified.lock().unwrap().take();
        let error = std::fs::File::open(path).unwrap_err().to_string();
        assert!(matches!(why, Some(Unverified::Unreadable(ref why)) if *why == error), "{why:?}");
        // Only these tests can skip the check. Nothing above passed it either.
        handler.accept_fingerprint = Some(raw.public_key().fingerprint(HashAlg::Sha256).to_string());
        assert!(russh::client::Handler::check_server_key(&mut handler, &raw).await.unwrap());
        assert_eq!(handler.host_key.get(), None, "a key that passed no check was kept");
    }

    /// Passwords keeps an answer about a host's terminals for the machine that was asked
    /// about, by the key it proved here. Another machine at the same address is refused until
    /// the person trusts it, and its connection then names its own key. A daemon on this
    /// computer has no key, so its connection names its socket.
    #[test]
    fn a_connection_tells_passwords_which_machine_it_reached() {
        use russh::keys::{
            PrivateKey,
            ssh_key::{LineEnding, private::Ed25519Keypair},
        };

        const TEST: &str = "transport::tests::a_connection_tells_passwords_which_machine_it_reached";
        let mut folder = None;
        if olo_kit::lint::own_program_with(TEST, |child| {
            let home = folder.insert(crate::test_dir::TestDir::new("host-key"));
            child.env_clear().current_dir(&**home).env("HOME", &**home).env("TMPDIR", home.parent().unwrap());
        })
        .is_some()
        {
            return;
        }
        struct Machine;
        impl russh::server::Handler for Machine {
            type Error = russh::Error;
            async fn auth_publickey(&mut self, _user: &str, _key: russh::server::VerifiedPublicKey<'_>) -> Result<russh::server::Auth, Self::Error> {
                Ok(russh::server::Auth::Accept)
            }
        }
        let key = |seed: u8| PrivateKey::from(Ed25519Keypair::from_seed(&[seed; 32]));
        let home = std::env::current_dir().unwrap();
        let known = known_hosts_file().unwrap();
        std::fs::create_dir(known.parent().unwrap()).unwrap();
        std::fs::write(home.join("id"), key(9).to_openssh(LineEnding::LF).unwrap().as_bytes()).unwrap();
        // Each connection reaches the machine that has the address at the time.
        let there = Arc::new(std::sync::Mutex::new(key(1)));
        let machine = there.clone();
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(1).build().unwrap();
        let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
        let port = listener.local_addr().unwrap().port();
        rt.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mut config = russh::server::Config::default();
                config.keys.push(machine.lock().unwrap().clone());
                tokio::spawn(async move {
                    let _ = russh::server::run_stream(Arc::new(config), stream, Machine).await;
                });
            }
        });
        let _road = test_roads::host_started(port, None);
        let user = LocalUserConfig::default();
        let named = |host: serde_json::Value| {
            let host: HostEntry = serde_json::from_value(host).unwrap();
            ArmadaConn::connect_until(&host, &user, &SignIn::default(), Instant::now() + CONNECT_WAIT).map(|conn| conn.host_identity())
        };
        let far = || named(serde_json::json!({ "id": "far", "label": "Build", "address": format!("dana@127.0.0.1:{port}"), "ssh_auth": { "kind": "key_file", "path": home.join("id") } }));
        let trust = |seed: u8| {
            let key = key(seed).public_key().to_openssh().unwrap();
            std::fs::write(&known, format!("[127.0.0.1]:{port} {key}\n")).unwrap();
            key
        };
        let first = trust(1);
        assert_eq!(far(), Ok(Some(first)));
        *there.lock().unwrap() = key(2);
        assert!(far().is_err(), "another machine was taken for the one that the person trusts");
        let second = trust(2);
        assert_eq!(far(), Ok(Some(second)));
        let here = |socket: &str| named(serde_json::json!({ "id": "here", "label": "Here", "address": "local", "socket_path": home.join(socket) })).unwrap();
        assert!(here("a.sock").is_some(), "Passwords would ask about every request of this computer's daemon");
        assert_ne!(here("a.sock"), here("b.sock"));
    }

    /// Under test the app takes no road out but to a test's own: a host that names no
    /// socket (the account's own daemon), a socket outside a test's folder, a call on a
    /// connection made to one, an SSH host the test didn't start, the desktop's SSH keys
    /// asked for a host, and a command on this computer for a host whose test gave no
    /// answers each panic before anything is reached, saying the road and the fault and
    /// nothing of where it led. A listener of the test's own stands behind each road, a
    /// socket spelled from outside its folder and a port on loopback, and nothing reaches
    /// it. A test that gave answers gets them, and nothing is run. (Without the guard a test
    /// window given a host dialled it as it opened, and one given `local` dialled the live
    /// daemon of the agent running the tests: found-9. A window connecting to a test's host
    /// on this computer asked the account's Token Manager how it stood, through `/bin/sh`,
    /// wherever `olo-pool` wasn't on PATH: heard-left-test.)
    #[test]
    fn a_test_reaches_nothing_but_its_own() {
        use std::os::unix::net::UnixListener;
        let dir = crate::test_dir::TestDir::new("roads-test");
        let unix = UnixListener::bind(dir.join("d.sock")).unwrap();
        unix.set_nonblocking(true).unwrap();
        // A later listener can get the same port. Bind it again here
        // instead of waiting for the kernel to pick it a second time.
        // Try a fresh pair if another test takes a port as we release it.
        let (tcp, udp) = (0..3)
            .find_map(|_| {
                let ssh = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                let addr = ssh.local_addr().unwrap();
                let quic = udp.local_addr().unwrap();
                let host = test_roads::host_started(addr.port(), Some(quic.port()));
                test_roads::host("127.0.0.1", addr.port(), "SSH");
                assert!(test_roads::quic(quic));
                drop((host, ssh, udp));
                Some((std::net::TcpListener::bind(addr).ok()?, std::net::UdpSocket::bind(quic).ok()?))
            })
            .expect("could not bind the test host's ports again");
        assert!(!test_roads::quic(udp.local_addr().unwrap()), "another listener inherited the test host's QUIC port");
        tcp.set_nonblocking(true).unwrap();
        let port = tcp.local_addr().unwrap().port();
        // (The test's own socket, by a path from outside its folder.)
        let outside = format!("/proc/self/root{}", dir.join("d.sock").display());
        let user = LocalUserConfig { handle: "sam".into(), email: String::new(), display_name: "Sam".into() };
        let host = |address: &str, socket_path: Option<String>| crate::config::HostEntry {
            id: "box".into(),
            label: "box".into(),
            address: address.into(),
            ssh_key_op_ref: None,
            ssh_auth: crate::config::SshAuth::Auto,
            socket_path,
            admin_address: None,
            setup_mode: None,
            ssh_keys: true,
            agents_sudo: Default::default(),
            agents_sudo_kept: false,
            containers_declined: false,
        };
        let refused = |road: &str, said: &[&str], go: &dyn Fn()| {
            let why = std::panic::catch_unwind(std::panic::AssertUnwindSafe(go)).expect_err(road);
            let why = why.downcast_ref::<String>().cloned().or_else(|| why.downcast_ref::<&str>().map(|s| (*s).to_owned())).unwrap_or_default();
            assert!(said.iter().all(|words| why.contains(words)), "{road}: {why}");
            let home = std::env::var("HOME").unwrap_or_default();
            for place in [outside.as_str(), &dir.display().to_string(), "127.0.0.1", &port.to_string(), "build-02.example.net", "/run/user", &home].into_iter().filter(|p| !p.is_empty()) {
                assert!(!why.contains(place), "{road} says where it led ({place}): {why}");
            }
        };
        refused("the account's daemon", &["named no socket", "ArmadaConn::connect"], &|| drop(ArmadaConn::connect(&host("local", None), &user)));
        refused("a socket outside a test's folder", &["outside a folder of its own", "ArmadaConn::connect"], &|| drop(ArmadaConn::connect(&host("local", Some(outside.clone())), &user)));
        let made = ArmadaConn::LocalUnix {
            sock_path: outside.clone().into(),
            user: UserIdentity { handle: "sam".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } },
            next_id: Default::default(),
            wait: ANSWER_WAIT,
        };
        refused("a call on a connection made to one", &["outside a folder of its own", "a call to the daemon"], &|| drop(made.call(Request::TreeList)));
        refused("an SSH host", &["a host it didn't start", "ArmadaConn::connect"], &|| drop(ArmadaConn::connect(&host(&format!("sam@127.0.0.1:{port}"), None), &user)));
        refused("SSH itself", &["a host it didn't start", "SSH"], &|| {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            drop(rt.block_on(connect_and_auth_ssh("sam", "127.0.0.1", port, &SshAuth::Auto, None)));
        });
        let answer = crate::keys_channel::desktop_answerer("box".into(), "sam@build-02.example.net".into(), None);
        refused("the desktop's SSH keys", &["the person's SSH keys"], &|| drop(answer("box/sam#1", &[11])));
        let mine = ArmadaConn::LocalUnix {
            sock_path: dir.join("d.sock"),
            user: UserIdentity { handle: "sam".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } },
            next_id: Default::default(),
            wait: ANSWER_WAIT,
        };
        refused("a command on this computer", &["a command on this computer", "transport.rs:"], &|| drop(mine.shell()));
        test_roads::shell_answers(&dir.join("d.sock"), |command| (true, format!("asked: {command}")));
        let ran = dir.join("ran");
        let said = shell_runtime().block_on(olo_pool_ui::remote::Reach::command(&mine.shell(), &format!("touch {}", ran.display()), None));
        assert_eq!(said, Ok((true, format!("asked: touch {}", ran.display()))), "a test's own answers weren't given");
        assert!(!ran.exists(), "a test's command was run on this computer");
        assert!(matches!(unix.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock), "a road reached the test's socket");
        assert!(matches!(tcp.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock), "a road reached the test's port");
    }

    #[test]
    fn parses_ssh_addresses_with_or_without_scheme_user_and_port() {
        assert_eq!(parse_ssh_address("sam@203.0.113.7"), ("sam".into(), "203.0.113.7".into(), 22));
        assert_eq!(parse_ssh_address("ssh://ubuntu@build.example:2222"), ("ubuntu".into(), "build.example".into(), 2222));
        assert_eq!(parse_ssh_address("ssh://sam@[2001:db8::1]:2200"), ("sam".into(), "2001:db8::1".into(), 2200));
        assert_eq!(default_host_label("ssh://sam@build.example:2222"), "build");
        assert_eq!(default_host_label("sam@203.0.113.7"), "203.0.113.7");
        assert_eq!(default_host_label("local"), "This Computer");
    }

    /// Nothing of the person is on a command line the app starts on a host, where every
    /// account there reads it (`ps`): neither their handle, email or name, their key's
    /// fingerprint, nor their keys channel's writer. The bridges of every mode, QUIC's and
    /// the SSH fallback's, are told them in their first line of input; the screens' relay,
    /// a job's log's and Token Manager's commands are given none of them. (Only a daemon older than
    /// `bridge` is started with the flags, as `person_on_command_line` says, in the
    /// sidebar.) Set Up's step that writes the person's key is builder-4's (9 S), and is
    /// left to it.
    #[test]
    fn nothing_of_the_person_is_on_a_command_line_the_app_starts_on_a_host() {
        use olo_armada_proto::bridge::BridgeHello;
        let person = UserIdentity {
            handle: "zoe-quill".into(),
            email: "zoe.quill@example.org".into(),
            display_name: "Zoe Quill".into(),
            auth_level: AuthLevel::VerifiedKey { fingerprint: "SHA256:zq0fpQ".into() },
        };
        let (fp, writer) = ("SHA256:zq0fpQ", "zq-writer-42");
        let theirs = ["zoe-quill", "zoe.quill", "Zoe", "Quill", "zq0fpQ", "zq-writer-42"];
        let mut commands = Vec::new();
        for mode in ["quic", "rpc", "push", "present", "keys", "files", "folders", "port"] {
            let (command, first) = bridge_start(mode, &person, Some(fp), (mode == "keys").then_some(writer), false);
            assert!(command.contains(&format!("bridge '{mode}'")), "{mode}: {command}");
            let hello = BridgeHello::read(&first).unwrap_or_else(|e| panic!("{mode}: {e}"));
            assert_eq!(
                (hello.handle.as_str(), hello.email.as_str(), hello.name.as_str(), hello.key_fp.as_deref(), hello.writer.as_deref()),
                ("zoe-quill", "zoe.quill@example.org", "Zoe Quill", Some(fp), (mode == "keys").then_some(writer)),
                "{mode}: not told it whole in its first line"
            );
            commands.push(command);
        }
        commands.push(crate::screens_host::relay_command("run-1", &["list"], true));
        commands.push(job_log_command());
        // (Token Manager's, as it runs them on the host: every command it asks.)
        #[derive(Clone, Default)]
        struct Recorded(Arc<std::sync::Mutex<Vec<String>>>);
        impl olo_pool_ui::remote::Reach for Recorded {
            fn command(&self, command: &str, _: Option<&[u8]>) -> impl std::future::Future<Output = Result<(bool, String), String>> + Send {
                self.0.lock().unwrap().push(command.to_owned());
                async { Ok((true, String::new())) }
            }
            fn follow(&self, command: &str, _: &mut (dyn FnMut(&[u8]) -> bool + Send)) -> impl std::future::Future<Output = olo_pool_ui::remote::Followed> + Send {
                self.0.lock().unwrap().push(command.to_owned());
                async { olo_pool_ui::remote::Followed::Ended }
            }
        }
        let pool = Recorded::default();
        shell_runtime().block_on(async {
            let _ = olo_pool_ui::remote::probe(&pool).await;
            let _ = olo_pool_ui::remote::ask(&pool, &olo_token_pool::host::Ask::Status).await;
            let _ = olo_pool_ui::remote::remove(&pool).await;
        });
        let asked = pool.0.lock().unwrap().clone();
        assert!(asked.len() >= 3, "the pool's commands weren't asked: {asked:?}");
        commands.extend(asked);
        for command in &commands {
            for word in theirs {
                assert!(!command.contains(word), "“{word}” is on a command line the app starts on a host: {command}");
            }
        }
    }

    // The previous daemon reads the header, and each previous bridge
    // rebuilds it from the fields it knows. None can send Ready.
    #[test]
    fn quick_answers_leave_the_terminal_on_an_old_connection() {
        use olo_armada_proto::{
            presence::{Place, PresenceSays, Presenting},
            quick,
        };
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Before {
            user: Option<UserIdentity>,
            wire: u32,
            ports: olo_armada_proto::ports::Support,
            draws: Vec<String>,
            replaces: Option<u64>,
            scoped_pty: bool,
            via: Option<olo_armada_proto::presence::PresenceVia>,
        }
        let dir = crate::test_dir::TestDir::new("older");
        let sock = dir.join("d.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let user = UserIdentity { handle: "sam".into(), email: String::new(), display_name: "Sam".into(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let conn = ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: ANSWER_WAIT };
        let (write, read) = conn.open_presence(Some(9), quick::VERSION, None).unwrap();
        let (mut daemon, _) = listener.accept().unwrap();
        daemon.set_read_timeout(Some(Duration::from_secs(75))).unwrap();
        read.set_read_timeout(Some(Duration::from_secs(75))).unwrap();
        let mut reader = BufReader::new(read);
        let mut lines = BufReader::new(daemon.try_clone().unwrap()).lines();
        let first = lines.next().unwrap().unwrap();
        let header = first.strip_prefix("PRESENT ").unwrap();
        assert_eq!(serde_json::from_str::<Presenting>(header).unwrap().quick, quick::VERSION);
        let old: Before = serde_json::from_str(header).unwrap();
        assert_eq!(old.replaces, Some(9));
        assert!(old.scoped_pty);
        let rebuilt: Presenting = serde_json::from_value(serde_json::to_value(old).unwrap()).unwrap();
        assert_eq!(rebuilt.quick, 0);
        assert!(rebuilt.scoped_pty);
        writeln!(daemon, "{}", serde_json::to_string(&ServerPush::Present { conn: 10 }).unwrap()).unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(matches!(serde_json::from_str(&line), Ok(ServerPush::Present { conn: 10 })));
        let (out, rx) = PresenceOut::heard();
        out.visit(rebuilt.quick, Place::default(), 1, None);
        drop(out);
        say_places(write, &rx);
        assert!(matches!(serde_json::from_str(&lines.next().unwrap().unwrap()), Ok(PresenceSays::Place { .. })));
    }

    #[test]
    fn oversized_places_keep_the_presence_channel_and_visit_order() {
        use olo_armada_proto::presence::{Place, PlaceTab, PresenceSays, SAYS_LINE_MOST};
        let (out, rx) = PresenceOut::heard();
        let (writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
        reader.set_read_timeout(Some(Duration::from_secs(75))).unwrap();
        let here = Place { tree_id: Some("𐐀".repeat(40)), agent: Some("ana".into()), tab: Some(PlaceTab::Agent), ..Default::default() };
        let long = Place { tree_id: Some("site".repeat(SAYS_LINE_MOST)), ..here.clone() };
        let showing = olo_armada_proto::quick::Showing { view_seq: 4, question_id: "one".into(), pty_id: "term".into() };
        out.say(long.clone());
        out.visit(1, long, 1, Some(showing.clone()));
        out.visit(1, here.clone(), 2, Some(olo_armada_proto::quick::Showing { question_id: "\\".repeat(SAYS_LINE_MOST / 2), ..showing.clone() }));
        out.visit(1, here.clone(), 3, Some(showing.clone()));
        drop(out);
        say_places(writer, &rx);
        let lines: Vec<_> = BufReader::new(reader)
            .lines()
            .map(|line| {
                let line = line.unwrap();
                assert!(line.len() < SAYS_LINE_MOST, "the daemon closes the channel at {} bytes including the newline", line.len() + 1);
                serde_json::from_str::<PresenceSays>(&line).unwrap()
            })
            .collect();
        assert_eq!(
            lines,
            [
                PresenceSays::Place { place: Place::default() },
                PresenceSays::Viewing { place: Place::default(), visit: 1, showing: None },
                PresenceSays::Viewing { place: here.clone(), visit: 2, showing: None },
                PresenceSays::Viewing { place: here, visit: 3, showing: Some(showing) },
            ]
        );
    }

    #[test]
    fn quick_answers_keep_visits_in_order_when_typing_is_coalesced() {
        use olo_armada_proto::presence::{Place, PlaceTab, PresenceSays, TypingInto};
        let (out, rx) = PresenceOut::heard();
        let (writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
        reader.set_read_timeout(Some(Duration::from_secs(75))).unwrap();
        let here = Place { tree_id: Some("site".into()), agent: Some("ana".into()), tab: Some(PlaceTab::Agent), ..Default::default() };
        let showing = olo_armada_proto::quick::Showing { view_seq: 4, question_id: "one".into(), pty_id: "term".into() };
        for version in [0, 2] {
            out.visit(version, here.clone(), 1, Some(showing.clone()));
            assert!(matches!(rx.try_recv(), Ok(PresenceSays::Place { .. })));
        }
        out.visit(1, here.clone(), 1, Some(showing.clone()));
        out.say(Place { typing: Some(TypingInto::Bar), ..here.clone() });
        out.say(here.clone());
        out.visit(1, here.clone(), 2, None);
        out.visit(1, here, 3, Some(showing));
        drop(out);
        say_places(writer, &rx);
        let visits: Vec<_> = BufReader::new(reader)
            .lines()
            .map(|line| serde_json::from_str::<PresenceSays>(&line.unwrap()).unwrap())
            .filter_map(|line| match line {
                PresenceSays::Viewing { visit, showing, .. } => Some((visit, showing.is_some())),
                _ => None,
            })
            .collect();
        assert_eq!(visits, [(1, true), (2, false), (3, true)]);
    }

    /// The app speaks to each daemon in what it knows: to one with a presence channel,
    /// that channel, saying which of its own it replaces and then where it is; to an older
    /// one, its push stream (which reads "PRESENT" as no request at all: the app heard
    /// nothing from it again). Either way the host's pushes reach the app, and its end is
    /// told when the host closes it.
    #[test]
    fn the_app_hears_an_older_daemon_and_a_newer_one() {
        use olo_armada_proto::presence::{Place, PresenceSays, Presenting};
        let dir = crate::test_dir::TestDir::new("presence-test");
        let sock = dir.join("d.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let user = UserIdentity { handle: "jo".into(), email: String::new(), display_name: "Jo".into(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let conn = ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: ANSWER_WAIT };
        for presence in [false, true] {
            let (tx, rx) = std::sync::mpsc::channel();
            let ended = tx.clone();
            // (`_stream`: an older daemon's, held till the end, as a window's hearing holds it.)
            let (out, _stream) = conn.listen(
                presence,
                Some(7),
                move |push| {
                    let _ = tx.send(Some(push));
                },
                move || {
                    let _ = ended.send(None);
                },
            );
            let (mut daemon, _) = listener.accept().unwrap();
            daemon.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut said = BufReader::new(daemon.try_clone().unwrap());
            let mut first = String::new();
            said.read_line(&mut first).unwrap();
            if presence {
                let header: Presenting = serde_json::from_str(first.strip_prefix("PRESENT ").expect("a presence channel")).unwrap();
                assert_eq!((header.user.map(|u| u.handle), header.replaces), (Some("jo".into()), Some(7)));
                let here = Place { tree_id: Some("site".into()), ..Default::default() };
                out.as_ref().expect("where the app is said").say(here.clone());
                let mut line = String::new();
                said.read_line(&mut line).unwrap();
                assert_eq!(serde_json::from_str::<PresenceSays>(&line).unwrap(), PresenceSays::Place { place: here });
            } else {
                assert_eq!(first, "SUBSCRIBE_PUSH\n", "an older daemon asked for what it hasn't");
                assert!(out.is_none());
            }
            let push = serde_json::to_string(&ServerPush::PresenceUpdated(Vec::new())).unwrap();
            daemon.write_all(format!("{push}\n").as_bytes()).unwrap();
            assert!(matches!(rx.recv_timeout(Duration::from_secs(5)), Ok(Some(ServerPush::PresenceUpdated(_)))), "a push lost");
            drop(said);
            daemon.shutdown(std::net::Shutdown::Both).unwrap();
            assert!(matches!(rx.recv_timeout(Duration::from_secs(5)), Ok(None)), "its end untold");
        }
    }

    /// An older daemon's push stream, let go with the window's hearing (the window chose
    /// another host, or connected again), ends on the host, which reads its end: so does
    /// the app's thread reading it, from the same socket. (Read on for as long as the host
    /// sent, each push parsed and thrown away, by a window that had left that host.)
    #[test]
    fn a_push_stream_let_go_ends_on_the_host() {
        let dir = crate::test_dir::TestDir::new("push-let-go-test");
        let sock = dir.join("d.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let user = UserIdentity { handle: "jo".into(), email: String::new(), display_name: "Jo".into(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let conn = ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: ANSWER_WAIT };
        let hearing = conn.hear_until(false, None, ANSWER_WAIT, &SignIn::default()).unwrap();
        let (daemon, _) = listener.accept().unwrap();
        daemon.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut said = BufReader::new(daemon);
        let mut first = String::new();
        said.read_line(&mut first).unwrap();
        assert_eq!(first, "SUBSCRIBE_PUSH\n");
        drop(hearing);
        let mut more = String::new();
        let read = said.read_line(&mut more).map_err(|e| e.kind());
        assert_eq!(read, Ok(0), "an older daemon's push stream let go wasn't ended: {more:?}");
    }

    #[test]
    fn a_command_too_large_after_quoting_opens_no_ssh_channel() {
        let host = test_rpc::MockRpcController::new();
        let conn = test_rpc::ssh_conn(host.clone());
        let ArmadaConn::RemoteSshStdio { rt, ssh, .. } = &*conn else { unreachable!() };
        let command = "x".repeat(LINE_MOST);
        assert!(rt.block_on(ssh_exec(ssh, "A command", &command, LinePath::Account, None, Duration::from_secs(5), |_| {})).is_err());
        assert!(host.sessions.lock().unwrap().is_empty(), "the host received a channel for a command the app refused");
    }

    /// Carrying a line to a host ([`by_sh`]) changes which shell reads it, and nothing else
    /// (ARMADA-HOST-9 S-3): what it is given arrives byte for byte; what it writes and its exit
    /// are its own (an older daemon is known by "exit 2 and nothing written"); the app's roads
    /// keep the account's PATH, where Set Up's alone put the system's folders first; Token
    /// Manager's `sh -c '…'` lines give their `sh` the very words, and write the very same, as
    /// they do uncarried; and a line too long for a shell is refused by the road's name, its
    /// words (a person's name, on an older daemon's bridge's) never said. found-1's two ways
    /// through it hold carried: a bridge's hello, on its input, reaches the daemon unchanged
    /// (`nothing_of_the_person_is_on_a_command_line_the_app_starts_on_a_host`), and an older
    /// daemon's refusal of `bridge` is still exactly that, and nothing else is
    /// (`only_an_older_daemons_refusal_takes_the_flags`). `/bin/sh` stands in here for the
    /// account's shell (the machine test has fish and tcsh), its PATH the test's folder alone:
    /// a `sh` that says what it was given, the pool's program as a fake, and this computer's
    /// `cat` and `base64`, which change nothing.
    #[test]
    fn a_line_carried_to_a_host_is_the_lines_own() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};
        use std::os::unix::fs::PermissionsExt as _;
        let dir = crate::test_dir::TestDir::new("carried");
        let (bin, home) = (dir.join("bin"), dir.join("home"));
        let pool = home.join(".local/share/olo/pool");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&pool).unwrap();
        for program in ["cat", "base64"] {
            std::os::unix::fs::symlink(format!("/usr/bin/{program}"), bin.join(program)).unwrap();
        }
        let fake = |at: std::path::PathBuf, body: &str| {
            std::fs::write(&at, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        fake(bin.join("sh"), "for a in \"$@\"; do printf '<%s>\\n' \"$a\"; done\nexec /bin/sh \"$@\"");
        fake(pool.join("olo-pool-host"), "printf '[%s]' \"$@\"; echo; cat; echo");
        let path = bin.display().to_string();
        let run = |line: &str, input: &[u8]| -> (Option<i32>, Vec<u8>, Vec<u8>) {
            let mut child = Command::new("/bin/sh")
                .arg("-c")
                .arg(line)
                .env_clear()
                .env("PATH", &path)
                .env("HOME", &home)
                .env("XDG_RUNTIME_DIR", dir.join("run"))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            let input = input.to_vec();
            // (A program that ends without reading what it is given, as an older daemon's
            // refusal does, closes its input: a write then is a broken pipe, and whether the
            // write or its end comes first is the scheduler's. What it read is judged by its
            // output and exit below, so a broken pipe is that and passes; any other error
            // fails.)
            let fed = std::thread::spawn(move || match stdin.write_all(&input) {
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
                fed => fed,
            });
            let out = child.wait_with_output().unwrap();
            fed.join().unwrap().unwrap();
            (out.status.code(), out.stdout, out.stderr)
        };
        let through = |line: &str, path: LinePath, input: &[u8]| run(&by_sh(line, path), input);

        let every_byte: Vec<u8> = (0..1000).flat_map(|_| 0..=255u8).collect();
        assert_eq!(through("cat", LinePath::Account, &every_byte), (Some(0), every_byte.clone(), Vec::new()), "what a carried line is given isn't what it reads");
        for line in ["printf 'out\\n'; printf 'err\\n' >&2; exit 3", "exit 2"] {
            assert_eq!(through(line, LinePath::Account, b""), run(line, b""), "carried, {line:?} writes or ends otherwise");
        }
        assert_eq!(through("exit 2", LinePath::Account, b""), (Some(2), Vec::new(), Vec::new()));
        let path_of = |path: LinePath| String::from_utf8(through("printf %s \"$PATH\"", path, b"").1).unwrap();
        assert_eq!(path_of(LinePath::Account), path, "an app's road changed the account's PATH");
        assert_eq!(path_of(LinePath::SystemFirst), format!("{SYSTEM_PATH}:{path}"), "Set Up's road doesn't put the system's folders first");

        #[derive(Clone, Default)]
        struct Given(Arc<std::sync::Mutex<Vec<String>>>);
        impl olo_pool_ui::remote::Reach for Given {
            async fn command(&self, command: &str, _input: Option<&[u8]>) -> Result<(bool, String), String> {
                self.0.lock().unwrap().push(command.to_owned());
                Ok((true, String::new()))
            }
            async fn follow(&self, command: &str, _chunk: &mut (dyn FnMut(&[u8]) -> bool + Send)) -> olo_pool_ui::remote::Followed {
                self.0.lock().unwrap().push(command.to_owned());
                olo_pool_ui::remote::Followed::NotBegun
            }
        }
        let given = Given::default();
        let _ = shell_runtime().block_on(olo_pool_ui::remote::probe(&given));
        let _ = shell_runtime().block_on(olo_pool_ui::remote::remove(&given));
        let lines = given.0.lock().unwrap().clone();
        assert!(lines.len() == 2 && lines.iter().all(|line| line.starts_with("sh -c '")), "the pool's lines: {lines:?}");
        for line in &lines {
            let plain = run(line, b"");
            assert!(String::from_utf8_lossy(&plain.1).starts_with("<-c>\n<"), "the pool's {line:?} reached no sh: {plain:?}");
            assert_eq!(through(line, LinePath::Account, b""), plain, "the pool's {line:?} reads otherwise carried");
        }

        // (found-1's bridge, on the account's own daemon of the test's: a hello arrives whole,
        // and it is started with the person's words on its input alone; a daemon older than
        // `bridge` is known by its refusal carried as plain, its own bridge's refusal not.)
        let person = UserIdentity {
            handle: "dana".into(),
            email: "dana@example.org".into(),
            display_name: "Dana Made-Up".into(),
            auth_level: AuthLevel::VerifiedKey { fingerprint: "SHA256:dmu0fp".into() },
        };
        let (bridge, hello) = bridge_start("rpc", &person, Some("SHA256:dmu0fp"), None, false);
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        let daemon = home.join(".local/bin/olo-armadad");
        fake(daemon.clone(), "printf '%s|' \"$@\" > \"$HOME/args\"; cat");
        assert_eq!(through(&bridge, LinePath::Account, &hello), (Some(0), hello.clone(), Vec::new()), "the hello isn't what the bridge reads");
        assert_eq!(std::fs::read_to_string(home.join("args")).unwrap(), "bridge|rpc|");
        let older = "error: unknown command `bridge` (run `oa --help`)\n";
        for (refusal, is_older) in [(older, true), ("olo-armadad bridge: its input ended before a hello line: nothing served\n", false)] {
            fake(daemon.clone(), &format!("printf '%s' '{refusal}' >&2; exit 2"));
            let (code, out, err) = through(&bridge, LinePath::Account, &hello);
            assert_eq!((code, out.as_slice(), err.as_slice()), (Some(2), &b""[..], refusal.as_bytes()), "carried, the refusal reads otherwise");
            assert_eq!(olo_armada_proto::bridge::refused_by_older(code.map(|c| c as u32), &String::from_utf8_lossy(&out), &String::from_utf8_lossy(&err)), is_older, "{refusal}");
            assert_eq!(run(&bridge, &hello), (code, out, err), "plain, the refusal reads otherwise");
        }

        let name = "Dana Made-Up";
        let long = format!("exec olo-armadad stdio-bridge --name '{name}' --pad '{}'", "x".repeat(LINE_MOST));
        let refused = carried("Asking the host's daemon", &long, LinePath::Account).unwrap_err();
        assert!(refused.starts_with("Asking the host's daemon: ") && refused.contains("so nothing was run") && !refused.contains(name), "{refused}");
        assert!(carried("Asking the host's daemon", &"x".repeat(LINE_MOST / 2), LinePath::Account).is_ok());
    }

    /// Adaptive SSH window ([`next_window`]): shrinks to `WINDOW_LEAST` on a slow link so a
    /// flood never buffers seconds of traffic behind interactive typing, settles near
    /// `rate * max(250 ms, 3 * rtt)` on mid-speed links, and ramps up to `WINDOW_MOST` on fast links.
    #[test]
    fn next_window_adapts_to_link_rate_and_round_trip() {
        let settled = |rate: f64, trip: Duration| {
            let mut window = WINDOW_FAR;
            for _ in 0..8 {
                window = next_window(window, rate, trip);
            }
            window
        };
        assert_eq!(settled(30_000.0, Duration::from_millis(100)), WINDOW_LEAST);
        assert_eq!(settled(300_000.0, Duration::from_millis(100)), 90_000);
        assert_eq!(settled(10_000_000.0, Duration::from_millis(100)), WINDOW_MOST);
        assert_eq!(settled(20_000.0, Duration::from_millis(600)), 36_000);
    }

    /// A trust answer is taken for known_hosts as it is when the answer comes, not as it was
    /// when the host was refused: the key is appended only where it is still unknown. A file
    /// that can't be read is said, and nothing is written. (Fault: the key was appended
    /// whatever the file had come to say, also beside another key for the host, beside a
    /// line that revokes it, and a second time.)
    #[test]
    fn a_trust_answer_is_checked_against_known_hosts_as_it_is_now() {
        use russh::keys::{known_hosts::check_known_hosts_path, parse_public_key_base64};
        const ASKED: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
        const OTHER: &str = "AAAAC3NzaC1lZDI1NTE5AAAAILIG2T/B0l0gaqj3puu510tu9N1OkQ4znY3LYuEm5zCF";
        let dir = crate::test_dir::TestDir::new("trust-answer");
        let asked = parse_public_key_base64(ASKED).unwrap();
        let key = HostKey { host: "example.com".into(), port: 22, kind: "ED25519".into(), fingerprint: String::new(), openssh: format!("ssh-ed25519 {ASKED}") };
        // (What the file came to hold while the question stood, and after the answer:
        // whether the answer was taken, whether the file changed, and what it says of the
        // key.)
        let cases = [
            ("another key for the host", Some(format!("example.com ssh-ed25519 {OTHER}\n")), (true, false, None)),
            ("the key revoked", Some(format!("@revoked example.com ssh-ed25519 {ASKED}\n")), (true, false, None)),
            ("the key itself", Some(format!("example.com ssh-ed25519 {ASKED}\n")), (true, false, Some(true))),
            ("another host's key", Some(format!("other.example ssh-ed25519 {OTHER}\n")), (true, true, Some(true))),
            ("no file", None, (true, true, Some(true))),
        ];
        let mut wrong = Vec::new();
        for (n, (what, records, expected)) in cases.into_iter().enumerate() {
            let path = dir.join(format!("known-hosts-{n}"));
            if let Some(records) = &records {
                std::fs::write(&path, records).unwrap();
            }
            let taken = key.trust_in(&path).is_ok();
            let now = std::fs::read_to_string(&path).ok();
            let got = (taken, now != records, check_known_hosts_path("example.com", 22, &asked, &path).ok());
            if got != expected {
                wrong.push(format!("{what}: {got:?}, not {expected:?}"));
            }
        }
        let folder = dir.join("a-folder");
        std::fs::create_dir(&folder).unwrap();
        if key.trust_in(&folder).is_ok() || std::fs::read_dir(&folder).unwrap().next().is_some() {
            wrong.push("a folder where the file is: taken, or written in".to_owned());
        }
        assert_eq!(wrong, Vec::<String>::new());
    }

    /// `ssh-keyscan` writes a host's `ssh-mldsa44-ed25519` key beside its others. The host must
    /// still be recognised by a key we can read, and refused when that key changed. A damaged
    /// key of a type we read is still an error, whichever field is damaged, and so is a
    /// damaged key whose line names another type than its bytes do.
    #[test]
    fn a_key_type_we_cannot_read_does_not_hide_the_hosts_other_keys() {
        use russh::keys::{Error, known_hosts::check_known_hosts_path, parse_public_key_base64};
        const KNOWN: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
        const OTHER: &str = "AAAAC3NzaC1lZDI1NTE5AAAAILIG2T/B0l0gaqj3puu510tu9N1OkQ4znY3LYuEm5zCF";
        // An ECDSA P-256 key with its curve's name damaged: `nistp257`, `nistp384`, the key's
        // own type `ecdsa-sha2-nistp256`, and `ssh-mldsa44-ed25519`, the last on a line that
        // names that type.
        const CURVE_NAME: &str = "AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTcAAABBBMZa/NKqmBUWAkaxju2ZOHQ/J1gMSzY0o92l5BAVWK87vP9NY5dwf/ETJskOXYFXySYshQ9OzXpp2t9c/ufzL1c=";
        const OTHER_CURVE: &str = "AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAzODQAAABBBMZa/NKqmBUWAkaxju2ZOHQ/J1gMSzY0o92l5BAVWK87vP9NY5dwf/ETJskOXYFXySYshQ9OzXpp2t9c/ufzL1c=";
        const ITS_TYPE: &str = "AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAATZWNkc2Etc2hhMi1uaXN0cDI1NgAAAEEExlr80qqYFRYCRrGO7Zk4dD8nWAxLNjSj3aXkEBVYrzu8/01jl3B/8RMmyQ5dgVfJJiyFD07Nemna31z+5/MvVw==";
        const A_TYPE_WE_CANNOT_READ: &str = "AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAATc3NoLW1sZHNhNDQtZWQyNTUxOQAAAEEExlr80qqYFRYCRrGO7Zk4dD8nWAxLNjSj3aXkEBVYrzu8/01jl3B/8RMmyQ5dgVfJJiyFD07Nemna31z+5/MvVw==";
        let dir = crate::test_dir::TestDir::new("known-hosts");
        let path = dir.join("known_hosts");
        std::fs::write(
            &path,
            format!(
                "# a comment\n\
                 example.com ssh-mldsa44-ed25519 AAAAE3NzaC1tbGRzYTQ0LWVkMjU1MTkAAAAQAAAAAAAAAAAAAAAAAAAAAA==\n\
                 example.com ssh-ed25519 {KNOWN}\n\
                 damaged.example ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD\n\
                 curve.example ecdsa-sha2-nistp256 {CURVE_NAME}\n\
                 other-curve.example ecdsa-sha2-nistp256 {OTHER_CURVE}\n\
                 repeated.example ecdsa-sha2-nistp256 {ITS_TYPE}\n\
                 column.example ssh-mldsa44-ed25519 {A_TYPE_WE_CANNOT_READ}\n"
            ),
        )
        .unwrap();
        let known = parse_public_key_base64(KNOWN).unwrap();
        let other = parse_public_key_base64(OTHER).unwrap();

        assert!(check_known_hosts_path("example.com", 22, &known, &path).unwrap());
        assert!(matches!(check_known_hosts_path("example.com", 22, &other, &path), Err(Error::KeyChanged { line: 3 })));
        for damaged in ["damaged.example", "curve.example", "other-curve.example", "repeated.example", "column.example"] {
            assert!(check_known_hosts_path(damaged, 22, &known, &path).is_err(), "{damaged}'s damaged key was skipped");
        }
    }
}

/// In-process RPC test servers across all three transports (local Unix socket, in-process
/// `russh::server` SSH, and in-process `quinn` CNSA 2.0 QUIC) with deterministic count-based
/// pipelining, mid-stream break, and blackhole controls. Never uses `/usr/bin/sshd` or `~/.ssh`.
#[cfg(test)]
pub(crate) mod test_rpc {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::AtomicUsize;

    #[derive(Clone, Debug)]
    pub(crate) struct ReceivedReq {
        pub(crate) stream_no: usize,
        pub(crate) seq: u64,
        pub(crate) bytes: Vec<u8>,
    }

    /// A session channel the app opened on the SSH host, in the order they were opened.
    #[derive(Clone)]
    pub(crate) struct MockSession {
        pub(crate) handle: russh::server::Handle,
        pub(crate) id: russh::ChannelId,
        /// Whether the host has seen it closed.
        pub(crate) closed: bool,
        pub(crate) killed_before_close: bool,
    }

    #[derive(Default)]
    pub(crate) struct MockRpcController {
        pub(crate) streams_opened: AtomicUsize,
        pub(crate) envelopes: AtomicUsize,
        pub(crate) routes: std::sync::Mutex<Vec<usize>>,
        pub(crate) hold_open: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        pub(crate) serve_attach: AtomicBool,
        pub(crate) preview: std::sync::Mutex<std::collections::VecDeque<Vec<u8>>>,
        stdout: std::sync::Mutex<Option<Vec<Vec<u8>>>>,
        pub(crate) requests: std::sync::Mutex<Vec<ReceivedReq>>,
        pub(crate) pty_written: std::sync::Mutex<Vec<u8>>,
        seen_seqs: std::sync::Mutex<HashSet<(String, u64)>>,
        hold_replies: AtomicBool,
        break_after_answers: AtomicUsize,
        blackhole_after_answers: AtomicUsize,
        refuse_sessions: std::sync::Mutex<Option<russh::ChannelOpenFailure>>,
        keep_commands_open: AtomicBool,
        pub(crate) channels_closed: AtomicUsize,
        pub(crate) channel_eofs: AtomicUsize,
        starve_windows: AtomicBool,
        ssh_received: AtomicUsize,
        upload_delay: std::sync::OnceLock<Duration>,
        /// What an SSH command says, and the status it then ends with, at the first of its
        /// input: it reads no more.
        ends_early: std::sync::Mutex<Option<(&'static str, Option<u32>)>>,
        pub(crate) sessions: std::sync::Mutex<Vec<MockSession>>,
        refusal: std::sync::Mutex<Option<&'static str>>,
        changed_mu: std::sync::Mutex<()>,
        changed_cv: std::sync::Condvar,
        release_notify: tokio::sync::Notify,
    }

    impl MockRpcController {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        pub(crate) fn set_hold_replies(&self, hold: bool) {
            self.hold_replies.store(hold, Ordering::SeqCst);
            if !hold {
                self.release_notify.notify_waiters();
                let _g = self.changed_mu.lock().unwrap_or_else(|e| e.into_inner());
                self.changed_cv.notify_all();
            }
        }

        pub(crate) fn set_break_after_answers(&self, k: usize) {
            self.break_after_answers.store(k, Ordering::SeqCst);
        }

        pub(crate) fn set_blackhole_after_answers(&self, k: usize) {
            self.blackhole_after_answers.store(k, Ordering::SeqCst);
        }

        /// The SSH host refuses each new session with `reason`, as one at its limit of
        /// sessions does.
        pub(crate) fn set_refuse_sessions(&self, reason: Option<russh::ChannelOpenFailure>) {
            *self.refuse_sessions.lock().unwrap() = reason;
        }

        /// A command on the SSH host stays open after its reply, as a bridge slow to end does.
        pub(crate) fn set_keep_commands_open(&self, keep: bool) {
            self.keep_commands_open.store(keep, Ordering::SeqCst);
        }

        pub(crate) fn set_stdout(&self, chunks: Vec<Vec<u8>>) {
            *self.stdout.lock().unwrap() = Some(chunks);
        }

        /// The SSH host gives a channel window once more and then never again, as one
        /// that has stopped reading does.
        pub(crate) fn set_starve_windows(&self, starve: bool) {
            self.starve_windows.store(starve, Ordering::SeqCst);
        }

        /// The SSH host sends `times` messages of a byte each on the `n`th session channel
        /// the app opened.
        pub(crate) fn say_on_session(&self, n: usize, times: usize) {
            let (handle, id) = {
                let sessions = self.sessions.lock().unwrap();
                (sessions[n].handle.clone(), sessions[n].id)
            };
            tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
                for _ in 0..times {
                    handle.data(id, vec![b'.']).await.unwrap();
                }
            });
        }

        /// The SSH host closes, from its side, the `n`th session channel the app opened.
        pub(crate) fn close_session(&self, n: usize) {
            let (handle, id) = {
                let sessions = self.sessions.lock().unwrap();
                (sessions[n].handle.clone(), sessions[n].id)
            };
            tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(handle.close(id)).unwrap();
        }

        /// Every request is refused with `code`.
        pub(crate) fn set_refusal(&self, code: Option<&'static str>) {
            *self.refusal.lock().unwrap() = code;
        }

        pub(crate) fn record_envelope(&self, stream_no: usize, env: RpcEnvelope) -> RpcReply {
            self.routes.lock().unwrap().push(stream_no);
            {
                let _g = self.changed_mu.lock().unwrap();
                self.envelopes.fetch_add(1, Ordering::SeqCst);
                self.changed_cv.notify_all();
            }
            if self.serve_attach.load(Ordering::SeqCst) && matches!(env.request, Request::PtyAttach { .. } | Request::PtyAttachPacked { .. }) {
                return RpcReply::ok(env.id, ResponseData::PtyAttached {
                    pty_id: "run".into(), seq: Some(7), cols: 80, rows: 24, ended: false, snapshot: b"ready".to_vec(),
                });
            }
            if let Request::PtyInput { bytes, writer, seq, .. } = env.request {
                self.requests.lock().unwrap_or_else(|e| e.into_inner()).push(ReceivedReq { stream_no, seq, bytes: bytes.clone() });
                let key = (writer.unwrap_or_default(), seq);
                let first_time = seq == 0 || self.seen_seqs.lock().unwrap_or_else(|e| e.into_inner()).insert(key);
                if first_time {
                    self.pty_written.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(&bytes);
                }
                let _g = self.changed_mu.lock().unwrap_or_else(|e| e.into_inner());
                self.changed_cv.notify_all();
            }
            match *self.refusal.lock().unwrap() {
                Some(code) => RpcReply::err(env.id, code, "refused by the test host"),
                None => RpcReply::ok(env.id, ResponseData::Ok),
            }
        }

        pub(crate) fn wait_until(&self, what: &str, timeout: Duration, pred: impl Fn(&Self) -> bool) {
            let deadline = std::time::Instant::now() + timeout;
            let mut g = self.changed_mu.lock().unwrap_or_else(|e| e.into_inner());
            while !pred(self) {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!left.is_zero(), "timed out waiting for {what}; streams={}, reqs={:?}", self.streams_opened.load(Ordering::SeqCst), self.requests.lock().unwrap());
                g = self.changed_cv.wait_timeout(g, left.min(Duration::from_millis(50))).unwrap_or_else(|e| e.into_inner()).0;
            }
        }

        pub(crate) fn bytes_on_stream(&self, stream_no: usize) -> Vec<u8> {
            self.requests.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|r| r.stream_no == stream_no).flat_map(|r| r.bytes.iter().copied()).collect()
        }

        pub(crate) fn seqs_on_stream(&self, stream_no: usize) -> Vec<u64> {
            self.requests.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|r| r.stream_no == stream_no).map(|r| r.seq).collect()
        }

        pub(crate) fn pty_bytes(&self) -> Vec<u8> {
            self.pty_written.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }

        fn wait_released_blocking(&self) {
            let mut g = self.changed_mu.lock().unwrap_or_else(|e| e.into_inner());
            while self.hold_replies.load(Ordering::SeqCst) {
                g = self.changed_cv.wait_timeout(g, Duration::from_millis(20)).unwrap_or_else(|e| e.into_inner()).0;
            }
        }

        async fn wait_released_async(&self) {
            while self.hold_replies.load(Ordering::SeqCst) {
                let notified = self.release_notify.notified();
                if !self.hold_replies.load(Ordering::SeqCst) {
                    break;
                }
                let _ = tokio::time::timeout(Duration::from_millis(20), notified).await;
            }
        }
    }

    fn dana_user() -> UserIdentity {
        UserIdentity { handle: "dana".into(), email: "dana@example.org".into(), display_name: "Dana".into(), auth_level: AuthLevel::LocalPeer { uid: 0 } }
    }

    /// Starts an in-process local Unix socket mock RPC daemon driven by `ctrl`.
    pub(crate) fn local_conn(dir: &crate::test_dir::TestDir, ctrl: Arc<MockRpcController>) -> Arc<ArmadaConn> {
        let sock = dir.join("mock-rpc.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let ctrl_accept = ctrl.clone();
        std::thread::spawn(move || {
            for incoming in listener.incoming() {
                let Ok(stream) = incoming else { break };
                let stream_no = ctrl_accept.streams_opened.fetch_add(1, Ordering::SeqCst) + 1;
                let ctrl = ctrl_accept.clone();
                std::thread::spawn(move || {
                    let Ok(mut out) = stream.try_clone() else { return };
                    let Ok(shut) = stream.try_clone() else { return };
                    let (rep_tx, rep_rx) = std::sync::mpsc::channel::<RpcReply>();
                    let ctrl_rep = ctrl.clone();
                    std::thread::spawn(move || {
                        let mut sent = 0usize;
                        while let Ok(reply) = rep_rx.recv() {
                            ctrl_rep.wait_released_blocking();
                            let brk = ctrl_rep.break_after_answers.load(Ordering::SeqCst);
                            if stream_no == 1 && brk > 0 && sent >= brk {
                                let _ = shut.shutdown(std::net::Shutdown::Both);
                                break;
                            }
                            let bh = ctrl_rep.blackhole_after_answers.load(Ordering::SeqCst);
                            if stream_no == 1 && bh > 0 && sent >= bh {
                                // Drop reply without closing socket so the client's RTT overdue rule triggers.
                                continue;
                            }
                            let line = serde_json::to_string(&reply).unwrap();
                            if out.write_all(format!("{line}\n").as_bytes()).is_err() || out.flush().is_err() {
                                break;
                            }
                            sent += 1;
                        }
                    });
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let trimmed = line.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                if let Ok(env) = serde_json::from_str::<RpcEnvelope>(trimmed) {
                                    let reply = ctrl.record_envelope(stream_no, env);
                                    if rep_tx.send(reply).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                });
            }
        });
        Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user: dana_user(), next_id: Arc::default(), wait: ANSWER_WAIT })
    }

    /// A host that closes a command's channel with no exit status (its shell killed, or the
    /// connection going) was read as one whose command went well: Set Up called a step done
    /// that wasn't, and planned from half a look. A bridge's answer is its line, and stands.
    #[test]
    fn a_command_that_ends_without_an_exit_status_did_not_go_well_for_set_up() {
        let ctrl = MockRpcController::new();
        let conn = ssh_conn(ctrl.clone());
        let ArmadaConn::RemoteSshStdio { rt, ssh, .. } = &*conn else { unreachable!() };
        let half = || *ctrl.stdout.lock().unwrap() = Some(vec![b"OS=Linux\n".to_vec()]);
        half();
        let got = rt.block_on(ssh_exec_to_end(ssh, "This step", "look", LinePath::SystemFirst, None, SSH_ANSWER_WAIT, |_| {}));
        assert_eq!(got.map(|o| o.stdout), Err("the command on the host was cut off before it finished".to_owned()));
        half();
        let got = rt.block_on(ssh_exec(ssh, "Reading the reply", "bridge", LinePath::Account, None, SSH_ANSWER_WAIT, |_| {})).unwrap();
        assert_eq!((got.exit_code, got.stdout.as_str()), (0, "OS=Linux\n"));
    }

    #[test]
    fn ssh_keeps_a_split_character_and_the_last_unterminated_line() {
        let ctrl = MockRpcController::new();
        let out = "  {\"name\":\"René\"}\r\n\nnext\nlast";
        let split = out.find('é').unwrap() + 1;
        *ctrl.stdout.lock().unwrap() = Some(vec![out.as_bytes()[..split].to_vec(), out.as_bytes()[split..].to_vec()]);
        let conn = ssh_conn(ctrl);
        let ArmadaConn::RemoteSshStdio { rt, ssh, .. } = &*conn else { unreachable!() };
        let mut lines = Vec::new();
        let got = rt.block_on(ssh_exec(ssh, "Reading the reply", "demo", LinePath::Account, None, SSH_ANSWER_WAIT, |line| lines.push(line.to_owned()))).unwrap();
        assert_eq!(got.stdout, out);
        assert_eq!(lines, ["{\"name\":\"René\"}", "next", "last"]);
    }

    /// Starts an in-process `russh::server` SSH mock bridge driven by `ctrl` and returns an
    /// authenticated `ArmadaConn::RemoteSshStdio`. Uses ephemeral in-memory keys (no `/usr/bin/sshd`, no `~/.ssh`).
    pub(crate) fn ssh_conn(ctrl: Arc<MockRpcController>) -> Arc<ArmadaConn> {
        use russh::server::Server as _;

        struct MockSshServer {
            ctrl: Arc<MockRpcController>,
        }
        struct MockSshChannel {
            stream_no: usize,
            got_hello: bool,
            buf: String,
            rep_tx: tokio::sync::mpsc::UnboundedSender<RpcReply>,
        }
        struct MockSshHandler {
            ctrl: Arc<MockRpcController>,
            channels: HashMap<russh::ChannelId, MockSshChannel>,
        }

        impl russh::server::Server for MockSshServer {
            type Handler = MockSshHandler;
            fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self::Handler {
                MockSshHandler { ctrl: self.ctrl.clone(), channels: HashMap::new() }
            }
        }

        impl russh::server::Handler for MockSshHandler {
            type Error = russh::Error;

            async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
                Ok(russh::server::Auth::Accept)
            }

            async fn channel_open_session(
                &mut self,
                channel: russh::Channel<russh::server::Msg>,
                reply: russh::server::ChannelOpenHandle,
                session: &mut russh::server::Session,
            ) -> Result<(), Self::Error> {
                let refused = self.ctrl.refuse_sessions.lock().unwrap().clone();
                match refused {
                    Some(reason) => reply.reject(reason).await,
                    None => {
                        self.ctrl.sessions.lock().unwrap().push(MockSession { handle: session.handle(), id: channel.id(), closed: false, killed_before_close: false });
                        let gate = self.ctrl.hold_open.lock().unwrap().take();
                        if let Some(gate) = gate {
                            self.ctrl.changed_cv.notify_all();
                            let _ = gate.await;
                        }
                        reply.accept().await
                    }
                }
                Ok(())
            }

            fn adjust_window(&mut self, _channel: russh::ChannelId, current: u32) -> u32 {
                if self.ctrl.starve_windows.load(Ordering::SeqCst) { 1 } else { current }
            }

            async fn exec_request(&mut self, channel: russh::ChannelId, _data: &[u8], session: &mut russh::server::Session) -> Result<(), Self::Error> {
                session.channel_success(channel)?;
                let stream_no = self.ctrl.streams_opened.fetch_add(1, Ordering::SeqCst) + 1;
                let (rep_tx, mut rep_rx) = tokio::sync::mpsc::unbounded_channel::<RpcReply>();
                self.channels.insert(channel, MockSshChannel { stream_no, got_hello: false, buf: String::new(), rep_tx });
                let handle = session.handle();
                let ctrl = self.ctrl.clone();
                tokio::spawn(async move {
                    let stdout = ctrl.stdout.lock().unwrap().take();
                    if let Some(chunks) = stdout {
                        for piece in chunks {
                            handle.data(channel, piece).await.unwrap();
                        }
                        let _ = handle.eof(channel).await;
                        let _ = handle.close(channel).await;
                        return;
                    }
                    let mut sent = 0usize;
                    while let Some(reply) = rep_rx.recv().await {
                        ctrl.wait_released_async().await;
                        let brk = ctrl.break_after_answers.load(Ordering::SeqCst);
                        if stream_no == 1 && brk > 0 && sent >= brk {
                            let _ = handle.eof(channel).await;
                            let _ = handle.close(channel).await;
                            return;
                        }
                        let bh = ctrl.blackhole_after_answers.load(Ordering::SeqCst);
                        if stream_no == 1 && bh > 0 && sent >= bh {
                            continue;
                        }
                        let line = serde_json::to_string(&reply).unwrap();
                        if handle.data(channel, format!("{line}\n").into_bytes()).await.is_err() {
                            return;
                        }
                        sent += 1;
                    }
                    // (Its input ended, a command given its one request: answered, it ends
                    // as a bridge on a host does.)
                    if ctrl.keep_commands_open.load(Ordering::SeqCst) {
                        return;
                    }
                    let _ = handle.eof(channel).await;
                    let _ = handle.close(channel).await;
                });
                Ok(())
            }

            async fn channel_eof(&mut self, channel: russh::ChannelId, session: &mut russh::server::Session) -> Result<(), Self::Error> {
                if self.ctrl.upload_delay.get().is_some() {
                    session.data(channel, self.channels[&channel].buf.len().to_string().into_bytes())?;
                    session.exit_status_request(channel, 0)?;
                }
                self.channels.remove(&channel);
                let _g = self.ctrl.changed_mu.lock().unwrap_or_else(|e| e.into_inner());
                self.ctrl.channel_eofs.fetch_add(1, Ordering::SeqCst);
                self.ctrl.changed_cv.notify_all();
                Ok(())
            }

            async fn data(&mut self, channel: russh::ChannelId, data: &[u8], session: &mut russh::server::Session) -> Result<(), Self::Error> {
                let Some(ch) = self.channels.get_mut(&channel) else { return Ok(()) };
                self.ctrl.ssh_received.fetch_add(data.len(), Ordering::SeqCst);
                let ends = *self.ctrl.ends_early.lock().unwrap();
                if let Some((said, status)) = ends {
                    self.channels.remove(&channel);
                    session.extended_data(channel, 1, said.as_bytes().to_vec())?;
                    if let Some(status) = status {
                        session.exit_status_request(channel, status)?;
                    }
                    session.eof(channel)?;
                    session.close(channel)?;
                    return Ok(());
                }
                ch.buf.push_str(&String::from_utf8_lossy(data));
                if let Some(delay) = self.ctrl.upload_delay.get() {
                    // SSH can split one 32 KiB write across several packets.
                    if ch.buf.len().is_multiple_of(32 * 1024) {
                        tokio::time::sleep(*delay).await;
                    }
                    return Ok(());
                }
                while let Some(end) = ch.buf.find('\n') {
                    let line: String = ch.buf.drain(..=end).collect();
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if !ch.got_hello {
                        ch.got_hello = true;
                        // Skip the `BridgeHello` first line sent by `bridge 'rpc'`.
                        if trimmed.starts_with(olo_armada_proto::bridge::BRIDGE_HELLO) {
                            continue;
                        }
                    }
                    if let Ok(olo_armada_proto::helm_preview::Request::Attach(_) | olo_armada_proto::helm_preview::Request::Received) = serde_json::from_str(trimmed)
                        && let Some(block) = self.ctrl.preview.lock().unwrap().pop_front()
                    {
                        session.data(channel, block)?;
                    } else if let Ok(env) = serde_json::from_str::<RpcEnvelope>(trimmed) {
                        let reply = self.ctrl.record_envelope(ch.stream_no, env);
                        let _ = ch.rep_tx.send(reply);
                    }
                }
                Ok(())
            }

            async fn signal(&mut self, channel: russh::ChannelId, signal: russh::Sig, _session: &mut russh::server::Session) -> Result<(), Self::Error> {
                if matches!(signal, russh::Sig::KILL) {
                    let _g = self.ctrl.changed_mu.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(session) = self.ctrl.sessions.lock().unwrap().iter_mut().find(|s| s.id == channel && !s.closed) {
                        session.killed_before_close = true;
                    }
                    self.ctrl.changed_cv.notify_all();
                }
                Ok(())
            }

            async fn channel_close(&mut self, channel: russh::ChannelId, _session: &mut russh::server::Session) -> Result<(), Self::Error> {
                self.channels.remove(&channel);
                let _g = self.ctrl.changed_mu.lock().unwrap_or_else(|e| e.into_inner());
                self.ctrl.channels_closed.fetch_add(1, Ordering::SeqCst);
                if let Some(session) = self.ctrl.sessions.lock().unwrap().iter_mut().find(|s| s.id == channel) {
                    session.closed = true;
                }
                self.ctrl.changed_cv.notify_all();
                Ok(())
            }
        }

        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).build().unwrap();
        let (ssh, rtt) = rt.block_on(async {
            let mut seed = [0u8; 32];
            seed[0] = 0x51;
            seed[1] = 0x46;
            let host_key = russh::keys::PrivateKey::from(russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&seed));
            let host_fp = host_key.public_key().fingerprint(HashAlg::Sha256).to_string();
            let mut srv_cfg = russh::server::Config::default();
            if ctrl.upload_delay.get().is_some() {
                srv_cfg.window_size = 64 * 1024;
            }
            srv_cfg.keys.push(host_key);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let mut srv = MockSshServer { ctrl };
                let _ = srv.run_on_socket(Arc::new(srv_cfg), &listener).await;
            });

            let began = std::time::Instant::now();
            let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let rtt = began.elapsed();
            let _ = stream.set_nodelay(true);
            let client_cfg = russh::client::Config { nodelay: true, ..Default::default() };
            let handler = SshClientHandler {
                host: "127.0.0.1".into(),
                port: addr.port(),
                unverified: Arc::new(std::sync::Mutex::new(None)),
                host_key: Arc::default(),
                round_trip: Some(rtt),
                came: (std::time::Instant::now(), 0),
                accept_fingerprint: Some(host_fp),
            };
            let mut handle = russh::client::connect_stream(Arc::new(client_cfg), stream, handler).await.unwrap();
            assert!(handle.authenticate_none("dana").await.unwrap().success());
            (Arc::new(handle), rtt)
        });
        Arc::new(ArmadaConn::RemoteSshStdio { rt: Arc::new(rt), ssh, user: dana_user(), key_fp: None, next_id: Arc::default(), older: Arc::default(), rtt })
    }

    /// Starts an in-process CNSA 2.0 `quinn` QUIC server driven by `ctrl` (matching
    /// `apps/armadad/src/quic_server.rs` `AUTH {token} RPC\n` persistent-stream framing) and
    /// returns an authenticated `ArmadaConn::RemoteQuic`.
    pub(crate) fn quic_conn(ctrl: Arc<MockRpcController>) -> Arc<ArmadaConn> {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).build().unwrap();
        let (quic, ssh, token) = rt.block_on(async {
            // Dummy SSH handle for the `RemoteQuic.ssh` field (never dialed for RPCs).
            let mut seed = [0u8; 32];
            seed[0] = 0x52;
            seed[1] = 0x47;
            let host_key = russh::keys::PrivateKey::from(russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&seed));
            let host_fp = host_key.public_key().fingerprint(HashAlg::Sha256).to_string();
            let mut ssh_srv_cfg = russh::server::Config::default();
            ssh_srv_cfg.keys.push(host_key);
            struct DummySsh;
            impl russh::server::Server for DummySsh {
                type Handler = DummySsh;
                fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self::Handler {
                    DummySsh
                }
            }
            impl russh::server::Handler for DummySsh {
                type Error = russh::Error;
                async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
                    Ok(russh::server::Auth::Accept)
                }
            }
            use russh::server::Server as _;
            let ssh_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let ssh_addr = ssh_listener.local_addr().unwrap();
            tokio::spawn(async move {
                let mut srv = DummySsh;
                let _ = srv.run_on_socket(Arc::new(ssh_srv_cfg), &ssh_listener).await;
            });
            let tcp = tokio::net::TcpStream::connect(ssh_addr).await.unwrap();
            let ssh_handler = SshClientHandler {
                host: "127.0.0.1".into(),
                port: ssh_addr.port(),
                unverified: Arc::new(std::sync::Mutex::new(None)),
                host_key: Arc::default(),
                round_trip: Some(Duration::from_millis(5)),
                came: (std::time::Instant::now(), 0),
                accept_fingerprint: Some(host_fp),
            };
            let mut ssh = russh::client::connect_stream(Arc::new(russh::client::Config::default()), tcp, ssh_handler).await.unwrap();
            assert!(ssh.authenticate_none("dana").await.unwrap().success());

            // In-process CNSA 2.0 QUIC server.
            let cert = olo_pqc::tls::generate_mldsa87_self_signed("olo-armadad").unwrap();
            let sha384 = cert.sha384_hex.clone();
            let mut srv_tls = rustls::ServerConfig::builder_with_provider(Arc::new(olo_pqc::tls::strict_quic_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert.cert.clone()], rustls::pki_types::PrivateKeyDer::Pkcs8(cert.key.clone_key()))
                .unwrap();
            srv_tls.alpn_protocols = vec![QUIC_ALPN.to_vec()];
            let srv_crypto = olo_pqc::quic::server(srv_tls).unwrap();
            let srv_cfg = quinn::ServerConfig::with_crypto(Arc::new(srv_crypto));
            let srv_ep = quinn::Endpoint::server(srv_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
            let quic_addr = srv_ep.local_addr().unwrap();
            let token = "test-quic-token".to_owned();
            let expected_auth = format!("AUTH {token} RPC");

            tokio::spawn(async move {
                while let Some(incoming) = srv_ep.accept().await {
                    let ctrl = ctrl.clone();
                    let expected_auth = expected_auth.clone();
                    tokio::spawn(async move {
                        let Ok(conn) = incoming.await else { return };
                        while let Ok((mut send, recv)) = conn.accept_bi().await {
                            let ctrl = ctrl.clone();
                            let expected_auth = expected_auth.clone();
                            tokio::spawn(async move {
                                use tokio::io::AsyncBufReadExt as _;
                                let mut reader = tokio::io::BufReader::new(recv);
                                let mut first = String::new();
                                if reader.read_line(&mut first).await.unwrap_or(0) == 0 || first.trim() != expected_auth {
                                    let _ = send.finish();
                                    return;
                                }
                                let stream_no = {
                                    let _guard = ctrl.changed_mu.lock().unwrap();
                                    let number = ctrl.streams_opened.fetch_add(1, Ordering::SeqCst) + 1;
                                    ctrl.changed_cv.notify_all();
                                    number
                                };
                                let (rep_tx, mut rep_rx) = tokio::sync::mpsc::unbounded_channel::<RpcReply>();
                                let ctrl_rep = ctrl.clone();
                                tokio::spawn(async move {
                                    let mut sent = 0usize;
                                    while let Some(reply) = rep_rx.recv().await {
                                        ctrl_rep.wait_released_async().await;
                                        let brk = ctrl_rep.break_after_answers.load(Ordering::SeqCst);
                                        if stream_no == 1 && brk > 0 && sent >= brk {
                                            let _ = send.finish();
                                            break;
                                        }
                                        let bh = ctrl_rep.blackhole_after_answers.load(Ordering::SeqCst);
                                        if stream_no == 1 && bh > 0 && sent >= bh {
                                            continue;
                                        }
                                        let line = serde_json::to_string(&reply).unwrap();
                                        if send.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                                            break;
                                        }
                                        sent += 1;
                                    }
                                });
                                let mut line = String::new();
                                loop {
                                    line.clear();
                                    match reader.read_line(&mut line).await {
                                        Ok(0) | Err(_) => break,
                                        Ok(_) => {
                                            let trimmed = line.trim();
                                            if trimmed.is_empty() {
                                                continue;
                                            }
                                            if let Ok(env) = serde_json::from_str::<RpcEnvelope>(trimmed) {
                                                let reply = ctrl.record_envelope(stream_no, env);
                                                if rep_tx.send(reply).is_err() {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            });
                        }
                    });
                }
            });

            // Real client side using `Sha384PinVerifier` + `strict_quic_provider` + `QUIC_ALPN`.
            let mut cli_tls = rustls::ClientConfig::builder_with_provider(Arc::new(olo_pqc::tls::strict_quic_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(Sha384PinVerifier { expected_hex: sha384 }))
                .with_no_client_auth();
            cli_tls.alpn_protocols = vec![QUIC_ALPN.to_vec()];
            let cli_crypto = olo_pqc::quic::client(cli_tls).unwrap();
            let cli_cfg = quinn::ClientConfig::new(Arc::new(cli_crypto));
            let mut cli_ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            cli_ep.set_default_client_config(cli_cfg);
            let quic = cli_ep.connect(quic_addr, "olo-armadad").unwrap().await.unwrap();
            (quic, Arc::new(ssh), token)
        });
        Arc::new(ArmadaConn::RemoteQuic { rt: Arc::new(rt), conn: quic, ssh, token, user: dana_user(), next_id: Arc::default(), older: false })
    }

    /// Loopback CNSA 2.0 QUIC connection forwarding each accepted bidi stream to `on_stream`
    /// (for testing `FILES` streams such as parallel `transfers::upload` over QUIC).
    pub(crate) fn quic_files_conn<F, Fut>(on_stream: F) -> Arc<ArmadaConn>
    where
        F: Fn(quinn::SendStream, quinn::RecvStream) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        quic_files_conn_with_window(None, on_stream)
    }

    static DRAIN_REPLY_PEER_RESETS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<usize, tokio::sync::watch::Sender<usize>>>> = std::sync::OnceLock::new();

    pub(crate) struct DrainReplyResetGuard {
        conn_id: usize,
    }

    impl Drop for DrainReplyResetGuard {
        fn drop(&mut self) {
            if let Some(map) = DRAIN_REPLY_PEER_RESETS.get() {
                map.lock().unwrap().remove(&self.conn_id);
            }
        }
    }

    pub(crate) fn register_drain_reply_peer_reset(conn: &ArmadaConn, tx: tokio::sync::watch::Sender<usize>) -> DrainReplyResetGuard {
        let ArmadaConn::RemoteQuic { conn, .. } = conn else { panic!("expected RemoteQuic connection") };
        let conn_id = conn.stable_id();
        DRAIN_REPLY_PEER_RESETS.get_or_init(Default::default).lock().unwrap().insert(conn_id, tx);
        DrainReplyResetGuard { conn_id }
    }

    pub(super) fn note_drain_reply_peer_reset(conn_id: usize) {
        if let Some(map) = DRAIN_REPLY_PEER_RESETS.get()
            && let Some(tx) = map.lock().unwrap().get(&conn_id)
        {
            tx.send_modify(|n| *n += 1);
        }
    }

    pub(crate) fn quic_files_conn_with_window<F, Fut>(stream_rwnd: Option<u32>, on_stream: F) -> Arc<ArmadaConn>
    where
        F: Fn(quinn::SendStream, quinn::RecvStream) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        quic_files_peer(stream_rwnd, None, on_stream)
    }

    fn quic_files_peer<F, Fut>(stream_rwnd: Option<u32>, no_streams: Option<std::sync::mpsc::Sender<quinn::Connection>>, on_stream: F) -> Arc<ArmadaConn>
    where
        F: Fn(quinn::SendStream, quinn::RecvStream) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let on_stream = Arc::new(on_stream);
        let (quic, ssh, token) = rt.block_on(async move {
            let mut seed = [0u8; 32];
            seed[0] = 0x52;
            seed[1] = 0x48;
            let host_key = russh::keys::PrivateKey::from(russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&seed));
            let host_fp = host_key.public_key().fingerprint(HashAlg::Sha256).to_string();
            let mut ssh_srv_cfg = russh::server::Config::default();
            ssh_srv_cfg.keys.push(host_key);
            struct DummySsh;
            impl russh::server::Server for DummySsh {
                type Handler = DummySsh;
                fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self::Handler {
                    DummySsh
                }
            }
            impl russh::server::Handler for DummySsh {
                type Error = russh::Error;
                async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
                    Ok(russh::server::Auth::Accept)
                }
            }
            use russh::server::Server as _;
            let ssh_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let ssh_addr = ssh_listener.local_addr().unwrap();
            tokio::spawn(async move {
                let mut srv = DummySsh;
                let _ = srv.run_on_socket(Arc::new(ssh_srv_cfg), &ssh_listener).await;
            });
            let tcp = tokio::net::TcpStream::connect(ssh_addr).await.unwrap();
            let ssh_handler = SshClientHandler {
                host: "127.0.0.1".into(),
                port: ssh_addr.port(),
                unverified: Arc::new(std::sync::Mutex::new(None)),
                host_key: Arc::default(),
                round_trip: Some(Duration::from_millis(5)),
                came: (std::time::Instant::now(), 0),
                accept_fingerprint: Some(host_fp),
            };
            let mut ssh = russh::client::connect_stream(Arc::new(russh::client::Config::default()), tcp, ssh_handler).await.unwrap();
            assert!(ssh.authenticate_none("dana").await.unwrap().success());

            let cert = olo_pqc::tls::generate_mldsa87_self_signed("olo-armadad").unwrap();
            let sha384 = cert.sha384_hex.clone();
            let mut srv_tls = rustls::ServerConfig::builder_with_provider(Arc::new(olo_pqc::tls::strict_quic_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert.cert.clone()], rustls::pki_types::PrivateKeyDer::Pkcs8(cert.key.clone_key()))
                .unwrap();
            srv_tls.alpn_protocols = vec![QUIC_ALPN.to_vec()];
            let srv_crypto = olo_pqc::quic::server(srv_tls).unwrap();
            let mut srv_cfg = quinn::ServerConfig::with_crypto(Arc::new(srv_crypto));
            if no_streams.is_some() {
                let mut transport = quinn::TransportConfig::default();
                transport.max_concurrent_bidi_streams(0u32.into());
                srv_cfg.transport_config(Arc::new(transport));
            } else if let Some(rwnd) = stream_rwnd {
                let mut transport = quinn::TransportConfig::default();
                transport.stream_receive_window(rwnd.into());
                srv_cfg.transport_config(Arc::new(transport));
            }
            let srv_ep = quinn::Endpoint::server(srv_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
            let quic_addr = srv_ep.local_addr().unwrap();
            let token = "test-quic-files-token".to_owned();

            tokio::spawn(async move {
                while let Some(incoming) = srv_ep.accept().await {
                    let on_stream = on_stream.clone();
                    let no_streams = no_streams.clone();
                    tokio::spawn(async move {
                        let Ok(conn) = incoming.await else { return };
                        if let Some(connected) = no_streams {
                            let _ = connected.send(conn.clone());
                        }
                        while let Ok((send, recv)) = conn.accept_bi().await {
                            let on_stream = on_stream.clone();
                            tokio::spawn(async move {
                                on_stream(send, recv).await;
                            });
                        }
                    });
                }
            });

            let mut cli_tls = rustls::ClientConfig::builder_with_provider(Arc::new(olo_pqc::tls::strict_quic_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(Sha384PinVerifier { expected_hex: sha384 }))
                .with_no_client_auth();
            cli_tls.alpn_protocols = vec![QUIC_ALPN.to_vec()];
            let cli_crypto = olo_pqc::quic::client(cli_tls).unwrap();
            let cli_cfg = quinn::ClientConfig::new(Arc::new(cli_crypto));
            let mut cli_ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            cli_ep.set_default_client_config(cli_cfg);
            let quic = cli_ep.connect(quic_addr, "olo-armadad").unwrap().await.unwrap();
            (quic, Arc::new(ssh), token)
        });
        Arc::new(ArmadaConn::RemoteQuic { rt: Arc::new(rt), conn: quic, ssh, token, user: dana_user(), next_id: Arc::default(), older: false })
    }

    /// A bridge from before separate terminal output ignores the offer.
    /// Only a positive answer permits the companion, once for this channel.
    #[test]
    fn a_quic_terminal_offer_keeps_legacy_pushes_and_prioritizes_the_roster() {
        use tokio::io::AsyncBufReadExt as _;
        const WAIT: Duration = Duration::from_secs(15);
        for separate in [false, true] {
            let (offered, offer) = std::sync::mpsc::channel();
            let (release, paused) = std::sync::mpsc::channel();
            let (ready, sent) = tokio::sync::watch::channel(false);
            let conn = quic_files_conn(move |mut send, recv| {
                let (offered, release, ready, mut sent) = (offered.clone(), release.clone(), ready.clone(), sent.clone());
                async move {
                    let mut from = tokio::io::BufReader::new(recv).lines();
                    let header = from.next_line().await.unwrap().expect("authentication line");
                    let mut words = header.split_whitespace().skip(2);
                    let primary = words.next() == Some("PRESENT");
                    if primary {
                        let _ = offered.send(words.next() == Some("PTY_OUT_1"));
                        let _ = from.next_line().await.unwrap().expect("presentation");
                        if separate {
                            send.write_all(b"+").await.unwrap();
                        }
                        let present = ServerPush::Present { conn: 73 }.to_json_line(true).unwrap();
                        send.write_all(format!("{present}\n").as_bytes()).await.unwrap();
                    }
                    if !primary || !separate {
                        if !primary {
                            assert!(separate && header.ends_with(" PTY_OUT_1 0"));
                        }
                        for n in 1..=8 {
                            let push = ServerPush::PtyOutput { tree_id: "t".into(), handle: "shell".into(), bytes: vec![b'X'; 60 << 10], pty_id: Some("session".into()), seq: Some(n) };
                            send.write_all(format!("{}\n", push.to_json_line(true).unwrap()).as_bytes()).await.unwrap();
                        }
                        if !primary {
                            send.finish().unwrap();
                            let _ = tokio::time::timeout(WAIT, send.stopped()).await.unwrap();
                            ready.send_replace(true);
                            return;
                        }
                    } else {
                        tokio::time::timeout(WAIT, sent.wait_for(|v| *v)).await.unwrap().unwrap();
                    }
                    let roster = ServerPush::PresenceUpdated(Vec::new()).to_json_line(true).unwrap();
                    send.write_all(format!("{roster}\n").as_bytes()).await.unwrap();
                    send.finish().unwrap();
                    let _ = tokio::time::timeout(WAIT, send.stopped()).await.unwrap();
                    let _ = release.send(());
                }
            });
            let (tx, events) = std::sync::mpsc::channel();
            let _out = conn
                .spawn_presence(
                    None,
                    move |push| {
                        if matches!(push, ServerPush::Present { .. }) {
                            paused.recv_timeout(WAIT).expect("the host could not deliver the roster while the viewer was paused");
                        }
                        let _ = tx.send(push);
                    },
                    || {},
                )
                .unwrap();
            assert!(offer.recv_timeout(WAIT).unwrap(), "no separate terminal offer");
            assert!(matches!(events.recv_timeout(WAIT), Ok(ServerPush::Present { conn: 73 })));
            let mut ahead = 0;
            loop {
                match events.recv_timeout(WAIT).expect("viewer lost the roster") {
                    ServerPush::PresenceUpdated(_) => break,
                    ServerPush::PtyOutput { seq, .. } => {
                        ahead += 1;
                        assert_eq!(seq, Some(ahead));
                    }
                    _ => panic!("unexpected push"),
                }
            }
            if separate {
                assert!(ahead <= 4, "the roster was behind {ahead} terminal lines");
            } else {
                assert_eq!(ahead, 8, "legacy output was truncated");
            }
        }
    }

    #[test]
    fn dropping_a_download_releases_quic_even_before_the_host_allows_a_stream() {
        use olo_armada_proto::files::FileAsk;
        let (connected, received) = std::sync::mpsc::channel();
        let conn = quic_files_peer(None, Some(connected), |_, _| async {});
        let peer = received.recv_timeout(Duration::from_secs(10)).unwrap();
        let ArmadaConn::RemoteQuic { rt, .. } = &*conn else { unreachable!() };
        let runtime = rt.clone();
        let download = conn.open_files(FileAsk::HomeGet { path: "notes".into() }).unwrap();
        let attachment = conn.open_files(FileAsk::Get { tree_id: "t".into(), item_id: "a".into() }).unwrap();
        drop(conn);
        assert!(peer.close_reason().is_none());
        drop((download, attachment));
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(3), peer.closed()).await.expect("abandoned downloads retained the connection while waiting for credit");
        });
    }

    #[test]
    fn dropping_the_rpc_pipe_cancels_a_blocked_quic_write() {
        let (sent, writing) = std::sync::mpsc::channel();
        let (stop, stopped) = std::sync::mpsc::channel();
        let conn = quic_files_conn_with_window(Some(4096), move |send, mut recv| {
            let (sent, stop) = (sent.clone(), stop.clone());
            async move {
                // Read past the auth line, then leave the stream window full.
                recv.read_exact(&mut [0; 128]).await.unwrap();
                sent.send(()).unwrap();
                let result = send.stopped().await;
                let _ = stop.send(result);
            }
        });
        let pipe = conn.open_rpc_pipe(ANSWER_WAIT, |_| {}).unwrap();
        let RpcPipeTx::Async(tx) = &pipe.tx else { unreachable!() };
        tx.send("x".repeat(256 * 1024)).unwrap();
        writing.recv_timeout(ANSWER_WAIT).expect("no request bytes");
        drop(pipe);
        assert!(stopped.recv_timeout(ANSWER_WAIT).expect("the writer still holds the reply stream").unwrap().is_some());
    }

    #[test]
    fn rpc_pipe_rejects_an_unterminated_reply_after_complete_replies() {
        let reply = format!("{}\n", serde_json::to_string(&RpcReply::ok(1, ResponseData::Ok)).unwrap());
        let limit = reply.len();
        let conn = quic_files_conn(move |mut send, _recv| {
            let reply = reply.clone();
            async move {
                send.write_all(reply.repeat(2).as_bytes()).await.unwrap();
                send.write_all(&vec![b'x'; limit + 1]).await.unwrap();
                let _ = send.finish();
            }
        });
        conn.calls().reply_limit.set(limit).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let _pipe = conn
            .open_rpc_pipe(ANSWER_WAIT, move |event| {
                let _ = tx.send(event);
            })
            .unwrap();
        for _ in 0..2 {
            assert!(matches!(rx.recv_timeout(ANSWER_WAIT), Ok(PipeEvent::Reply(_))));
        }
        let PipeEvent::Broken(why) = rx.recv_timeout(ANSWER_WAIT).expect("no reply limit error") else { panic!("expected a broken pipe") };
        assert!(why.contains("too long"), "{why}");
    }

    #[test]
    fn a_local_command_that_never_reads_cannot_hold_an_upload() {
        let input = vec![0; 2 << 20];
        shell_runtime().block_on(async {
            let work = HostShell::Local.command_within("exec /usr/bin/sleep 60", Some(&input), Duration::from_millis(250));
            let error = tokio::time::timeout(ANSWER_WAIT, work).await.expect("the upload ignored the command timeout").unwrap_err();
            assert!(unanswered(&error), "{error}");
        });
    }

    #[test]
    fn ssh_setup_reports_the_full_upload_budget_when_it_runs_out() {
        let host = MockRpcController::new();
        let conn = ssh_conn(host.clone());
        let ArmadaConn::RemoteSshStdio { rt, ssh, .. } = &*conn else { unreachable!() };
        host.set_keep_commands_open(true);
        let (open, held) = tokio::sync::oneshot::channel();
        *host.hold_open.lock().unwrap() = Some(held);
        let input = vec![b'x'; 32 * 1024];
        rt.block_on(async {
            // Opening consumes more than the one extra second granted
            // for these bytes. The upload completes, and the command
            // remains open until the total four seconds run out.
            let upload = ssh_exec_to_end(ssh, "upload", "cat", LinePath::SystemFirst, Some(&input), Duration::from_secs(3), |_| {});
            let release = async {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                open.send(()).unwrap();
            };
            let both = async { tokio::join!(upload, release) };
            let (answer, ()) = tokio::time::timeout(ANSWER_WAIT, both).await.expect("the SSH command never finished");
            assert_eq!(host.ssh_received.load(std::sync::atomic::Ordering::SeqCst), input.len());
            let error = answer.unwrap_err();
            assert!(unanswered(&error) && (error.contains("4 s") || error.contains("4s")), "reported the idle wait after using the full allowance: {error}");
        });
    }

    #[test]
    fn ssh_setup_can_outlast_the_reply_timeout_while_uploading() {
        let host = MockRpcController::new();
        // Two 32 KiB writes fill the window. The host grants credit as it
        // consumes each batch. All 32 batches take over four seconds.
        host.upload_delay.set(Duration::from_millis(130)).unwrap();
        let conn = ssh_conn(host);
        let ArmadaConn::RemoteSshStdio { rt, ssh, .. } = &*conn else { unreachable!() };
        let input = vec![b'x'; 1 << 20];
        rt.block_on(async {
            let upload = ssh_exec_to_end(ssh, "upload", "wc -c", LinePath::SystemFirst, Some(&input), Duration::from_secs(3), |_| {});
            let result = tokio::time::timeout(ANSWER_WAIT, upload).await.expect("the host never answered").unwrap();
            assert_eq!((result.exit_code, result.stdout), (0, input.len().to_string()));
        });
    }

    #[test]
    fn dropping_an_ssh_stream_interrupts_a_stalled_header_or_upload() {
        use std::io::Write as _;
        for header in [true, false] {
            let host = MockRpcController::new();
            host.set_starve_windows(true);
            host.upload_delay.set(Duration::ZERO).unwrap();
            let conn = ssh_conn(host.clone());
            let ArmadaConn::RemoteSshStdio { rt, ssh, .. } = &*conn else { unreachable!() };
            let data = vec![b'x'; 1 << 20];
            let first = if header { data.clone() } else { Vec::new() };
            let mut app = ssh_stream(rt, ssh, "A file", "true".into(), first, false).unwrap();
            if !header {
                app.set_write_timeout(Some(Duration::from_millis(500))).unwrap();
                let _ = app.write_all(&data);
            }
            host.wait_until("the SSH window to fill", Duration::from_secs(5), |h| h.ssh_received.load(Ordering::SeqCst) >= 64 * 1024);
            drop(app);
            host.wait_until("the stalled channel to close", Duration::from_secs(3), |h| h.sessions.lock().unwrap()[0].closed);
        }
    }

    #[test]
    fn an_ssh_command_that_never_reads_cannot_hold_an_upload() {
        let host = MockRpcController::new();
        let conn = ssh_conn(host.clone());
        let ArmadaConn::RemoteSshStdio { rt, ssh, .. } = &*conn else { unreachable!() };
        host.set_starve_windows(true);
        let input = vec![b'x'; 8 << 20];
        let within = Duration::from_millis(500);
        rt.block_on(async {
            let shell = HostShell::Ssh(ssh.clone());
            let command = shell.command_within("cat", Some(&input), within);
            let upload = ssh_exec(ssh, "upload", "cat", LinePath::Account, Some(&input), within, |_| {});
            let both = async { tokio::join!(command, upload) };
            let (command, upload) = tokio::time::timeout(ANSWER_WAIT, both).await.expect("the SSH upload ignored the command timeout");
            for error in [command.unwrap_err(), upload.unwrap_err()] {
                assert!(unanswered(&error), "{error}");
            }
        });
    }

    /// A host with no room left ends `cat` with most of its input unsent. All anyone heard of
    /// it was the write that failed, "channel closed": what the command said was never read.
    #[test]
    fn an_ssh_command_that_ends_before_its_input_is_sent_says_why() {
        const FULL: &str = "cat: write error: No space left on device\n";
        let host = MockRpcController::new();
        let conn = ssh_conn(host.clone());
        let ArmadaConn::RemoteSshStdio { rt, ssh, .. } = &*conn else { unreachable!() };
        host.set_starve_windows(true);
        let input = vec![b'x'; 8 << 20];
        let run = |status| {
            *host.ends_early.lock().unwrap() = Some((FULL, status));
            rt.block_on(async {
                let shell = HostShell::Ssh(ssh.clone());
                let command = shell.command_within("cat", Some(&input), SSH_ANSWER_WAIT);
                let exec = ssh_exec(ssh, "upload", "cat", LinePath::Account, Some(&input), SSH_ANSWER_WAIT, |_| {});
                let step = ssh_exec_to_end(ssh, "upload", "cat", LinePath::SystemFirst, Some(&input), SSH_ANSWER_WAIT, |_| {});
                tokio::time::timeout(ANSWER_WAIT, async { tokio::join!(command, exec, step) }).await.expect("the ended command was waited for")
            })
        };
        // (One may read what it needs of its input and end well.)
        for status in [1, 0] {
            let (command, exec, step) = run(Some(status));
            assert_eq!(command, Ok((status == 0, FULL.to_owned())));
            for out in [exec, step] {
                assert_eq!(out.map(|o| (o.exit_code, o.stderr)), Ok((status, FULL.to_owned())));
            }
        }
        // With no status nobody knows how it ended, and `ssh_exec` reads none as 0.
        let (command, exec, step) = run(None);
        for error in [command.unwrap_err(), exec.map(|o| o.exit_code).unwrap_err(), step.map(|o| o.exit_code).unwrap_err()] {
            assert!(error.starts_with("SSH stdin write: "), "{error}");
        }
    }

    #[test]
    fn a_quic_call_times_out_without_replaying_or_cutting_off_a_pin_update() {
        let host = MockRpcController::new();
        let conn = quic_conn(host.clone());
        // Leave a second on an ordinary call. A pin run has its own
        // extra time, even while another stream on this connection stalls.
        let resume = Request::TreeRestore {
            selector: olo_armada_proto::TargetSelector { tree_id: "t".into(), handles: vec!["a".into()], ..Default::default() },
            swap_account: Default::default(),
            stagger_ms: Some(2_000),
            message: None,
        };
        conn.calls().quic_elapsed.set(resume.answered_within() - Duration::from_secs(1)).unwrap();
        let update = Request::PinSource { tree_id: "t".into(), name: "build".into(), ask: olo_armada_proto::pin_source::SourceAsk::Run, expected_created_at: None, expected_set_at: None };
        host.set_hold_replies(true);
        std::thread::scope(|scope| {
            // The hang guard releases both replies even on the old client.
            let (release, done) = std::sync::mpsc::channel::<()>();
            let peer = &host;
            scope.spawn(move || {
                let _ = done.recv_timeout(Duration::from_secs(6));
                peer.set_hold_replies(false);
            });
            let run = scope.spawn(|| conn.call_reply(update));
            host.wait_until("the pin update", ANSWER_WAIT, |p| p.envelopes.load(Ordering::SeqCst) == 1);
            let result = conn.call_reply(resume);
            let _ = release.send(());
            assert!(run.join().unwrap().expect("the pin update was still within its deadline").ok);
            assert!(unanswered(&result.expect_err("waited for the test host to release its late reply")));
        });

        // A late success belongs to the timed-out stream alone. The next
        // call must see its own refusal and the host must see exactly three calls.
        host.set_refusal(Some("not_found"));
        let reply = conn.call_reply_within(Request::DaemonStatus, ANSWER_WAIT).unwrap();
        assert_eq!(reply.error_code.as_deref(), Some("not_found"));
        assert_eq!(host.envelopes.load(Ordering::SeqCst), 3);
        assert_eq!(host.streams_opened.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn call_reply_routes_bounded_rpcs_over_navigation_line_and_keeps_waits_off_line() {
        // Predicate check: fast bounded RPCs use NavigationLine; long/blocking/lifecycle RPCs stay off-line.
        assert!(ArmadaConn::use_navigation_line(&Request::TreeList));
        assert!(ArmadaConn::use_navigation_line(&Request::AgentList { tree_id: Some("t".into()), tag: None, include_screens: false }));
        assert!(ArmadaConn::use_navigation_line(&Request::JobList { tree_id: "t".into(), listed: Default::default() }));
        assert!(ArmadaConn::use_navigation_line(&Request::PtyResize { view: None, tree_id: "t".into(), handle: "a".into(), cols: 80, rows: 24, cell_w: 8, cell_h: 16 }));
        assert!(!ArmadaConn::use_navigation_line(&Request::Wait { tree_id: "t".into(), handles: vec!["a".into()], waits_for: Vec::new(), timeout_secs: 5, peek: false }));
        assert!(!ArmadaConn::use_navigation_line(&Request::JobWait { job_id: "j".into(), timeout_secs: 10 }));
        assert!(!ArmadaConn::use_navigation_line(&Request::AgentStart { tree_id: "t".into(), handle: "a".into() }));
        assert!(!ArmadaConn::use_navigation_line(&Request::AgentStop { tree_id: "t".into(), handle: "a".into(), tree_subtree: false }));
        // Slow, external-CLI, external-probe, or mount-touching RPCs must stay off NavigationLine.
        assert!(!ArmadaConn::use_navigation_line(&Request::VaultActivate));
        assert!(!ArmadaConn::use_navigation_line(&Request::FsList { path: None, show_hidden: false, with_files: true }));
        assert!(!ArmadaConn::use_navigation_line(&Request::TempUsage));
        assert!(!ArmadaConn::use_navigation_line(&Request::ScreenList));
        assert!(!ArmadaConn::use_navigation_line(&Request::PoolStatus));
        assert!(!ArmadaConn::use_navigation_line(&Request::ProviderAccounts(olo_armada_proto::provider_accounts::Command::List { revision: 0 })));
        assert!(!ArmadaConn::use_navigation_line(&Request::AgyAuthStatus));

        // Live QUIC check: 20 sequential bounded `call_reply` RPCs reuse the warm NavigationLine
        // streams (`terminal` + `lists`), while a lifecycle RPC stays off-line on its own stream.
        let ctrl = MockRpcController::new();
        let conn = quic_conn(ctrl.clone());
        conn.set_daemon_wire(olo_armada_proto::WIRE_LEVEL);
        let _nav = conn.open_navigation().expect("open navigation pipes");
        for _ in 0..20 {
            let reply = conn.call_reply(Request::TreeList).expect("bounded RPC succeeds");
            assert!(reply.ok);
        }
        assert_eq!(ctrl.envelopes.load(Ordering::SeqCst), 20);
        ctrl.wait_until("the terminal pipe to open beside the list pipe", ANSWER_WAIT, |host| host.streams_opened.load(Ordering::SeqCst) >= 2);
        assert_eq!(ctrl.streams_opened.load(Ordering::SeqCst), 2, "20 bounded RPCs must reuse the 2 NavigationLine streams");
        let off_line = conn.call_reply(Request::AgentStart { tree_id: "t".into(), handle: "a".into() }).expect("off-line RPC succeeds");
        assert!(off_line.ok);
        assert_eq!(ctrl.streams_opened.load(Ordering::SeqCst), 3, "lifecycle RPC must open its own dedicated stream");

        // Wire-5 compact PtyInput encodes base64; wire-4 keeps legacy integer array.
        let env = RpcEnvelope {
            id: 1,
            caller: CallerContext::default(),
            request: Request::PtyInput {
                tree_id: "t".into(),
                handle: "a".into(),
                bytes: b"hello".to_vec(),
                writer: None,
                seq: 1,
                typed: true,
                pty_id: None,
                keys: Vec::new(),
            },
        };
        let wire5 = env.line_for_daemon(olo_armada_proto::WIRE_LEVEL, olo_armada_proto::COMPACT_BYTES_WIRE).unwrap();
        let wire4 = env.line_for_daemon(olo_armada_proto::WIRE_LEVEL, olo_armada_proto::COMPACT_BYTES_WIRE - 1).unwrap();
        assert!(wire5.contains("\"bytes\":\"aGVsbG8=\""), "expected compact base64 on wire 5, got {wire5}");
        assert!(wire4.contains("\"bytes\":[104,101,108,108,111]"), "expected legacy byte array on wire 4, got {wire4}");
    }

    #[test]
    fn ordered_link_local_unix_probes_and_reconnects_after_daemon_restart() {
        use std::io::{BufRead as _, Write as _};
        let dir = crate::test_dir::TestDir::new("ordered-local-probe");
        let sock = dir.join("d.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let (closed_tx, closed_rx) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            // Connection 1: answer 1 RPC then close (simulating daemon hot-upgrade/restart).
            let (mut s1, _) = listener.accept().unwrap();
            let mut r1 = BufReader::new(s1.try_clone().unwrap());
            let mut line = String::new();
            r1.read_line(&mut line).unwrap();
            let env: RpcEnvelope = serde_json::from_str(line.trim()).unwrap();
            let reply = serde_json::to_string(&RpcReply::ok(env.id, ResponseData::Ok)).unwrap();
            writeln!(s1, "{reply}").unwrap();
            drop(r1);
            drop(s1);
            let _ = closed_tx.send(());

            // Connection 2: accept reconnected OrderedLink and answer RPC 2.
            let (mut s2, _) = listener.accept().unwrap();
            let mut r2 = BufReader::new(s2.try_clone().unwrap());
            line.clear();
            r2.read_line(&mut line).unwrap();
            let env: RpcEnvelope = serde_json::from_str(line.trim()).unwrap();
            let reply = serde_json::to_string(&RpcReply::ok(env.id, ResponseData::Ok)).unwrap();
            writeln!(s2, "{reply}").unwrap();
        });

        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user: dana_user(), next_id: Arc::default(), wait: ANSWER_WAIT });
        let mut link = conn.ordered();
        assert!(link.call_reply(Request::TreeList, ANSWER_WAIT).unwrap().ok);
        closed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Idle probe detects EOF on connection 1 and reconnects transparently before writing RPC 2.
        assert!(link.call_reply(Request::TreeList, ANSWER_WAIT).expect("must reconnect transparently after idle peer EOF").ok);
        srv.join().unwrap();
    }

    #[test]
    fn send_and_slow_rpcs_stay_off_navigation_line_and_do_not_block_lists() {
        use tokio::io::AsyncBufReadExt as _;
        let send_req = Request::Send {
            selector: olo_armada_proto::TargetSelector { tree_id: "t".into(), handles: vec!["a".into()], ..Default::default() },
            text: "hello".into(),
            envelope: olo_armada_proto::MessageEnvelope::Human { user: dana_user(), place: None },
            pin: false,
            place: None,
            about: None,
            files: Vec::new(),
            reply_to: None,
        };
        assert!(!ArmadaConn::use_navigation_line(&send_req), "Send must stay off NavigationLine");
        assert!(!ArmadaConn::use_navigation_line(&Request::PastedRemove { tree_id: "t".into(), handle: "a".into(), agent_id: None, names: vec!["x".into()], all: false }));
        assert!(!ArmadaConn::use_navigation_line(&Request::VerbSetEffort { tree_id: "t".into(), handle: "a".into(), effort: olo_armada_proto::Effort::High }));
        assert!(!ArmadaConn::use_navigation_line(&Request::AgentList { tree_id: Some("t".into()), tag: None, include_screens: true }));
        assert!(ArmadaConn::use_navigation_line(&Request::AgentList { tree_id: Some("t".into()), tag: None, include_screens: false }));

        let (seen_send_tx, seen_send_rx) = std::sync::mpsc::channel();
        let seen_send_tx = Arc::new(std::sync::Mutex::new(Some(seen_send_tx)));
        let (rel_tx, rel_rx) = tokio::sync::watch::channel(false);
        let conn = quic_files_conn(move |mut send, recv| {
            let seen_send_tx = seen_send_tx.clone();
            let mut rel_rx = rel_rx.clone();
            async move {
                let mut reader = tokio::io::BufReader::new(recv);
                let mut first = String::new();
                if reader.read_line(&mut first).await.unwrap_or(0) == 0 {
                    return;
                }
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let Ok(env) = serde_json::from_str::<RpcEnvelope>(line.trim()) else { continue };
                    if matches!(env.request, Request::Send { .. }) {
                        if let Some(tx) = seen_send_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        let _ = tokio::time::timeout(Duration::from_secs(5), rel_rx.changed()).await;
                    }
                    let reply = RpcReply::ok(env.id, ResponseData::Ok);
                    let out = serde_json::to_string(&reply).unwrap();
                    if send.write_all(format!("{out}\n").as_bytes()).await.is_err() {
                        break;
                    }
                }
                let _ = send.finish();
            }
        });
        let _nav = conn.open_navigation().expect("open navigation pipes");
        let conn_send = conn.clone();
        let send_handle = std::thread::spawn(move || conn_send.call_reply(send_req));
        seen_send_rx.recv_timeout(Duration::from_secs(5)).expect("Send reached mock server");

        let conn_list = conn.clone();
        let (list_tx, list_rx) = std::sync::mpsc::channel();
        let list_handle = std::thread::spawn(move || {
            let _ = list_tx.send(conn_list.call_reply(Request::TreeList));
        });
        let list_res = list_rx.recv_timeout(Duration::from_secs(2));
        let _ = rel_tx.send(true);
        let _ = send_handle.join().unwrap().unwrap();
        let _ = list_handle.join();
        assert!(list_res.expect("TreeList must not block behind held Send").unwrap().ok);
    }

    #[test]
    fn session_vault_daemon_status_and_app_port_add_stay_off_navigation_line() {
        use tokio::io::AsyncBufReadExt as _;
        const HANG: Duration = Duration::from_secs(10);
        // 1. Predicate audit: slow/external/mount/callback/subprocess RPCs stay off NavigationLine.
        assert!(!ArmadaConn::use_navigation_line(&Request::SessionList { tree_id: "t".into(), handle: "a".into() }));
        assert!(!ArmadaConn::use_navigation_line(&Request::SessionUse { tree_id: "t".into(), handle: "a".into(), conversation_id: Some("c1".into()), conversation_cli: None }));
        assert!(!ArmadaConn::use_navigation_line(&Request::VaultList { tree_id: "t".into(), agent_handle: None, from_shell: false }));
        assert!(!ArmadaConn::use_navigation_line(&Request::VaultPending));
        assert!(!ArmadaConn::use_navigation_line(&Request::DaemonStatus));
        assert!(!ArmadaConn::use_navigation_line(&Request::AppPort { ticket: "tk".into(), change: olo_armada_proto::ports::FromApp::Add { tree_id: "t".into(), port: 8080 } }));
        assert!(!ArmadaConn::use_navigation_line(&Request::AppPort { ticket: "tk".into(), change: olo_armada_proto::ports::FromApp::Bound { id: "p1".into(), revision: 1, local: Some(8080) } }));
        assert!(!ArmadaConn::use_navigation_line(&Request::Port { tree_id: "t".into(), change: olo_armada_proto::ports::Change::Forward { port: 8080, to: "dana".into() } }));
        assert!(!ArmadaConn::use_navigation_line(&Request::ScreenAssign { screen_id: "s1".into(), agent_handle: None }));
        assert!(!ArmadaConn::use_navigation_line(&Request::PinRemove { tree_id: "t".into(), name: "p".into() }));
        assert!(!ArmadaConn::use_navigation_line(&Request::Approve { tree_id: "t".into(), handle: "a".into(), approval_id: "id".into(), choice_index: 1, allow_mode_change: false, reason: None }));
        assert!(ArmadaConn::use_navigation_line(&Request::ReminderAdd { agent_id: None, tree_id: "t".into(), handle: "a".into(), text: "ping".into(), give_now: false, place: None }));
        assert!(!ArmadaConn::use_navigation_line(&Request::ReminderAdd { agent_id: None, tree_id: "t".into(), handle: "a".into(), text: "ping".into(), give_now: true, place: None }));

        // The server holds each callback or probe until the test releases it.
        let (add_seen_tx, add_seen_rx) = std::sync::mpsc::channel();
        let add_seen_tx = Arc::new(std::sync::Mutex::new(Some(add_seen_tx)));
        let (bound_tx, bound_rx) = tokio::sync::watch::channel(false);
        let (batch_seen_tx, batch_seen_rx) = std::sync::mpsc::channel();
        let batch_seen_tx = Arc::new(std::sync::Mutex::new(Some(batch_seen_tx)));
        let (batch_rel_tx, batch_rel_rx) = tokio::sync::watch::channel(false);
        let (status_seen_tx, status_seen_rx) = std::sync::mpsc::channel();
        let status_seen_tx = Arc::new(std::sync::Mutex::new(Some(status_seen_tx)));
        let (status_rel_tx, status_rel_rx) = tokio::sync::watch::channel(false);

        let conn = quic_files_conn(move |mut send, recv| {
            let add_seen_tx = add_seen_tx.clone();
            let bound_tx = bound_tx.clone();
            let mut bound_rx = bound_rx.clone();
            let batch_seen_tx = batch_seen_tx.clone();
            let mut batch_rel_rx = batch_rel_rx.clone();
            let status_seen_tx = status_seen_tx.clone();
            let mut status_rel_rx = status_rel_rx.clone();
            async move {
                let mut reader = tokio::io::BufReader::new(recv);
                let mut first = String::new();
                if reader.read_line(&mut first).await.unwrap_or(0) == 0 {
                    return;
                }
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let Ok(env) = serde_json::from_str::<RpcEnvelope>(line.trim()) else { continue };
                    match &env.request {
                        Request::AppPort { change: olo_armada_proto::ports::FromApp::Add { .. }, .. } => {
                            if let Some(tx) = add_seen_tx.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                            if bound_rx.wait_for(|v| *v).await.is_err() {
                                break;
                            }
                        }
                        Request::AppPort { change: olo_armada_proto::ports::FromApp::Bound { .. }, .. } => {
                            let _ = bound_tx.send(true);
                        }
                        Request::ScreenInventory => {
                            if let Some(tx) = batch_seen_tx.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                            if batch_rel_rx.wait_for(|v| *v).await.is_err() {
                                break;
                            }
                        }
                        Request::DaemonStatus if *batch_rel_rx.borrow() => {
                            if let Some(tx) = status_seen_tx.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                            if status_rel_rx.wait_for(|v| *v).await.is_err() {
                                break;
                            }
                        }
                        _ => {}
                    }
                    let reply = RpcReply::ok(env.id, ResponseData::Ok);
                    let out = serde_json::to_string(&reply).unwrap();
                    if send.write_all(format!("{out}\n").as_bytes()).await.is_err() {
                        break;
                    }
                }
                let _ = send.finish();
            }
        });
        let _nav = conn.open_navigation().expect("open navigation pipes");

        // 2a. AppPort::Bound must arrive and unblock held AppPort::Add without any server timeout.
        let conn_add = conn.clone();
        let add_thread = std::thread::spawn(move || {
            conn_add.call_reply(Request::AppPort { ticket: "tk".into(), change: olo_armada_proto::ports::FromApp::Add { tree_id: "t".into(), port: 8080 } })
        });
        add_seen_rx.recv_timeout(HANG).expect("AppPort::Add reached server");
        let conn_bound = conn.clone();
        let (b_tx, b_rx) = std::sync::mpsc::channel();
        let bound_thread = std::thread::spawn(move || {
            let _ = b_tx.send(conn_bound.call_reply(Request::AppPort { ticket: "tk".into(), change: olo_armada_proto::ports::FromApp::Bound { id: "p1".into(), revision: 1, local: Some(8080) } }));
        });
        let bound_res = b_rx.recv_timeout(HANG).expect("AppPort::Bound must not deadlock behind AppPort::Add");
        assert!(bound_res.unwrap().ok);
        assert!(add_thread.join().unwrap().unwrap().ok);
        let _ = bound_thread.join();

        // Refresh can wait for an external screen probe. The project list must still work.
        let refresh = conn.clone();
        let batch_thread = std::thread::spawn(move || crate::fetch_snapshot(&refresh, None, Some(1)));
        batch_seen_rx.recv_timeout(HANG).expect("the screen inventory reached the host");
        let conn_bound2 = conn.clone();
        let (b2_tx, b2_rx) = std::sync::mpsc::channel();
        let bound2_thread = std::thread::spawn(move || {
            let _ = b2_tx.send(conn_bound2.call_reply(Request::AppPort { ticket: "tk".into(), change: olo_armada_proto::ports::FromApp::Bound { id: "p2".into(), revision: 1, local: Some(8081) } }));
        });
        let bound2_res = b2_rx.recv_timeout(HANG);
        let lists = conn.clone();
        let (read, done) = std::sync::mpsc::channel();
        let listing = std::thread::spawn(move || read.send(lists.call_reply(Request::TreeList)).unwrap());
        let projects = done.recv_timeout(Duration::from_secs(2));
        let _ = batch_rel_tx.send(true);
        let batch_res = batch_thread.join().unwrap();
        listing.join().unwrap();
        let _ = bound2_thread.join();
        assert!(bound2_res.expect("AppPort::Bound must not queue behind cold Refresh lists batch").unwrap().ok);
        assert!(projects.expect("the screen probe blocked the project list").unwrap().ok);
        batch_res.unwrap();

        // 2c. While standalone DaemonStatus is held, both PtyResize (terminal pipe) and
        // TreeList (lists pipe) complete immediately before DaemonStatus is released.
        let conn_st = conn.clone();
        let st_thread = std::thread::spawn(move || conn_st.call_reply(Request::DaemonStatus));
        status_seen_rx.recv_timeout(HANG).expect("DaemonStatus reached server");
        let conn_pty = conn.clone();
        let (p_tx, p_rx) = std::sync::mpsc::channel();
        let pty_thread = std::thread::spawn(move || {
            let _ = p_tx.send(conn_pty.call_reply(Request::PtyResize { view: None, tree_id: "t".into(), handle: "a".into(), cols: 80, rows: 24, cell_w: 8, cell_h: 16 }));
        });
        let conn_list = conn.clone();
        let (l_tx, l_rx) = std::sync::mpsc::channel();
        let list_thread = std::thread::spawn(move || {
            let _ = l_tx.send(conn_list.call_reply(Request::TreeList));
        });
        let pty_res = p_rx.recv_timeout(HANG);
        let list_res = l_rx.recv_timeout(HANG);
        let _ = status_rel_tx.send(true);
        assert!(pty_res.expect("PtyResize must not block behind cold DaemonStatus").unwrap().ok);
        assert!(list_res.expect("TreeList must not block behind cold DaemonStatus").unwrap().ok);
        assert!(st_thread.join().unwrap().unwrap().ok);
        let _ = pty_thread.join();
        let _ = list_thread.join();
    }

    #[test]
    fn timed_out_quic_download_drop_resets_stream_without_leaking_pump() {
        use std::io::Read as _;
        const HANG: Duration = Duration::from_secs(10);

        let (home_seen_tx, home_seen_rx) = std::sync::mpsc::channel();
        let home_seen_tx = Arc::new(std::sync::Mutex::new(Some(home_seen_tx)));
        let (put_stop_sent_tx, put_stop_sent_rx) = std::sync::mpsc::channel();
        let put_stop_sent_tx = Arc::new(std::sync::Mutex::new(Some(put_stop_sent_tx)));
        let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
        let stopped_tx = Arc::new(std::sync::Mutex::new(Some(stopped_tx)));
        let (put_stopped_tx, put_stopped_rx) = std::sync::mpsc::channel();
        let put_stopped_tx = Arc::new(std::sync::Mutex::new(Some(put_stopped_tx)));
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);

        let conn = quic_files_conn_with_window(Some(8 * 1024), move |send, mut recv| {
            let home_seen_tx = home_seen_tx.clone();
            let put_stop_sent_tx = put_stop_sent_tx.clone();
            let stopped_tx = stopped_tx.clone();
            let put_stopped_tx = put_stopped_tx.clone();
            let mut release_rx = release_rx.clone();
            async move {
                let mut hdr_bytes = Vec::new();
                let mut newlines = 0;
                let mut byte = [0u8; 1];
                while newlines < 2 {
                    match recv.read(&mut byte).await {
                        Ok(Some(1)) => {
                            hdr_bytes.push(byte[0]);
                            if byte[0] == b'\n' {
                                newlines += 1;
                            }
                        }
                        _ => return,
                    }
                }
                let is_put = String::from_utf8_lossy(&hdr_bytes).contains("\"put\"");
                if is_put {
                    // Simulate peer sending STOP_SENDING and then stalling without replying.
                    let _ = recv.stop(0u32.into());
                    if let Some(tx) = put_stop_sent_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                } else if let Some(tx) = home_seen_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                // Wait until the client resets/stops its receive half (pump exits cleanly)
                // or the test releases cleanup after timeout.
                tokio::select! {
                    res = send.stopped() => {
                        let target = if is_put { &put_stopped_tx } else { &stopped_tx };
                        if let Some(tx) = target.lock().unwrap().take() {
                            let _ = tx.send(res.is_ok());
                        }
                    }
                    _ = release_rx.wait_for(|v| *v) => {}
                }
            }
        });

        // 1. Timed-out download (`open_files(HomeGet)`): wait until the server has read the
        // header, then time out and drop the local socket; the pump must stop the QUIC stream
        // immediately instead of awaiting `from_peer` forever.
        let mut stream = conn.open_files(olo_armada_proto::files::FileAsk::HomeGet { path: "stalled.txt".into() }).unwrap();
        home_seen_rx.recv_timeout(HANG).expect("server read HomeGet header");
        stream.set_read_timeout(Some(Duration::from_millis(60))).unwrap();
        let mut buf = [0u8; 64];
        let err = stream.read(&mut buf).unwrap_err();
        assert!(matches!(err.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut), "expected read timeout, got {err:?}");
        drop(stream);
        let got_stop = stopped_rx.recv_timeout(HANG);

        // 2. Stalled `Put` after peer `STOP_SENDING`: wait until the server has read the header
        // and sent `recv.stop`, then drop the local socket without calling `StreamCancel`.
        let mut put_stream = conn.open_files(olo_armada_proto::files::FileAsk::Put {
            tree_id: "t".into(),
            handle: "a".into(),
            agent_id: None,
            name: "x.bin".into(),
            size: 64 * 1024,
            confirms: true,
        }).unwrap();
        let _ = std::io::Write::write_all(&mut put_stream, &vec![7u8; 64 * 1024]);
        put_stop_sent_rx.recv_timeout(HANG).expect("server read Put header and sent STOP_SENDING");
        put_stream.set_read_timeout(Some(Duration::from_millis(60))).unwrap();
        let _ = put_stream.read(&mut buf);
        drop(put_stream);
        let got_put_stop = put_stopped_rx.recv_timeout(HANG);

        let _ = release_tx.send(true);
        drop(conn);
        assert!(got_stop.expect("dropping a timed-out QUIC download must stop the QUIC stream instead of leaking the pump"));
        assert!(got_put_stop.expect("dropping a timed-out QUIC Put after STOP_SENDING must stop the QUIC stream instead of leaking the pump"));
    }

    #[test]
    fn quic_account_login_delivers_cancel_frame_on_local_shutdown() {
        use olo_armada_proto::account_login::Kind;
        use std::net::Shutdown;
        const HANG: Duration = Duration::from_secs(10);

        let (hdr_seen_tx, hdr_seen_rx) = std::sync::mpsc::channel();
        let hdr_seen_tx = Arc::new(std::sync::Mutex::new(Some(hdr_seen_tx)));
        let (read_go_tx, read_go_rx) = tokio::sync::watch::channel(false);
        let (frames_tx, frames_rx) = std::sync::mpsc::channel();
        let frames_tx = Arc::new(std::sync::Mutex::new(Some(frames_tx)));

        // Small stream receive window guarantees the final `Kind::Cancel` frame is still
        // buffered in QUIC when the client shuts down and drops its local Unix socketpair.
        let conn = quic_files_conn_with_window(Some(256), move |mut send, mut recv| {
            let hdr_seen_tx = hdr_seen_tx.clone();
            let mut read_go_rx = read_go_rx.clone();
            let frames_tx = frames_tx.clone();
            async move {
                // Keep the server send half open while reading client frames, matching the real
                // daemon's `ACCOUNT_LOGIN` session lifecycle.
                let mut newlines = 0;
                let mut byte = [0u8; 1];
                while newlines < 2 {
                    match recv.read(&mut byte).await {
                        Ok(Some(1)) => {
                            if byte[0] == b'\n' {
                                newlines += 1;
                            }
                        }
                        _ => return,
                    }
                }
                if let Some(tx) = hdr_seen_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                // Wait until client has written Start + Input + Cancel and closed its local socket.
                if read_go_rx.wait_for(|v| *v).await.is_err() {
                    return;
                }
                // Send an Output frame while outbound flow control is still full and the client's
                // local reader is closed (triggering EPIPE on `to_app` in the client pump), then
                // verify `STOP_SENDING(0)` arrives BEFORE granting receive credit on `recv`.
                let mut out_frame = Vec::new();
                Kind::Output.send(&mut out_frame, b"prompt> ").unwrap();
                if let Err(e) = send.write_all(&out_frame).await {
                    if let Some(tx) = frames_tx.lock().unwrap().take() {
                        let _ = tx.send(Err(format!("peer Output write failed: {e}")));
                    }
                    return;
                }
                match tokio::time::timeout(HANG, send.stopped()).await {
                    Ok(Ok(Some(code))) if code == 0u32.into() => {}
                    other => {
                        if let Some(tx) = frames_tx.lock().unwrap().take() {
                            let _ = tx.send(Err(format!("expected STOP_SENDING(0) while withholding receive credit, got {other:?}")));
                        }
                        return;
                    }
                }
                let mut raw = Vec::new();
                let mut buf = [0u8; 512];
                let res: Result<(), String> = loop {
                    match recv.read(&mut buf).await {
                        Ok(Some(n)) => raw.extend_from_slice(&buf[..n]),
                        Ok(None) => break Ok(()),
                        Err(e) => break Err(e.to_string()),
                    }
                };
                if let Some(tx) = frames_tx.lock().unwrap().take() {
                    let _ = tx.send(res.map(|()| raw));
                }
            }
        });

        let mut stream = conn.open_login("tk-1".into(), olo_armada_proto::CliKind::Claude, None).unwrap();
        hdr_seen_rx.recv_timeout(HANG).expect("ACCOUNT_LOGIN header reached QUIC server");
        Kind::Start.send(&mut stream, &[]).unwrap();
        Kind::Input.send(&mut stream, &vec![b'x'; 1024]).unwrap();
        Kind::Cancel.send(&mut stream, &[]).unwrap();
        let _ = stream.shutdown(Shutdown::Both);
        drop(stream);
        let _ = read_go_tx.send(true);

        let raw = frames_rx
            .recv_timeout(HANG)
            .expect("server finished reading ACCOUNT_LOGIN")
            .expect("ACCOUNT_LOGIN stream must stop recv on local EPIPE and finish send gracefully");
        let mut cursor = std::io::Cursor::new(raw);
        let mut kinds = Vec::new();
        while let Ok((kind, _)) = Kind::read(&mut cursor) {
            kinds.push(kind);
        }
        drop(conn);
        assert_eq!(kinds, vec![Kind::Start, Kind::Input, Kind::Cancel], "peer must receive final Kind::Cancel after local shutdown");
    }

    #[test]
    fn quic_finish_send_stop_recv_peer_reset_closes_app_reader_with_writer_open() {
        use olo_armada_proto::account_login::Kind;
        use std::io::Read as _;
        const HANG: Duration = Duration::from_secs(10);

        let (ready_seen_tx, ready_seen_rx) = tokio::sync::watch::channel(false);
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        let conn = quic_files_conn_with_window(None, move |mut send, mut recv| {
            let mut ready_seen_rx = ready_seen_rx.clone();
            let mut done_rx = done_rx.clone();
            async move {
                let mut newlines = 0;
                let mut byte = [0u8; 1];
                while newlines < 2 {
                    match recv.read(&mut byte).await {
                        Ok(Some(1)) => {
                            if byte[0] == b'\n' {
                                newlines += 1;
                            }
                        }
                        _ => return,
                    }
                }
                let mut ready = Vec::new();
                Kind::Output.send(&mut ready, b"ready").unwrap();
                if send.write_all(&ready).await.is_err() {
                    return;
                }
                if tokio::time::timeout(HANG, ready_seen_rx.wait_for(|v| *v)).await.is_err() {
                    return;
                }
                // Reset only the peer send half while keeping the stream receive half and
                // connection alive (matching an idle two-way channel whose peer aborts).
                let _ = send.reset(1u32.into());
                let _ = tokio::time::timeout(HANG, done_rx.wait_for(|v| *v)).await;
            }
        });

        let mut reader = conn.open_login("tk-1".into(), olo_armada_proto::CliKind::Claude, None).unwrap();
        // Keep the local write half open, as keys_channel, file_manager, and presence do.
        let _keep_writer_open = reader.try_clone().unwrap();
        reader.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let (kind, payload) = Kind::read(&mut reader).expect("client must read initial Output frame before peer reset");
        assert_eq!((kind, payload.as_slice()), (Kind::Output, b"ready".as_slice()));
        let _ = ready_seen_tx.send(true);

        let mut buf = [0u8; 64];
        let eof = reader.read(&mut buf);
        let _ = done_tx.send(true);
        drop(_keep_writer_open);
        drop(reader);
        drop(conn);
        assert!(matches!(eof, Ok(0)), "peer QUIC stream reset must close to_app promptly even while app writer stays open, got {eof:?}");
    }

    #[test]
    fn local_unix_call_within_enforces_one_absolute_deadline_against_slow_drip() {
        use std::ffi::OsStr;
        use std::io::{BufRead as _, Write as _};
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::io::AsRawFd as _;

        let dir = crate::test_dir::TestDir::new("local-abs");
        let sock = dir.join("d.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();

        // Interior NUL in a socket path must be rejected rather than silently truncating to `sock`,
        // while staying strictly below `sun_path.len()` so only `bytes.contains(&0)` triggers.
        let mut nul_bytes = sock.as_os_str().as_bytes().to_vec();
        nul_bytes.push(0);
        nul_bytes.push(b'x');
        let sun_path_len = std::mem::size_of_val(&unsafe { std::mem::zeroed::<libc::sockaddr_un>() }.sun_path);
        assert!(nul_bytes.len() < sun_path_len, "interior-NUL test path ({} bytes) must stay below sun_path cap ({sun_path_len})", nul_bytes.len());
        let nul_path = std::path::PathBuf::from(OsStr::from_bytes(&nul_bytes));
        let nul_conn = Arc::new(ArmadaConn::LocalUnix { sock_path: nul_path, user: dana_user(), next_id: Arc::default(), wait: ANSWER_WAIT });
        let nul_err = nul_conn.call_within(Request::DaemonStatus, Duration::from_millis(120)).expect_err("interior NUL socket path must be rejected");
        assert!(nul_err.contains("invalid socket path"), "expected invalid socket path error, got: {nul_err}");

        let req_read = Arc::new(AtomicBool::new(false));
        let req_read_s = req_read.clone();
        let srv = std::thread::spawn(move || {
            let mut pfd = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let ready = unsafe { libc::poll(&mut pfd, 1, 5_000) };
            assert!(ready > 0, "mock listener timed out waiting for client connect");
            let Ok((mut stream, _)) = listener.accept() else { return };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).is_ok() && serde_json::from_str::<RpcEnvelope>(req_line.trim()).is_ok() {
                req_read_s.store(true, Ordering::SeqCst);
            }
            // Drip 1 space byte every 75 ms (each step < 120 ms, total 450 ms > 120 ms).
            // A naive SO_RCVTIMEO restarts on every byte and never enforces the 120 ms deadline.
            for _ in 0..6 {
                std::thread::sleep(Duration::from_millis(75));
                if stream.write_all(b" ").is_err() {
                    break;
                }
            }
        });

        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user: dana_user(), next_id: Arc::default(), wait: ANSWER_WAIT });
        let started = Instant::now();
        let res = conn.call_within(Request::DaemonStatus, Duration::from_millis(120));
        let elapsed = started.elapsed();
        let _ = srv.join();
        assert!(req_read.load(Ordering::SeqCst), "mock server must have received and parsed the client RPC request");
        let err = res.expect_err("slow-drip peer must time out under 120 ms deadline");
        assert!(err.contains("didn’t answer"), "expected deadline timeout error, got: {err}");
        assert!(elapsed >= Duration::from_millis(100) && elapsed < Duration::from_millis(320), "LocalUnix call_within must enforce one absolute 120 ms deadline, elapsed={elapsed:?}");
    }
}
