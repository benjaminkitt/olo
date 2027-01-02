//! Native Rust SSH transport (`russh` + `ssh2-config`) for reaching remote Rex
//! servers without shelling out to `ssh`.
//!
//! Features:
//! - Honors `~/.ssh/config` (`HostName`, `User`, `Port`, `IdentityFile`, `ProxyCommand`)
//! - Connects to Olo Passwords' `SSH_AUTH_SOCK` (or a user-selected custom socket)
//!   and reports agent availability + loaded key count
//! - Native askpass callback ([`SshAskpass`]) for `known_hosts` verification,
//!   key passphrases, passwords, and keyboard-interactive 2FA prompts
//! - Opens `direct-streamlocal@openssh.com` to remote Rex Unix sockets, falling
//!   back to `rex __internal dial-stdio` over an SSH exec channel
//! - Pools authenticated SSH sessions so `/api/control` and all `/api/data`
//!   streams multiplex over a single SSH connection!

use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io::{self, BufReader},
    net::Ipv6Addr,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use russh::{
    MethodKind,
    client::{self, AuthResult, Handle, KeyboardInteractiveAuthResponse},
    keys::{
        PublicKeyOrCertificate,
        agent::{AgentIdentity, client::AgentClient},
        known_hosts::{check_known_hosts_identity_path, known_hosts_path, learn_known_hosts_path},
        load_secret_key,
    },
};
use ssh2_config::{ParseRule, SshConfig};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::Mutex,
};
use zeroize::Zeroizing;

use crate::{error::RexError, transport::AsyncReadWrite};

mod jump;

/// Non-blocking warning emitted when an SSH or QUIC connection succeeds using
/// classical or legacy cryptography (non-ML-KEM KEX, 128-bit cipher, weak
/// RSA/DSA key, or a pre-upgrade Rex QUIC helper).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WeakCryptoNotice {
    pub dedup_key: String,
    pub title: String,
    pub body: String,
}

type WeakCryptoHook = Arc<dyn Fn(WeakCryptoNotice) + Send + Sync>;

static WEAK_CRYPTO_HOOK: std::sync::LazyLock<std::sync::RwLock<Option<WeakCryptoHook>>> = std::sync::LazyLock::new(|| std::sync::RwLock::new(None));

/// Register a callback invoked whenever an SSH or QUIC connection uses weaker
/// legacy cryptography (e.g. desktop notifications in Olo Rex Client).
pub fn set_weak_crypto_hook(hook: Option<WeakCryptoHook>) {
    *WEAK_CRYPTO_HOOK.write().unwrap_or_else(|e| e.into_inner()) = hook;
}

fn emit_weak_crypto(notice: WeakCryptoNotice) {
    tracing::warn!(dedup = %notice.dedup_key, "{}: {}", notice.title, notice.body);
    let hook = WEAK_CRYPTO_HOOK.read().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(cb) = hook {
        cb(notice);
    }
}

fn weak_public_key_label(pk: &russh::keys::PublicKey) -> Option<String> {
    match pk.key_data() {
        russh::keys::ssh_key::public::KeyData::Dsa(_) => Some("DSA (1024-bit)".into()),
        russh::keys::ssh_key::public::KeyData::Rsa(rsa) => olo_pqc::weak_rsa_label(olo_pqc::rsa_modulus_bits(rsa.n().as_bytes())),
        _ => None,
    }
}

fn weak_ssh_session_notice(host: &str, kex: &str, cipher: &str) -> Option<WeakCryptoNotice> {
    let pq_kex = olo_pqc::is_pq_ssh_kex(kex);
    let strong_cipher = olo_pqc::is_strong_ssh_cipher(cipher);
    if pq_kex && strong_cipher {
        return None;
    }
    let (title, body) = match (pq_kex, strong_cipher) {
        (false, false) => (
            format!("Weak SSH encryption on {host}"),
            format!("Connected using classical {kex} and 128-bit {cipher} because this host does not yet support post-quantum ML-KEM or 256-bit ciphers. Your connection was not blocked."),
        ),
        (false, true) => (
            format!("Classical SSH encryption on {host}"),
            format!("Connected using {kex} instead of post-quantum ML-KEM (requires OpenSSH 9.9+ on the remote host). Your connection was not blocked."),
        ),
        (true, false) => (format!("128-bit SSH cipher on {host}"), format!("Connected using {cipher} because this host did not negotiate a 256-bit cipher. Your connection was not blocked.")),
        (true, true) => unreachable!(),
    };
    Some(WeakCryptoNotice { dedup_key: format!("ssh-alg:{host}:{kex}:{cipher}"), title, body })
}

/// Parsed SSH target (`[user@]host[:port][/remote/socket.sock]`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct SshTarget {
    pub host: String,
    pub user: Option<String>,
    pub port: Option<u16>,
    /// Optional explicit remote Unix socket path; if `None`, discovers or runs
    /// `rex __internal dial-stdio`.
    pub socket_path: Option<String>,
    /// Optional explicit SSH agent socket path overriding `SSH_AUTH_SOCK`.
    pub agent_socket: Option<PathBuf>,
    /// Sign in with this key of the agent's alone (its SHA-256
    /// fingerprint, as [`AgentKey::fingerprint`] has it): the person chose
    /// it. A server lets a client try only so many keys (OpenSSH: six),
    /// so with many keys in the agent the right one may never be offered.
    pub only_key: Option<String>,
    /// Sign in with keys or not at all: no password or other question is
    /// put to the person (root, tried to set a host up).
    pub keys_only: bool,
    /// Read this file in place of `~/.ssh/config`, as ssh's own `-F`
    /// does: no other config file is read, and no `ProxyCommand` but
    /// this file's is followed (`/dev/null`: none). Nothing of the
    /// person's sets it: tests do, so that a dial of theirs reads
    /// nothing of the account's and starts no program of its config.
    /// It is set in the process only, never read from a record or a
    /// file.
    #[serde(skip)]
    pub config_file: Option<PathBuf>,
    /// Opt in to the experimental client's native SSH jump routing.
    /// A saved or remote host record cannot grant itself permission.
    #[serde(skip)]
    pub allow_proxy_jump: bool,
}

impl SshTarget {
    /// The same host as root, signed in with keys alone (`key`: only that
    /// one of the agent's): for setting the host up, never for a
    /// connection that is kept.
    pub fn as_root(&self, key: Option<String>) -> SshTarget {
        SshTarget { user: Some("root".to_owned()), socket_path: None, only_key: key, keys_only: true, ..self.clone() }
    }

    pub fn parse(raw: &str) -> Result<Self, RexError> {
        let s = raw.trim().strip_prefix("ssh://").unwrap_or(raw.trim());
        if s.is_empty() {
            return Err(RexError::InvalidEndpoint("empty ssh target".to_owned()));
        }
        let (authority, socket_path) = match s.find('/') {
            Some(idx) => (&s[..idx], Some(s[idx..].to_owned())),
            None => (s, None),
        };
        let (user, host_port) = match authority.rsplit_once('@') {
            Some((u, hp)) => (Some(u.to_owned()), hp),
            None => (None, authority),
        };
        let invalid = || RexError::InvalidEndpoint(format!("invalid SSH authority in {raw}"));
        if authority.chars().any(|c| c.is_whitespace() || c.is_control()) || user.as_deref() == Some("") {
            return Err(invalid());
        }
        let (host, port) = if let Some(bracketed) = host_port.strip_prefix('[') {
            let (host, suffix) = bracketed.split_once(']').ok_or_else(invalid)?;
            host.parse::<Ipv6Addr>().map_err(|_| invalid())?;
            let port = if suffix.is_empty() { None } else { Some(suffix.strip_prefix(':').ok_or_else(invalid)?) };
            (host, port)
        } else if host_port.parse::<Ipv6Addr>().is_ok() {
            (host_port, None)
        } else {
            host_port.split_once(':').map_or((host_port, None), |(host, port)| (host, Some(port)))
        };
        if host.is_empty() || host.contains(['[', ']']) || host.starts_with('-') {
            return Err(invalid());
        }
        let port = port.map(|p| p.parse::<u16>()).transpose().map_err(|_| invalid())?;
        if port == Some(0) {
            return Err(invalid());
        }
        let host = host.to_owned();
        let socket_path = socket_path.filter(|s| s != "/");
        Ok(Self { host, user, port, socket_path, agent_socket: None, only_key: None, keys_only: false, config_file: None, allow_proxy_jump: false })
    }

    pub fn display(&self) -> String {
        let mut s = String::from("ssh://");
        if let Some(u) = &self.user {
            s.push_str(u);
            s.push('@');
        }
        s.push_str(&crate::transport::authority_host(&self.host));
        if let Some(p) = self.port {
            s.push(':');
            s.push_str(&p.to_string());
        }
        if let Some(sp) = &self.socket_path {
            s.push_str(sp);
        }
        s
    }
}

/// Interactive authentication & host-key verification prompt callback implemented
/// by the Olo UI (native sheets) or headless test stubs.
pub trait SshAskpass: Send + Sync + std::fmt::Debug {
    /// Ask whether to trust an unknown SSH host key. A known key that changes is refused.
    fn confirm_host_key(&self, host: &str, port: u16, fingerprint: &str, key_type: &str, changed: bool) -> bool;

    /// Ask for a passphrase or password (`echo = false` for secrets).
    fn prompt_secret(&self, title: &str, prompt: &str, echo: bool) -> Option<Zeroizing<String>>;

    /// Only the verified destination's SSH password request reaches
    /// this method. An interactive challenge can use any title it wants.
    fn prompt_password(&self, _peer: &Verified, prompt: &str) -> Option<Zeroizing<String>> {
        self.prompt_secret("SSH Password", prompt, false)
    }

    /// The key agent was asked to sign for `host` and has not answered
    /// for a moment (`waiting`: it may be locked, or asking the person),
    /// or has now. Called on the connection's task: note it and return.
    fn waiting_for_agent(&self, _host: &str, _waiting: bool) {}

    /// Show the host's sign-in instructions while login is pending.
    /// Dropping the returned handle dismisses them, even after a timeout.
    fn login_notice(&self, _host: &str, _message: &str) -> Option<Box<dyn Send>> {
        None
    }
}

/// How long the key agent has to sign before the app is told it is
/// being waited for.
const AGENT_SLOW: Duration = Duration::from_secs(3);

/// What the selected agent reported during a refused sign-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentIssue {
    Unavailable,
    Empty,
}

/// Live status of an SSH agent socket (Olo Passwords or custom agent).
#[derive(Debug, Clone, Default)]
pub struct AgentStatus {
    pub socket_path: Option<PathBuf>,
    pub reachable: bool,
    pub key_count: usize,
    pub key_comments: Vec<String>,
    /// Its keys, as a person would choose among them.
    pub keys: Vec<AgentKey>,
    pub error: Option<String>,
}

/// A key the agent holds: its name there (a key's comment; in Olo
/// Passwords, the item's), its kind, and its fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentKey {
    pub name: String,
    /// "ED25519", "RSA", "ECDSA".
    pub kind: String,
    /// `SHA256:…`, as `ssh-keygen -l` and a server's log show it.
    pub fingerprint: String,
}

impl AgentKey {
    fn of(identity: &AgentIdentity) -> AgentKey {
        let (name, key) = match identity {
            AgentIdentity::PublicKey { key, comment } => (comment.clone(), key.clone()),
            AgentIdentity::Certificate { certificate, comment } => (comment.clone(), russh::keys::PublicKey::from(certificate.public_key().clone())),
        };
        let kind = match key.algorithm().as_str() {
            a if a.contains("ed25519") => "ED25519".to_owned(),
            a if a.contains("rsa") => "RSA".to_owned(),
            a if a.contains("ecdsa") => "ECDSA".to_owned(),
            other => other.to_owned(),
        };
        AgentKey { name, kind, fingerprint: key.fingerprint(russh::keys::HashAlg::Sha256).to_string() }
    }
}

/// Resolve the preferred SSH agent socket path: explicit override → `SSH_AUTH_SOCK`
/// → Olo Passwords' own SSH agent socket (`olo_xdg::ssh_agent_socket()`).
pub fn resolve_agent_socket(override_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = override_path
        && !p.as_os_str().is_empty()
    {
        return Some(p.to_path_buf());
    }
    if let Ok(env_sock) = std::env::var("SSH_AUTH_SOCK")
        && !env_sock.is_empty()
    {
        let p = PathBuf::from(env_sock);
        if p.exists() {
            return Some(p);
        }
    }
    let olo_sock = olo_xdg::ssh_agent_socket();
    if olo_sock.exists() {
        return Some(olo_sock);
    }
    None
}

/// Inspect an SSH agent socket to report reachability, key count, and comments.
pub async fn inspect_ssh_agent(override_path: Option<&Path>) -> AgentStatus {
    let Some(sock) = resolve_agent_socket(override_path) else {
        return AgentStatus { error: Some("No SSH agent socket found".to_owned()), ..Default::default() };
    };
    let query = async {
        match AgentClient::connect_uds(&sock).await {
            Ok(mut client) => match client.request_identities().await {
                Ok(ids) => {
                    let comments = ids
                        .iter()
                        .map(|id| match id {
                            AgentIdentity::PublicKey { comment, .. } => comment.clone(),
                            AgentIdentity::Certificate { comment, .. } => comment.clone(),
                        })
                        .collect::<Vec<_>>();
                    AgentStatus { socket_path: Some(sock.clone()), reachable: true, key_count: ids.len(), key_comments: comments, keys: ids.iter().map(AgentKey::of).collect(), error: None }
                }
                Err(e) => AgentStatus { socket_path: Some(sock.clone()), reachable: true, error: Some(format!("agent list failed: {e}")), ..Default::default() },
            },
            Err(e) => AgentStatus { socket_path: Some(sock.clone()), reachable: false, error: Some(format!("connect failed: {e}")), ..Default::default() },
        }
    };
    tokio::time::timeout(Duration::from_secs(5), query).await.unwrap_or_else(|_| AgentStatus { socket_path: Some(sock), error: Some("SSH agent timed out".into()), ..Default::default() })
}

type LoginNotice = std::sync::Mutex<Option<Box<dyn Send>>>;

#[derive(Clone)]
struct Prompts {
    ui: Arc<dyn SshAskpass>,
    waiting: tokio::sync::watch::Sender<bool>,
    notice: std::sync::Weak<LoginNotice>,
}

impl Prompts {
    fn message(&self, host: &str, text: &str) {
        if let Some(slot) = self.notice.upgrade()
            && let Some(note) = self.ui.login_notice(host, text)
        {
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(note);
        }
    }

    async fn ask<T: Send + 'static>(&self, prompt: impl FnOnce(&dyn SshAskpass) -> T + Send + 'static) -> Result<T, tokio::task::JoinError> {
        let ui = self.ui.clone();
        self.waiting.send_replace(true);
        let result = tokio::task::spawn_blocking(move || prompt(ui.as_ref())).await;
        self.waiting.send_replace(false);
        result
    }

    async fn secret(&self, title: &str, message: &str, echo: bool) -> Result<Zeroizing<String>, RexError> {
        let (title, message) = (title.to_owned(), message.to_owned());
        self.ask(move |ui| ui.prompt_secret(&title, &message, echo)).await.map_err(|e| RexError::Ssh(e.to_string()))?.ok_or_else(cancelled)
    }
}

/// An answer from the key agent, the app told while it is slow to come
/// (and that it has come, or that the asking was given up). The
/// connection's deadline waits meanwhile, as it does while the person
/// reads a question: an agent that is locked answers when it is
/// unlocked, and the host's own patience bounds the wait.
async fn signed<T>(prompts: Option<&Prompts>, host: &str, sign: impl Future<Output = T>) -> T {
    struct Told<'a>(Option<&'a Prompts>, &'a str);
    impl Drop for Told<'_> {
        fn drop(&mut self) {
            if let Some(p) = self.0 {
                p.ui.waiting_for_agent(self.1, false);
                p.waiting.send_replace(false);
            }
        }
    }
    tokio::pin!(sign);
    tokio::select! {
        biased;
        answer = &mut sign => return answer,
        _ = tokio::time::sleep(AGENT_SLOW) => {}
    }
    let _told = Told(prompts, host);
    if let Some(p) = prompts {
        p.ui.waiting_for_agent(host, true);
        p.waiting.send_replace(true);
    }
    sign.await
}

// Network deadlines pause while the person is reading a sheet. The caller
// keeps the watch sender alive throughout the handshake, even without a UI.
async fn network_timeout<T>(limit: Duration, waiting: &mut tokio::sync::watch::Receiver<bool>, operation: impl Future<Output = Result<T, RexError>>) -> Result<T, RexError> {
    tokio::pin!(operation);
    let mut remaining = limit;
    loop {
        let paused = *waiting.borrow_and_update();
        let start = tokio::time::Instant::now();
        tokio::select! {
            result = &mut operation => return result,
            _ = tokio::time::sleep(remaining), if !paused => return Err(RexError::Timeout),
            _ = waiting.changed() => {}
        }
        if !paused {
            remaining = remaining.saturating_sub(start.elapsed());
        }
    }
}

struct SshClientHandler {
    host: String,
    port: u16,
    user: String,
    askpass: Option<Prompts>,
    known_hosts: Option<std::path::PathBuf>,
    /// How long the host's TCP connection took to open: a round trip
    /// of its link, near enough ([`next_window`]). Not known through a
    /// `ProxyCommand`.
    round_trip: Option<Duration>,
    /// What has come from the host on all channels, and since when it
    /// is counted: the link's rate, taken over a stretch
    /// ([`Self::adjust_window`]).
    came: (std::time::Instant, u64),
    /// The window stays what it began as (`OLO_REX_SSH_WINDOW`, for
    /// measuring).
    fixed: bool,
    /// The host's agent relay, where it has one.
    agent: AgentCell,
    /// The host's key once it was checked, where it went (primary only;
    /// secondary connections get a private cell and never overwrite the
    /// primary target's verified key).
    verified: KeyCell,
    /// When `Some`, secondary connections strictly require this exact OpenSSH
    /// host key (the one verified by the primary connection) instead of
    /// trusting any other known host or prompting `askpass` (Finding 6).
    expected_key: Option<String>,
}

/// A forwarded agent connection (a program on the host asks its
/// `SSH_AUTH_SOCK`): each message, its length and then it, is answered
/// through the live relay cell, observing revocation (`set_agent(None)` or a
/// newer grant generation) or host-identity mismatch before every request.
async fn relay_agent(stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin, cell: AgentCell, expected_gen: u64, verified: KeyCell) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut from, mut to) = tokio::io::split(stream);
    loop {
        let mut len = [0u8; 4];
        if from.read_exact(&mut len).await.is_err() {
            return;
        }
        let len = u32::from_be_bytes(len) as usize;
        if len == 0 || len > AGENT_MESSAGE_MOST {
            return;
        }
        let mut message = vec![0u8; len];
        if from.read_exact(&mut message).await.is_err() {
            return;
        }
        let relay = {
            let slot = cell.lock().unwrap_or_else(|e| e.into_inner());
            if slot.generation != expected_gen {
                return;
            }
            if let Some(exp) = &slot.expected {
                let got = verified.lock().unwrap_or_else(|e| e.into_inner());
                if got.as_ref() != Some(exp) {
                    return;
                }
            }
            match slot.relay.clone() {
                Some(r) => r,
                None => return,
            }
        };
        // (A failure is a message of its own: one byte, 5.)
        let answer = tokio::task::spawn_blocking(move || relay(&message)).await.ok().flatten().unwrap_or_else(|| vec![5]);
        // Re-verify grant generation and pinned identity after the potentially
        // blocking Passwords approval so a late reply is never delivered after
        // revocation.
        let still_valid = {
            let slot = cell.lock().unwrap_or_else(|e| e.into_inner());
            slot.generation == expected_gen && slot.relay.is_some() && slot.expected.as_ref().is_none_or(|exp| verified.lock().unwrap_or_else(|e| e.into_inner()).as_ref() == Some(exp))
        };
        if !still_valid {
            return;
        }
        let mut framed = (answer.len() as u32).to_be_bytes().to_vec();
        framed.extend_from_slice(&answer);
        if to.write_all(&framed).await.is_err() || to.flush().await.is_err() {
            return;
        }
    }
}

/// The least and the most a host may send on a channel before it is
/// told to go on, and where a far host's connection begins (a near
/// one's begins at the most, as russh's own does).
const WINDOW_LEAST: u32 = 16 * 1024;
const WINDOW_MOST: u32 = 2 * 1024 * 1024;
const WINDOW_FAR: u32 = 64 * 1024;

/// How much a host may send on a channel before it is told to go on
/// (the channel's window), from the rate at which its link has just
/// been bringing things (`rate`, bytes a second, over a stretch in
/// which a window was used up) and the link's round trip.
///
/// What the host has been let send is on its way whatever happens
/// next: on one connection everything else waits behind it (another
/// terminal, a key's answer, the word that a command is over), for the
/// window's size over the link's rate. Beside a flood on a link of
/// 30,000 bytes a second a small request waited more than 40 s with
/// russh's window of 2 MiB, 1.2 to 1.8 s with 64 kB and 0.1 to 0.5 s
/// with 16 kB (measured, 2026-11-23: HACKING, Rex, "A flood that
/// doesn't hold the link"). And a window too small for the link holds
/// the host back: it sends what it may, and waits to be told to go on
/// (a window is topped up when half of it has come, so one under two
/// round trips' worth of the link runs dry before the top-up is
/// there).
///
/// So the window is what the link brings in a quarter of a second, or
/// in three round trips where that is longer: enough that the host
/// never waits for leave, and no more on its way than that holds
/// anything else up for. No more than four times, nor less than half,
/// what it was, at a step (a rate measured while the host was waiting
/// for leave is the window's own, not the link's: it grows by steps
/// until the link is the bound).
fn next_window(window: u32, rate: f64, round_trip: Duration) -> u32 {
    let held = Duration::from_millis(250).max(round_trip * 3).as_secs_f64();
    let wanted = (rate * held).clamp(f64::from(window) / 2.0, f64::from(window) * 4.0);
    (wanted as u32).clamp(WINDOW_LEAST, WINDOW_MOST)
}

impl client::Handler for SshClientHandler {
    type Error = russh::Error;

    async fn auth_banner(&mut self, banner: &str, _: &mut client::Session) -> Result<(), Self::Error> {
        if let Some(prompts) = &self.askpass {
            prompts.message(&self.host, banner);
        }
        Ok(())
    }

    async fn check_server_key(&mut self, server_public_key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let known_hosts = self.known_hosts.as_deref().ok_or(russh::keys::Error::NoHomeDir)?;
        let host_is_known = check_known_hosts_identity_path(&self.host, self.port, server_public_key, known_hosts)?;
        let pubkey = server_public_key.public_key();

        let openssh_key = pubkey.to_openssh().ok().map(|key| key.split_whitespace().take(2).collect::<Vec<_>>().join(" "));
        let verified = |openssh_key: Option<&str>| {
            if let Some(key) = openssh_key {
                *self.verified.lock().unwrap_or_else(|e| e.into_inner()) = Some(Verified { hostname: self.host.clone(), port: self.port, user: self.user.clone(), key: key.to_owned() });
            }
        };
        if let Some(expected) = &self.expected_key {
            if openssh_key.as_deref() == Some(expected.as_str()) {
                verified(openssh_key.as_deref());
                return Ok(true);
            }
            tracing::warn!("rejecting secondary SSH connection to {}:{}: host key does not match primary connection", self.host, self.port);
            return Ok(false);
        }
        match host_is_known {
            true => {
                verified(openssh_key.as_deref());
                if let Some(alg) = weak_public_key_label(&pubkey) {
                    emit_weak_crypto(WeakCryptoNotice {
                        dedup_key: format!("ssh-host-key:{}:{}", self.host, self.port),
                        title: format!("Weak SSH host key on {}", self.host),
                        body: format!("This server identifies itself with a legacy {alg} host key. Your connection was not blocked."),
                    });
                }
                Ok(true)
            }
            false => {
                let fp = pubkey.fingerprint(russh::keys::HashAlg::Sha256).to_string();
                let kt = pubkey.algorithm().to_string();
                if let Some(ask) = &self.askpass {
                    let (host, port) = (self.host.clone(), self.port);
                    let ok = ask.ask(move |ui| ui.confirm_host_key(&host, port, &fp, &kt, false)).await.map_err(io::Error::other)?;
                    if ok {
                        // The file may have changed while the prompt was open.
                        if !check_known_hosts_identity_path(&self.host, self.port, server_public_key, known_hosts)? {
                            learn_known_hosts_path(&self.host, self.port, &pubkey, known_hosts)?;
                        }
                        verified(openssh_key.as_deref());
                        if let Some(alg) = weak_public_key_label(&pubkey) {
                            emit_weak_crypto(WeakCryptoNotice {
                                dedup_key: format!("ssh-host-key:{}:{}", self.host, self.port),
                                title: format!("Weak SSH host key on {}", self.host),
                                body: format!("This server identifies itself with a legacy {alg} host key. Your connection was not blocked."),
                            });
                        }
                    }
                    Ok(ok)
                } else {
                    tracing::warn!("rejecting unknown SSH host key for {}:{} ({fp})", self.host, self.port);
                    Ok(false)
                }
            }
        }
    }

    async fn kex_done(&mut self, _shared_secret: Option<&[u8]>, names: &russh::Names, _session: &mut client::Session) -> Result<(), Self::Error> {
        // Primary connections only so multiplexed secondary streams don't duplicate warnings.
        if self.expected_key.is_none()
            && let Some(notice) = weak_ssh_session_notice(&self.host, names.kex.as_ref(), names.cipher.as_ref())
        {
            emit_weak_crypto(notice);
        }
        Ok(())
    }

    /// The host's SSH server opens an agent connection: taken only
    /// where this host has been given a relay matching this handle's verified
    /// identity (a server that opens one unasked, after the person took the
    /// host's leave back, or on a different account/host key is refused), and
    /// answered through the live cell so later revocation ends active streams.
    async fn server_channel_open_agent_forward(&mut self, channel: russh::Channel<client::Msg>, reply: client::ChannelOpenHandle, _session: &mut client::Session) -> Result<(), Self::Error> {
        let allowed_gen = {
            let slot = self.agent.lock().unwrap_or_else(|e| e.into_inner());
            let identity_ok = slot.expected.as_ref().is_none_or(|exp| self.verified.lock().unwrap_or_else(|e| e.into_inner()).as_ref() == Some(exp));
            (slot.relay.is_some() && identity_ok).then_some(slot.generation)
        };
        match allowed_gen {
            Some(relay_gen) => {
                reply.accept().await;
                tokio::spawn(relay_agent(channel.into_stream(), self.agent.clone(), relay_gen, self.verified.clone()));
            }
            None => reply.reject(russh::ChannelOpenFailure::AdministrativelyProhibited).await,
        }
        Ok(())
    }

    /// A channel's window was topped up (half of it had come): what
    /// the next top-ups go to, for every channel of the connection
    /// ([`next_window`]; the vendored russh takes the answer, where the
    /// published one asked and didn't listen).
    fn adjust_window(&mut self, _channel: russh::ChannelId, window: u32) -> u32 {
        if self.fixed {
            return window;
        }
        let now = std::time::Instant::now();
        let round_trip = self.round_trip.unwrap_or(Duration::from_millis(100));
        // The link's rate, over a stretch and all channels together
        // (not from one top-up to the next: what the link brings is
        // read in pieces of many packets, whose top-ups come
        // microseconds apart whatever the link's rate; taken one by
        // one they sent the window of a link of 300,000 bytes a second
        // to its most, with seven seconds of flood on its way:
        // measured). A stretch in which little came says nothing of
        // the link, and one that began long ago began in quiet.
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

    /// (Counted for the link's rate: [`Self::adjust_window`].)
    async fn data(&mut self, _channel: russh::ChannelId, data: &[u8], _session: &mut client::Session) -> Result<(), Self::Error> {
        self.came.1 += data.len() as u64;
        Ok(())
    }
}

/// Pool of live authenticated SSH sessions keyed by target, allowing `/api/control`
/// and every `/api/data` stream for a remote host to share one SSH connection.
/// Answers one message of the SSH agent protocol for a host's programs
/// (`None`: a failure). It may take as long as a person takes to say
/// yes: it is run off the connection's own thread.
pub type AgentRelay = Arc<dyn Fn(&[u8]) -> Option<Vec<u8>> + Send + Sync>;

/// A host's relay, its monotonic grant generation, and the authenticated host
/// identity pinned when it was granted ([`SshSessionPool::set_agent`]): looked
/// at when the host's SSH server opens an agent connection and on every message
/// on an already-open stream, so revocation or an alias redirect counts at once.
#[derive(Default)]
struct AgentSlot {
    relay: Option<AgentRelay>,
    generation: u64,
    expected: Option<Verified>,
    /// The installation and saved host that own an OTalk offer.
    app_offer: Option<[u8; 16]>,
}

type AgentCell = Arc<std::sync::Mutex<AgentSlot>>;

/// The connection shares its relay, but this report belongs only to the current attempt.
#[derive(Default)]
struct AttemptAgent<'a> {
    relay: AgentCell,
    issue: Option<&'a mut Option<AgentIssue>>,
}

/// The most an agent message may be (OpenSSH's own limit).
const AGENT_MESSAGE_MOST: usize = 256 * 1024;

/// Maximum byte length accepted for the single-line `agent.sock` path printed
/// by [`AGENT_KEPT`] before rejecting unbounded remote output.
const AGENT_PATH_MAX: usize = 4096;

/// Distinct exit status returned by [`AGENT_KEPT`] when `$SSH_AUTH_SOCK` is
/// absent (server refused agent forwarding), distinguishing it from transient
/// setup I/O errors or signal exits.
const AGENT_UNSUPPORTED_EXIT: u32 = 42;

/// Prefix written before the announced socket path by [`AGENT_KEPT`] so any
/// remote command banner printed to stdout before it is ignored.
const AGENT_PATH_TAG: &str = "OLO_REX_AGENT_SOCK=";

/// What is run on a host to give its programs the forwarded agent at a
/// path that stays the same from one connection to the next (the SSH
/// server makes a new socket for each): a link to it in the account's
/// own folder, whose path is said back, and then nothing but waiting
/// (the socket is there as long as this is).
///
/// And `ssh` there is told of it, whatever shell runs it: a file of
/// Olo's own beside the account's SSH config (`~/.ssh/olo-rex.conf`,
/// read first by one `Include` line put at the config's head, once)
/// names the link as the agent while its socket is there and the shell's
/// own agent offers no keys: none, one that is gone, or a live one with
/// nothing in it. (Live and empty is what most hosts give: the
/// openssh user service starts an `ssh-agent` for every login and puts
/// it in `SSH_AUTH_SOCK`, `/run/user/UID/openssh_agent`. Going by
/// whether the shell had a live agent, Olo's was never used there, and
/// `git clone` in a Rex terminal was "Permission denied (publickey)"
/// with the keys forwarded beside it: Ben, 2026-11-23, "on rex it
/// doesn't work". `ssh-add -l` says no keys by its exit, and
/// `timeout` keeps an agent that never answers from holding up every
/// `ssh`: one that doesn't answer in two seconds counts as none.) A shell that was open before the keys
/// were given has no `SSH_AUTH_SOCK` for it, which is most shells in
/// sessions that last for weeks: there `git clone` was refused,
/// "Permission denied (publickey)", with the agent working beside it
/// (Ben, 2026-11-23, the day it was built). With the keys taken back
/// the socket goes and the file says nothing: `ssh` is as it was.
///
/// Several clients can give one account the keys at once: both Rex apps
/// on a desktop, or two desktops. Each keeper has a link of its own,
/// `active.PID`, and `agent.sock` leads to the newest one. A keeper
/// removes its link when it ends. If `agent.sock` led there, the keeper
/// points it at another client's link, or at the socket an older Rex had
/// put there. It looks again afterwards, since that client may have left
/// at the same moment. With no client left, `agent.sock` leads nowhere
/// and `ssh` skips it. (OpenSSH keeps its own socket until the connection
/// ends, so that socket says nothing about whether the keys are still
/// offered.)
const AGENT_KEPT: &str = r##"d="$HOME/.local/state/olo-rex"; [ -n "$SSH_AUTH_SOCK" ] || exit 42
mkdir -p "$d" && chmod 700 "$d" || exit 1
for o in "$d"/active.*; do [ -S "$o" ] || rm -f "$o"; done
k="$d/active.$$"; before=$(readlink "$d/agent.sock" 2> /dev/null)
leave() {
  rm -f "$k"
  [ "$(readlink "$d/agent.sock" 2> /dev/null)" = "$k" ] || return 0
  for o in "$d"/active.* "$before"; do
    [ -S "$o" ] && ln -sfn "$o" "$d/agent.sock" && [ -S "$o" ] && return 0
  done
}
trap leave EXIT
trap 'exit 1' HUP INT TERM
ln -sfn "$SSH_AUTH_SOCK" "$k" && ln -sfn "$k" "$d/agent.sock" || exit 1
s="$HOME/.ssh"; c="$s/config"
if mkdir -p "$s" 2> /dev/null && chmod 700 "$s" 2> /dev/null; then
  (
    umask 077
    l="$s/.olo-rex.lock"; t=""
    install_cfg() {
      t="$s/.olo-rex.conf.$$"
      printf '%s\n' "# Olo's Rex: your SSH keys from Olo Passwords on this host, while Rex is connected and has" "# been given them (Preferences > Rex). Used where a shell's own agent offers no keys." 'Match exec "[ -S $HOME/.local/state/olo-rex/agent.sock ] && ! timeout 2 ssh-add -l > /dev/null 2>&1"' '    IdentityAgent ~/.local/state/olo-rex/agent.sock' > "$t" && chmod 600 "$t" && mv -f "$t" "$s/olo-rex.conf"
      t=""
      dest="$c"
      if [ -L "$c" ]; then
        r=$(readlink -f "$c" 2> /dev/null) || return 0
        [ -n "$r" ] || return 0
        dest="$r"
      fi
      if [ -e "$dest" ]; then
        [ -f "$dest" ] && [ -r "$dest" ] || return 0
        grep -qs 'olo-rex\.conf' "$dest" && return 0
        t="${dest}.olo-rex.$$"
        { echo 'Include ~/.ssh/olo-rex.conf'; echo; cat "$dest"; } > "$t" && chmod 600 "$t" && mv -f "$t" "$dest"
      else
        t="${dest}.olo-rex.$$"
        { echo 'Include ~/.ssh/olo-rex.conf'; echo; } > "$t" && chmod 600 "$t" && mv -f "$t" "$dest"
      fi
      t=""
    }
    if command -v flock > /dev/null 2>&1; then
      trap 'rm -f "$t"' EXIT
      trap 'rm -f "$t"; exit 1' HUP INT TERM
      exec 9>"$s/.olo-rex.flock" && flock -w 5 9 && install_cfg
    else
      find "$l" -maxdepth 0 -mmin +1 -exec rmdir {} + 2> /dev/null || true
      i=0
      while ! mkdir "$l" 2> /dev/null; do
        i=$((i + 1))
        if sleep 0.1 2> /dev/null; then [ "$i" -ge 30 ] && exit 0; else [ "$i" -ge 3 ] && exit 0; sleep 1; fi
      done
      trap 'rm -rf "$l" "$t"' EXIT
      trap 'rm -rf "$l" "$t"; exit 1' HUP INT TERM
      install_cfg
    fi
  )
fi
printf 'OLO_REX_AGENT_SOCK=%s\n' "$d/agent.sock" && cat"##;

/// What [`AGENT_KEPT`] says of itself in the file it puts beside the account's SSH config.
const AGENT_KEPT_ABOUT: &str = r##"Olo's Rex: your SSH keys from Olo Passwords on this host, while Rex is connected and has" "# been given them (Preferences > Rex)."##;

/// [`AGENT_KEPT`] for another of Olo's programs that gives a host the person's SSH keys
/// over a connection of its own (Olo Agent Armada): its link and its file named `name`
/// (`~/.local/state/NAME/agent.sock`, `~/.ssh/NAME.conf`), so that neither takes the
/// other's place on an account both reach, and the file saying `about` of itself (one
/// line of a comment: no double quotes, `$`, backquotes or backslashes). What it says
/// back, and how, is [`AGENT_KEPT`]'s: the path after [`AGENT_SOCK_TAG`], 42 where the
/// connection has no agent. Its lock is Rex's: both put a line at the head of one
/// `~/.ssh/config`, and with a lock each, two connecting at once could each write the
/// config as it was before the other's line, one line lost.
pub fn agent_kept_for(name: &str, about: &str) -> String {
    assert!(!name.is_empty() && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'), "a plain name");
    assert!(!about.contains(['"', '$', '`', '\\', '\n']), "said plainly");
    let locks = ["/.olo-rex.flock\"", "/.olo-rex.lock\""];
    let mut script = AGENT_KEPT.replace(AGENT_KEPT_ABOUT, about).replace("olo-rex", name);
    for lock in locks {
        script = script.replace(&lock.replace("olo-rex", name), lock);
    }
    script
}

/// [`AGENT_KEPT`] for an OTalk app that the person lets use their keys
/// on this account. `offer` names the installation and the saved host.
fn app_agent_kept(offer: [u8; 16]) -> String {
    agent_kept_for(&format!("olo-otalk-{:032x}", u128::from_be_bytes(offer)), "OTalk: this app offers SSH keys from Olo Passwords while connected and allowed.")
}

/// What [`agent_kept_for`]'s script says before the path it gives the agent at.
pub const AGENT_SOCK_TAG: &str = AGENT_PATH_TAG;

/// Why a forwarded SSH agent channel ([`SshSessionPool::forward_agent_watched`])
/// ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentForwardEnd {
    /// The remote `AGENT_KEPT` channel or underlying SSH session closed
    /// unexpectedly (peer EOF/close, exit status/signal, failed ping probe, or
    /// network change cutting the old SSH session): callers should re-forward
    /// while the host remains connected and allowed.
    ChannelClosed,
    /// Deliberately stopped by [`SshSessionPool::set_agent`] (`None`), a newer
    /// forward replacing this one, [`SshSessionPool::close`], or dropping the
    /// pool: callers must not retry.
    Stopped,
}

struct KeptAgent {
    id: u64,
    network: u64,
    /// Target-pool generation that produced `pooled` (so `invalidate` retires
    /// only keepers from the invalidated pool and cannot cut a replacement).
    target_gen: u64,
    /// Strong handle kept for the lifetime of this registration so an evicted
    /// handle (`drop_stale_*`) stays probeable until torn down (`None` only in
    /// synthetic network-generation unit tests without a live SSH handle).
    pooled: Option<Arc<PooledHandle>>,
    stop_tx: Option<tokio::sync::oneshot::Sender<AgentForwardEnd>>,
}

impl KeptAgent {
    fn stop(mut self, reason: AgentForwardEnd) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(reason);
        }
    }
}

#[derive(Default)]
pub struct SshSessionPool {
    /// Per-target SSH connection pools: the outer sync lock is only held to
    /// clone or remove an `Arc<TargetPool>`, never across any `.await` so one
    /// stalled host can never block another host's opens or `close` (Finding 8).
    targets: std::sync::Mutex<HashMap<SshTarget, Arc<TargetPool>>>,
    /// Monotonic generation counter for target lifecycles and QUIC bootstrap
    /// tasks (Findings 6, 8, 12).
    next_gen: AtomicU64,
    /// The hosts' agent relays, and the watched keeper tasks that keep a
    /// forwarded agent's socket alive there ([`Self::forward_agent_watched`]).
    agents: std::sync::Mutex<HashMap<SshTarget, AgentCell>>,
    /// Each with its unique forward ID, network/target generations, strong SSH
    /// handle (keeper tasks hold a weak reference back to this map), and stop
    /// signal ([`Self::on_network_change`] ends pre-change ones with
    /// [`AgentForwardEnd::ChannelClosed`] so callers re-forward immediately).
    agent_channels: Arc<std::sync::Mutex<HashMap<SshTarget, KeptAgent>>>,
    agent_next_id: AtomicU64,
    /// Olo's helper on the hosts: the name of the build the app
    /// carries ([`Self::set_helper`]).
    helper: std::sync::Mutex<Option<String>>,
    /// The helper's own link over UDP to each host ([`crate::quic`]): sync
    /// lock (never held across `.await`) so `set_helper`, `close`, and
    /// `invalidate` immediately drop keepers and abort in-flight bootstraps
    /// (Finding 12).
    links: std::sync::Mutex<HashMap<SshTarget, Link>>,
    /// Where each host's primary SSH connection went (none: through a proxy):
    /// where its link goes too.
    peers: std::sync::Mutex<HashMap<SshTarget, PeerCell>>,
    /// Each host's key as its primary connection checked it ([`Self::verified`]).
    keys: std::sync::Mutex<HashMap<SshTarget, KeyCell>>,
    /// The network each target's connections are of: the generation the
    /// last [`Self::on_network_change`] for it was given (none: the one
    /// they were made on, before any change was said).
    networks: std::sync::Mutex<HashMap<SshTarget, u64>>,
}

/// An authenticated `russh` session paired with the Tokio runtime that drives
/// its connection task (so channel teardown always runs on the live driver's
/// runtime even if a stream's opener runtime has shut down) and its pinned
/// endpoint + verified host key (Findings 6 & 9).
struct PooledHandle {
    handle: Handle<SshClientHandler>,
    runtime: tokio::runtime::Handle,
    pinned: PinnedEndpoint,
    verified: Option<Verified>,
    /// Its transport's own end, from this side ([`Severable`]).
    cut: Arc<Cut>,
}

impl PooledHandle {
    fn is_closed(&self) -> bool {
        self.handle.is_closed()
    }
}

/// Dedicated SSH connection for Agent Screens fallback streams: tracks active
/// leases so the connection is closed immediately once its last stream drops
/// (zero idle keepalive wakeups — Finding 9) and marks itself unresponsive if
/// an open times out behind an unread stream (Finding 8).
struct ScreenHandle {
    pooled: Arc<PooledHandle>,
    leases: AtomicUsize,
    unresponsive: AtomicBool,
}

/// RAII lease on a [`ScreenHandle`]; acquired and released under
/// `TargetPool::state` so `1 -> 0` teardown is race-free with concurrent opens.
struct ScreenLease {
    target_pool: Arc<TargetPool>,
    handle: Arc<ScreenHandle>,
    released: bool,
}

impl ScreenLease {
    async fn release(mut self) {
        self.released = true;
        let disconnect = {
            let mut st = self.target_pool.state.lock().unwrap_or_else(|e| e.into_inner());
            let prev = self.handle.leases.fetch_sub(1, Ordering::AcqRel);
            if prev == 1 {
                st.screens.retain(|h| !Arc::ptr_eq(h, &self.handle));
                true
            } else {
                false
            }
        };
        if disconnect {
            let _ = self.handle.pooled.handle.disconnect(russh::Disconnect::ByApplication, "", "en").await;
        }
    }
}

impl Drop for ScreenLease {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let disconnect = {
            let mut st = self.target_pool.state.lock().unwrap_or_else(|e| e.into_inner());
            let prev = self.handle.leases.fetch_sub(1, Ordering::AcqRel);
            if prev == 1 {
                st.screens.retain(|h| !Arc::ptr_eq(h, &self.handle));
                true
            } else {
                false
            }
        };
        if disconnect {
            let h = self.handle.clone();
            let rt = h.pooled.runtime.clone();
            rt.spawn(async move {
                let _ = h.pooled.handle.disconnect(russh::Disconnect::ByApplication, "", "en").await;
            });
        }
    }
}

#[derive(Default)]
struct TargetState {
    primary: Option<Arc<PooledHandle>>,
    further: Vec<Arc<PooledHandle>>,
    screens: Vec<Arc<ScreenHandle>>,
    /// Primary generation for which silent secondary screen connect failed
    /// (password-only or 1-connection host), avoiding repeated wasted dials.
    screen_secondary_disabled_gen: Option<u64>,
}

impl TargetState {
    fn prune_closed(&mut self) {
        if self.primary.as_ref().is_some_and(|h| h.is_closed()) {
            self.primary = None;
        }
        self.further.retain(|h| !h.is_closed());
        self.screens.retain(|h| !h.pooled.is_closed() && !h.unresponsive.load(Ordering::Acquire));
    }

    fn live_connection_count(&mut self) -> usize {
        self.prune_closed();
        usize::from(self.primary.is_some()) + self.further.len() + self.screens.len()
    }
}

struct TargetPool {
    primary_connect: Mutex<()>,
    secondary_connect: Mutex<()>,
    generation: u64,
    closed_tx: tokio::sync::watch::Sender<bool>,
    state: std::sync::Mutex<TargetState>,
}

impl TargetPool {
    fn new(generation: u64) -> Self {
        let (closed_tx, _) = tokio::sync::watch::channel(false);
        Self { primary_connect: Mutex::new(()), secondary_connect: Mutex::new(()), generation, closed_tx, state: std::sync::Mutex::new(TargetState::default()) }
    }

    fn is_closed(&self) -> bool {
        *self.closed_tx.borrow()
    }

    async fn until_closed(&self) {
        let mut rx = self.closed_tx.subscribe();
        let _ = rx.wait_for(|&closed| closed).await;
    }
}

/// Line-buffering collector for [`SshSessionPool::exec`] and
/// [`SshSessionPool::exec_bounded`]: separates stdout from stderr so
/// half-written lines never mix, keeps `Ran::stdout` and `Ran::stderr` apart,
/// and applies optional `(max_output, max_line)` caps only when requested
/// (`None` keeps all bytes whole).
struct ExecCollector {
    bounds: Option<(usize, usize)>,
    out: Vec<u8>,
    err: Vec<u8>,
    ran: crate::provision::Ran,
}

impl ExecCollector {
    fn new(bounds: Option<(usize, usize)>) -> Self {
        Self { bounds, out: Vec::new(), err: Vec::new(), ran: crate::provision::Ran::default() }
    }

    fn take(&mut self, bytes: &[u8], is_stdout: bool, said: &mut (dyn FnMut(&str) + Send)) {
        let pending = if is_stdout { &mut self.out } else { &mut self.err };
        for chunk in bytes.split_inclusive(|b| *b == b'\n') {
            if chunk.ends_with(b"\n") {
                let body = &chunk[..chunk.len() - 1];
                if let Some((_, max_line)) = self.bounds {
                    let room = max_line.saturating_sub(pending.len());
                    if body.len() > room {
                        self.ran.truncated = true;
                    }
                    pending.extend_from_slice(&body[..body.len().min(room)]);
                } else {
                    pending.extend_from_slice(body);
                }
                let line = String::from_utf8_lossy(pending).trim_end_matches('\r').to_owned();
                pending.clear();
                said(&line);
                if let Some((max_output, _)) = self.bounds {
                    if self.ran.output.len() + line.len() < max_output {
                        self.ran.output.push_str(&line);
                        self.ran.output.push('\n');
                    } else {
                        self.ran.truncated = true;
                    }
                    let stream = if is_stdout { &mut self.ran.stdout } else { &mut self.ran.stderr };
                    if stream.len() + line.len() < max_output {
                        stream.push_str(&line);
                        stream.push('\n');
                    } else {
                        self.ran.truncated = true;
                    }
                } else {
                    self.ran.output.push_str(&line);
                    self.ran.output.push('\n');
                    let stream = if is_stdout { &mut self.ran.stdout } else { &mut self.ran.stderr };
                    stream.push_str(&line);
                    stream.push('\n');
                }
            } else if let Some((_, max_line)) = self.bounds {
                let room = max_line.saturating_sub(pending.len());
                if chunk.len() > room {
                    self.ran.truncated = true;
                }
                pending.extend_from_slice(&chunk[..chunk.len().min(room)]);
            } else {
                pending.extend_from_slice(chunk);
            }
        }
    }

    fn finish(mut self, said: &mut (dyn FnMut(&str) + Send)) -> crate::provision::Ran {
        if !self.out.is_empty() {
            self.take(b"\n", true, said);
        }
        if !self.err.is_empty() {
            self.take(b"\n", false, said);
        }
        self.ran
    }
}

/// Where a host's SSH connection went, and how long it took to open
/// (its round trip).
type PeerCell = Arc<std::sync::Mutex<Option<(std::net::IpAddr, Duration)>>>;

/// A host as its SSH connection found it: the name and port it went to
/// (its `~/.ssh/config` alias resolved) and the host's key as it was
/// checked (known, or accepted by the person), in OpenSSH's form
/// (`ssh-ed25519 AAAA…`). What another machine is told to trust of it
/// (a move from one host to another pins it; never trusted on first
/// sight there).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verified {
    pub hostname: String,
    pub port: u16,
    pub user: String,
    pub key: String,
}

type KeyCell = Arc<std::sync::Mutex<Option<Verified>>>;

/// Whether the helper's own link is to be used, by its round trip and
/// the SSH connection's: not where the network carries UDP to the host
/// more slowly than TCP (more than a quarter and 10 ms: a letter's
/// echo is one round trip, and the link is for making things quicker).
/// Measured on a real host, 2026-11-23: 225 ms over UDP on four
/// connections of five where TCP's was 167 ms.
fn link_is_as_quick(link: Duration, ssh: Duration) -> bool {
    link <= ssh + ssh / 4 + Duration::from_millis(10)
}

enum Link {
    Up {
        link: Arc<crate::quic::QuicLink>,
        /// SSH keeper channel for `olo-rex-link quic`: dropping sends EOF +
        /// CLOSE on the connection driver's runtime so the host QUIC helper
        /// exits and frees its `MaxSessions` slot (Finding 6).
        #[allow(dead_code)]
        keeper: GuardedChannel,
        /// Helper build ID that launched this link (Finding 12).
        helper_id: String,
        /// Target lifecycle generation this link belongs to (Finding 12).
        target_gen: u64,
        /// Flips to `false` if this helper resets `wire::SCREEN` with code 3
        /// (built without `screens`), routing screen streams to SSH while
        /// keeping terminals on UDP (Finding 12).
        screens_supported: Arc<AtomicBool>,
    },
    /// Being made, behind the streams that go over SSH meanwhile. Dropping
    /// aborts the bootstrap task and wakes any `OLO_REX_QUIC=yes` waiters.
    Starting { generation: u64, target_gen: u64, helper_id: String, abort: tokio::task::AbortHandle, done: tokio::sync::watch::Sender<bool> },
    /// Retry delays belong to the pool whose attempt failed. A delayed
    /// network change must keep a refusal from a newer pool.
    Down { until: std::time::Instant, target_gen: u64 },
}

impl Drop for Link {
    fn drop(&mut self) {
        if let Link::Starting { abort, done, .. } = self {
            abort.abort();
            let _ = done.send(true);
        }
    }
}

/// Ensures an aborted or runtime-shutdown QUIC bootstrap always clears its
/// `Link::Starting` marker instead of stranding the target on SSH forever
/// (Finding 12).
struct LinkStartGuard {
    pool: Arc<SshSessionPool>,
    target: SshTarget,
    link_gen: u64,
    done: tokio::sync::watch::Sender<bool>,
    finished: bool,
}

impl Drop for LinkStartGuard {
    fn drop(&mut self) {
        if !self.finished {
            let mut links = self.pool.links.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(links.get(&self.target), Some(Link::Starting { generation, .. }) if *generation == self.link_gen) {
                links.remove(&self.target);
            }
            let _ = self.done.send(true);
        }
    }
}

/// A link that couldn't be made isn't tried again for so long (UDP
/// that doesn't get through to a host today won't in a minute).
const LINK_AGAIN: Duration = Duration::from_secs(600);

/// Maximum time allowed for opening an SSH session channel and receiving its
/// initial `exec` / `request_pty` reply (Findings 10 & 13).
const SSH_OPEN_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum bytes accepted while reading `olo-rex-link quic`'s single-line
/// `olo-rex-quic 1 PORT PRINT\n` announcement (Finding 13).
const ANNOUNCE_LINE_MAX: usize = 512;

/// Maximum early `ChannelMsg`s / bytes buffered if a quirky server emits data
/// ahead of `CHANNEL_SUCCESS` for `exec(true, ...)` (Finding 10).
const EXEC_PREFETCH_MSG_LIMIT: usize = 64;
const EXEC_PREFETCH_BYTES_LIMIT: usize = 256 * 1024;

/// The most further connections to one host: with OpenSSH's ten
/// sessions a connection, fifty sessions in all.
const FURTHER_MOST: usize = 4;

/// Unified per-target connection cap across primary + further + dedicated
/// screen SSH connections (1 primary + at most 4 secondary = 5, matching
/// docs/HACKING.md; Finding 9).
const MAX_CONNECTIONS_PER_TARGET: usize = 1 + FURTHER_MOST;

/// Whether a session channel was refused because the connection has
/// all the sessions the host's SSH server allows it (OpenSSH's
/// `MaxSessions`, ten unless its configuration says otherwise: it
/// answers "connect failed" then; others may say the other two).
fn sessions_full(e: &russh::Error) -> bool {
    use russh::ChannelOpenFailure::{AdministrativelyProhibited, ConnectFailed, ResourceShortage};
    matches!(e, russh::Error::ChannelOpenFailure(ConnectFailed | AdministrativelyProhibited | ResourceShortage))
}

enum SessionOpenErr {
    Full,
    Timeout,
    Other(russh::Error),
}

impl std::fmt::Debug for SshSessionPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshSessionPool").finish_non_exhaustive()
    }
}

/// A link let go of by the pool, ended: a live one's QUIC connection
/// closed at once, so every stream still open on it ends with it (a
/// terminal's data on a route gone, its new control connection answering
/// meanwhile: Astra and Neon, round 1). Dropping it closed only a bootstrap
/// in progress; its streams kept the connection itself open.
fn end_link(gone: Option<Link>) {
    if let Some(Link::Up { link, .. }) = &gone {
        link.close_now();
    }
    drop(gone);
}

impl SshSessionPool {
    fn alloc_gen(&self) -> u64 {
        self.next_gen.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn target_pool(&self, target: &SshTarget) -> Arc<TargetPool> {
        let mut map = self.targets.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(target.clone()).or_insert_with(|| Arc::new(TargetPool::new(self.alloc_gen()))).clone()
    }

    fn target_pool_if_same(&self, target: &SshTarget, target_gen: u64) -> bool {
        self.targets.lock().unwrap_or_else(|e| e.into_inner()).get(target).is_some_and(|tp| tp.generation == target_gen && !tp.is_closed())
    }

    /// The network changed under `target`'s connections (an address went,
    /// the way out moved: `olo_net`): what was made on the old one is let
    /// go of at once. Its connections leave the pool, so new channels go
    /// on one made on the new network; whoever waits on them is told now
    /// (`until_closed`), not after the old one's time-outs; the forwarded
    /// agent's channel goes with them; and the helper's own link is made
    /// again on the new network, even one that failed on the old within
    /// [`LINK_AGAIN`] (a network that let no UDP through, left for one
    /// that does). Nothing is waited for: the old connections may never
    /// answer.
    ///
    /// Once a network (`network`, its generation): two saved hosts that
    /// reach the same account share its connections, and the second to
    /// say the change let go of what the first had made on the new one
    /// (its link, its agent's channel: Astra R2 #9). Whether it let go.
    pub fn on_network_change(&self, target: &SshTarget, network: u64) -> bool {
        // (What was had before the change is let go of, chosen by its
        // generation, never by the host's name alone: a pool, a link or an
        // agent's channel a later change's new connection made since stays.
        // Astra, round 2: a change that waited between its number and its
        // eviction severed the newer network's connection, and a link begun
        // between the pool's eviction and the link's went with them.
        // `fence`: the last generation handed out as the number is set; a
        // pool made after it has a higher one.)
        let fence = {
            let mut networks = self.networks.lock().unwrap_or_else(|e| e.into_inner());
            let of = networks.entry(target.clone()).or_insert(0);
            if *of >= network {
                return false;
            }
            *of = network;
            self.next_gen.load(Ordering::Acquire)
        };
        let had = {
            let mut targets = self.targets.lock().unwrap_or_else(|e| e.into_inner());
            if targets.get(target).is_some_and(|tp| tp.generation <= fence) { targets.remove(target) } else { None }
        };
        if let Some(tp) = had {
            // (Kept whoever waits: `send` keeps nothing while nobody has
            // subscribed yet, and a wait begun after it never ended.)
            tp.closed_tx.send_replace(true);
            let mut st = tp.state.lock().unwrap_or_else(|e| e.into_inner());
            // The old network's connections ended, not only let go of: a
            // stream still open on one (a terminal's data, its route gone)
            // was left half open with no EOF ever while control, on a new
            // connection, answered (Astra R2 #6). Ended, each of its streams
            // ends with it, and what read it reattaches on the new network.
            // Ended here, its transport cut ([`Severable`]), whatever its
            // driver waits on: asked to disconnect, one whose channel's data
            // waited for window never read the asking (Astra, round 1). Not
            // waited for: the old connections may never answer.
            let mut old: Vec<Arc<PooledHandle>> = st.primary.take().into_iter().collect();
            old.append(&mut st.further);
            old.extend(st.screens.drain(..).map(|s| s.pooled.clone()));
            st.screen_secondary_disabled_gen = None;
            drop(st);
            for pooled in old {
                pooled.cut.sever();
            }
        }
        let kept = {
            let mut channels = self.agent_channels.lock().unwrap_or_else(|e| e.into_inner());
            // A forward can read the new network number and still open
            // its channel on the old pool before we take it out.
            let before = channels.get(target).is_some_and(|k| k.network < network || (k.network == network && k.target_gen <= fence));
            if before { channels.remove(target) } else { None }
        };
        if let Some(kept) = kept {
            kept.stop(AgentForwardEnd::ChannelClosed);
        }
        // A new network can retry failures from the previous one at once.
        let gone = {
            let mut links = self.links.lock().unwrap_or_else(|e| e.into_inner());
            let before = match links.get(target) {
                Some(Link::Up { target_gen, .. } | Link::Starting { target_gen, .. } | Link::Down { target_gen, .. }) => *target_gen <= fence,
                None => false,
            };
            if before { links.remove(target) } else { None }
        };
        end_link(gone);
        true
    }

    /// The network `target`'s connections are of ([`Self::on_network_change`]).
    fn network_of(&self, target: &SshTarget) -> u64 {
        self.networks.lock().unwrap_or_else(|e| e.into_inner()).get(target).copied().unwrap_or(0)
    }

    /// Install `kept` as `target`'s active forwarded-agent keeper ONLY while the
    /// grant generation still matches `expected_relay_gen`, the handle's
    /// verified identity matches any pinned identity, the network generation
    /// still matches `expected_net`, and no newer forward ID has already taken
    /// ownership. Returns any replaced older [`KeptAgent`] for the caller to
    /// stop outside the lock.
    fn install_kept_agent(&self, target: &SshTarget, expected_net: u64, expected_relay_gen: u64, verified: Option<&Verified>, kept: KeptAgent) -> Result<Option<KeptAgent>, RexError> {
        let mut channels = self.agent_channels.lock().unwrap_or_else(|e| e.into_inner());
        let cell = self.agent_cell(target);
        let mut slot = cell.lock().unwrap_or_else(|e| e.into_inner());
        if slot.relay.is_none() || slot.generation != expected_relay_gen {
            return Err(RexError::Ssh(format!("the agent forwarded to {} was revoked or replaced before completing", target.display())));
        }
        if slot.expected.as_ref().is_some_and(|exp| verified != Some(exp)) {
            return Err(RexError::SshAgentIdentityChanged(target.display()));
        }
        if self.network_of(target) != expected_net {
            return Err(RexError::Ssh(format!("the agent forwarded to {} on a network since left was let go of", target.display())));
        }
        if kept.target_gen != 0 && !self.target_pool_if_same(target, kept.target_gen) {
            return Err(RexError::Ssh(format!("{}’s SSH session pool was invalidated before agent forwarding completed", target.display())));
        }
        if channels.get(target).is_some_and(|cur| cur.id > kept.id) {
            return Err(RexError::Ssh(format!("a newer agent forward to {} already took its place", target.display())));
        }
        if slot.expected.is_none()
            && let Some(v) = verified
        {
            slot.expected = Some(v.clone());
        }
        Ok(channels.insert(target.clone(), kept))
    }

    /// Retire `agent_channels[target]` with [`AgentForwardEnd::ChannelClosed`]
    /// if its registered keeper ran on `stale`.
    fn retire_agent_if_handle(&self, target: &SshTarget, stale: &Arc<PooledHandle>) {
        let gone = {
            let mut channels = self.agent_channels.lock().unwrap_or_else(|e| e.into_inner());
            if channels.get(target).is_some_and(|k| k.pooled.as_ref().is_some_and(|p| Arc::ptr_eq(p, stale))) { channels.remove(target) } else { None }
        };
        if let Some(kept) = gone {
            kept.stop(AgentForwardEnd::ChannelClosed);
        }
    }

    /// Drop any cached SSH session for `target` (e.g. after disconnect/reconnect).
    pub async fn invalidate(&self, target: &SshTarget) {
        let removed_gen = if let Some(tp) = self.targets.lock().unwrap_or_else(|e| e.into_inner()).remove(target) {
            let mut st = tp.state.lock().unwrap_or_else(|e| e.into_inner());
            st.primary = None;
            st.further.clear();
            st.screens.clear();
            st.screen_secondary_disabled_gen = None;
            Some(tp.generation)
        } else {
            None
        };
        if let Some(gen_id) = removed_gen {
            let old_agent = {
                let mut channels = self.agent_channels.lock().unwrap_or_else(|e| e.into_inner());
                if channels.get(target).is_some_and(|k| k.target_gen == gen_id) { channels.remove(target) } else { None }
            };
            if let Some(old_agent) = old_agent {
                if let Some(pooled) = &old_agent.pooled {
                    pooled.cut.sever();
                }
                old_agent.stop(AgentForwardEnd::ChannelClosed);
            }
        }
        self.keys.lock().unwrap_or_else(|e| e.into_inner()).remove(target);
        // (A link that is up or starting went with its SSH lifecycle; one that
        // couldn't be made is still not tried before its time.)
        let gone = {
            let mut links = self.links.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(links.get(target), Some(Link::Up { .. } | Link::Starting { .. })) { links.remove(target) } else { None }
        };
        end_link(gone);
    }

    fn peer_cell(&self, target: &SshTarget) -> PeerCell {
        self.peers.lock().unwrap_or_else(|e| e.into_inner()).entry(target.clone()).or_default().clone()
    }

    fn key_cell(&self, target: &SshTarget) -> KeyCell {
        self.keys.lock().unwrap_or_else(|e| e.into_inner()).entry(target.clone()).or_default().clone()
    }

    /// The host as its connection found it (where it went, its key as it
    /// was checked): `None` before a connection to it was made.
    pub fn verified(&self, target: &SshTarget) -> Option<Verified> {
        self.keys.lock().unwrap_or_else(|e| e.into_inner()).get(target).and_then(|c| c.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    /// Whether the host's streams go over the helper's own link (UDP)
    /// now.
    pub async fn linked(&self, target: &SshTarget) -> bool {
        matches!(self.links.lock().unwrap_or_else(|e| e.into_inner()).get(target), Some(Link::Up { link, .. }) if link.alive())
    }

    /// Close the live QUIC connection for `target` without touching its SSH
    /// session, then demote the link (for tests verifying keeper cleanup on
    /// link discard while SSH stays alive, Finding 6).
    #[doc(hidden)]
    pub async fn discard_dead_link_for_test(&self, target: &SshTarget) {
        let link = match self.links.lock().unwrap_or_else(|e| e.into_inner()).get(target) {
            Some(Link::Up { link, .. }) => link.clone(),
            _ => return,
        };
        link.close_now();
        self.demote_link_if_dead(target, &link, "test discard").await;
    }

    /// Count `(session_channels, encrypted_channels)` across all cached SSH
    /// connections for `target` (for tests verifying zero channel leaks).
    /// Returns an error if any cached handle's driver died or is wedged past 2 s.
    #[doc(hidden)]
    pub async fn open_channel_count(&self, target: &SshTarget) -> Result<(usize, usize), RexError> {
        let handles = {
            let tp = self.targets.lock().unwrap_or_else(|e| e.into_inner()).get(target).cloned();
            let mut list = Vec::new();
            if let Some(tp) = tp {
                let st = tp.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(h) = &st.primary {
                    list.push(h.clone());
                }
                list.extend(st.further.iter().cloned());
                list.extend(st.screens.iter().map(|s| s.pooled.clone()));
            }
            list
        };
        let (mut sess, mut enc) = (0usize, 0usize);
        for h in handles {
            let (s, e) = tokio::time::timeout(Duration::from_secs(2), h.handle.open_channel_count())
                .await
                .map_err(|_| RexError::Timeout)?
                .map_err(|e| RexError::Ssh(format!("open_channel_count failed: {e}")))?;
            sess += s;
            enc += e;
        }
        Ok((sess, enc))
    }

    /// Count live cached `(primary, further, screens)` SSH connections for
    /// `target` (for tests verifying unified connection budget and immediate
    /// idle screen-connection teardown, Finding 9).
    #[doc(hidden)]
    pub fn open_connection_count(&self, target: &SshTarget) -> (usize, usize, usize) {
        let Some(tp) = self.targets.lock().unwrap_or_else(|e| e.into_inner()).get(target).cloned() else {
            return (0, 0, 0);
        };
        let mut st = tp.state.lock().unwrap_or_else(|e| e.into_inner());
        st.prune_closed();
        (usize::from(st.primary.is_some()), st.further.len(), st.screens.len())
    }

    /// The helper's own link to the host, where it is up. Where it
    /// isn't and may be tried, it is begun now, behind what asked: a
    /// stream never waits for it (made first, a connection took
    /// seven tenths of a second longer on a real host, and longer
    /// still where UDP then turned out the slower way), so a host's
    /// first streams go over SSH and those opened once it is up go
    /// over it. None where the host hasn't the app's helper, where UDP
    /// doesn't get through or is the slower way, or where it is turned
    /// off (`OLO_REX_QUIC=no`). `OLO_REX_QUIC=yes`: waited for, and
    /// used whatever its round trip, for measuring.
    async fn link(self: &Arc<Self>, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>) -> Option<Arc<crate::quic::QuicLink>> {
        self.link_entry(target, askpass).await.map(|(link, _)| link)
    }

    async fn link_for_screens(self: &Arc<Self>, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>) -> Option<(Arc<crate::quic::QuicLink>, Arc<AtomicBool>)> {
        let (link, screens_supported) = self.link_entry(target, askpass).await?;
        if !screens_supported.load(Ordering::Acquire) {
            return None;
        }
        Some((link, screens_supported))
    }

    async fn link_entry(self: &Arc<Self>, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>) -> Option<(Arc<crate::quic::QuicLink>, Arc<AtomicBool>)> {
        let knob = std::env::var("OLO_REX_QUIC").ok();
        if knob.as_deref() == Some("no") {
            return None;
        }
        let wait_sync = knob.as_deref() == Some("yes");

        let mut wait_rx: Option<tokio::sync::watch::Receiver<bool>> = None;
        let mut evicted = None;
        // (The helper and the pool it read, checked again under the locks an
        // eviction takes, `helper` and then `links`, the order the bootstrap
        // publishes in: one changed since is looked for again, and what stands
        // there now is never taken for stale. Astra, round 3: a lookup that
        // read before a change removed and closed the newer link the change's
        // own lookup had made, and every stream on it ended.)
        let mut tries = 0;
        let (helper, target_gen) = loop {
            tries += 1;
            let helper = self.helper.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
            let tp = self.target_pool(target);
            let target_gen = tp.generation;
            let helper_cur = self.helper.lock().unwrap_or_else(|e| e.into_inner());
            let mut links = self.links.lock().unwrap_or_else(|e| e.into_inner());
            if helper_cur.as_deref() != Some(helper.as_str()) || !self.target_pool_if_same(target, target_gen) {
                drop(links);
                drop(helper_cur);
                if tries < 4 {
                    continue;
                }
                return None;
            }
            match links.get(target) {
                Some(Link::Up { link, helper_id, screens_supported, target_gen: g, .. }) if link.alive() && *helper_id == helper && *g == target_gen => {
                    return Some((link.clone(), screens_supported.clone()));
                }
                Some(Link::Down { until, .. }) if std::time::Instant::now() < *until => return None,
                Some(Link::Starting { helper_id, target_gen: g, done, .. }) if *helper_id == helper && *g == target_gen => {
                    if wait_sync {
                        wait_rx = Some(done.subscribe());
                    } else {
                        return None;
                    }
                }
                _ => {
                    // Evict stale / dead / old-helper link immediately so its
                    // `GuardedChannel` keeper sends SSH EOF + CLOSE right away
                    // or its stale `Starting` task aborts; and ended, once the
                    // lock is let go of, its streams with it (round 2: only
                    // its keeper went, the old helper kept by its streams).
                    evicted = links.remove(target);
                }
            }
            if wait_rx.is_none() {
                let link_gen = self.alloc_gen();
                let (done_tx, done_rx) = tokio::sync::watch::channel(false);
                if wait_sync {
                    wait_rx = Some(done_rx);
                }
                let runtime = tp.state.lock().unwrap_or_else(|e| e.into_inner()).primary.as_ref().filter(|h| !h.is_closed()).map(|h| h.runtime.clone()).unwrap_or_else(tokio::runtime::Handle::current);
                let (pool, target_c, helper_c, tp_c, done_c) = (self.clone(), target.clone(), helper.clone(), tp.clone(), done_tx.clone());
                let guard = LinkStartGuard { pool: pool.clone(), target: target_c.clone(), link_gen, done: done_c.clone(), finished: false };
                let join = runtime.spawn(async move {
                    let mut guard = guard;
                    let made = tokio::select! {
                        biased;
                        _ = tp_c.until_closed() => Err("SSH target closed during QUIC bootstrap".to_owned()),
                        res = pool.start_link(&target_c, askpass, &helper_c, target_gen) => res,
                    };
                    // Acquire `helper` -> `links` in canonical order, and only
                    // publish if helper selection, target lifecycle, and start
                    // generation ALL still match (Finding 12).
                    let helper_cur = pool.helper.lock().unwrap_or_else(|e| e.into_inner());
                    let mut links = pool.links.lock().unwrap_or_else(|e| e.into_inner());
                    let still_valid = helper_cur.as_deref() == Some(helper_c.as_str())
                        && pool.target_pool_if_same(&target_c, target_gen)
                        && matches!(links.get(&target_c), Some(Link::Starting { generation, .. }) if *generation == link_gen);
                    if still_valid {
                        pool.made(&mut links, &target_c, &helper_c, target_gen, made);
                    }
                    guard.finished = true;
                    drop(links);
                    drop(helper_cur);
                    let _ = done_c.send(true);
                });
                links.insert(target.clone(), Link::Starting { generation: link_gen, target_gen, helper_id: helper.clone(), abort: join.abort_handle(), done: done_tx });
            }
            drop(links);
            drop(helper_cur);
            break (helper, target_gen);
        };
        end_link(evicted);

        if let Some(mut rx) = wait_rx {
            let _ = rx.wait_for(|&done| done).await;
            let links = self.links.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(Link::Up { link, helper_id, screens_supported, target_gen: g, .. }) = links.get(target)
                && link.alive()
                && *helper_id == helper
                && *g == target_gen
            {
                return Some((link.clone(), screens_supported.clone()));
            }
        }
        None
    }

    fn made(&self, links: &mut HashMap<SshTarget, Link>, target: &SshTarget, helper_id: &str, target_gen: u64, made: Result<(crate::quic::QuicLink, GuardedChannel), String>) {
        match made {
            Ok((link, keeper)) => {
                tracing::info!("ssh: {}'s streams go over the helper's own link (UDP) from now", target.display());
                let link = Arc::new(link);
                let screens_supported = Arc::new(AtomicBool::new(true));
                links.insert(target.clone(), Link::Up { link, keeper, helper_id: helper_id.to_owned(), target_gen, screens_supported });
            }
            Err(why) => {
                tracing::info!("ssh: no link over UDP to {} ({why}); its streams go over SSH", target.display());
                links.insert(target.clone(), Link::Down { until: std::time::Instant::now() + LINK_AGAIN, target_gen });
            }
        }
    }

    /// Demote a failed QUIC link to `Link::Down` ONLY when the connection
    /// itself is actually dead (`!failed.alive()`) AND it is still the cached
    /// `Link::Up` instance (Findings 5 & 6). Replacing `Link::Up` drops its
    /// `GuardedChannel` keeper, sending SSH `EOF` + `CLOSE` to end the host
    /// helper immediately.
    async fn demote_link_if_dead(&self, target: &SshTarget, failed: &Arc<crate::quic::QuicLink>, why: &str) {
        if failed.alive() {
            tracing::info!("ssh: {}'s QUIC stream failed while link stays up ({why}); using SSH for this stream", target.display());
            return;
        }
        tracing::info!("ssh: {}'s link over UDP failed ({why}); its streams go over SSH", target.display());
        let mut links = self.links.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(Link::Up { link, target_gen, .. }) = links.get(target)
            && Arc::ptr_eq(link, failed)
        {
            let target_gen = *target_gen;
            links.insert(target.clone(), Link::Down { until: std::time::Instant::now() + LINK_AGAIN, target_gen });
        }
    }

    /// The helper started in its `quic` mode over SSH, given a token,
    /// and the link made to where it says it listens: the link, and
    /// the guarded SSH channel that keeps the helper there.
    async fn start_link(&self, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>, helper: &str, target_gen: u64) -> Result<(crate::quic::QuicLink, GuardedChannel), String> {
        // (Made first: the host's address is known once it is reached.)
        let primary = self.get_or_connect(target, askpass.clone()).await.map_err(|e| e.to_string())?;
        if primary.pinned.generation != target_gen {
            return Err("SSH target was closed or replaced during QUIC bootstrap".to_owned());
        }
        let (peer, ssh_round_trip) = (*self.peer_cell(target).lock().unwrap_or_else(|e| e.into_inner())).ok_or("the host is reached through a proxy")?;
        let token = crate::quic::new_token()?;
        let mut channel = self.session(target, askpass).await.map_err(|e| e.to_string())?;
        channel.exec_and_confirm(quic_command(target.socket_path.as_deref(), helper), SSH_OPEN_TIMEOUT, "the host hasn't the helper with its link").await.map_err(|e| e.to_string())?;
        tokio::time::timeout(SSH_OPEN_TIMEOUT, channel.data(format!("{}\n", crate::quic::hex(&token)).as_bytes()))
            .await
            .map_err(|_| "timed out sending QUIC token over SSH".to_owned())?
            .map_err(|e| e.to_string())?;
        let announced = tokio::time::timeout(Duration::from_secs(5), read_announce_line(&mut channel)).await.map_err(|_| "the helper didn't say where it listens")??;
        // (`OLO_REX_QUIC_DIAL=IP:PORT`: reached there instead, for the
        // rig, whose slow link for UDP stands in front of the helper.)
        let to = std::env::var("OLO_REX_QUIC_DIAL").ok().and_then(|v| v.parse().ok()).unwrap_or_else(|| std::net::SocketAddr::new(peer, announced.port));
        let link = crate::quic::QuicLink::connect_pq(to, &announced.print, announced.pq_sha384.as_deref(), token).await?;
        if announced.pq_sha384.is_none() {
            emit_weak_crypto(WeakCryptoNotice {
                dedup_key: format!("quic-legacy:{}", target.host),
                title: format!("Legacy Rex helper on {}", target.host),
                body: "Connected over classical QUIC because this host’s helper has not been upgraded to ML-KEM-1024 / ML-DSA-87 yet. Your connection was not blocked.".into(),
            });
        }
        tracing::info!(
            "ssh: {}'s QUIC link is up ({})",
            target.display(),
            if announced.pq_sha384.is_some() { "CNSA 2.0 strict PQ: ML-KEM-1024 + ML-DSA-87 + 256-bit AEAD" } else { "PQ-preferred TLS 1.3 (legacy helper)" }
        );
        // (`OLO_REX_QUIC=yes`: used whatever its round trip, for measuring.)
        let (round_trip, forced) = (link.round_trip(), std::env::var("OLO_REX_QUIC").is_ok_and(|v| v == "yes"));
        tracing::info!("ssh: {}'s round trip is {} ms over UDP, {} ms over SSH's connection", target.display(), round_trip.as_millis(), ssh_round_trip.as_millis());
        if !forced && !link_is_as_quick(round_trip, ssh_round_trip) {
            return Err(format!("UDP's round trip there is {} ms, SSH's {} ms", round_trip.as_millis(), ssh_round_trip.as_millis()));
        }
        Ok((link, channel))
    }

    /// Drops `stale` from the primary slot of `tp` if it is still cached there.
    fn drop_stale_primary(tp: &TargetPool, stale: &Arc<PooledHandle>) {
        let mut st = tp.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.primary.as_ref().is_some_and(|h| Arc::ptr_eq(h, stale)) {
            st.primary = None;
        }
    }

    fn drop_stale_further(tp: &TargetPool, stale: &Arc<PooledHandle>) {
        let mut st = tp.state.lock().unwrap_or_else(|e| e.into_inner());
        st.further.retain(|h| !Arc::ptr_eq(h, stale));
    }

    /// Open a session channel on `pooled` directly (no detached wrapper task!)
    /// bounded by `within` and cancelled immediately if `tp` closes (Findings 8,
    /// 10, 15): russh's own `UnclaimedOpenGuard` + `encrypted.rs` send-error
    /// close ensure cancellation or timeout at any point leaves zero detached
    /// tasks and zero leaked channels.
    async fn open_session_guarded(tp: &TargetPool, pooled: &Arc<PooledHandle>, within: Duration) -> Result<GuardedChannel, SessionOpenErr> {
        let open = tokio::select! {
            biased;
            _ = tp.until_closed() => return Err(SessionOpenErr::Other(russh::Error::Disconnect)),
            res = tokio::time::timeout(within, pooled.handle.channel_open_session()) => res,
        };
        match open {
            Ok(Ok(ch)) => Ok(GuardedChannel::new(ch, pooled.runtime.clone())),
            Ok(Err(e)) if sessions_full(&e) => Err(SessionOpenErr::Full),
            Ok(Err(e)) => Err(SessionOpenErr::Other(e)),
            Err(_) => Err(SessionOpenErr::Timeout),
        }
    }

    /// A session channel on the host (what a command there is run on).
    /// Everything Rex has on a host goes over one SSH connection, each
    /// stream to its server a session of it, and an SSH server opens
    /// only so many sessions on a connection (OpenSSH ten, its
    /// `MaxSessions`). Where the connection is full, the session is opened on
    /// a further connection pinned to the primary's endpoint and host key
    /// (never re-resolving `~/.ssh/config`, never holding any global lock
    /// across `.await`, and sharing the unified [`MAX_CONNECTIONS_PER_TARGET`]
    /// budget; Findings 6, 8, 9, 10).
    async fn session(&self, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>) -> Result<GuardedChannel, RexError> {
        self.session_with_verified(target, askpass).await.map(|(ch, _)| ch)
    }

    /// A session channel on the host paired with the exact authenticated
    /// [`Verified`] identity of the live SSH handle that opened that channel.
    async fn session_with_verified(&self, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>) -> Result<(GuardedChannel, Option<Verified>), RexError> {
        self.session_with_handle(target, askpass).await.map(|(ch, handle)| (ch, handle.verified.clone()))
    }

    /// A session channel on the host paired with the exact live [`PooledHandle`]
    /// that opened it (used by [`Self::forward_agent_watched`] to probe liveness
    /// on network changes).
    async fn session_with_handle(&self, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>) -> Result<(GuardedChannel, Arc<PooledHandle>), RexError> {
        self.session_with_handle_timeout(target, askpass, SSH_OPEN_TIMEOUT, true).await
    }

    async fn session_with_handle_timeout(
        &self,
        target: &SshTarget,
        askpass: Option<Arc<dyn SshAskpass>>,
        open_timeout: Duration,
        allow_fresh_login: bool,
    ) -> Result<(GuardedChannel, Arc<PooledHandle>), RexError> {
        let failed = |e: SessionOpenErr| match e {
            SessionOpenErr::Timeout => RexError::Timeout,
            SessionOpenErr::Full => RexError::Ssh("open ssh session channel: MaxSessions reached".into()),
            SessionOpenErr::Other(e) => RexError::Ssh(format!("open ssh session channel: {e}")),
        };
        let tp = self.target_pool(target);
        let existing_primary = tp.state.lock().unwrap_or_else(|e| e.into_inner()).primary.as_ref().filter(|h| !h.is_closed()).cloned();
        let primary = match existing_primary {
            Some(h) => h,
            None if !allow_fresh_login => return Err(RexError::SshRefused(format!("{} requires fresh login while credentials are locked", target.display()))),
            None => self.get_or_connect(target, askpass.clone()).await?,
        };
        match Self::open_session_guarded(&tp, &primary, open_timeout).await {
            Ok(channel) => return Ok((channel, primary)),
            Err(SessionOpenErr::Full) => {}
            Err(SessionOpenErr::Timeout) => {
                // Retire the nonresponding handle from selection without
                // severing live sibling transfers (a queued open can time out
                // behind a paused download on a healthy transport).
                Self::drop_stale_primary(&tp, &primary);
                self.retire_agent_if_handle(target, &primary);
                return Err(RexError::Timeout);
            }
            Err(SessionOpenErr::Other(_)) => {
                Self::drop_stale_primary(&tp, &primary);
                self.retire_agent_if_handle(target, &primary);
                if !allow_fresh_login {
                    return Err(RexError::SshRefused(format!("{} requires fresh login while credentials are locked", target.display())));
                }
                let fresh = self.get_or_connect(target, askpass.clone()).await?;
                match Self::open_session_guarded(&tp, &fresh, open_timeout).await {
                    Ok(channel) => return Ok((channel, fresh)),
                    Err(SessionOpenErr::Full) => {}
                    Err(SessionOpenErr::Timeout) => {
                        Self::drop_stale_primary(&tp, &fresh);
                        self.retire_agent_if_handle(target, &fresh);
                        return Err(RexError::Timeout);
                    }
                    Err(e) => return Err(failed(e)),
                }
            }
        }

        // Try existing `further` handles WITHOUT holding any lock across awaits.
        let snapshot: Vec<Arc<PooledHandle>> = {
            let mut st = tp.state.lock().unwrap_or_else(|e| e.into_inner());
            st.prune_closed();
            st.further.clone()
        };
        for handle in &snapshot {
            match Self::open_session_guarded(&tp, handle, open_timeout).await {
                Ok(channel) => return Ok((channel, handle.clone())),
                Err(SessionOpenErr::Full) => {}
                Err(SessionOpenErr::Timeout | SessionOpenErr::Other(_)) => {
                    Self::drop_stale_further(&tp, handle);
                    self.retire_agent_if_handle(target, handle);
                }
            }
        }

        // Single-flight secondary connection creation per target only.
        let _sec = tp.secondary_connect.lock().await;
        // Re-check any handle another task may have added while we waited.
        let fresh_further: Vec<Arc<PooledHandle>> = {
            let mut st = tp.state.lock().unwrap_or_else(|e| e.into_inner());
            st.prune_closed();
            st.further.iter().filter(|h| !snapshot.iter().any(|old| Arc::ptr_eq(old, h))).cloned().collect()
        };
        for handle in &fresh_further {
            match Self::open_session_guarded(&tp, handle, open_timeout).await {
                Ok(channel) => return Ok((channel, handle.clone())),
                Err(SessionOpenErr::Full) => {}
                Err(SessionOpenErr::Timeout | SessionOpenErr::Other(_)) => {
                    Self::drop_stale_further(&tp, handle);
                    self.retire_agent_if_handle(target, handle);
                }
            }
        }

        if !allow_fresh_login {
            return Err(RexError::SshRefused(format!("{} requires fresh secondary login while credentials are locked", target.display())));
        }

        let (total, pinned) = {
            let mut st = tp.state.lock().unwrap_or_else(|e| e.into_inner());
            let total = st.live_connection_count();
            let pinned = st.primary.as_ref().map(|p| p.pinned.clone()).unwrap_or_else(|| primary.pinned.clone());
            (total, pinned)
        };
        if total >= MAX_CONNECTIONS_PER_TARGET {
            return Err(RexError::Ssh(format!(
                "{} will open no more sessions: its SSH server allows only so many on a connection (MaxSessions), and Rex has {} connections to it, all full",
                target.display(),
                total
            )));
        }
        tracing::info!("ssh: {}'s connection has all the sessions its server allows; opening another", target.display());
        let handle = tokio::select! {
            biased;
            _ = tp.until_closed() => return Err(RexError::Ssh("SSH connection closed".into())),
            res = connect_and_authenticate(target, askpass, AttemptAgent { relay: self.agent_cell(target), issue: None }, ConnectMode::Secondary { pinned, silent: false }) => Arc::new(res?),
        };
        if !self.target_pool_matches_install(&tp, target, |st| st.further.push(handle.clone())) {
            let _ = handle.handle.disconnect(russh::Disconnect::ByApplication, "", "en").await;
            return Err(RexError::Ssh("SSH connection closed".into()));
        }
        drop(_sec);
        match Self::open_session_guarded(&tp, &handle, open_timeout).await {
            Ok(channel) => Ok((channel, handle)),
            Err(e) => {
                if matches!(e, SessionOpenErr::Timeout | SessionOpenErr::Other(_)) {
                    Self::drop_stale_further(&tp, &handle);
                    self.retire_agent_if_handle(target, &handle);
                }
                Err(failed(e))
            }
        }
    }

    /// Install a newly opened handle under `tp.state` ONLY if `tp` is still
    /// live and the active `TargetPool` for `target`; otherwise return `false`.
    fn target_pool_matches_install(&self, tp: &TargetPool, target: &SshTarget, install: impl FnOnce(&mut TargetState)) -> bool {
        if !self.target_pool_if_same(target, tp.generation) {
            return false;
        }
        let mut st = tp.state.lock().unwrap_or_else(|e| e.into_inner());
        if tp.is_closed() {
            return false;
        }
        install(&mut st);
        true
    }

    /// A session channel for Agent Screens SSH fallback: tries a dedicated
    /// SSH connection ONLY where it costs the person nothing (silent key/agent
    /// auth with NO askpass, pinned to the primary connection's exact address
    /// and host key, bounded by the unified [`MAX_CONNECTIONS_PER_TARGET`]
    /// budget, and closed immediately when its last stream ends — Findings 6,
    /// 7, 8, 9). Wherever a secondary connection is refused, needs interactive
    /// auth, or exceeds the budget, falls back transparently to a channel on
    /// the primary connection via [`Self::session`].
    async fn screen_session(&self, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>) -> Result<GuardedChannel, RexError> {
        let tp = self.target_pool(target);
        let primary = self.get_or_connect(target, askpass.clone()).await?;
        let primary_gen = primary.pinned.generation;

        // If silent secondary connect already failed for this primary generation
        // (e.g. password-only or 1-connection host), go straight to primary.
        if tp.state.lock().unwrap_or_else(|e| e.into_inner()).screen_secondary_disabled_gen == Some(primary_gen) {
            return self.session(target, askpass).await;
        }

        // 1. Try existing dedicated screen connections (fewest active leases
        //    first, zero locks held across `.await`).
        let mut tried: Vec<Arc<ScreenHandle>> = Vec::new();
        loop {
            let next_lease = {
                let mut st = tp.state.lock().unwrap_or_else(|e| e.into_inner());
                st.prune_closed();
                st.screens.iter().filter(|h| !tried.iter().any(|t| Arc::ptr_eq(t, h))).min_by_key(|h| h.leases.load(Ordering::Acquire)).cloned().map(|h| {
                    h.leases.fetch_add(1, Ordering::AcqRel);
                    ScreenLease { target_pool: tp.clone(), handle: h, released: false }
                })
            };
            let Some(lease) = next_lease else { break };
            let sh = lease.handle.clone();
            tried.push(sh.clone());
            match Self::open_session_guarded(&tp, &sh.pooled, SSH_OPEN_TIMEOUT).await {
                Ok(mut channel) => {
                    channel.set_screen_lease(lease);
                    return Ok(channel);
                }
                Err(SessionOpenErr::Full) => {
                    drop(lease);
                }
                Err(SessionOpenErr::Timeout) => {
                    // Mark wedged screen driver unresponsive and remove from
                    // active pool so other opens proceed without waiting on it.
                    sh.unresponsive.store(true, Ordering::Release);
                    tp.state.lock().unwrap_or_else(|e| e.into_inner()).screens.retain(|h| !Arc::ptr_eq(h, &sh));
                    drop(lease);
                }
                Err(SessionOpenErr::Other(_)) => {
                    tp.state.lock().unwrap_or_else(|e| e.into_inner()).screens.retain(|h| !Arc::ptr_eq(h, &sh));
                    drop(lease);
                }
            }
        }

        // 2. Single-flight silent secondary screen connect per target.
        let _sec = tp.secondary_connect.lock().await;
        // Re-check handles added while waiting for `_sec`, and check budget / disabled flag.
        enum ScreenRetry {
            Disabled,
            Lease(ScreenLease),
            Connect,
        }
        let retry = {
            let mut st = tp.state.lock().unwrap_or_else(|e| e.into_inner());
            st.prune_closed();
            if st.screen_secondary_disabled_gen == Some(primary_gen) {
                ScreenRetry::Disabled
            } else if let Some(h) = st.screens.iter().filter(|h| !tried.iter().any(|t| Arc::ptr_eq(t, h))).min_by_key(|h| h.leases.load(Ordering::Acquire)).cloned() {
                h.leases.fetch_add(1, Ordering::AcqRel);
                ScreenRetry::Lease(ScreenLease { target_pool: tp.clone(), handle: h, released: false })
            } else {
                ScreenRetry::Connect
            }
        };
        match retry {
            ScreenRetry::Disabled => {
                drop(_sec);
                return self.session(target, askpass).await;
            }
            ScreenRetry::Lease(lease) => {
                let sh = lease.handle.clone();
                drop(_sec);
                if let Ok(mut channel) = Self::open_session_guarded(&tp, &sh.pooled, SSH_OPEN_TIMEOUT).await {
                    channel.set_screen_lease(lease);
                    return Ok(channel);
                }
                drop(lease);
                return self.session(target, askpass).await;
            }
            ScreenRetry::Connect => {}
        }

        let (total, pinned) = {
            let mut st = tp.state.lock().unwrap_or_else(|e| e.into_inner());
            let total = st.live_connection_count();
            let pinned = st.primary.as_ref().map(|p| p.pinned.clone()).unwrap_or_else(|| primary.pinned.clone());
            (total, pinned)
        };
        if total >= MAX_CONNECTIONS_PER_TARGET {
            drop(_sec);
            return self.session(target, askpass).await;
        }

        // Connect SILENTLY (`askpass = None`, `silent = true`, pinned to primary):
        // never prompts the user and never touches primary's verified key/peer.
        let silent_res = tokio::select! {
            biased;
            _ = tp.until_closed() => return Err(RexError::Ssh("SSH connection closed".into())),
            res = connect_and_authenticate(target, None, AttemptAgent { relay: self.agent_cell(target), issue: None }, ConnectMode::Secondary { pinned, silent: true }) => res,
        };
        let pooled = match silent_res {
            Ok(h) => Arc::new(h),
            Err(why) => {
                tracing::info!("ssh: silent secondary screen connection to {} unavailable ({why}); using primary SSH connection", target.display());
                {
                    let mut st = tp.state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.screens.is_empty() {
                        st.screen_secondary_disabled_gen = Some(primary_gen);
                    }
                }
                drop(_sec);
                return self.session(target, askpass).await;
            }
        };

        let sh = Arc::new(ScreenHandle { pooled, leases: AtomicUsize::new(1), unresponsive: AtomicBool::new(false) });
        if !self.target_pool_matches_install(&tp, target, |st| st.screens.push(sh.clone())) {
            let _ = sh.pooled.handle.disconnect(russh::Disconnect::ByApplication, "", "en").await;
            return Err(RexError::Ssh("SSH connection closed".into()));
        }
        let lease = ScreenLease { target_pool: tp.clone(), handle: sh.clone(), released: false };
        drop(_sec);

        match Self::open_session_guarded(&tp, &sh.pooled, SSH_OPEN_TIMEOUT).await {
            Ok(mut channel) => {
                channel.set_screen_lease(lease);
                Ok(channel)
            }
            Err(_) => {
                drop(lease);
                self.session(target, askpass).await
            }
        }
    }

    /// Olo's helper on the hosts, by the name of the build the app
    /// carries (`helper::file`; letters and digits only, or it is
    /// refused): a control connection goes through that build where
    /// the host has it, through another build of the helper where it
    /// has only that, and straight to the server where it has none
    /// ([`Self::open_rex_channel`], [`dial_command`]). `None`: straight
    /// to the server everywhere.
    ///
    /// Disabling (`None`) or changing the helper ID immediately drops any
    /// cached QUIC link / keeper and aborts any in-flight QUIC bootstrap for
    /// a different helper ID (Finding 12).
    pub fn set_helper(&self, id: Option<&str>) {
        let new_id = id.filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric())).map(str::to_owned);
        let mut helper_guard = self.helper.lock().unwrap_or_else(|e| e.into_inner());
        if *helper_guard == new_id {
            return;
        }
        *helper_guard = new_id.clone();
        let mut links = self.links.lock().unwrap_or_else(|e| e.into_inner());
        let stays = |link: &Link| match (&new_id, link) {
            (None, link) => matches!(link, Link::Down { .. }),
            (Some(id), Link::Up { helper_id, .. } | Link::Starting { helper_id, .. }) => helper_id == id,
            (Some(_), Link::Down { .. }) => false,
        };
        let going: Vec<SshTarget> = links.iter().filter(|(_, link)| !stays(link)).map(|(target, _)| target.clone()).collect();
        let gone: Vec<Link> = going.iter().filter_map(|target| links.remove(target)).collect();
        drop(links);
        drop(helper_guard);
        // (The old helper's links ended, their streams with them, not only
        // their keepers let go of: round 2, the old helper kept serving the
        // streams of a link its keeper had gone from.)
        for link in gone {
            end_link(Some(link));
        }
    }

    /// Open a bidirectional byte stream to the remote Rex server over SSH:
    /// tries `direct-streamlocal@openssh.com` if an explicit socket path is
    /// configured, otherwise launches `rex __internal dial-stdio` over an SSH
    /// exec channel (which automatically discovers or starts the remote Rex server).
    /// The control connection (`control`) goes through Olo's helper where the
    /// host has it ([`Self::set_helper`]); then always by `dial-stdio`, which
    /// the helper runs.
    fn agent_cell(&self, target: &SshTarget) -> AgentCell {
        self.agents.lock().unwrap_or_else(|e| e.into_inner()).entry(target.clone()).or_default().clone()
    }

    /// A host's programs may use an SSH agent of this computer's through
    /// `relay` (which answers each of their messages), or no longer
    /// (`None`: what the host's server opens from then on is refused, active
    /// relay streams stop observing the revoked grant, and the socket kept
    /// there goes). Pins the target's currently verified SSH identity if one
    /// is already known. Nothing is forwarded until [`Self::forward_agent`].
    /// `None` leaves the offer of an OTalk app in place, since the person
    /// allowed that separately ([`Self::clear_app_agent`]).
    pub fn set_agent(&self, target: &SshTarget, relay: Option<AgentRelay>) {
        let expected = if relay.is_some() { self.verified(target) } else { None };
        self.set_agent_pinned(target, relay, expected);
    }

    /// Like [`Self::set_agent`], pinning an explicit authenticated host
    /// identity so automatic re-forwarding refuses any replacement handle
    /// pointing at a different endpoint, remote user, or host key.
    pub fn set_agent_pinned(&self, target: &SshTarget, relay: Option<AgentRelay>, expected: Option<Verified>) {
        self.update_agent(target, relay, expected, None);
    }

    /// Install an authorized OTalk relay for this verified account. The
    /// caller checks the app grant. The stable offer ID only names its
    /// socket and config on the host, independently of native Rex.
    pub fn set_app_agent_pinned(&self, target: &SshTarget, relay: AgentRelay, expected: Verified, offer: [u8; 16]) {
        self.update_agent(target, Some(relay), Some(expected), Some(offer));
    }

    /// Whether the target still carries this installation's offer.
    pub fn has_app_agent(&self, target: &SshTarget, offer: [u8; 16]) -> bool {
        self.agents.lock().unwrap_or_else(|e| e.into_inner()).get(target).is_some_and(|cell| cell.lock().unwrap_or_else(|e| e.into_inner()).app_offer == Some(offer))
    }

    /// Stop this offer only. The caller checks the live connection and
    /// watcher generation before retiring a previous visit to the same host.
    pub fn clear_app_agent(&self, target: &SshTarget, offer: [u8; 16]) -> bool {
        self.update_agent(target, None, None, Some(offer))
    }

    fn update_agent(&self, target: &SshTarget, relay: Option<AgentRelay>, expected: Option<Verified>, offer: Option<[u8; 16]>) -> bool {
        let old = {
            let mut channels = self.agent_channels.lock().unwrap_or_else(|e| e.into_inner());
            let cell = self.agent_cell(target);
            let mut slot = cell.lock().unwrap_or_else(|e| e.into_inner());
            let clearing = relay.is_none();
            if clearing && slot.app_offer != offer {
                return false;
            }
            let retire = clearing || slot.app_offer != offer;
            slot.generation = slot.generation.wrapping_add(1);
            slot.relay = relay;
            slot.expected = if clearing { None } else { expected };
            slot.app_offer = if clearing { None } else { offer };
            if retire { channels.remove(target) } else { None }
        };
        if let Some(old) = old {
            old.stop(AgentForwardEnd::Stopped);
        }
        true
    }

    /// Whether a relay is currently installed for `target`.
    pub fn has_agent(&self, target: &SshTarget) -> bool {
        self.agents.lock().unwrap_or_else(|e| e.into_inner()).get(target).is_some_and(|cell| cell.lock().unwrap_or_else(|e| e.into_inner()).relay.is_some())
    }

    /// Whether `target` currently has a live cached primary SSH connection
    /// (allowing silent re-forwarding without starting a fresh login).
    pub fn has_live_session(&self, target: &SshTarget) -> bool {
        let tp = self.targets.lock().unwrap_or_else(|e| e.into_inner()).get(target).cloned();
        tp.is_some_and(|tp| {
            let st = tp.state.lock().unwrap_or_else(|e| e.into_inner());
            st.primary.as_ref().is_some_and(|h| !h.is_closed())
        })
    }

    /// The agent is forwarded to the host over its SSH connection, kept
    /// until the connection ends or the host's relay is taken back: the
    /// path on the host that its programs take as `SSH_AUTH_SOCK` (a
    /// link in the account's own folder to the socket the SSH server
    /// made, the same path at every connection). Asked again after each
    /// connection. An error where the host's SSH server doesn't forward
    /// agents.
    pub async fn forward_agent(&self, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>) -> Result<String, RexError> {
        self.forward_agent_watched(target, askpass).await.map(|(path, _)| path)
    }

    /// Like [`Self::forward_agent`], also returning a zero-polling oneshot
    /// receiver that fires the instant the kept SSH channel closes (peer EOF,
    /// `sshd` exit, dead TCP session, or network change) or is deliberately
    /// stopped/replaced.
    pub async fn forward_agent_watched(&self, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>) -> Result<(String, tokio::sync::oneshot::Receiver<AgentForwardEnd>), RexError> {
        self.forward_agent_watched_opts(target, askpass, true).await
    }

    /// Like [`Self::forward_agent_watched`], controlling whether a fresh SSH
    /// login may be opened (`allow_fresh_login = false` reuses only existing
    /// live sessions and fails with `RexError::SshRefused` rather than dialing
    /// a fresh login when credentials such as Olo Passwords are locked).
    pub async fn forward_agent_watched_opts(
        &self,
        target: &SshTarget,
        askpass: Option<Arc<dyn SshAskpass>>,
        allow_fresh_login: bool,
    ) -> Result<(String, tokio::sync::oneshot::Receiver<AgentForwardEnd>), RexError> {
        use russh::ChannelMsg;
        // Reserve monotonic forward ID and sample grant generation + pinned
        // identity BEFORE opening the channel so a slow older attempt can
        // never overwrite a newer forward or sneak past `set_agent(None)`.
        let id = self.agent_next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (relay_gen, expected_verified, app_offer) = {
            let cell = self.agent_cell(target);
            let slot = cell.lock().unwrap_or_else(|e| e.into_inner());
            if slot.relay.is_none() {
                return Err(RexError::Ssh("no agent has been given for this host".to_owned()));
            }
            (slot.generation, slot.expected.clone(), slot.app_offer)
        };
        // (The network it is had on: kept only while that is still the
        // one, its channel never put in place of one had on the new.)
        let network = self.network_of(target);
        // Keep session opening outside the 15 s exec/announce timeout with its
        // own 12 s channel-open budget so a wedged primary is retired cleanly
        // instead of being cancelled before `drop_stale_primary`.
        let (mut channel, pooled) = self.session_with_handle_timeout(target, askpass, Duration::from_secs(12), allow_fresh_login).await?;
        if let Some(exp) = &expected_verified
            && pooled.verified.as_ref() != Some(exp)
        {
            return Err(RexError::SshAgentIdentityChanged(target.display()));
        }
        let kept = async {
            channel.agent_forward(false).await.map_err(|e| RexError::Ssh(format!("asking {} to forward the agent failed: {e}", target.display())))?;
            // A slow channel open can outlive its grant. Avoid updating
            // an app's socket after another visit took over the relay.
            if app_offer.is_some() && self.agent_cell(target).lock().unwrap_or_else(|e| e.into_inner()).generation != relay_gen {
                return Err(RexError::Ssh("The SSH agent offer changed before forwarding.".into()));
            }
            let app_script = app_offer.map(app_agent_kept);
            let script = app_script.as_deref().unwrap_or(AGENT_KEPT);
            channel.exec_and_confirm(format!("sh -c {}", shell_escape(script)), Duration::from_secs(15), &format!("exec on {} refused", target.display())).await?;
            let mut said = Vec::new();
            let mut line_start = 0usize;
            loop {
                match channel.wait().await {
                    Some(ChannelMsg::Data { data }) => {
                        let prev = said.len();
                        let room = AGENT_PATH_MAX.saturating_sub(prev);
                        let take = data.len().min(room);
                        said.extend_from_slice(&data[..take]);
                        let mut scan = prev.max(line_start);
                        while let Some(rel) = said[scan..].iter().position(|b| *b == b'\n') {
                            let end = scan + rel;
                            let line = String::from_utf8_lossy(&said[line_start..end]);
                            let trimmed = line.trim_end_matches('\r');
                            if let Some(raw_path) = trimmed.strip_prefix(AGENT_PATH_TAG) {
                                let path = raw_path.trim().to_owned();
                                if path.is_empty() || !path.starts_with('/') || path.bytes().any(|b| b == 0 || b < 0x20) {
                                    return Err(RexError::Ssh(format!("{} reported an invalid SSH agent socket path", target.display())));
                                }
                                return Ok(path);
                            }
                            line_start = end + 1;
                            scan = line_start;
                        }
                        if said.len() >= AGENT_PATH_MAX {
                            return Err(RexError::Ssh(format!("{}’s SSH agent socket announcement exceeded {AGENT_PATH_MAX} bytes", target.display())));
                        }
                    }
                    Some(ChannelMsg::Close) | None => {
                        channel.mark_peer_closed();
                        return Err(RexError::Ssh(format!("{}’s SSH agent forwarding channel closed before reporting a socket", target.display())));
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => {
                        channel.mark_peer_exited();
                        if exit_status == AGENT_UNSUPPORTED_EXIT {
                            return Err(RexError::SshAgentUnsupported(format!("{}’s SSH server doesn’t forward agents (AllowAgentForwarding)", target.display())));
                        }
                        return Err(RexError::Ssh(format!("{}’s SSH agent setup exited with status {exit_status}", target.display())));
                    }
                    Some(ChannelMsg::ExitSignal { signal_name, .. }) => {
                        channel.mark_peer_exited();
                        return Err(RexError::Ssh(format!("{}’s SSH agent setup ended on signal {signal_name:?}", target.display())));
                    }
                    Some(ChannelMsg::Failure) => {
                        channel.mark_peer_exited();
                        return Err(RexError::SshAgentUnsupported(format!("{}’s SSH server doesn’t forward agents (AllowAgentForwarding)", target.display())));
                    }
                    _ => {}
                }
            }
        };
        let path = tokio::time::timeout(Duration::from_secs(15), kept).await.map_err(|_| RexError::Timeout)??;
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<AgentForwardEnd>();
        let (ended_tx, ended_rx) = tokio::sync::oneshot::channel::<AgentForwardEnd>();
        let runtime = pooled.runtime.clone();
        let verified = pooled.verified.clone();
        let target_gen = pooled.pinned.generation;
        let old = self.install_kept_agent(target, network, relay_gen, verified.as_ref(), KeptAgent { id, network, target_gen, pooled: Some(pooled), stop_tx: Some(stop_tx) })?;
        if let Some(old) = old {
            old.stop(AgentForwardEnd::Stopped);
        }
        // Weak map reference so dropping `SshSessionPool` drops `KeptAgent`
        // and its `stop_tx`, delivering `AgentForwardEnd::Stopped` promptly.
        let channels = Arc::downgrade(&self.agent_channels);
        let target_key = target.clone();
        runtime.spawn(async move {
            let reason = loop {
                tokio::select! {
                    biased;
                    res = &mut stop_rx => break res.unwrap_or(AgentForwardEnd::Stopped),
                    msg = channel.wait() => match msg {
                        Some(ChannelMsg::Close) | None => {
                            channel.mark_peer_closed();
                            break AgentForwardEnd::ChannelClosed;
                        }
                        Some(ChannelMsg::ExitStatus { .. } | ChannelMsg::ExitSignal { .. }) => {
                            channel.mark_peer_exited();
                            break AgentForwardEnd::ChannelClosed;
                        }
                        Some(ChannelMsg::Eof) => {
                            // Leave `ChannelDropGuard` armed to send EOF+CLOSE
                            // so the remote `MaxSessions` slot never leaks.
                            break AgentForwardEnd::ChannelClosed;
                        }
                        _ => {}
                    }
                }
            };
            drop(channel);
            if reason == AgentForwardEnd::ChannelClosed
                && let Some(channels) = channels.upgrade()
            {
                let mut map = channels.lock().unwrap_or_else(|e| e.into_inner());
                if map.get(&target_key).is_some_and(|k| k.id == id) {
                    map.remove(&target_key);
                }
            }
            let _ = ended_tx.send(reason);
        });
        Ok((path, ended_rx))
    }

    /// Probe the SSH session holding `target`'s forwarded agent (called on a
    /// network route change while QUIC stays connected). Uses a priority
    /// keepalive probe (`Handle::probe_alive`) so channel-window backpressure
    /// on active transfers never falsely severs a healthy SSH connection, and
    /// verifies forward ownership before severing. If the probe confirms a
    /// dead/unanswered transport, severs and retires that handle (and probes
    /// any sibling handles individually before retiring them) and ends the
    /// kept agent channel with [`AgentForwardEnd::ChannelClosed`]. On an
    /// inconclusive `NotTransmitted` (e.g. rekey stalled on a gone route),
    /// retires the keeper to re-forward on a fresh handle without cutting
    /// potentially live transfers on the old handle. Safe to call outside a
    /// Tokio runtime; zero-cost no-op when no agent is forwarded for `target`.
    pub fn probe_agent_session(self: &Arc<Self>, target: &SshTarget, timeout: Duration) {
        let found = {
            let map = self.agent_channels.lock().unwrap_or_else(|e| e.into_inner());
            map.get(target).and_then(|k| k.pooled.as_ref().map(|p| (k.id, p.clone())))
        };
        let Some((id, pooled)) = found else { return };
        let pre_probe_siblings: Vec<Arc<PooledHandle>> = self
            .targets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(target)
            .cloned()
            .map(|tp| {
                let st = tp.state.lock().unwrap_or_else(|e| e.into_inner());
                let mut handles: Vec<Arc<PooledHandle>> = st.primary.iter().cloned().collect();
                handles.extend(st.further.iter().cloned());
                handles.into_iter().filter(|h| !Arc::ptr_eq(h, &pooled)).collect()
            })
            .unwrap_or_default();
        let pool = self.clone();
        let target = target.clone();
        let runtime = pooled.runtime.clone();
        runtime.spawn(async move {
            use russh::client::PingProbe;
            let outcome = pooled.handle.probe_alive(timeout).await;
            if outcome == PingProbe::Alive {
                return;
            }
            // Verify this exact forward is still current BEFORE retiring or
            // severing anything: revoking or replacing the forward during the
            // probe must never disturb an unrelated session.
            let gone = {
                let mut map = pool.agent_channels.lock().unwrap_or_else(|e| e.into_inner());
                if map.get(&target).is_some_and(|k| k.id == id) { map.remove(&target) } else { None }
            };
            let Some(kept) = gone else { return };
            let confirmed_dead = matches!(outcome, PingProbe::TimedOut | PingProbe::Disconnected);
            if confirmed_dead {
                tracing::info!("ssh: agent-forwarding session to {} stopped answering after route change; severing to re-forward", target.display());
                pooled.cut.sever();
            } else {
                tracing::info!("ssh: agent-forwarding probe to {} could not transmit within {:?}; moving keeper to a fresh handle", target.display(), timeout);
            }
            if let Some(tp) = pool.targets.lock().unwrap_or_else(|e| e.into_inner()).get(&target).cloned() {
                Self::drop_stale_primary(&tp, &pooled);
                Self::drop_stale_further(&tp, &pooled);
                if confirmed_dead && !pre_probe_siblings.is_empty() {
                    // Probe each sibling individually before cutting it so a
                    // healthy primary carrying active transfers is never
                    // severed just because an idle secondary died.
                    for sibling in pre_probe_siblings {
                        let tp_sib = tp.clone();
                        let sib_rt = sibling.runtime.clone();
                        sib_rt.spawn(async move {
                            if matches!(sibling.handle.probe_alive(timeout).await, PingProbe::TimedOut | PingProbe::Disconnected) {
                                sibling.cut.sever();
                                Self::drop_stale_primary(&tp_sib, &sibling);
                                Self::drop_stale_further(&tp_sib, &sibling);
                            }
                        });
                    }
                }
            }
            kept.stop(AgentForwardEnd::ChannelClosed);
        });
    }

    /// The host is connected and signed in to (or was already): what
    /// [`Self::open_rex_channel`] begins with, by itself.
    pub async fn reach(&self, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>) -> Result<(), RexError> {
        self.get_or_connect(target, askpass).await.map(|_| ())
    }

    /// Like reach, but a refusal can explain the agent used by this attempt.
    /// A successful fallback, cancelled prompt or reused connection has no report.
    pub async fn reach_with_agent_issue(&self, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>) -> Result<(), (RexError, Option<AgentIssue>)> {
        let mut issue = None;
        self.connect_reporting(target, askpass, Some(&mut issue)).await.map(|_| ()).map_err(|error| (error, issue))
    }

    pub async fn open_rex_channel(self: &Arc<Self>, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>, control: bool) -> Result<Pin<Box<dyn AsyncReadWrite + Send>>, RexError> {
        // Over the helper's own link where there is one (UDP: `quic`);
        // a link that fails a stream is given up for a while only if it is
        // actually dead, and the stream goes over SSH as every stream did.
        if let Some(link) = self.link(target, askpass.clone()).await {
            match link.open(control).await {
                Ok(stream) => return Ok(stream),
                Err(why) => {
                    self.demote_link_if_dead(target, &link, &why).await;
                }
            }
        }
        let handle = self.get_or_connect(target, askpass.clone()).await?;
        let helper = if control { self.helper.lock().unwrap_or_else(|e| e.into_inner()).clone() } else { None };
        // (Longer where a further connection has to be made for it.)
        tokio::time::timeout(Duration::from_secs(30), self.channel(&handle, target, askpass, helper.as_deref())).await.map_err(|_| RexError::Timeout)?
    }

    /// Open a host Agent Screens byte stream (`follow`, `stream NAME`,
    /// `history-stream NAME`, `history NAME`, legacy `history NAME --wire`,
    /// `export NAME …`, `--protocol`):
    /// - `["--protocol"]` is explicitly routed as a one-shot over SSH.
    /// - Validated legacy `["history", NAME, "--wire"]` is routed over the
    ///   isolated SSH screen path without touching QUIC (Finding 13).
    /// - Valid streaming args are checked and encoded up front; disallowed
    ///   arguments fail immediately with [`RexError::Protocol`], while valid
    ///   selectors exceeding QUIC's 4 KiB JSON cap go straight over SSH
    ///   without demoting the live UDP link (Finding 5).
    /// - Over QUIC, send priority is `-1`; `Unsupported` (reset 3),
    ///   `EmptyStartup` (pre-SCREEN helper or startup crash), and pre-dispatch
    ///   `OpenTimeout` fall back to SSH while keeping healthy UDP alive for
    ///   terminals, whereas post-dispatch `StartupTimeout` returns
    ///   [`RexError::Timeout`] without re-running an already-dispatched host
    ///   job a second time.
    /// - Over SSH, streaming verbs try a silent dedicated screen connection
    ///   pinned to the primary's endpoint and host key (no askpass), falling
    ///   back transparently to the primary connection whenever a second
    ///   connection is unavailable (Findings 6, 7, 8, 9).
    pub async fn open_screen_stream(self: &Arc<Self>, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>, args: &[String]) -> Result<Pin<Box<dyn AsyncReadWrite + Send>>, RexError> {
        let helper = self.helper.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if args.len() == 1 && args[0] == "--protocol" {
            let cmd = screen_command(helper.as_deref(), args);
            return self.exec_io_kind(target, askpass, &cmd, ExecKind::Screen, false).await;
        }
        // Validated legacy binary history form (`history NAME --wire`): runs on
        // the isolated SSH screen path without touching QUIC (Finding 13).
        if args.len() == 3 && args[0] == "history" && args[2] == "--wire" && olo_rex_link::screen_wire::validate_quic_screen_args(&["history".to_owned(), args[1].clone()]).is_ok() {
            let cmd = screen_command(helper.as_deref(), args);
            return self.exec_io_kind(target, askpass, &cmd, ExecKind::Screen, true).await;
        }
        if let Err(e) = olo_rex_link::screen_wire::validate_quic_screen_args(args) {
            return Err(RexError::Protocol(e.to_string()));
        }
        let quic_encodable = olo_rex_link::screen_wire::encode_quic_screen_args(args).is_ok();
        if quic_encodable && let Some((link, screens_supported)) = self.link_for_screens(target, askpass.clone()).await {
            use crate::quic::QuicScreenError;
            match link.open_screen_checked(args, crate::quic::STREAM_OPEN_TIMEOUT).await {
                Ok(stream) => return Ok(stream),
                Err(QuicScreenError::Unsupported) => {
                    tracing::info!("ssh: {}'s QUIC helper does not support screens (reset 3); using SSH for screens while keeping UDP up", target.display());
                    screens_supported.store(false, Ordering::Release);
                }
                Err(QuicScreenError::EmptyStartup) => {
                    // Either an older pre-SCREEN helper silently closed with 0-byte
                    // FIN or the child crashed before emitting bytes (with stderr
                    // discarded by QUIC): try validated SSH once so an eligible
                    // helper works or surfaces the exact host stderr/exit status.
                    tracing::info!("ssh: {}'s QUIC screen helper ended before replying; trying validated SSH once", target.display());
                }
                Err(QuicScreenError::Refused(code)) => {
                    return Err(RexError::Protocol(format!("remote screen stream refused (code {code})")));
                }
                Err(QuicScreenError::InvalidArgs(msg)) => {
                    return Err(RexError::Protocol(msg));
                }
                Err(QuicScreenError::OpenTimeout) => {
                    self.demote_link_if_dead(target, &link, "screen stream open timed out before dispatch").await;
                }
                Err(QuicScreenError::StartupTimeout) => {
                    self.demote_link_if_dead(target, &link, "screen helper startup timed out after dispatch").await;
                    return Err(RexError::Timeout);
                }
                Err(QuicScreenError::Transport(why)) => {
                    self.demote_link_if_dead(target, &link, &why).await;
                }
            }
        }
        let cmd = screen_command(helper.as_deref(), args);
        self.exec_io_kind(target, askpass, &cmd, ExecKind::Screen, true).await
    }

    /// Runs `command` on the host, in a shell there, and waits for it:
    /// what it writes (both its outputs, as they come) goes to `said`
    /// line by line and comes back whole with its exit status. For
    /// setting a host up and looking after it ([`crate::provision`]).
    /// Unbounded so whole-record callers (Tracker directory listings,
    /// base64 accounts files) never lose data.
    pub async fn exec(&self, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>, command: &str, said: &mut (dyn FnMut(&str) + Send)) -> Result<crate::provision::Ran, RexError> {
        let (ran, _) = self.exec_inner(target, askpass, command, None, None, said).await?;
        Ok(ran)
    }

    /// Runs `command` like [`Self::exec_bounded`], also returning the exact
    /// authenticated [`Verified`] identity of the live SSH handle that ran it.
    pub async fn exec_bounded_verified(
        &self,
        target: &SshTarget,
        askpass: Option<Arc<dyn SshAskpass>>,
        command: &str,
        max_output: usize,
        max_line: usize,
        said: &mut (dyn FnMut(&str) + Send),
    ) -> Result<(crate::provision::Ran, Option<Verified>), RexError> {
        self.exec_inner(target, askpass, command, Some((max_output, max_line)), None, said).await
    }

    /// Runs `command` like [`Self::exec_bounded`], verifying `check` against the
    /// exact authenticated [`Verified`] identity of the acquired channel's live
    /// SSH handle BEFORE sending `exec` on the wire.
    #[allow(clippy::too_many_arguments)]
    pub async fn exec_bounded_expect_verified(
        &self,
        target: &SshTarget,
        askpass: Option<Arc<dyn SshAskpass>>,
        command: &str,
        max_output: usize,
        max_line: usize,
        check: impl FnOnce(Option<&Verified>) -> Result<(), String> + Send,
        said: &mut (dyn FnMut(&str) + Send),
    ) -> Result<crate::provision::Ran, RexError> {
        let mut check_opt = Some(check);
        let mut wrapper = |v: Option<&Verified>| -> Result<(), String> { if let Some(f) = check_opt.take() { f(v) } else { Ok(()) } };
        let (ran, _) = self.exec_inner(target, askpass, command, Some((max_output, max_line)), Some(&mut wrapper), said).await?;
        Ok(ran)
    }

    /// Runs `command` like [`Self::exec`], capping stored output at
    /// `max_output` bytes per stream and each pending line at `max_line`
    /// bytes, setting [`crate::provision::Ran::truncated`] and closing the SSH
    /// channel immediately once any bound is exceeded (and keeping
    /// [`crate::provision::Ran::stderr`] separate from `stdout`).
    pub async fn exec_bounded(
        &self,
        target: &SshTarget,
        askpass: Option<Arc<dyn SshAskpass>>,
        command: &str,
        max_output: usize,
        max_line: usize,
        said: &mut (dyn FnMut(&str) + Send),
    ) -> Result<crate::provision::Ran, RexError> {
        let (ran, _) = self.exec_inner(target, askpass, command, Some((max_output, max_line)), None, said).await?;
        Ok(ran)
    }

    #[allow(clippy::type_complexity)]
    async fn exec_inner(
        &self,
        target: &SshTarget,
        askpass: Option<Arc<dyn SshAskpass>>,
        command: &str,
        bounds: Option<(usize, usize)>,
        verify_handle: Option<&mut (dyn FnMut(Option<&Verified>) -> Result<(), String> + Send)>,
        said: &mut (dyn FnMut(&str) + Send),
    ) -> Result<(crate::provision::Ran, Option<Verified>), RexError> {
        use russh::ChannelMsg;
        let (mut channel, verified) = self.session_with_verified(target, askpass).await?;
        if let Some(check) = verify_handle
            && let Err(msg) = check(verified.as_ref())
        {
            return Err(RexError::Ssh(msg));
        }
        channel.exec_and_confirm(command, SSH_OPEN_TIMEOUT, &format!("exec on {} refused", target.display())).await?;
        let mut collector = ExecCollector::new(bounds);
        let mut closed_cleanly = false;
        loop {
            match channel.wait().await {
                Some(ChannelMsg::Data { data }) => {
                    collector.take(&data, true, said);
                    if bounds.is_some() && collector.ran.truncated {
                        break;
                    }
                }
                Some(ChannelMsg::ExtendedData { data, .. }) => {
                    collector.take(&data, false, said);
                    if bounds.is_some() && collector.ran.truncated {
                        break;
                    }
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => collector.ran.status = Some(exit_status),
                Some(ChannelMsg::ExitSignal { .. }) => {
                    collector.ran.status.get_or_insert(128);
                }
                Some(ChannelMsg::Close) => {
                    channel.mark_peer_closed();
                    closed_cleanly = true;
                    break;
                }
                None => {
                    channel.mark_peer_closed();
                    break;
                }
                _ => {}
            }
        }
        // If we broke early on truncation, `channel` drops here with its guard
        // still armed, immediately sending EOF + CLOSE on the driver runtime.
        let ran = collector.finish(said);
        if !closed_cleanly && !ran.truncated && ran.status.is_none() && ran.output.trim().is_empty() {
            return Err(RexError::Ssh(format!("connection to {} closed unexpectedly", target.display())));
        }
        Ok((ran, verified))
    }

    /// [`Self::exec`] with `input` given to the command on its input,
    /// which then ends: for putting a file on the host (the command
    /// reads it: `cat > …`). What the command writes comes back whole
    /// with its exit status. It is given two minutes and a second for
    /// each 20 kB: a command that stops reading, or a link that stops,
    /// isn't waited for longer.
    pub async fn put(&self, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>, command: &str, input: &[u8]) -> Result<crate::provision::Ran, RexError> {
        self.put_inner(target, askpass, None, command, input).await
    }

    /// A background transfer may use the signed-in account but cannot
    /// start a login, even if the server runs out of session channels.
    pub(crate) async fn put_connected(&self, target: &SshTarget, expected: &Verified, command: &str, input: &[u8]) -> Result<crate::provision::Ran, RexError> {
        self.put_inner(target, None, Some(expected), command, input).await
    }

    async fn put_inner(&self, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>, expected: Option<&Verified>, command: &str, input: &[u8]) -> Result<crate::provision::Ran, RexError> {
        let within = Duration::from_secs(120 + input.len() as u64 / 20_000);
        let sent = async {
            let channel = match expected {
                Some(identity) => self.connected_session(target, identity).await?,
                None => self.session(target, askpass).await?,
            };
            let (rx, tx) = channel.into_parts();
            let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4);
            let feed = async {
                for chunk in input.chunks(64 * 1024) {
                    if chunk_tx.send(chunk.to_vec()).await.is_err() {
                        break;
                    }
                }
                drop(chunk_tx);
            };
            let target_display = target.display();
            // Whole-reply callers (such as carried-settings comparisons) can
            // legitimately return more than `PUT_STREAM_MAX_OUTPUT` (1 MiB).
            let limit = expected.map(|_| PUT_STREAM_MAX_OUTPUT);
            let run = put_stream_driver(&target_display, rx, tx, command, chunk_rx, PUT_STREAM_SEND_TIMEOUT, PUT_STREAM_DRAIN_IDLE_TIMEOUT, PUT_STREAM_EXIT_DRAIN_TIMEOUT, limit, None);
            let ((), res) = tokio::join!(feed, run);
            res
        };
        tokio::time::timeout(within, sent).await.map_err(|_| RexError::Timeout)?
    }

    /// A command on the host to talk with: what is written goes to its
    /// input, what it writes comes back (a program's own protocol over
    /// its input and output: Codex's server, told of copied sessions).
    /// Let go of, its input ends (`EOF`) and its channel closes.
    ///
    /// **Ending rule for command streams:**
    /// - Any explicit failure (non-zero `ExitStatus` or `ExitSignal`) is
    ///   returned as an `io::Error` after all received stdout bytes have been
    ///   delivered, regardless of arrival order.
    /// - Channel `EOF` certifies that output is complete: `EOF` followed by
    ///   `ExitStatus(0)`, or `EOF` followed by explicit `CLOSE` (with status 0
    ///   or with no status), ends cleanly (`Ok(0)`).
    /// - Ending without `EOF` (lost transport, bare `CLOSE`, or dropped
    ///   receiver) returns `io::ErrorKind::UnexpectedEof` regardless of any
    ///   earlier `ExitStatus(0)`.
    /// - After `EOF`, the reader waits for `ExitStatus`, `ExitSignal`, or
    ///   `CLOSE` before returning so a failure reported after `EOF` is never
    ///   lost. Consequently, a remote command that closes stdout/stderr and
    ///   continues running will keep its reader waiting until it exits or the
    ///   channel closes. All workspace callers were audited and none expects
    ///   stdout EOF from a still-living process:
    ///   `crates/rex/src/sync.rs` (`send_to`, `receive_from`, `fetch_index`,
    ///   `mutate_host`, `receive_paths`, `send_paths`),
    ///   `apps/rex/src/files_sock.rs` (`handle_read_to_cache`),
    ///   `apps/rex/src/hub.rs` (`tell_codex`, remote folder
    ///   watcher), `apps/rex/src/activity_watch.rs` (`tail_command`,
    ///   `run_host_link_within`, `follow_host_link`,
    ///   `resolve_pane_transcript_once`), and `apps/rex/src/screens_sock.rs`
    ///   (legacy `history --wire`, `open_screen_stream`).
    pub async fn exec_io(&self, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>, command: &str) -> Result<Pin<Box<dyn AsyncReadWrite + Send>>, RexError> {
        self.exec_io_kind(target, askpass, command, ExecKind::Command, false).await
    }

    /// Open a command stream only on an existing, authenticated connection
    /// to the same SSH account and key as the active Rex control connection.
    pub async fn exec_io_connected(&self, target: &SshTarget, expected: &Verified, command: &str) -> Result<Pin<Box<dyn AsyncReadWrite + Send>>, RexError> {
        let mut channel = self.connected_session(target, expected).await?;
        channel.exec_and_confirm(command, SSH_OPEN_TIMEOUT, "remote SSH server refused exec").await?;
        Ok(channel.into_exec_stream(ExecKind::Command))
    }

    async fn connected_session(&self, target: &SshTarget, expected: &Verified) -> Result<GuardedChannel, RexError> {
        let (channel, handle) = self.session_with_handle_timeout(target, None, SSH_OPEN_TIMEOUT, false).await?;
        if handle.verified.as_ref() != Some(expected) {
            return Err(RexError::SshRefused("The active SSH connection changed.".into()));
        }
        Ok(channel)
    }

    async fn exec_io_kind(
        &self,
        target: &SshTarget,
        askpass: Option<Arc<dyn SshAskpass>>,
        command: &str,
        kind: ExecKind,
        isolate_screen: bool,
    ) -> Result<Pin<Box<dyn AsyncReadWrite + Send>>, RexError> {
        let mut channel = if isolate_screen { self.screen_session(target, askpass).await? } else { self.session(target, askpass).await? };
        let refused_msg = match kind {
            ExecKind::Dial => "remote SSH server refused dial-stdio",
            ExecKind::Screen => "remote SSH server refused screen helper",
            ExecKind::Command => "remote SSH server refused exec",
        };
        channel.exec_and_confirm(command, SSH_OPEN_TIMEOUT, refused_msg).await?;
        Ok(channel.into_exec_stream(kind))
    }

    /// Run a one-shot command on the host and stream its raw stdout chunks
    /// (for `olo-rex-link fs read`, where zero stdout bytes is valid when exit
    /// status is 0). Checks the exit status on close, collects stderr for
    /// error messages, and closes the SSH channel immediately if dropped early.
    pub async fn exec_stdout(&self, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>, command: &str) -> Result<ExecStdout, RexError> {
        let mut channel = self.session(target, askpass).await?;
        channel.exec_and_confirm(command, SSH_OPEN_TIMEOUT, &format!("exec on {} refused", target.display())).await?;
        let _ = channel.eof().await;
        let (rx, tx) = channel.into_parts();
        Ok(ExecStdout { target: target.display(), rx, tx, exit_status: None, exit_signal: None, stderr: Vec::new(), done: false })
    }

    /// Run a command on the host inside a remote PTY (`xterm-256color`, `cols × rows`):
    /// used for read-only `tmux attach -r -f ignore-size` viewers of nested subagents.
    /// Waits for the server's PTY allocation reply before issuing `exec`, and
    /// waits for the `exec` acknowledgement before returning (Findings 10 & 15).
    /// Dropping the returned stream closes the SSH channel and cleanly detaches tmux.
    pub async fn exec_pty(&self, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>, cols: u16, rows: u16, command: &str) -> Result<Pin<Box<dyn AsyncReadWrite + Send>>, RexError> {
        let mut channel = self.session(target, askpass).await?;
        tokio::time::timeout(SSH_OPEN_TIMEOUT, channel.request_pty(true, "xterm-256color", u32::from(cols.max(20)), u32::from(rows.max(5)), 0, 0, &[]))
            .await
            .map_err(|_| RexError::Timeout)?
            .map_err(|e| RexError::Ssh(format!("pty on {} failed: {e}", target.display())))?;
        match channel.wait_request_reply(SSH_OPEN_TIMEOUT).await {
            Ok(true) => {}
            Ok(false) => return Err(RexError::Ssh(format!("pty on {} refused by SSH server", target.display()))),
            Err(e) => return Err(e),
        }
        channel.exec_and_confirm(command, SSH_OPEN_TIMEOUT, "remote SSH server refused exec").await?;
        Ok(channel.into_exec_stream(ExecKind::Command))
    }

    /// [`Self::put`] for input too large to hold at once (a week of an
    /// agent's sessions can be gigabytes): `chunks` given to the command
    /// on its input as they come, its input ending when they end; what
    /// it writes back whole (up to 1 MiB), with its exit status. Let go of
    /// before it ends (Stop), its channel is closed and the command ends on
    /// the host. Drains `channel.wait()` concurrently while writing so an
    /// early remote exit returns the helper's reply immediately instead of
    /// stalling for 60 s once the channel window fills.
    pub async fn put_stream(&self, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>, command: &str, chunks: tokio::sync::mpsc::Receiver<Vec<u8>>) -> Result<crate::provision::Ran, RexError> {
        self.put_stream_tracked(target, askpass, command, chunks, None).await
    }

    /// Like [`Self::put_stream`], flipping `eof_sent` to `true` ONLY after
    /// `channel.eof().await` succeeds on the SSH channel (the exact remote
    /// commit boundary for one-shot helpers like `olo-rex-link fs write --len`).
    pub async fn put_stream_tracked(
        &self,
        target: &SshTarget,
        askpass: Option<Arc<dyn SshAskpass>>,
        command: &str,
        chunks: tokio::sync::mpsc::Receiver<Vec<u8>>,
        eof_sent: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<crate::provision::Ran, RexError> {
        let channel = self.session(target, askpass).await?;
        let (rx, tx) = channel.into_parts();
        put_stream_driver(&target.display(), rx, tx, command, chunks, PUT_STREAM_SEND_TIMEOUT, PUT_STREAM_DRAIN_IDLE_TIMEOUT, PUT_STREAM_EXIT_DRAIN_TIMEOUT, Some(PUT_STREAM_MAX_OUTPUT), eof_sent)
            .await
    }

    async fn channel(&self, pooled: &PooledHandle, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>, helper: Option<&str>) -> Result<Pin<Box<dyn AsyncReadWrite + Send>>, RexError> {
        if let Some(sock) = target.socket_path.as_ref().filter(|_| helper.is_none()) {
            match tokio::time::timeout(SSH_OPEN_TIMEOUT, pooled.handle.channel_open_direct_streamlocal(sock.clone())).await {
                Ok(Ok(ch)) => return Ok(Box::pin(ch.into_stream())),
                Ok(Err(e)) => {
                    tracing::debug!("direct-streamlocal {sock} failed ({e}), falling back to dial-stdio");
                }
                Err(_) => {
                    tracing::debug!("direct-streamlocal {sock} timed out, falling back to dial-stdio");
                }
            }
        }

        // Standard Rex SSH transport: `rex __internal dial-stdio` (auto-discovers
        // remote Rex Unix socket and autostart if needed).
        let mut channel = self.session(target, askpass).await?;
        let cmd = dial_command(target.socket_path.as_deref(), helper);
        // (Nothing can be sent behind this before the server has taken
        // it: OpenSSH's server opens a session's channel with a window
        // of nothing, and gives it one only when the command is set up,
        // so a stream over SSH costs a round trip for its channel, one
        // for this, and then its upgrade. Read off the wire against the
        // rig's far host and timed against the test host, 2026-11-23;
        // not asking for the reply changes nothing, so it is asked for:
        // a server that refuses the command says so.)
        channel.exec_and_confirm(cmd, SSH_OPEN_TIMEOUT, "remote SSH server refused dial-stdio").await?;
        Ok(channel.into_exec_stream(ExecKind::Dial))
    }

    /// Lets go of a host: its link over UDP (or in-flight bootstrap), the
    /// channel that keeps a forwarded agent's socket there, and its SSH
    /// connections (the primary, any further, and any screen connections),
    /// cancelling any pending opens/connects on that host without blocking on
    /// or stalling any other host (Findings 8 & 12).
    pub async fn close(&self, target: &SshTarget) {
        let gone = {
            let mut links = self.links.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(links.get(target), Some(Link::Up { .. } | Link::Starting { .. })) { links.remove(target) } else { None }
        };
        end_link(gone);
        let old_agent = self.agent_channels.lock().unwrap_or_else(|e| e.into_inner()).remove(target);
        if let Some(old_agent) = old_agent {
            old_agent.stop(AgentForwardEnd::Stopped);
        }
        self.keys.lock().unwrap_or_else(|e| e.into_inner()).remove(target);
        let mut handles = Vec::new();
        if let Some(tp) = self.targets.lock().unwrap_or_else(|e| e.into_inner()).remove(target) {
            // (Kept for whoever waits, later too: `send` keeps nothing while
            // nobody has subscribed, and a wait begun after it never ended.)
            tp.closed_tx.send_replace(true);
            let mut st = tp.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(h) = st.primary.take() {
                handles.push(h);
            }
            handles.append(&mut st.further);
            handles.extend(st.screens.drain(..).map(|s| s.pooled.clone()));
        }
        for pooled in handles {
            let _ = pooled.handle.disconnect(russh::Disconnect::ByApplication, "", "en").await;
        }
    }

    async fn get_or_connect(&self, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>) -> Result<Arc<PooledHandle>, RexError> {
        self.connect_reporting(target, askpass, None).await
    }

    async fn connect_reporting(&self, target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>, issue: Option<&mut Option<AgentIssue>>) -> Result<Arc<PooledHandle>, RexError> {
        let tp = self.target_pool(target);
        if let Some(handle) = tp.state.lock().unwrap_or_else(|e| e.into_inner()).primary.as_ref().filter(|h| !h.is_closed()).cloned() {
            return Ok(handle);
        }
        let _guard = tp.primary_connect.lock().await;
        if let Some(handle) = tp.state.lock().unwrap_or_else(|e| e.into_inner()).primary.as_ref().filter(|h| !h.is_closed()).cloned() {
            return Ok(handle);
        }
        let handle = tokio::select! {
            biased;
            _ = tp.until_closed() => return Err(RexError::Ssh("SSH connection closed".into())),
            res = connect_and_authenticate(
                target,
                askpass,
                AttemptAgent { relay: self.agent_cell(target), issue },
                ConnectMode::Primary { peer: self.peer_cell(target), verified: self.key_cell(target), generation: tp.generation },
            ) => Arc::new(res?),
        };
        if !self.target_pool_matches_install(&tp, target, |st| {
            st.primary = Some(handle.clone());
            st.screen_secondary_disabled_gen = None;
        }) {
            let _ = handle.handle.disconnect(russh::Disconnect::ByApplication, "", "en").await;
            return Err(RexError::Ssh("SSH connection closed".into()));
        }
        Ok(handle)
    }
}

/// Read `olo-rex-link quic`'s single-line `olo-rex-quic 1 PORT PRINT\n`
/// announcement with a strict [`ANNOUNCE_LINE_MAX`] byte cap, scanning only
/// newly appended bytes for `\n` (Findings 11 & 13).
///
/// Only marks `peer_closed` on explicit `ChannelMsg::Close` or receiver loss
/// (`None`); `Failure` or `ExitStatus` before `Close` leaves `ChannelDropGuard`
/// armed so dropping the channel sends `CHANNEL_CLOSE` and frees the server's
/// `MaxSessions` slot.
async fn read_announce_line(channel: &mut GuardedChannel) -> Result<crate::quic::Announced, &'static str> {
    use russh::ChannelMsg;
    let mut said = Vec::new();
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Data { data }) => {
                let prev = said.len();
                let room = ANNOUNCE_LINE_MAX.saturating_sub(prev);
                let take = data.len().min(room);
                said.extend_from_slice(&data[..take]);
                if let Some(rel) = said[prev..].iter().position(|b| *b == b'\n') {
                    let end = prev + rel;
                    return crate::quic::announced_pq(&String::from_utf8_lossy(&said[..end])).ok_or("the helper said something else");
                }
                if said.len() >= ANNOUNCE_LINE_MAX {
                    return Err("the helper's announcement exceeded 512 bytes");
                }
            }
            Some(ChannelMsg::Close) | None => {
                channel.mark_peer_closed();
                return Err("the host hasn't the helper with its link");
            }
            Some(ChannelMsg::ExitStatus { .. } | ChannelMsg::ExitSignal { .. } | ChannelMsg::Failure) => {
                channel.mark_peer_exited();
                return Err("the host hasn't the helper with its link");
            }
            _ => {}
        }
    }
}

/// Shared lifecycle flags between `ExecOutput`, `ExecWriter`, and
/// `ChannelDropGuard` so writes fail immediately on local shutdown or peer
/// exit/close, `EOF` is sent at most once, and a pending writer wakes
/// promptly when the channel closes (Finding 10).
#[derive(Default)]
struct ExecShared {
    shutdown_started: AtomicBool,
    eof_sent: AtomicBool,
    peer_exited: AtomicBool,
    peer_closed: AtomicBool,
    writer_waker: futures_util::task::AtomicWaker,
}

impl ExecShared {
    fn mark_peer_exited(&self) {
        self.peer_exited.store(true, Ordering::Release);
        self.writer_waker.wake();
    }

    fn mark_peer_closed(&self) {
        self.peer_closed.store(true, Ordering::Release);
        self.peer_exited.store(true, Ordering::Release);
        self.writer_waker.wake();
    }
}

/// Drop guard attached to every SSH session channel from confirmation until
/// peer close: dropping from any thread schedules `EOF` (if not already sent)
/// and `CLOSE` on the SSH connection driver's own runtime, then releases any
/// dedicated [`ScreenLease`] so an unused screen connection closes immediately
/// (Findings 6, 8, 9).
struct ChannelDropGuard {
    write_half: Option<russh::ChannelWriteHalf<client::Msg>>,
    shared: Arc<ExecShared>,
    runtime: tokio::runtime::Handle,
    screen_lease: Option<ScreenLease>,
}

impl Drop for ChannelDropGuard {
    fn drop(&mut self) {
        let lease = self.screen_lease.take();
        if let Some(write_half) = self.write_half.take() {
            if self.shared.peer_closed.load(Ordering::Acquire) {
                if let Some(lease) = lease {
                    self.runtime.spawn(async move {
                        lease.release().await;
                    });
                }
                return;
            }
            let send_eof = !self.shared.eof_sent.swap(true, Ordering::AcqRel) && !self.shared.peer_exited.load(Ordering::Acquire);
            self.runtime.spawn(async move {
                if send_eof {
                    let _ = write_half.eof().await;
                }
                let _ = write_half.close().await;
                if let Some(lease) = lease {
                    lease.release().await;
                }
            });
        } else if let Some(lease) = lease {
            drop(lease);
        }
    }
}

/// An SSH session channel wrapped in [`ChannelDropGuard`] from the instant
/// `channel_open_session` confirms, so cancellation or failure during `exec`,
/// `request_pty`, `agent_forward`, or `start_link` never leaks a host session
/// or local russh channel (Findings 6, 8, 9, 10, 11).
struct GuardedChannel {
    read: russh::ChannelReadHalf,
    /// Early channel messages (e.g. `Data` / `ExtendedData` / `Eof` /
    /// `ExitStatus`) received before `ChannelMsg::Success` during
    /// [`Self::exec_and_confirm`], drained in order before polling `read`.
    prefetched: VecDeque<russh::ChannelMsg>,
    guard: ChannelDropGuard,
}

impl GuardedChannel {
    fn new(channel: russh::Channel<client::Msg>, runtime: tokio::runtime::Handle) -> Self {
        let (read, write_half) = channel.split();
        let shared = Arc::new(ExecShared::default());
        Self { read, prefetched: VecDeque::new(), guard: ChannelDropGuard { write_half: Some(write_half), shared, runtime, screen_lease: None } }
    }

    fn set_screen_lease(&mut self, lease: ScreenLease) {
        self.guard.screen_lease = Some(lease);
    }

    fn write_half(&self) -> &russh::ChannelWriteHalf<client::Msg> {
        self.guard.write_half.as_ref().expect("GuardedChannel write_half present")
    }

    async fn exec<A: Into<Vec<u8>>>(&self, want_reply: bool, command: A) -> Result<(), russh::Error> {
        self.write_half().exec(want_reply, command).await
    }

    /// Send `exec(true, command)` and wait (bounded by `within`) for the
    /// server's `ChannelMsg::Success` / `Failure` reply, preserving any early
    /// messages that arrive ahead of `Success` (Finding 10). On `Failure`,
    /// leaves `peer_closed` unset so dropping `GuardedChannel` closes the
    /// channel on the server (Finding 11).
    async fn exec_and_confirm<A: Into<Vec<u8>>>(&mut self, command: A, within: Duration, refused_msg: &str) -> Result<(), RexError> {
        use russh::ChannelMsg;
        let deadline = tokio::time::Instant::now() + within;
        tokio::time::timeout_at(deadline, self.exec(true, command)).await.map_err(|_| RexError::Timeout)?.map_err(|e| RexError::Ssh(format!("exec failed: {e}")))?;
        let mut early_bytes = 0usize;
        let wait_reply = async {
            loop {
                match self.read.wait().await {
                    Some(ChannelMsg::Success) => return Ok(()),
                    Some(ChannelMsg::Failure) => {
                        self.mark_peer_exited();
                        return Err(RexError::Ssh(refused_msg.to_owned()));
                    }
                    Some(ChannelMsg::Close) | None => {
                        self.mark_peer_closed();
                        return Err(RexError::Ssh("SSH channel closed before exec reply".into()));
                    }
                    Some(other) => {
                        if let ChannelMsg::Data { ref data } | ChannelMsg::ExtendedData { ref data, .. } = other {
                            early_bytes = early_bytes.saturating_add(data.len());
                        }
                        if self.prefetched.len() >= EXEC_PREFETCH_MSG_LIMIT || early_bytes > EXEC_PREFETCH_BYTES_LIMIT {
                            return Err(RexError::Ssh("SSH server sent excessive data before exec reply".into()));
                        }
                        self.prefetched.push_back(other);
                    }
                }
            }
        };
        tokio::time::timeout_at(deadline, wait_reply).await.map_err(|_| RexError::Timeout)?
    }

    #[allow(clippy::too_many_arguments)]
    async fn request_pty(&self, want_reply: bool, term: &str, col_width: u32, row_height: u32, pix_width: u32, pix_height: u32, terminal_modes: &[(russh::Pty, u32)]) -> Result<(), russh::Error> {
        self.write_half().request_pty(want_reply, term, col_width, row_height, pix_width, pix_height, terminal_modes).await
    }

    async fn agent_forward(&self, want_reply: bool) -> Result<(), russh::Error> {
        self.write_half().agent_forward(want_reply).await
    }

    async fn data(&self, bytes: &[u8]) -> Result<(), russh::Error> {
        self.write_half().data(bytes).await
    }

    async fn eof(&self) -> Result<(), russh::Error> {
        self.guard.shared.shutdown_started.store(true, Ordering::Release);
        let res = self.write_half().eof().await;
        if res.is_ok() {
            self.guard.shared.eof_sent.store(true, Ordering::Release);
        }
        res
    }

    async fn wait(&mut self) -> Option<russh::ChannelMsg> {
        if let Some(msg) = self.prefetched.pop_front() {
            return Some(msg);
        }
        self.read.wait().await
    }

    fn mark_peer_exited(&self) {
        self.guard.shared.mark_peer_exited();
    }

    fn mark_peer_closed(&self) {
        self.guard.shared.mark_peer_closed();
    }

    /// Wait for the server's `ChannelMsg::Success` / `Failure` reply to a
    /// preceding `want_reply = true` request (e.g. `request_pty`, Finding 15).
    async fn wait_request_reply(&mut self, within: Duration) -> Result<bool, RexError> {
        use russh::ChannelMsg;
        let fut = async {
            loop {
                match self.read.wait().await {
                    Some(ChannelMsg::Success) => return Ok(true),
                    Some(ChannelMsg::Failure) => {
                        self.mark_peer_exited();
                        return Ok(false);
                    }
                    Some(ChannelMsg::Close) | None => {
                        self.mark_peer_closed();
                        return Err(RexError::Ssh("SSH channel closed before request reply".into()));
                    }
                    Some(_) => {}
                }
            }
        };
        tokio::time::timeout(within, fut).await.map_err(|_| RexError::Timeout)?
    }

    fn into_parts(self) -> (GuardedChannelRx, ChannelDropGuard) {
        (GuardedChannelRx { read: self.read, prefetched: self.prefetched }, self.guard)
    }

    fn into_exec_stream(self, kind: ExecKind) -> Pin<Box<dyn AsyncReadWrite + Send>> {
        let shared = self.guard.shared.clone();
        let writer = ExecWriter { inner: self.write_half().make_writer(), shared: shared.clone() };
        let reader = ExecOutput {
            read: Some(self.read),
            prefetched: self.prefetched,
            pending: None,
            kind,
            opened: false,
            eof_seen: false,
            done: false,
            exit_status: None,
            exit_signal: None,
            stderr: Vec::new(),
            shared,
            _guard: self.guard,
        };
        Box::pin(tokio::io::join(reader, writer))
    }
}

struct GuardedChannelRx {
    read: russh::ChannelReadHalf,
    prefetched: VecDeque<russh::ChannelMsg>,
}

const PUT_STREAM_SEND_TIMEOUT: Duration = Duration::from_secs(60);
const PUT_STREAM_DRAIN_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const PUT_STREAM_EXIT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const PUT_STREAM_MAX_OUTPUT: usize = 1024 * 1024;
const EXEC_STDOUT_MAX_STDERR: usize = 64 * 1024;

trait ChannelRx {
    async fn wait(&mut self) -> Option<russh::ChannelMsg>;
}

trait ChannelTx {
    async fn exec(&self, command: &str) -> Result<(), String>;
    async fn data(&self, chunk: &[u8]) -> Result<(), String>;
    async fn eof(&self) -> Result<(), String>;
    fn disarm_close(&mut self);
}

impl ChannelRx for GuardedChannelRx {
    async fn wait(&mut self) -> Option<russh::ChannelMsg> {
        if let Some(msg) = self.prefetched.pop_front() {
            return Some(msg);
        }
        self.read.wait().await
    }
}

impl ChannelTx for ChannelDropGuard {
    async fn exec(&self, command: &str) -> Result<(), String> {
        let Some(writer) = self.write_half.as_ref() else {
            return Err("channel closed".to_owned());
        };
        writer.exec(true, command).await.map_err(|e| e.to_string())
    }

    async fn data(&self, chunk: &[u8]) -> Result<(), String> {
        let Some(writer) = self.write_half.as_ref() else {
            return Err("channel closed".to_owned());
        };
        writer.data(chunk).await.map_err(|e| e.to_string())
    }

    async fn eof(&self) -> Result<(), String> {
        let Some(writer) = self.write_half.as_ref() else {
            return Err("channel closed".to_owned());
        };
        self.shared.shutdown_started.store(true, Ordering::Release);
        let res = writer.eof().await.map_err(|e| e.to_string());
        if res.is_ok() {
            self.shared.eof_sent.store(true, Ordering::Release);
        }
        res
    }

    fn disarm_close(&mut self) {
        self.shared.mark_peer_closed();
    }
}

enum PutMsgAction {
    Continue,
    Exited,
    ClosedClean,
    TransportLost,
}

fn handle_put_msg(
    target_display: &str,
    msg: Option<russh::ChannelMsg>,
    written: &mut Vec<u8>,
    max_output: Option<usize>,
    ran: &mut crate::provision::Ran,
    refused: &mut Option<String>,
) -> Result<(PutMsgAction, bool), RexError> {
    use russh::ChannelMsg;
    match msg {
        Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
            if let Some(limit) = max_output
                && written.len().saturating_add(data.len()) > limit
            {
                return Err(RexError::Ssh(format!("output from {target_display} exceeded {limit} byte limit")));
            }
            written.extend_from_slice(&data);
            Ok((PutMsgAction::Continue, true))
        }
        Some(ChannelMsg::ExitStatus { exit_status }) => {
            ran.status = Some(exit_status);
            Ok((PutMsgAction::Exited, true))
        }
        Some(ChannelMsg::ExitSignal { signal_name, .. }) => {
            ran.status.get_or_insert(128);
            refused.get_or_insert_with(|| format!("remote command on {target_display} terminated by signal {signal_name:?}"));
            Ok((PutMsgAction::Exited, true))
        }
        Some(ChannelMsg::Failure) => Err(RexError::Ssh(format!("exec on {target_display} was refused"))),
        Some(ChannelMsg::Close) => Ok((PutMsgAction::ClosedClean, true)),
        None => {
            refused.get_or_insert_with(|| format!("connection to {target_display} closed unexpectedly"));
            Ok((PutMsgAction::TransportLost, false))
        }
        Some(ChannelMsg::Success | ChannelMsg::Eof) => Ok((PutMsgAction::Continue, true)),
        Some(_) => Ok((PutMsgAction::Continue, false)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn put_stream_driver<R: ChannelRx, W: ChannelTx>(
    target_display: &str,
    mut rx: R,
    mut tx: W,
    command: &str,
    mut chunks: tokio::sync::mpsc::Receiver<Vec<u8>>,
    send_timeout: Duration,
    drain_idle_timeout: Duration,
    exit_drain_timeout: Duration,
    max_output: Option<usize>,
    eof_sent: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> Result<crate::provision::Ran, RexError> {
    tx.exec(command).await.map_err(|e| RexError::Ssh(format!("exec on {target_display} failed: {e}")))?;

    let mut ran = crate::provision::Ran::default();
    let mut written = Vec::new();
    let mut refused = None;
    let mut remote_closed = false;
    let mut closed_cleanly = false;
    let mut transport_lost = false;
    let mut remote_exited = false;

    'send: loop {
        let chunk = tokio::select! {
            c = chunks.recv() => match c {
                Some(chunk) => chunk,
                None => break 'send,
            },
            msg = rx.wait() => {
                let (action, _) = handle_put_msg(target_display, msg, &mut written, max_output, &mut ran, &mut refused)?;
                match action {
                    PutMsgAction::Continue => continue 'send,
                    PutMsgAction::Exited => {
                        remote_exited = true;
                        break 'send;
                    }
                    PutMsgAction::ClosedClean => {
                        remote_closed = true;
                        closed_cleanly = true;
                        break 'send;
                    }
                    PutMsgAction::TransportLost => {
                        remote_closed = true;
                        transport_lost = true;
                        break 'send;
                    }
                }
            }
        };
        let send = tx.data(&chunk[..]);
        tokio::pin!(send);
        let deadline = tokio::time::sleep(send_timeout);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                res = &mut send => match res {
                    Ok(()) => break,
                    Err(e) => {
                        refused = Some(format!("sending to {target_display} failed: {e}"));
                        break 'send;
                    }
                },
                msg = rx.wait() => {
                    let (action, _) = handle_put_msg(target_display, msg, &mut written, max_output, &mut ran, &mut refused)?;
                    match action {
                        PutMsgAction::Continue => {}
                        PutMsgAction::Exited => {
                            remote_exited = true;
                            break 'send;
                        }
                        PutMsgAction::ClosedClean => {
                            remote_closed = true;
                            closed_cleanly = true;
                            break 'send;
                        }
                        PutMsgAction::TransportLost => {
                            remote_closed = true;
                            transport_lost = true;
                            break 'send;
                        }
                    }
                }
                () = &mut deadline => return Err(RexError::Timeout),
            }
        }
    }

    if !remote_closed && !remote_exited && refused.is_none() {
        let eof = tx.eof();
        tokio::pin!(eof);
        let deadline = tokio::time::sleep(send_timeout);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                res = &mut eof => match res {
                    Ok(()) => {
                        if let Some(flag) = &eof_sent {
                            flag.store(true, std::sync::atomic::Ordering::Release);
                        }
                        break;
                    }
                    Err(e) => {
                        refused = Some(format!("sending to {target_display} failed: {e}"));
                        break;
                    }
                },
                msg = rx.wait() => {
                    let (action, _) = handle_put_msg(target_display, msg, &mut written, max_output, &mut ran, &mut refused)?;
                    match action {
                        PutMsgAction::Continue => {}
                        PutMsgAction::Exited => {
                            remote_exited = true;
                            break;
                        }
                        PutMsgAction::ClosedClean => {
                            remote_closed = true;
                            closed_cleanly = true;
                            break;
                        }
                        PutMsgAction::TransportLost => {
                            remote_closed = true;
                            transport_lost = true;
                            break;
                        }
                    }
                }
                () = &mut deadline => return Err(RexError::Timeout),
            }
        }
    }

    if !remote_closed {
        let mut post_exit_deadline = remote_exited.then(|| tokio::time::Instant::now() + exit_drain_timeout);
        let initial_deadline = post_exit_deadline.unwrap_or_else(|| tokio::time::Instant::now() + drain_idle_timeout);
        let deadline = tokio::time::sleep_until(initial_deadline);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                msg = rx.wait() => {
                    let (action, progress) = handle_put_msg(target_display, msg, &mut written, max_output, &mut ran, &mut refused)?;
                    match action {
                        PutMsgAction::ClosedClean => {
                            closed_cleanly = true;
                            break;
                        }
                        PutMsgAction::TransportLost => {
                            transport_lost = true;
                            break;
                        }
                        PutMsgAction::Exited => {
                            remote_exited = true;
                            // Set ONE fixed post-exit drain deadline on the first terminal
                            // exit message; never renew it on subsequent descendant output.
                            if post_exit_deadline.is_none() {
                                let fixed = tokio::time::Instant::now() + exit_drain_timeout;
                                post_exit_deadline = Some(fixed);
                                deadline.as_mut().reset(fixed);
                            }
                        }
                        PutMsgAction::Continue if progress && !remote_exited => {
                            deadline.as_mut().reset(tokio::time::Instant::now() + drain_idle_timeout);
                        }
                        PutMsgAction::Continue => {}
                    }
                }
                () = &mut deadline => {
                    if remote_exited {
                        // Command already exited and reported status; do not wait
                        // indefinitely for a lingering Close and leave the close
                        // guard armed so the channel closes on drop.
                        break;
                    }
                    return Err(RexError::Timeout);
                }
            }
        }
    }

    if closed_cleanly {
        tx.disarm_close();
    }
    ran.output = String::from_utf8_lossy(&written).into_owned();
    if transport_lost && !(ran.status.is_some_and(|s| s != 0) && !ran.output.trim().is_empty()) {
        return Err(RexError::Ssh(refused.unwrap_or_else(|| format!("connection to {target_display} closed unexpectedly"))));
    }
    if let Some(refused) = refused.filter(|_| ran.output.trim().is_empty()) {
        ran.output = refused;
        ran.status.get_or_insert(1);
    }
    Ok(ran)
}

/// Streaming stdout reader for one-shot remote commands (such as `olo-rex-link
/// fs read`) where 0 bytes of stdout is a valid result when exit status is 0.
pub struct ExecStdout {
    target: String,
    rx: GuardedChannelRx,
    tx: ChannelDropGuard,
    exit_status: Option<u32>,
    exit_signal: Option<String>,
    stderr: Vec<u8>,
    done: bool,
}

impl ExecStdout {
    /// Read the next non-empty stdout chunk, `Ok(None)` when the command exited
    /// cleanly with status 0 and closed its channel, or `Err` on non-zero exit,
    /// refused exec, or unexpected transport disconnect.
    pub async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>, RexError> {
        exec_stdout_next(&self.target, &mut self.rx, &mut self.tx, &mut self.exit_status, &mut self.exit_signal, &mut self.stderr, &mut self.done).await
    }
}

async fn exec_stdout_next<R: ChannelRx, W: ChannelTx>(
    target: &str,
    rx: &mut R,
    tx: &mut W,
    exit_status: &mut Option<u32>,
    exit_signal: &mut Option<String>,
    stderr: &mut Vec<u8>,
    done: &mut bool,
) -> Result<Option<bytes::Bytes>, RexError> {
    use russh::ChannelMsg;
    if *done {
        return Ok(None);
    }
    loop {
        match rx.wait().await {
            Some(ChannelMsg::Data { data }) => {
                if !data.is_empty() {
                    return Ok(Some(data));
                }
            }
            Some(ChannelMsg::ExtendedData { data, .. }) => {
                let room = EXEC_STDOUT_MAX_STDERR.saturating_sub(stderr.len());
                if room > 0 {
                    stderr.extend_from_slice(&data[..data.len().min(room)]);
                }
            }
            Some(ChannelMsg::ExitStatus { exit_status: code }) => {
                *exit_status = Some(code);
            }
            Some(ChannelMsg::ExitSignal { signal_name, .. }) => {
                *exit_signal = Some(format!("{signal_name:?}"));
            }
            Some(ChannelMsg::Failure) => {
                *done = true;
                return Err(RexError::Ssh(format!("exec on {target} was refused")));
            }
            Some(ChannelMsg::Close) => {
                *done = true;
                tx.disarm_close();
                if *exit_status == Some(0) {
                    return Ok(None);
                }
                let err_text = String::from_utf8_lossy(stderr).trim().to_owned();
                if !err_text.is_empty() {
                    return Err(RexError::Ssh(err_text));
                }
                if let Some(sig) = exit_signal.as_deref() {
                    return Err(RexError::Ssh(format!("remote command on {target} terminated by signal {sig}")));
                }
                if let Some(code) = *exit_status {
                    return Err(RexError::Ssh(format!("remote command on {target} exited with status {code}")));
                }
                return Err(RexError::Ssh(format!("remote command on {target} closed without exit status")));
            }
            None => {
                *done = true;
                return Err(RexError::Ssh(format!("connection to {target} closed unexpectedly")));
            }
            Some(_) => {}
        }
    }
}

#[derive(Clone, Copy)]
enum ExecKind {
    Dial,
    Command,
    Screen,
}

#[derive(Clone, Copy)]
enum EndReason {
    /// Both `ChannelMsg::Eof` and an explicit exit status or signal arrived.
    EofWithStatus,
    /// Peer sent explicit `ChannelMsg::Close`.
    ExplicitClose,
    /// Receiver ended (`None`) without explicit `ChannelMsg::Close`
    /// (SSH transport lost or driver exited).
    TransportLost,
}

/// Maximum stderr bytes retained across the lifetime of an exec stream so a
/// failed remote command explains why it failed without unbounded buffering.
const EXEC_STDERR_CAP: usize = 4096;

struct ExecWriter<W> {
    inner: W,
    shared: Arc<ExecShared>,
}

impl<W: AsyncWrite + Unpin> AsyncWrite for ExecWriter<W> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &[u8]) -> std::task::Poll<io::Result<usize>> {
        use std::task::Poll;
        if self.shared.shutdown_started.load(Ordering::Acquire) {
            return Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "SSH channel stdin already shut down")));
        }
        if self.shared.peer_closed.load(Ordering::Acquire) || self.shared.peer_exited.load(Ordering::Acquire) {
            return Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "SSH channel closed by peer")));
        }
        match Pin::new(&mut self.inner).poll_write(cx, buf) {
            Poll::Ready(res) => Poll::Ready(res),
            Poll::Pending => {
                // Only pay for waker registration when actually stalled (e.g.
                // waiting on window credit), then recheck peer state so a
                // concurrent peer exit/close can never lose a wakeup. Note:
                // russh's own driver ALSO wakes `ChannelTx` directly on peer
                // CLOSE / disconnect even when nobody is reading (Finding 4).
                self.shared.writer_waker.register(cx.waker());
                if self.shared.peer_closed.load(Ordering::Acquire) || self.shared.peer_exited.load(Ordering::Acquire) {
                    return Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "SSH channel closed by peer")));
                }
                Poll::Pending
            }
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<io::Result<()>> {
        use std::task::Poll;
        if self.shared.eof_sent.load(Ordering::Acquire) {
            return Poll::Ready(Ok(()));
        }
        // Set `shutdown_started` BEFORE polling `inner.poll_shutdown` so even
        // if shutdown is cancelled at `Pending`, a subsequent `poll_write`
        // cannot complete russh's stored EOF permit (Finding 10).
        self.shared.shutdown_started.store(true, Ordering::Release);
        if self.shared.peer_closed.load(Ordering::Acquire) {
            self.shared.eof_sent.store(true, Ordering::Release);
            return Poll::Ready(Ok(()));
        }
        let res = std::task::ready!(Pin::new(&mut self.inner).poll_shutdown(cx));
        if res.is_ok() {
            self.shared.eof_sent.store(true, Ordering::Release);
        }
        Poll::Ready(res)
    }
}

/// Streams bytes from an SSH exec channel with the final ending rule for
/// `Command` / `Screen` streams (Findings 2, 3, 5):
/// - Any non-zero `ExitStatus` or `ExitSignal` is an error after received
///   stdout bytes, whenever it arrives (retaining bounded `ext == 1` stderr).
/// - Channel `EOF` certifies output completeness: `EOF` + `ExitStatus(0)`, or
///   `EOF` + explicit `CLOSE` (with status 0 or with no status), ends cleanly.
/// - Any end without `EOF` (transport lost, bare `CLOSE`, dropped receiver)
///   returns `UnexpectedEof` regardless of any earlier `ExitStatus(0)`.
/// - After `EOF`, waits for `ExitStatus`, `ExitSignal`, or `CLOSE` before
///   answering (see [`SshSessionPool::exec_io`] for the audited caller list).
/// - Releases `read` immediately on terminal completion (`Command`/`Screen`
///   end or `Dial` half-close `EOF`) so a kept stream never fills russh's
///   channel buffer, while preserving duplex half-close writes on `Dial`.
struct ExecOutput {
    read: Option<russh::ChannelReadHalf>,
    prefetched: VecDeque<russh::ChannelMsg>,
    pending: Option<(bytes::Bytes, usize)>,
    kind: ExecKind,
    opened: bool,
    eof_seen: bool,
    done: bool,
    exit_status: Option<u32>,
    exit_signal: Option<russh::Sig>,
    stderr: Vec<u8>,
    shared: Arc<ExecShared>,
    _guard: ChannelDropGuard,
}

impl ExecOutput {
    fn format_with_stderr(&self, base: String) -> io::Error {
        let err = String::from_utf8_lossy(&self.stderr).trim().to_owned();
        if err.is_empty() { io::Error::other(base) } else { io::Error::other(format!("{base}: {err}")) }
    }

    fn finish_outcome(&mut self, reason: EndReason) -> io::Result<()> {
        self.done = true;
        // Drop the russh mpsc::Receiver immediately so no subsequent
        // WindowAdjusted/ExitStatus/Close can fill its queue and stall the
        // SSH packet driver while the stream is still held (Finding 2).
        self.read = None;
        self.prefetched.clear();
        match self.kind {
            ExecKind::Dial => {
                if self.opened {
                    return Ok(());
                }
                if let Some(127) = self.exit_status {
                    return Err(io::Error::other("remote rex command not found; install Rex on the remote host and add it to PATH"));
                }
                if let Some(code) = self.exit_status {
                    return Err(io::Error::other(format!("remote rex dial-stdio exited with status {code}")));
                }
                if let Some(sig) = &self.exit_signal {
                    return Err(io::Error::other(format!("remote command terminated by signal {sig:?}")));
                }
                Err(io::Error::other("remote SSH channel closed before dial-stdio replied"))
            }
            ExecKind::Command | ExecKind::Screen => {
                // 1. Explicit failure (non-zero exit status or exit signal) is
                //    ALWAYS an error to the reader, whenever it arrived.
                if let Some(code) = self.exit_status
                    && code != 0
                {
                    if matches!(self.kind, ExecKind::Screen) && !self.opened {
                        if code == 69 {
                            return Err(io::Error::other("the host has no screens-capable Olo helper"));
                        }
                        if code == 127 {
                            return Err(io::Error::other("Olo's helper was not found on the host"));
                        }
                    }
                    let what = if matches!(self.kind, ExecKind::Screen) { "remote screen helper" } else { "remote command" };
                    return Err(self.format_with_stderr(format!("{what} exited with status {code}")));
                }
                if let Some(sig) = &self.exit_signal {
                    return Err(self.format_with_stderr(format!("remote command terminated by signal {sig:?}")));
                }
                // 2. Channel EOF certifies output is whole: EOF + ExitStatus(0)
                //    or EOF + explicit CLOSE (with status 0 or none) is clean.
                if self.eof_seen && matches!(reason, EndReason::EofWithStatus | EndReason::ExplicitClose) {
                    return Ok(());
                }
                // 3. Ending without EOF (transport lost, bare CLOSE, or dropped
                //    receiver), or losing transport after EOF before status or
                //    CLOSE, is `UnexpectedEof` whatever status came before it.
                let base = if self.opened { "remote SSH channel closed before command finished" } else { "remote SSH channel closed before replying" };
                let err = String::from_utf8_lossy(&self.stderr).trim().to_owned();
                let msg = if err.is_empty() { base.to_owned() } else { format!("{base}: {err}") };
                Err(io::Error::new(io::ErrorKind::UnexpectedEof, msg))
            }
        }
    }
}

impl AsyncRead for ExecOutput {
    fn poll_read(self: Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &mut ReadBuf<'_>) -> std::task::Poll<io::Result<()>> {
        use russh::ChannelMsg;
        use std::task::{Poll, ready};
        let this = self.get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if let Some((data, idx)) = this.pending.as_mut() {
            let n = buf.remaining().min(data.len() - *idx);
            buf.put_slice(&data[*idx..*idx + n]);
            *idx += n;
            if *idx == data.len() {
                this.pending = None;
            }
            return Poll::Ready(Ok(()));
        }
        if this.done {
            return Poll::Ready(Ok(()));
        }
        loop {
            let message = if let Some(msg) = this.prefetched.pop_front() {
                Some(msg)
            } else {
                let Some(read) = this.read.as_mut() else {
                    this.done = true;
                    return Poll::Ready(Ok(()));
                };
                ready!(std::pin::pin!(read.wait()).poll(cx))
            };
            match message {
                Some(ChannelMsg::Data { data }) => {
                    if data.is_empty() || this.eof_seen {
                        continue;
                    }
                    this.opened = true;
                    let n = buf.remaining().min(data.len());
                    buf.put_slice(&data[..n]);
                    if n < data.len() {
                        this.pending = Some((data, n));
                    }
                    return Poll::Ready(Ok(()));
                }
                Some(ChannelMsg::ExtendedData { data, ext: 1 }) if !matches!(this.kind, ExecKind::Dial) => {
                    let room = EXEC_STDERR_CAP.saturating_sub(this.stderr.len());
                    if room > 0 {
                        this.stderr.extend_from_slice(&data[..data.len().min(room)]);
                    }
                }
                Some(ChannelMsg::Eof) => {
                    this.eof_seen = true;
                    if matches!(this.kind, ExecKind::Dial) && this.opened {
                        // Preserve duplex byte-stream half-close for dial-stdio:
                        // drop receiver immediately (Finding 2) without marking
                        // `peer_closed` so opposite-direction writes still work
                        // (and russh's driver still wakes writes on peer CLOSE).
                        this.done = true;
                        this.read = None;
                        return Poll::Ready(Ok(()));
                    }
                    if this.exit_status.is_some() || this.exit_signal.is_some() {
                        return Poll::Ready(this.finish_outcome(EndReason::EofWithStatus));
                    }
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    this.exit_status = Some(exit_status);
                    this.shared.mark_peer_exited();
                    if this.eof_seen && !matches!(this.kind, ExecKind::Dial) {
                        return Poll::Ready(this.finish_outcome(EndReason::EofWithStatus));
                    }
                }
                Some(ChannelMsg::ExitSignal { signal_name, .. }) => {
                    this.exit_signal = Some(signal_name);
                    this.shared.mark_peer_exited();
                    if this.eof_seen && !matches!(this.kind, ExecKind::Dial) {
                        return Poll::Ready(this.finish_outcome(EndReason::EofWithStatus));
                    }
                }
                Some(ChannelMsg::Failure) => {
                    this.shared.mark_peer_exited();
                    this.done = true;
                    this.read = None;
                    let msg = match this.kind {
                        ExecKind::Dial => "remote SSH server refused dial-stdio",
                        ExecKind::Screen => "remote SSH server refused screen helper",
                        ExecKind::Command => "remote SSH server refused exec",
                    };
                    return Poll::Ready(Err(io::Error::other(msg)));
                }
                Some(ChannelMsg::Close) => {
                    this.shared.mark_peer_closed();
                    return Poll::Ready(this.finish_outcome(EndReason::ExplicitClose));
                }
                None => {
                    this.shared.mark_peer_closed();
                    return Poll::Ready(this.finish_outcome(EndReason::TransportLost));
                }
                _ => {}
            }
        }
    }
}

#[derive(Clone)]
struct ResolvedSshConfig {
    hostname: String,
    port: u16,
    user: String,
    identity_files: Vec<PathBuf>,
    keepalive_secs: u64,
    keepalive_max: usize,
    connect_timeout: Duration,
    proxy_command: Option<String>,
    jumps: Vec<String>,
    /// `Compression` in the person's SSH config, where it says.
    compression: Option<bool>,
}

/// Resolved endpoint & host identity pinned by a primary connection so every
/// secondary (`further` or `screen`) connection dials the exact same machine
/// and verifies the exact same host key (Finding 6).
#[derive(Clone)]
struct PinnedEndpoint {
    resolved: ResolvedSshConfig,
    peer_addr: Option<std::net::SocketAddr>,
    verified_key: Option<String>,
    generation: u64,
    /// Keep the authenticated jump chain for secondary connections too.
    via: Option<Arc<PooledHandle>>,
}

enum ConnectMode {
    Primary { peer: PeerCell, verified: KeyCell, generation: u64 },
    Secondary { pinned: PinnedEndpoint, silent: bool },
}

/// Cap connect and silent key/agent authentication on automatic secondary
/// screen connections so a 1-connection gateway or firewall drop falls back
/// promptly to the primary connection (Finding 7).
const SILENT_SCREEN_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

fn resolve_ssh_config(target: &SshTarget) -> Result<ResolvedSshConfig, RexError> {
    resolve_ssh_config_in(target, std::env::var("HOME").ok().as_deref())
}

/// [`resolve_ssh_config`] for an account whose home is `home`.
fn resolve_ssh_config_in(target: &SshTarget, home: Option<&str>) -> Result<ResolvedSshConfig, RexError> {
    let default_user = std::env::var("USER").unwrap_or_else(|_| "root".to_owned());
    let mut cfg = ResolvedSshConfig {
        hostname: target.host.clone(),
        port: target.port.unwrap_or(22),
        user: target.user.clone().unwrap_or(default_user),
        identity_files: Vec::new(),
        keepalive_secs: 30,
        keepalive_max: 3,
        connect_timeout: Duration::from_secs(10),
        proxy_command: None,
        jumps: Vec::new(),
        compression: None,
    };

    let ssh_dir = home.map(|home| PathBuf::from(home).join(".ssh"));
    // (The file the target names, as ssh's `-F`, that one alone, read
    // whether there is a home or not; else `~/.ssh/config`.)
    let cfg_path = target.config_file.clone().or_else(|| ssh_dir.as_ref().map(|dir| dir.join("config")));
    if let Some(file) = cfg_path.and_then(|path| File::open(path).ok()) {
        let mut reader = BufReader::new(file);
        let parsed = SshConfig::default().parse(&mut reader, ParseRule::ALLOW_UNKNOWN_FIELDS | ParseRule::ALLOW_UNSUPPORTED_FIELDS).map_err(|e| RexError::Ssh(format!("reading SSH config: {e}")))?;
        let params = parsed.query(&target.host);
        if let Some(limit) = params.connect_timeout.filter(|t| !t.is_zero()) {
            cfg.connect_timeout = limit;
        }
        if let Some(hn) = params.host_name {
            cfg.hostname = hn;
        }
        if target.port.is_none()
            && let Some(p) = params.port
        {
            cfg.port = p;
        }
        if target.user.is_none()
            && let Some(u) = params.user
        {
            cfg.user = u;
        }
        if let Some(files) = params.identity_file {
            for f in files {
                cfg.identity_files.push(match home {
                    Some(home) => expand_tilde(&f, home),
                    None => f,
                });
            }
        }
        cfg.compression = params.compression;
        if let Some(ka) = params.server_alive_interval {
            cfg.keepalive_secs = ka.as_secs();
        }
        if let Some(value) = params.unsupported_fields.get("serveralivecountmax").and_then(|v| v.first()) {
            cfg.keepalive_max = value.parse().map_err(|_| RexError::Ssh("invalid ServerAliveCountMax".into()))?;
        }
        if let Some(parts) = params.unsupported_fields.get("proxycommand") {
            let command = parts.join(" ");
            if !command.is_empty() && !command.eq_ignore_ascii_case("none") {
                cfg.proxy_command = Some(command);
            }
        }
        if cfg.proxy_command.is_none()
            && let Some(jumps) = params.proxy_jump.filter(|jumps| !jumps.is_empty() && !(jumps.len() == 1 && jumps[0].eq_ignore_ascii_case("none")))
        {
            if !target.allow_proxy_jump {
                return Err(RexError::Ssh("ProxyJump is unsupported. Configure a ProxyCommand for this host.".into()));
            }
            cfg.jumps = jumps;
        }
    }
    if let Some(ssh_dir) = &ssh_dir {
        for name in ["id_ed25519", "id_ecdsa", "id_rsa"] {
            let p = ssh_dir.join(name);
            if p.exists() && !cfg.identity_files.contains(&p) {
                cfg.identity_files.push(p);
            }
        }
    }
    Ok(cfg)
}

fn expand_tilde(path: &Path, home: &str) -> PathBuf {
    if let Some(s) = path.to_str()
        && let Some(rest) = s.strip_prefix("~/")
    {
        return PathBuf::from(home).join(rest);
    }
    path.to_path_buf()
}

/// A connection's transport that this side can end at once, whatever its
/// driver waits on ([`Cut::sever`]): its reads end there (end of file),
/// its writes fail, and a task waiting on either is woken. A network change
/// ends its old connections so: a disconnect asked of the driver waits in a
/// queue it doesn't read while a channel's data waits for window, and a
/// stream on the gone route waited with it (Astra, round 1).
struct Severable<S> {
    inner: S,
    cut: Arc<Cut>,
}

/// The end of a [`Severable`] transport, kept by its connection.
#[derive(Default)]
struct Cut {
    severed: AtomicBool,
    reader: futures_util::task::AtomicWaker,
    writer: futures_util::task::AtomicWaker,
}

impl Cut {
    /// Ends the transport: what reads it is told of its end, what writes
    /// it fails, now.
    fn sever(&self) {
        self.severed.store(true, Ordering::SeqCst);
        self.reader.wake();
        self.writer.wake();
    }

    fn is_severed(&self) -> bool {
        self.severed.load(Ordering::SeqCst)
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Severable<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &mut ReadBuf<'_>) -> std::task::Poll<io::Result<()>> {
        // (Its waker kept before it is looked at again: a cut between the two
        // still wakes it.)
        self.cut.reader.register(cx.waker());
        if self.cut.is_severed() {
            return std::task::Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Severable<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>, data: &[u8]) -> std::task::Poll<io::Result<usize>> {
        self.cut.writer.register(cx.waker());
        if self.cut.is_severed() {
            return std::task::Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "the connection was ended here")));
        }
        Pin::new(&mut self.inner).poll_write(cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<io::Result<()>> {
        self.cut.writer.register(cx.waker());
        if self.cut.is_severed() {
            return std::task::Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "the connection was ended here")));
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<io::Result<()>> {
        if self.cut.is_severed() {
            return std::task::Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

struct ChildStdioStream {
    _child: tokio::process::Child,
    stdout: tokio::process::ChildStdout,
    stdin: tokio::process::ChildStdin,
}

impl tokio::io::AsyncRead for ChildStdioStream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> std::task::Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for ChildStdioStream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stdin).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_shutdown(cx)
    }
}

/// A host whose TCP connection took this long to open is far: what
/// passes between it and here is worth packing ([`compresses`]).
const FAR: Duration = Duration::from_millis(20);

/// Whether an SSH connection asks for compression (`zlib@openssh.com`,
/// begun once signed in): what the person's SSH config says
/// (`Compression`), else `OLO_REX_SSH_COMPRESSION` (yes or no: for
/// measuring), else whether the host is far, by how long its TCP
/// connection took to open (`opened_in`; not known through a
/// `ProxyCommand`, which is taken for far).
///
/// Measured, 2026-11-23 (HACKING, Rex, "Fewer bytes"): packed, a far
/// host's flood is a quarter to a third of its bytes, a program that
/// redraws its box at each key a tenth, and what Rex sends a fifth;
/// on a link with no delay the same flood took a quarter longer (the
/// host's SSH server packs on one core) and cost the app 6% more
/// instructions. So where the link is the bound, and not where it
/// isn't.
fn compresses(said: Option<bool>, knob: Option<bool>, opened_in: Option<Duration>) -> bool {
    said.or(knob).unwrap_or_else(|| opened_in.is_none_or(|took| took >= FAR))
}

async fn connect_and_authenticate(target: &SshTarget, askpass: Option<Arc<dyn SshAskpass>>, agent: AttemptAgent<'_>, mode: ConnectMode) -> Result<PooledHandle, RexError> {
    let (pinned, peer, verified, prompts) = match mode {
        ConnectMode::Primary { peer, verified, generation } => {
            let resolved = resolve_ssh_config(target)?;
            let via = jump::open(target, &resolved, askpass.clone(), generation).await?;
            (PinnedEndpoint { resolved, peer_addr: None, verified_key: None, generation, via }, peer, verified, PromptMode::Destination)
        }
        ConnectMode::Secondary { pinned, silent } => (pinned, PeerCell::default(), KeyCell::default(), if silent { PromptMode::Silent } else { PromptMode::Manual }),
    };
    authenticate_one(target, askpass, agent, pinned, peer, verified, prompts).await
}

enum PromptMode {
    Destination,
    Manual,
    Silent,
}

async fn authenticate_one(
    target: &SshTarget,
    askpass: Option<Arc<dyn SshAskpass>>,
    agent: AttemptAgent<'_>,
    pinned: PinnedEndpoint,
    peer: PeerCell,
    verified: KeyCell,
    prompts: PromptMode,
) -> Result<PooledHandle, RexError> {
    let silent = matches!(prompts, PromptMode::Silent);
    let PinnedEndpoint { resolved, peer_addr: pinned_addr, verified_key: expected_key, generation, via } = pinned;
    let mut config = client::Config::default();
    // Post-quantum KEX (`mlkem768x25519-sha256` first, classical fallback for
    // older OpenSSH < 9.9 hosts) and 256-bit AEAD ciphers preferred first while
    // retaining 128-bit fallback so older servers are never blocked (`kex_done`
    // emits a non-blocking warning notification whenever a legacy cipher/KEX
    // is negotiated).
    config.preferred.cipher =
        std::borrow::Cow::Borrowed(&[russh::cipher::CHACHA20_POLY1305, russh::cipher::AES_256_GCM, russh::cipher::AES_256_CTR, russh::cipher::AES_128_GCM, russh::cipher::AES_128_CTR]);
    // A small write goes when it is written. russh leaves Nagle's
    // algorithm on, which holds one back until what went before it is
    // acknowledged (a round trip of the link) and sends the two
    // together: two requests in one packet, which the server then takes
    // at once and may answer out of order. OpenSSH turns it off for a
    // terminal, and every other way Rex reaches a server has it off
    // (`transport`). Measured over a real link of 167 to 229 ms
    // (2026-11-23, `tests/host.rs`, typing): no change to what is typed
    // one write at a time, which is how Rex types (a letter's echo at
    // 241 to 355 ms with it on, 255 to 355 ms with it off, another
    // terminal printing or not); requests sent on each other's heels
    // are answered in one round trip, not one and a half (183 and 228
    // ms for 256 and 347), and in the order sent.
    config.nodelay = true;
    config.keepalive_interval = (resolved.keepalive_secs > 0).then(|| Duration::from_secs(resolved.keepalive_secs));
    config.keepalive_max = resolved.keepalive_max;
    // (For measuring: how much a host may send on a channel before it
    // is told to go on, to begin with.)
    let window_knob: Option<u32> = std::env::var("OLO_REX_SSH_WINDOW").ok().and_then(|v| v.parse().ok());
    if let Some(window) = window_knob {
        config.window_size = window;
    }
    let knob = std::env::var("OLO_REX_SSH_COMPRESSION").ok().map(|v| matches!(v.as_str(), "yes" | "1" | "on"));
    // (russh's names: its `ZLIB_LEGACY` is `zlib@openssh.com`, the one
    // OpenSSH's server offers; `ZLIB`, from the first packet, for
    // servers that still have it.)
    let packed = |mut config: client::Config, opened_in: Option<Duration>| {
        // (A far host's channels begin with a small window, which then
        // follows the link: `next_window`. `OLO_REX_SSH_WINDOW` says
        // otherwise, for measuring.)
        if window_knob.is_none() && opened_in.is_none_or(|took| took >= FAR) {
            config.window_size = WINDOW_FAR;
        }
        if compresses(resolved.compression, knob, opened_in) {
            config.preferred.compression = std::borrow::Cow::Borrowed(&[russh::compression::ZLIB_LEGACY, russh::compression::ZLIB, russh::compression::NONE]);
        }
        Arc::new(config)
    };

    let (waiting_tx, mut waiting) = tokio::sync::watch::channel(false);
    let notice = Arc::new(LoginNotice::default());
    let askpass = if silent { None } else { askpass.map(|ui| Prompts { ui, waiting: waiting_tx.clone(), notice: Arc::downgrade(&notice) }) };
    // Keep Verified identity private to this attempt until user authentication
    // actually succeeds so failed auth attempts never poison the pool's cell.
    let attempt_verified: KeyCell = Arc::new(std::sync::Mutex::new(None));
    let known_hosts = known_hosts_path().ok();
    let mut handler = SshClientHandler {
        host: resolved.hostname.clone(),
        port: resolved.port,
        user: resolved.user.clone(),
        askpass: askpass.clone(),
        known_hosts: known_hosts.clone(),
        round_trip: None,
        came: (std::time::Instant::now(), 0),
        fixed: window_knob.is_some(),
        agent: agent.relay,
        verified: attempt_verified.clone(),
        expected_key: expected_key.clone(),
    };
    // (A key nobody could be asked about is its own error: what to do
    // about it is another thing than for a host that can't be reached.)
    let unasked = askpass.is_none();
    let host = || format!("{}:{}", resolved.hostname, resolved.port);
    let path = || known_hosts.clone().unwrap_or_else(|| "~/.ssh/known_hosts".into());
    let failed_at = |how: &str, e: russh::Error| match e {
        russh::Error::UnknownKey if unasked => RexError::SshHostUnknown(host()),
        russh::Error::UnknownKey if target.allow_proxy_jump => cancelled(),
        russh::Error::Keys(russh::keys::Error::KeyChanged { line }) => RexError::SshHostChanged { host: host(), line, path: path() },
        russh::Error::Keys(russh::keys::Error::KeyRevoked { line }) => RexError::SshHostRevoked { host: host(), line, path: path() },
        russh::Error::Keys(russh::keys::Error::IO(e)) => RexError::Ssh(format!("the key of {}:{} couldn’t be checked ({e})", resolved.hostname, resolved.port)),
        e => RexError::Ssh(format!("{how} failed: {e}")),
    };
    let connected_addr: Arc<std::sync::Mutex<Option<std::net::SocketAddr>>> = Arc::new(std::sync::Mutex::new(pinned_addr));
    let connected_addr_w = connected_addr.clone();
    let cut = Arc::new(Cut::default());
    let connection = async {
        if let Some(parent) = &via {
            let channel = parent
                .handle
                .channel_open_direct_tcpip(resolved.hostname.clone(), u32::from(resolved.port), "127.0.0.1", 0)
                .await
                .map_err(|e| RexError::Ssh(format!("ProxyJump to {} failed: {e}", host())))?;
            let stream = Severable { inner: channel.into_stream(), cut: cut.clone() };
            client::connect_stream(packed(config, None), stream, handler).await.map_err(|e| failed_at("SSH connect via ProxyJump", e))
        } else if let Some(pc) = &resolved.proxy_command {
            let expanded = expand_proxy(pc, &resolved)?;
            let mut child = tokio::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(&expanded)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|e| RexError::Ssh(format!("ProxyCommand `{expanded}` failed: {e}")))?;
            let stdin = child.stdin.take().ok_or_else(|| RexError::Ssh("ProxyCommand missing stdin".into()))?;
            let stdout = child.stdout.take().ok_or_else(|| RexError::Ssh("ProxyCommand missing stdout".into()))?;
            let stream = Severable { inner: ChildStdioStream { _child: child, stdout, stdin }, cut: cut.clone() };
            client::connect_stream(packed(config, None), stream, handler).await.map_err(|e| failed_at("SSH connect via ProxyCommand", e))
        } else {
            // (The connection is opened here, not by russh, to know
            // how long it took: the host's name is looked up first, so
            // that isn't counted. Secondary connections dial the exact
            // `pinned_addr` of the primary without re-resolving DNS.)
            let failed = |e: std::io::Error| RexError::Ssh(format!("SSH connect {}:{} failed: {e}", resolved.hostname, resolved.port));
            let addresses: Vec<std::net::SocketAddr> = match pinned_addr {
                Some(addr) => vec![addr],
                None => tokio::net::lookup_host((resolved.hostname.as_str(), resolved.port)).await.map_err(failed)?.collect(),
            };
            let began = std::time::Instant::now();
            let stream = tokio::net::TcpStream::connect(&addresses[..]).await.map_err(failed)?;

            // (`OLO_REX_SSH_OPENED_IN_MS`: taken to have opened in so
            // long, for the rig, whose far host opens at once whatever
            // its link's delay: what follows from a host being far, or
            // from its round trip, is then as on a real one.)
            let opened_in = std::env::var("OLO_REX_SSH_OPENED_IN_MS").ok().and_then(|v| v.parse().ok()).map_or(began.elapsed(), Duration::from_millis);
            handler.round_trip = Some(opened_in);
            let peer_sock = stream.peer_addr().ok();
            *connected_addr_w.lock().unwrap_or_else(|e| e.into_inner()) = peer_sock;
            *peer.lock().unwrap_or_else(|e| e.into_inner()) = peer_sock.map(|a| (a.ip(), opened_in));
            stream.set_nodelay(true).map_err(failed)?;
            let stream = Severable { inner: stream, cut: cut.clone() };
            client::connect_stream(packed(config, Some(opened_in)), stream, handler).await.map_err(|e| failed_at(&format!("SSH connect {}:{}", resolved.hostname, resolved.port), e))
        }
    };

    let connect_limit = if silent { resolved.connect_timeout.min(SILENT_SCREEN_CONNECT_TIMEOUT) } else { resolved.connect_timeout };
    let auth_limit = if silent { SILENT_SCREEN_CONNECT_TIMEOUT } else { Duration::from_secs(120) };
    let session = network_timeout(connect_limit, &mut waiting, connection).await?;
    // The key belongs to this handshake. Never use the pool's last
    // successful connection or a jump host for a saved login.
    let checked = matches!(prompts, PromptMode::Destination).then_some(&attempt_verified);
    let handle = network_timeout(auth_limit, &mut waiting, authenticate(session, target, &resolved, askpass, checked, agent.issue)).await?;
    drop(notice);
    let peer_addr = *connected_addr.lock().unwrap_or_else(|e| e.into_inner());
    // Bind and publish Verified identity ONLY after user authentication succeeds.
    let handle_verified = attempt_verified
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .or_else(|| expected_key.clone().map(|key| Verified { hostname: resolved.hostname.clone(), port: resolved.port, user: resolved.user.clone(), key }));
    *verified.lock().unwrap_or_else(|e| e.into_inner()) = handle_verified.clone();
    let verified_key = expected_key.or_else(|| handle_verified.as_ref().map(|v| v.key.clone()));
    Ok(PooledHandle { handle, runtime: tokio::runtime::Handle::current(), pinned: PinnedEndpoint { resolved, peer_addr, verified_key, generation, via }, verified: handle_verified, cut })
}

fn expand_proxy(command: &str, resolved: &ResolvedSshConfig) -> Result<String, RexError> {
    let mut expanded = String::new();
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            expanded.push(c);
            continue;
        }
        let value = match chars.next() {
            Some('%') => {
                expanded.push('%');
                continue;
            }
            Some('p') => {
                expanded.push_str(&resolved.port.to_string());
                continue;
            }
            Some('h') => &resolved.hostname,
            Some('r') => &resolved.user,
            _ => return Err(RexError::Ssh("Unsupported ProxyCommand substitution".into())),
        };
        if value.starts_with('-') || !value.bytes().all(|c| c.is_ascii_alphanumeric() || b".-_@:+%".contains(&c)) {
            return Err(RexError::Ssh("Invalid name for ProxyCommand substitution".into()));
        }
        expanded.push_str(value);
    }
    Ok(expanded)
}

async fn authenticate(
    mut session: Handle<SshClientHandler>,
    target: &SshTarget,
    resolved: &ResolvedSshConfig,
    askpass: Option<Prompts>,
    checked: Option<&KeyCell>,
    report: Option<&mut Option<AgentIssue>>,
) -> Result<Handle<SshClientHandler>, RexError> {
    // 1. Try SSH Agent (`SSH_AUTH_SOCK` / Olo Passwords).
    let socket = resolve_agent_socket(target.agent_socket.as_deref());
    let mut issue = socket.as_ref().map(|_| AgentIssue::Unavailable);
    if let Some(agent_sock) = socket
        && let Ok(mut agent) = AgentClient::connect_uds(&agent_sock).await
        && let Ok(identities) = agent.request_identities().await
    {
        issue = identities.is_empty().then_some(AgentIssue::Empty);
        let rsa_hash = session.best_supported_rsa_hash().await.ok().flatten().flatten();
        let is_olo_passwords_agent = agent_sock == olo_xdg::ssh_agent_socket();
        for ident in identities {
            // (The key the person chose, and no other: each one tried
            // counts against what the server allows.)
            if target.only_key.as_ref().is_some_and(|only| *only != AgentKey::of(&ident).fingerprint) {
                continue;
            }
            let (weak_alg, fp) = match &ident {
                AgentIdentity::PublicKey { key, .. } => (weak_public_key_label(key), key.fingerprint(russh::keys::HashAlg::Sha256).to_string()),
                AgentIdentity::Certificate { certificate, .. } => {
                    let pk = russh::keys::PublicKey::from(certificate.public_key().clone());
                    (weak_public_key_label(&pk), pk.fingerprint(russh::keys::HashAlg::Sha256).to_string())
                }
            };
            let ok = match ident {
                AgentIdentity::PublicKey { key, .. } => {
                    let hash = if key.algorithm().is_rsa() { rsa_hash } else { None };
                    signed(askpass.as_ref(), &resolved.hostname, session.authenticate_publickey_with(&resolved.user, key, hash, &mut agent)).await.map(|r| r.success()).unwrap_or(false)
                }
                AgentIdentity::Certificate { certificate, .. } => {
                    let hash = if certificate.algorithm().is_rsa() { rsa_hash } else { None };
                    signed(askpass.as_ref(), &resolved.hostname, session.authenticate_certificate_with(&resolved.user, certificate, hash, &mut agent)).await.map(|r| r.success()).unwrap_or(false)
                }
            };
            if ok {
                // Olo Passwords' own SSH agent already warns with the item title;
                // warn here for external agents (e.g. system ssh-agent).
                if !is_olo_passwords_agent && let Some(alg) = weak_alg {
                    emit_weak_crypto(WeakCryptoNotice {
                        dedup_key: format!("ssh-auth-key:{fp}"),
                        title: format!("Weak SSH key used for {}", resolved.hostname),
                        body: format!("Authenticated with a legacy {alg} key. Your connection was not blocked — open Olo Doctor’s Post-Quantum Transition Wizard to generate an Ed25519 replacement."),
                    });
                }
                return Ok(session);
            }
        }
    }

    // 2. Try local identity files (with optional askpass passphrase prompt).
    let rsa_hash = session.best_supported_rsa_hash().await.ok().flatten().flatten();
    for key_path in &resolved.identity_files {
        if !key_path.is_file() || target.only_key.is_some() {
            continue;
        }
        let key = match load_secret_key(key_path, None) {
            Ok(k) => Some(k),
            Err(russh::keys::Error::KeyIsEncrypted) => {
                if let Some(ask) = askpass.as_ref() {
                    let prompt = format!("Enter passphrase for SSH key {}:", key_path.display());
                    let pw = ask.secret("SSH Key Passphrase", &prompt, false).await?;
                    load_secret_key(key_path, Some(pw.as_str())).ok()
                } else {
                    None
                }
            }
            Err(e) => {
                tracing::debug!("could not load SSH identity {}: {e}", key_path.display());
                None
            }
        };
        if let Some(k) = key {
            let weak_alg = weak_public_key_label(k.public_key());
            let hash = if k.algorithm().is_rsa() { rsa_hash } else { None };
            let pair = russh::keys::PrivateKeyWithHashAlg::new(Arc::new(k), hash);
            if session.authenticate_publickey(&resolved.user, pair).await.map(|r| r.success()).unwrap_or(false) {
                if let Some(alg) = weak_alg {
                    let name = key_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| key_path.display().to_string());
                    emit_weak_crypto(WeakCryptoNotice {
                        dedup_key: format!("ssh-file-key:{}", key_path.display()),
                        title: format!("Weak SSH key used: {name}"),
                        body: format!(
                            "Authenticated to {} with a legacy {alg} key. Your connection was not blocked — open Olo Doctor’s Post-Quantum Transition Wizard to generate an Ed25519 replacement.",
                            resolved.hostname
                        ),
                    });
                }
                return Ok(session);
            }
        }
    }

    // 3. Try keyboard-interactive (2FA / PAM) or password via native Olo askpass.
    if let Some(ask) = askpass.as_ref().filter(|_| !target.keys_only) {
        let methods = match session.authenticate_none(&resolved.user).await.map_err(|e| RexError::Ssh(e.to_string()))? {
            AuthResult::Success => return Ok(session),
            AuthResult::Failure { remaining_methods, .. } => remaining_methods,
        };
        if methods.contains(&MethodKind::KeyboardInteractive) {
            'attempts: for _ in 0..3 {
                let mut resp = session.authenticate_keyboard_interactive_start(&resolved.user, None).await.map_err(|e| RexError::Ssh(e.to_string()))?;
                loop {
                    match resp {
                        KeyboardInteractiveAuthResponse::Success => return Ok(session),
                        KeyboardInteractiveAuthResponse::Failure { remaining_methods, .. } => {
                            if !remaining_methods.contains(&MethodKind::KeyboardInteractive) {
                                break 'attempts;
                            }
                            break;
                        }
                        KeyboardInteractiveAuthResponse::InfoRequest { name, instructions, prompts } => {
                            if prompts.is_empty() {
                                ask.message(&resolved.hostname, &instructions);
                            }
                            let mut answers = Vec::with_capacity(prompts.len());
                            let title = if name.is_empty() { format!("SSH Authentication ({}@{})", resolved.user, resolved.hostname) } else { name };
                            for p in prompts {
                                let full_prompt = if instructions.is_empty() { p.prompt } else { format!("{instructions}\n{}", p.prompt) };
                                let ans = ask.secret(&title, &full_prompt, p.echo).await?;
                                answers.push(ans.to_string());
                            }
                            resp = session.authenticate_keyboard_interactive_respond(answers).await.map_err(|e| RexError::Ssh(format!("keyboard-interactive failed: {e}")))?;
                        }
                    }
                }
            }
        }
        if methods.contains(&MethodKind::Password) {
            let prompt = format!("Password for {}@{}:", resolved.user, resolved.hostname);
            for _ in 0..3 {
                let peer = checked.and_then(|cell| cell.lock().unwrap_or_else(|e| e.into_inner()).clone());
                let pw = if let Some(peer) = peer {
                    let (shown, text) = (peer.clone(), prompt.clone());
                    let answer = ask.ask(move |ui| ui.prompt_password(&shown, &text)).await.map_err(|e| RexError::Ssh(e.to_string()))?.ok_or_else(cancelled)?;
                    if !checked.is_some_and(|key| key.lock().unwrap_or_else(|e| e.into_inner()).as_ref() == Some(&peer)) {
                        return Err(cancelled());
                    }
                    answer
                } else {
                    ask.secret("SSH Password", &prompt, false).await?
                };
                match session.authenticate_password(&resolved.user, pw.as_str()).await.map_err(|e| RexError::Ssh(e.to_string()))? {
                    AuthResult::Success => return Ok(session),
                    AuthResult::Failure { remaining_methods, .. } if !remaining_methods.contains(&MethodKind::Password) => break,
                    _ => {}
                }
            }
        }
    }

    if let Some(report) = report {
        *report = issue;
    }
    Err(RexError::SshRefused(format!("{}@{}:{}", resolved.user, resolved.hostname, resolved.port)))
}

fn cancelled() -> RexError {
    RexError::Ssh("SSH authentication canceled".into())
}

fn shell_escape(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// What is run on the host for a connection to its Rex server: the
/// server's own `dial-stdio`, and for a control connection that may go
/// through Olo's helper (`helper`, the name of the build the app
/// carries), the helper in front of it:
/// - the app's own build, where the host has it;
/// - else the newest other build of the helper there (after an upgrade
///   of Olo, until the new one is put there: the helper says what it
///   does by a number, `olo_rex_link::VERSION`, and the app asks no
///   more of it);
/// - else the server itself, as before.
///
/// A helper is only run if the file is the account's own and answers
/// when asked its version (a home that runs nothing, a file for
/// another machine, a file cut short: straight to the server, never a
/// connection that fails). Its file is named for the machine too
/// (`uname -m` there): a home shared by hosts of two kinds holds one
/// for each. The choice is made by `sh`, whatever the account's own
/// shell is (fish and csh have no `if … then … fi`); every shell takes
/// the one quoted word it is given.
/// What is run on the host to start the helper's own link over UDP:
/// the app's own build of the helper (no other: the two ends of the
/// link are of one build), in its `quic` mode, with what it dials for
/// each stream. Where that build isn't there, or runs nothing, it ends
/// at once and there is no link.
fn quic_command(socket: Option<&str>, id: &str) -> String {
    let dial = rex_dial(socket);
    let dir = crate::helper::DIR;
    let script = format!("{FIND_REX}L=\"$HOME\"/{dir}/olo-rex-link-{id}-$(uname -m); if [ -f \"$L\" ] && [ -O \"$L\" ]; then exec \"$L\" quic -- {dial}; fi; exit 127");
    format!("sh -c {}", shell_escape(&script))
}

/// `rex` where an SSH command on the host finds it: on its path, else
/// where Rex's own installer puts an account's (`~/.local/bin`), which a
/// command's shell doesn't have on its path on Ubuntu (its `.bashrc` stops
/// before its lines when not interactive): as `provision`'s look finds it.
/// An Ubuntu host set up for an account's own server was never reached
/// ("remote rex command not found", the rig's move test, 2026-11-25).
const FIND_REX: &str = "R=$(command -v rex 2> /dev/null) || R=\"$HOME\"/.local/bin/rex; ";

/// The server's command, `rex` as [`FIND_REX`] found it.
fn rex_dial(socket: Option<&str>) -> String {
    match socket {
        Some(sock) => format!("\"$R\" -S unix://{} __internal dial-stdio", shell_escape(sock)),
        None => "\"$R\" __internal dial-stdio".to_owned(),
    }
}

fn dial_command(socket: Option<&str>, helper: Option<&str>) -> String {
    let dial = rex_dial(socket);
    let Some(id) = helper else { return format!("sh -c {}", shell_escape(&format!("{FIND_REX}exec {dial}"))) };
    let dir = crate::helper::DIR;
    let script = format!(
        "{FIND_REX}d=\"$HOME\"/{dir}; m=$(uname -m); \
         run() {{ if [ -f \"$1\" ] && [ -O \"$1\" ] && \"$1\" --version > /dev/null 2>&1; then exec \"$1\" -- {dial}; fi; }}; \
         run \"$d/olo-rex-link-{id}-$m\"; \
         for L in $(ls -t \"$d\"/olo-rex-link-*-\"$m\" 2> /dev/null); do run \"$L\"; done; \
         exec {dial}"
    );
    format!("sh -c {}", shell_escape(&script))
}

/// What is run on the host over SSH for an Agent Screens command or stream
/// ([`SshSessionPool::open_screen_stream`] and one-shot `olo-rex-link screen`
/// commands): prefers the app's own build of the helper (`helper`, from
/// [`SshSessionPool::set_helper`]), else the newest eligible other build for
/// this machine in `helper::DIR` (selected from quoted glob matches with
/// `[ -nt ]`, never word-splitting `ls` output).
///
/// Each candidate is verified to be an account-owned regular file whose
/// `PATH=/dev/null "$1" screen --protocol </dev/null 2>/dev/null` exits 0 and
/// emits valid JSON carrying `"proto": <digit>` and a `"commands": [...]`
/// array (allowing arbitrary JSON whitespace around `:` and `[`); for the
/// streaming verbs (`follow`, `stream`, `history-stream`, `export`, and 2-arg
/// `history NAME`), membership is tested strictly inside the `"commands"`
/// array (never `"capabilities"`). For non-streaming commands (`--protocol`,
/// one-shot CLI verbs, and legacy `history NAME --wire`), a `--protocol`-capable
/// helper always wins over a newer help-only build, falling back to a legacy
/// `screen --help` (`"usage: olo screen"*`) helper only when no
/// `--protocol`-capable build exists on the host. Exits with status 69 if no
/// eligible helper is found.
///
/// Mirrors `olo-rex-link`'s QUIC `SCREEN` dispatch by rewriting 2-arg
/// `history NAME` to `history-stream NAME` so both transports speak the same
/// binary wire protocol, and quotes every argument for the remote POSIX shell
/// via [`shell_escape`].
pub fn screen_command(helper: Option<&str>, args: &[String]) -> String {
    let dir = crate::helper::DIR;
    let helper = helper.filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric()));
    let streaming_verb = match args.first().map(String::as_str) {
        Some("follow") => Some("follow"),
        Some("stream") => Some("stream"),
        Some("history-stream") => Some("history-stream"),
        Some("history") if args.len() == 2 => Some("history-stream"),
        Some("export") => Some("export"),
        _ => None,
    };
    let mut quoted = String::new();
    for (i, arg) in args.iter().enumerate() {
        let arg = if i == 0 && arg == "history" && args.len() == 2 { "history-stream" } else { arg.as_str() };
        quoted.push(' ');
        quoted.push_str(&shell_escape(arg));
    }
    let verb_match = streaming_verb.map(|v| format!("case \"$cmds\" in *'\"{v}\"'*) ;; *) return 1 ;; esac; ")).unwrap_or_default();
    let preferred_proto = helper.map(|id| format!("if probe_proto \"$d/olo-rex-link-{id}-$m\"; then exec \"$d/olo-rex-link-{id}-$m\" screen{quoted}; fi; ")).unwrap_or_default();
    let legacy_fallback = if streaming_verb.is_none() {
        let preferred_legacy = helper.map(|id| format!("if probe_legacy \"$d/olo-rex-link-{id}-$m\"; then exec \"$d/olo-rex-link-{id}-$m\" screen{quoted}; fi; ")).unwrap_or_default();
        format!(
            "probe_legacy() {{ \
               [ -f \"$1\" ] && [ -O \"$1\" ] || return 1; \
               case \"$(PATH=/dev/null \"$1\" screen --help </dev/null 2>/dev/null)\" in \"usage: olo screen\"*) return 0 ;; esac; \
               return 1; \
             }}; \
             {preferred_legacy}\
             best=\"\"; \
             for p in \"$d\"/olo-rex-link-*-\"$m\"; do \
               if probe_legacy \"$p\"; then \
                 if [ -z \"$best\" ] || [ \"$p\" -nt \"$best\" ]; then best=\"$p\"; fi; \
               fi; \
             done; \
             if [ -n \"$best\" ]; then exec \"$best\" screen{quoted}; fi; "
        )
    } else {
        String::new()
    };
    // Pure POSIX `sh` JSON field extractor for `"proto": <digit>` and the
    // `"commands": [...]` slice (allows spaces, tabs, CR, LF around `:`/`[`).
    let skip_ws = "while :; do case \"$r\" in \" \"*|\"\t\"*|\"\r\"*|\"\n\"*) r=${r#?} ;; *) break ;; esac; done";
    let script = format!(
        "d=\"$HOME\"/{dir}; m=$(uname -m); \
         probe_proto() {{ \
           [ -f \"$1\" ] && [ -O \"$1\" ] || return 1; \
           out=$(PATH=/dev/null \"$1\" screen --protocol </dev/null 2>/dev/null) || return 1; \
           r=${{out#*'\"proto\"'}}; [ \"$r\" != \"$out\" ] || return 1; \
           {skip_ws}; \
           case \"$r\" in :*) r=${{r#:}} ;; *) return 1 ;; esac; \
           {skip_ws}; \
           case \"$r\" in [0-9]*) ;; *) return 1 ;; esac; \
           r=${{out#*'\"commands\"'}}; [ \"$r\" != \"$out\" ] || return 1; \
           {skip_ws}; \
           case \"$r\" in :*) r=${{r#:}} ;; *) return 1 ;; esac; \
           {skip_ws}; \
           case \"$r\" in '['*) r=${{r#'['}} ;; *) return 1 ;; esac; \
           cmds=${{r%%']'*}}; [ \"$cmds\" != \"$r\" ] || return 1; \
           {verb_match}return 0; \
         }}; \
         {preferred_proto}\
         best=\"\"; \
         for p in \"$d\"/olo-rex-link-*-\"$m\"; do \
           if probe_proto \"$p\"; then \
             if [ -z \"$best\" ] || [ \"$p\" -nt \"$best\" ]; then best=\"$p\"; fi; \
           fi; \
         done; \
         if [ -n \"$best\" ]; then exec \"$best\" screen{quoted}; fi; \
         {legacy_fallback}\
         exit 69"
    );
    format!("sh -c {}", shell_escape(&script))
}

#[cfg(test)]
mod dial_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn ssh_key_files_follow_regular_links_and_refuse_pipes() {
        use russh::keys::{
            self, PrivateKey,
            ssh_key::{self, LineEnding, certificate, private::Ed25519Keypair},
        };
        use std::io::ErrorKind;
        use std::os::unix::{ffi::OsStrExt as _, fs::OpenOptionsExt as _};

        let dir = crate::test_dir::new("rex-key-files-");
        let path = dir.path().join("fixture");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("fixture", &link).unwrap();
        let signer = PrivateKey::from(Ed25519Keypair::from_seed(&[1; 32]));
        let key = PrivateKey::from(Ed25519Keypair::from_seed(&[2; 32]));
        let mut builder = certificate::Builder::new(vec![3; 32], key.public_key(), 0, u64::MAX).unwrap();
        builder.valid_principal("fixture").unwrap();
        let certificate = builder.sign(&signer).unwrap();
        std::fs::write(&path, key.to_openssh(LineEnding::LF).unwrap().as_bytes()).unwrap();
        assert_eq!(keys::load_secret_key(&link, None).unwrap().public_key(), key.public_key());
        std::fs::write(&path, key.public_key().to_openssh().unwrap()).unwrap();
        assert_eq!(&keys::load_public_key(&link).unwrap(), key.public_key());
        std::fs::write(&path, certificate.to_openssh().unwrap()).unwrap();
        assert_eq!(keys::load_openssh_certificate(&link).unwrap(), certificate);

        // Replace the linked file with a FIFO. Keep a writer open so a
        // blocking reader would wait for input even after opening it.
        std::fs::remove_file(&path).unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: name is a terminated path inside this test's private folder.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let writer = std::fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NONBLOCK).open(&path).unwrap();
        let (send, recv) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let refused = [
                matches!(keys::load_secret_key(&link, None), Err(keys::Error::IO(e)) if e.kind() == ErrorKind::InvalidInput),
                matches!(keys::load_public_key(&link), Err(keys::Error::IO(e)) if e.kind() == ErrorKind::InvalidInput),
                matches!(keys::load_openssh_certificate(&link), Err(ssh_key::Error::Io(ErrorKind::InvalidInput))),
            ];
            let _ = send.send(refused);
        });
        let refused = recv.recv_timeout(Duration::from_secs(3));
        std::fs::remove_file(path).unwrap();
        drop(writer);
        reader.join().unwrap();
        assert_eq!(refused, Ok([true; 3]), "an SSH file loader waited for data or parsed the pipe");
    }

    #[tokio::test]
    async fn known_hosts_policy_applies_before_the_primary_key_pin() {
        use russh::keys::{
            PrivateKey,
            ssh_key::{certificate, private::Ed25519Keypair},
        };

        let scratch = crate::test_dir::new("rex-host-policy-");
        let host = "ssh.example";
        let signer = PrivateKey::from(Ed25519Keypair::from_seed(&[1; 32]));
        let leaf = PrivateKey::from(Ed25519Keypair::from_seed(&[2; 32]));
        let other = PrivateKey::from(Ed25519Keypair::from_seed(&[4; 32]));
        let mut cert = certificate::Builder::new(vec![3; 32], leaf.public_key(), 0, u64::MAX).unwrap();
        cert.cert_type(certificate::CertType::Host).unwrap();
        cert.valid_principal(host).unwrap();
        let cert = PublicKeyOrCertificate::from(cert.sign(&signer).unwrap());
        let leaf = leaf.public_key().to_openssh().unwrap();
        let signer = signer.public_key().to_openssh().unwrap();
        let other = other.public_key().to_openssh().unwrap();
        let known = scratch.path().join("known_hosts");
        let pin = |key: &str| Some(key.split_whitespace().take(2).collect::<Vec<_>>().join(" "));
        let revoked_signer = format!("{host} {leaf}\n@revoked {host} {signer}\n");
        let revoked_leaf = format!("{host} {other}\n@revoked {host} {leaf}\n");
        let mut verdicts = Vec::new();
        for (expected_key, entries) in [
            // Signer revocation applies to primary and secondary connections.
            (None, revoked_signer.clone()),
            (pin(&leaf), revoked_signer),
            // File errors take precedence when the presented key differs from the primary.
            (pin(&other), revoked_leaf),
            (pin(&other), format!("{host} {other}\n")),
            // A different key fails the primary's pin even if known_hosts accepts it.
            (pin(&other), format!("{host} {leaf}\n")),
        ] {
            std::fs::write(&known, entries).unwrap();
            let mut handler = SshClientHandler {
                host: host.into(),
                port: 22,
                user: "fixture".into(),
                askpass: None,
                known_hosts: Some(known.clone()),
                round_trip: None,
                came: (std::time::Instant::now(), 0),
                fixed: false,
                agent: Default::default(),
                verified: Default::default(),
                expected_key,
            };
            let checked = client::Handler::check_server_key(&mut handler, &cert).await.map_err(|e| e.to_string());
            verdicts.push((checked, handler.verified.lock().unwrap().is_some()));
        }
        let rejected = || (Err("The server key is revoked at line 2".to_owned()), false);
        assert_eq!(verdicts, [rejected(), rejected(), rejected(), (Err("The server key changed at line 1".into()), false), (Ok(false), false)]);
    }

    #[tokio::test]
    async fn only_a_verified_destination_password_can_offer_a_saved_login() {
        use russh::{MethodSet, server};
        // Every question is canceled. No password, agent or network is needed.
        #[derive(Debug, Default)]
        struct Questions(std::sync::Mutex<Vec<Option<Verified>>>);
        impl SshAskpass for Questions {
            fn confirm_host_key(&self, _: &str, _: u16, _: &str, _: &str, _: bool) -> bool {
                false
            }

            fn prompt_secret(&self, _: &str, _: &str, _: bool) -> Option<Zeroizing<String>> {
                self.0.lock().unwrap().push(None);
                None
            }

            fn prompt_password(&self, peer: &Verified, _: &str) -> Option<Zeroizing<String>> {
                self.0.lock().unwrap().push(Some(peer.clone()));
                None
            }
        }

        struct Peer(bool);
        impl server::Handler for Peer {
            type Error = russh::Error;

            async fn auth_none(&mut self, _: &str) -> Result<server::Auth, Self::Error> {
                let mut methods = MethodSet::empty();
                methods.push(if self.0 { MethodKind::KeyboardInteractive } else { MethodKind::Password });
                Ok(server::Auth::Reject { proceed_with_methods: Some(methods), partial_success: false })
            }

            async fn auth_keyboard_interactive<'a>(&'a mut self, _: &str, _: &str, _: Option<server::Response<'a>>) -> Result<server::Auth, Self::Error> {
                Ok(server::Auth::Partial { name: "SSH Password".into(), instructions: "".into(), prompts: vec![("Password for fixture@host.invalid:".into(), false)].into() })
            }
        }

        let scratch = crate::test_dir::new("rex-password-");
        let known = scratch.path().join("known_hosts");
        let key = russh::keys::PrivateKey::from(russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&crate::quic::new_token().unwrap()));
        let public = key.public_key().to_openssh().unwrap();
        std::fs::write(&known, format!("host.invalid {public}\n")).unwrap();
        let mut server = server::Config::default();
        server.keys.push(key);
        let server = Arc::new(server);
        let mut target = SshTarget::parse("fixture@host.invalid").unwrap();
        target.agent_socket = Some(scratch.path().join("no-agent"));
        let cfg = ResolvedSshConfig {
            hostname: target.host.clone(),
            port: 22,
            user: "fixture".into(),
            identity_files: Vec::new(),
            keepalive_secs: 0,
            keepalive_max: 0,
            connect_timeout: Duration::from_secs(5),
            proxy_command: None,
            jumps: Vec::new(),
            compression: None,
        };
        let peer = Verified { hostname: cfg.hostname.clone(), port: cfg.port, user: cfg.user.clone(), key: public };
        let prompts = Arc::new(Questions::default());
        let checks = async {
            for (interactive, destination) in [(false, true), (true, true), (false, false)] {
                let (local, remote) = tokio::io::duplex(128 * 1024);
                let checked = KeyCell::default();
                let handler = SshClientHandler {
                    host: cfg.hostname.clone(),
                    port: cfg.port,
                    user: cfg.user.clone(),
                    known_hosts: Some(known.clone()),
                    askpass: None,
                    round_trip: None,
                    came: (std::time::Instant::now(), 0),
                    fixed: false,
                    agent: Default::default(),
                    verified: checked.clone(),
                    expected_key: None,
                };
                let (connection, serving) = tokio::join!(client::connect_stream(Arc::new(client::Config::default()), local, handler), server::run_stream(server.clone(), remote, Peer(interactive)));
                let _serving = serving.unwrap();
                let ui = Prompts { ui: prompts.clone(), waiting: tokio::sync::watch::channel(false).0, notice: Default::default() };
                let reply = authenticate(connection.unwrap(), &target, &cfg, Some(ui), destination.then_some(&checked), None).await;
                assert!(matches!(reply, Err(RexError::Ssh(why)) if why == "SSH authentication canceled"));
            }
        };
        tokio::time::timeout(Duration::from_secs(12), checks).await.expect("in-memory sign-in did not finish");
        assert_eq!(*prompts.0.lock().unwrap(), [Some(peer), None, None]);
    }

    #[tokio::test]
    async fn accepting_an_ssh_host_rechecks_the_policy_from_the_prompt() {
        use russh::keys::{
            PrivateKey,
            ssh_key::{certificate, private::Ed25519Keypair},
        };

        #[derive(Debug)]
        struct Prompt {
            path: std::path::PathBuf,
            write: Option<String>,
            yes: bool,
        }

        impl SshAskpass for Prompt {
            fn confirm_host_key(&self, _host: &str, _port: u16, _fingerprint: &str, _key_type: &str, changed: bool) -> bool {
                assert!(!changed);
                if let Some(records) = &self.write {
                    std::fs::write(&self.path, records).unwrap();
                }
                self.yes
            }

            fn prompt_secret(&self, _title: &str, _prompt: &str, _echo: bool) -> Option<Zeroizing<String>> {
                panic!("unexpected authentication prompt");
            }
        }

        let scratch = crate::test_dir::new("rex-host-confirm-");
        let host = "ssh.example";
        let signer = PrivateKey::from(Ed25519Keypair::from_seed(&[1; 32]));
        let leaf = PrivateKey::from(Ed25519Keypair::from_seed(&[2; 32]));
        let other = PrivateKey::from(Ed25519Keypair::from_seed(&[4; 32]));
        let mut cert = certificate::Builder::new(vec![3; 32], leaf.public_key(), 0, u64::MAX).unwrap();
        cert.cert_type(certificate::CertType::Host).unwrap();
        cert.valid_principal(host).unwrap();
        let presented = PublicKeyOrCertificate::from(cert.sign(&signer).unwrap());
        let pin = format!("{host} {}\n", leaf.public_key().to_openssh().unwrap());
        let cases = [
            (Some(format!("{host} {}\n", other.public_key().to_openssh().unwrap())), true, Err("changed"), false),
            (Some(format!("@revoked {host} {}\n", signer.public_key().to_openssh().unwrap())), true, Err("revoked"), false),
            (Some(pin.clone()), true, Ok(true), false),
            (None, true, Ok(true), true),
            (None, false, Ok(false), false),
        ];
        let results = async {
            let mut results = Vec::new();
            for (index, (records, yes, expected, learn)) in cases.into_iter().enumerate() {
                let known = scratch.path().join(format!("known-hosts-{index}"));
                let ui = Arc::new(Prompt { path: known.clone(), write: records.clone(), yes });
                let mut handler = SshClientHandler {
                    host: host.into(),
                    port: 22,
                    user: "fixture".into(),
                    askpass: Some(Prompts { ui, waiting: tokio::sync::watch::channel(false).0, notice: Default::default() }),
                    known_hosts: Some(known.clone()),
                    round_trip: None,
                    came: (std::time::Instant::now(), 0),
                    fixed: false,
                    agent: Default::default(),
                    verified: Default::default(),
                    expected_key: None,
                };
                let verdict = match client::Handler::check_server_key(&mut handler, &presented).await {
                    Ok(ok) => Ok(ok),
                    Err(russh::Error::Keys(russh::keys::Error::KeyChanged { line: 1 })) => Err("changed"),
                    Err(russh::Error::Keys(russh::keys::Error::KeyRevoked { line: 1 })) => Err("revoked"),
                    Err(other) => panic!("unexpected host policy error: {other}"),
                };
                let verified = handler.verified.lock().unwrap().is_some();
                let kept = std::fs::read_to_string(&known).ok();
                let file_correct = if learn { kept.as_ref().is_some_and(|text| text.trim_start() == pin) } else { kept == records };
                results.push((index, verdict, verified, file_correct, expected));
            }
            results
        };
        let results = tokio::time::timeout(Duration::from_secs(5), results).await.expect("host trust prompts did not finish");
        assert!(results.iter().all(|(_, verdict, verified, file_correct, expected)| verdict == expected && *verified == (*expected == Ok(true)) && *file_correct), "{results:?}");
    }

    /// A keeper as a host's SSH server runs it, with the server's socket
    /// for this connection, and the path it gives the host's programs.
    async fn start_keeper(home: &Path, script: &str, socket: &Path) -> (tokio::process::Child, PathBuf) {
        use std::process::Stdio;
        use tokio::io::{AsyncBufReadExt as _, BufReader};
        let mut child = tokio::process::Command::new("sh")
            .args(["-c", script])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home)
            .env("SSH_AUTH_SOCK", socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let line = tokio::time::timeout(Duration::from_secs(8), lines.next_line()).await.expect("waiting for the agent link").unwrap().unwrap();
        (child, line.strip_prefix(AGENT_SOCK_TAG).unwrap().into())
    }

    /// The client ends the keeper's channel.
    async fn stop_keeper(mut child: tokio::process::Child) {
        drop(child.stdin.take());
        assert!(tokio::time::timeout(Duration::from_secs(3), child.wait()).await.expect("waiting for keeper EOF").unwrap().success());
    }

    /// Both Rex apps on a desktop can give one account the keys, and so can
    /// two desktops. Programs there know one path, which has to work while
    /// any client is left, whichever leaves first. An older Rex counts too:
    /// it linked the path straight to its own socket.
    #[tokio::test]
    async fn the_agent_path_works_while_any_client_is_left() {
        use std::os::unix::net::UnixListener;
        let scratch = crate::test_dir::with_limit("rx-", 107 - "/.local/state/olo-rex/agent.sock".len());
        let home = scratch.path().to_owned();
        let sockets = ["one", "two"].map(|name| home.join(format!("{name}.sock")));
        let _listening = sockets.each_ref().map(|path| UnixListener::bind(path).unwrap());
        let link = home.join(".local/state/olo-rex/agent.sock");
        for leaves_first in [0, 1] {
            let (one, path) = start_keeper(&home, AGENT_KEPT, &sockets[0]).await;
            let (two, again) = start_keeper(&home, AGENT_KEPT, &sockets[1]).await;
            assert_eq!((&path, &again), (&link, &link));
            assert_eq!(link.canonicalize().unwrap(), sockets[1]);
            let (first, last) = if leaves_first == 0 { (one, two) } else { (two, one) };
            stop_keeper(first).await;
            assert_eq!(link.canonicalize().unwrap(), sockets[1 - leaves_first], "the client that is left");
            stop_keeper(last).await;
            assert!(!link.exists(), "neither client offers its keys now, though both sockets are still there");
        }
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&sockets[0], &link).unwrap();
        let (newer, _) = start_keeper(&home, AGENT_KEPT, &sockets[1]).await;
        assert_eq!(link.canonicalize().unwrap(), sockets[1]);
        stop_keeper(newer).await;
        assert_eq!(link.canonicalize().unwrap(), sockets[0], "back to the older client");
    }

    /// Another program of Olo's that gives an account the keys (Olo Agent Armada) keeps
    /// them beside Rex's, not in their place: each its own link to its own connection's
    /// agent and its own file, both read by the account's ssh, each saying whose it is.
    /// (Sharing Rex's link, the program that went last took the keys away from the other's
    /// sessions when it disconnected.)
    #[tokio::test]
    async fn another_programs_keys_are_kept_beside_rexs() {
        use std::os::unix::net::{UnixListener, UnixStream};

        let scratch = crate::test_dir::with_limit("rx-", 107 - "/.local/state/olo-otalk-00000000000000000000000000000000/agent.sock".len());
        let home = scratch.path().to_owned();
        let (rex_sock, other_sock) = (home.join("rex.sock"), home.join("other.sock"));
        let _listening = (UnixListener::bind(&rex_sock).unwrap(), UnixListener::bind(&other_sock).unwrap());
        let other = agent_kept_for("olo-armada-keys", "Olo Agent Armada: your SSH keys, while it is connected.");
        // (One lock for the one config both change: each its own, a line could be lost.)
        assert!(other.contains(r#"9>"$s/.olo-rex.flock""#) && other.contains(r#"l="$s/.olo-rex.lock""#), "{other}");
        let (rex, rex_link) = start_keeper(&home, AGENT_KEPT, &rex_sock).await;
        let (armada, other_link) = start_keeper(&home, &other, &other_sock).await;
        assert_eq!(other_link, home.join(".local/state/olo-armada-keys/agent.sock"));
        assert_eq!(rex_link.canonicalize().unwrap(), rex_sock);
        assert_eq!(other_link.canonicalize().unwrap(), other_sock);
        let config = std::fs::read_to_string(home.join(".ssh/config")).unwrap();
        assert_eq!(config, "Include ~/.ssh/olo-armada-keys.conf\n\nInclude ~/.ssh/olo-rex.conf\n\n");
        let own = std::fs::read_to_string(home.join(".ssh/olo-armada-keys.conf")).unwrap();
        assert!(own.starts_with("# Olo Agent Armada: your SSH keys, while it is connected. Used where") && !own.contains("Rex"), "{own}");
        assert!(own.contains("IdentityAgent ~/.local/state/olo-armada-keys/agent.sock"), "{own}");
        // Two OTalk apps share the remote account. Replacing a keeper
        // can reuse the same OpenSSH listener and the same advertised path.
        let first = app_agent_kept([0x12; 16]);
        let second = app_agent_kept([0xab; 16]);
        let sockets = ["first", "second"].map(|name| home.join(format!("{name}.sock")));
        let _listeners = sockets.each_ref().map(|path| UnixListener::bind(path).unwrap());
        let (original, first_link) = start_keeper(&home, &first, &sockets[0]).await;
        let (newer, second_link) = start_keeper(&home, &second, &sockets[1]).await;
        let config_with_apps = std::fs::read_to_string(home.join(".ssh/config")).unwrap();
        assert_eq!(config_with_apps.lines().filter(|l| l.starts_with("Include ~/.ssh/olo-otalk-")).count(), 2);
        assert!(config_with_apps.ends_with(&config));
        let (replacement, again) = start_keeper(&home, &first, &sockets[0]).await;
        assert_eq!(again, first_link);
        stop_keeper(original).await;
        assert_eq!(first_link.canonicalize().unwrap(), sockets[0]);
        assert_eq!(second_link.canonicalize().unwrap(), sockets[1]);
        assert_eq!(std::fs::read_to_string(home.join(".ssh/config")).unwrap(), config_with_apps);
        // The first Include must fall through when its relay stops.
        // Both SSH transports and their listening sockets remain up.
        stop_keeper(newer).await;
        assert!(!second_link.exists());
        UnixStream::connect(&sockets[1]).expect("the underlying listener is still up");
        UnixStream::connect(&first_link).expect("the remaining app still offers its agent");
        stop_keeper(replacement).await;
        assert!(!first_link.exists());
        for live in [rex_link, other_link] {
            UnixStream::connect(live).expect("the other connection still offers its agent");
        }
        stop_keeper(rex).await;
        stop_keeper(armada).await;
        let no_sock = std::process::Command::new("sh").arg("-c").arg(&other).env("HOME", &home).env_remove("SSH_AUTH_SOCK").stdin(std::process::Stdio::null()).output().unwrap();
        assert_eq!(no_sock.status.code(), Some(AGENT_UNSUPPORTED_EXIT as i32));
    }

    /// What keeps the agent on a host tells `ssh` there of it: a file
    /// of Olo's own, read first by one line put at the head of the
    /// account's SSH config, once, with what the config had kept as it
    /// was (a config that is a link stays one); and `ssh` itself reads
    /// it as meant: the link's path is its agent while the socket is
    /// there and the shell has none of its own, and not otherwise.
    #[tokio::test]
    async fn ssh_on_the_host_finds_the_agent_with_no_variable() {
        use std::os::unix::net::UnixListener;
        let scratch = crate::script_dir();
        let home = scratch.path().to_owned();
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::create_dir_all(home.join("dotfiles")).unwrap();
        std::fs::write(home.join("dotfiles/ssh-config"), "Host build\n    User you\n").unwrap();
        std::os::unix::fs::symlink(home.join("dotfiles/ssh-config"), home.join(".ssh/config")).unwrap();
        let forwarded = home.join("forwarded.sock");
        let _listening = UnixListener::bind(&forwarded).unwrap();
        // (As the SSH server runs it: `sh -c`, with the socket it made
        // in SSH_AUTH_SOCK; it says the path and waits on its input.)
        let run = || {
            let out = std::process::Command::new("sh").arg("-c").arg(AGENT_KEPT).env("HOME", &home).env("SSH_AUTH_SOCK", &forwarded).stdin(std::process::Stdio::null()).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().strip_prefix(AGENT_PATH_TAG).expect("tagged path").to_owned()
        };
        let link = home.join(".local/state/olo-rex/agent.sock");
        assert_eq!(run(), link.to_str().unwrap());
        assert_eq!(run(), link.to_str().unwrap());
        let config = std::fs::read_to_string(home.join(".ssh/config")).unwrap();
        assert_eq!(config, "Include ~/.ssh/olo-rex.conf\n\nHost build\n    User you\n", "one line at its head, however often; the rest as it was");
        assert!(std::fs::symlink_metadata(home.join(".ssh/config")).unwrap().file_type().is_symlink(), "a config that is a link stays one");
        // What ssh makes of it (`-G`: the settings it would use), read
        // from this home's files: by `-F`, and the include by its
        // whole path, since ssh takes `~` from the account, not HOME.
        let own = std::fs::read_to_string(home.join(".ssh/olo-rex.conf")).unwrap();
        let conf = home.join("read.conf");
        std::fs::write(&conf, own.replace("~/.local", &format!("{}/.local", home.display()))).unwrap();
        let agent = |auth: Option<&std::path::Path>| {
            let mut ssh = std::process::Command::new("ssh");
            ssh.arg("-F").arg(&conf).args(["-G", "example.invalid"]).env("HOME", &home).env_remove("SSH_AUTH_SOCK");
            if let Some(auth) = auth {
                ssh.env("SSH_AUTH_SOCK", auth);
            }
            let out = ssh.output().unwrap();
            String::from_utf8_lossy(&out.stdout).lines().find_map(|l| l.strip_prefix("identityagent ").map(str::to_owned)).unwrap_or_default()
        };
        if std::process::Command::new("ssh").arg("-V").output().is_ok() {
            let (keeper, _) = start_keeper(&home, AGENT_KEPT, &forwarded).await;
            assert_eq!(agent(None), link.to_str().unwrap(), "a shell with no agent: Olo's");
            assert_eq!(agent(Some(&home.join("gone.sock"))), link.to_str().unwrap(), "a shell whose agent is gone: Olo's");
            // A live agent with nothing in it (the host's own openssh
            // service gives every login one): Olo's.
            let empty = home.join("empty.sock");
            fake_agent(&empty, false);
            assert_eq!(agent(Some(&empty)), link.to_str().unwrap(), "a shell whose agent is empty: Olo's");
            // (No agent named: ssh goes by the shell's own, as without the file.)
            let keyed = home.join("keyed.sock");
            fake_agent(&keyed, true);
            assert_eq!(agent(Some(&keyed)), "", "a shell whose own agent has keys keeps it");
            // One that never answers holds nothing up for long, and counts as none.
            let began = std::time::Instant::now();
            assert_eq!(agent(Some(&forwarded)), link.to_str().unwrap(), "a shell whose agent never answers: Olo's");
            assert!(began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
            // The keys taken back: ssh is as it was, though the SSH
            // server keeps its socket until the connection ends.
            stop_keeper(keeper).await;
            assert_eq!(agent(None), "");
        }
        // Without SSH_AUTH_SOCK (AllowAgentForwarding no): distinct exit 42
        // so callers treat it as permanent SshAgentUnsupported.
        let no_sock = std::process::Command::new("sh").arg("-c").arg(AGENT_KEPT).env("HOME", &home).env_remove("SSH_AUTH_SOCK").stdin(std::process::Stdio::null()).output().unwrap();
        assert_eq!(no_sock.status.code(), Some(AGENT_UNSUPPORTED_EXIT as i32));
        // Concurrent runs against a fresh symlinked ~/.ssh/config must never
        // truncate or duplicate the Include line, and must preserve the symlink.
        let scratch = crate::test_dir::new("agent-kept-conc-");
        let conc_home = scratch.path().to_owned();
        std::fs::create_dir_all(conc_home.join(".ssh")).unwrap();
        std::fs::create_dir_all(conc_home.join("dots")).unwrap();
        let dot_cfg = conc_home.join("dots/config");
        std::fs::write(&dot_cfg, "Host alpha\n    User a\n").unwrap();
        std::os::unix::fs::symlink(&dot_cfg, conc_home.join(".ssh/config")).unwrap();
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let h = conc_home.clone();
                let f = forwarded.clone();
                std::thread::spawn(move || {
                    let out = std::process::Command::new("sh").arg("-c").arg(AGENT_KEPT).env("HOME", &h).env("SSH_AUTH_SOCK", &f).stdin(std::process::Stdio::null()).output().unwrap();
                    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let conc_cfg = std::fs::read_to_string(conc_home.join(".ssh/config")).unwrap();
        assert_eq!(conc_cfg, "Include ~/.ssh/olo-rex.conf\n\nHost alpha\n    User a\n");
        assert!(std::fs::symlink_metadata(conc_home.join(".ssh/config")).unwrap().file_type().is_symlink());
        // An existing unreadable ~/.ssh/config must NEVER be replaced with just the Include.
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = crate::test_dir::new("agent-kept-unread-");
        let unread_home = scratch.path().to_owned();
        std::fs::create_dir_all(unread_home.join(".ssh")).unwrap();
        let unread_cfg = unread_home.join(".ssh/config");
        std::fs::write(&unread_cfg, "Host secret\n    User keepme\n").unwrap();
        std::fs::set_permissions(&unread_cfg, std::fs::Permissions::from_mode(0o000)).unwrap();
        let out = std::process::Command::new("sh").arg("-c").arg(AGENT_KEPT).env("HOME", &unread_home).env("SSH_AUTH_SOCK", &forwarded).stdin(std::process::Stdio::null()).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        std::fs::set_permissions(&unread_cfg, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read_to_string(&unread_cfg).unwrap(), "Host secret\n    User keepme\n");
        // An account with no SSH config yet gets one, its own alone,
        // that says only this (seen on the rig: none was made, and
        // ssh there went on without the agent).
        std::fs::remove_file(home.join(".ssh/config")).unwrap();
        run();
        assert_eq!(std::fs::read_to_string(home.join(".ssh/config")).unwrap(), "Include ~/.ssh/olo-rex.conf\n\n");
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(home.join(".ssh/config")).unwrap().permissions()) & 0o777, 0o600);
    }

    /// An SSH agent at `path` for the test, on a thread: asked for its
    /// keys, it has none, or one (an Ed25519 key's public half).
    fn fake_agent(path: &std::path::Path, with_a_key: bool) {
        use std::io::{Read, Write};
        let listening = std::os::unix::net::UnixListener::bind(path).unwrap();
        std::thread::spawn(move || {
            for mut stream in listening.incoming().flatten() {
                let mut len = [0u8; 4];
                while stream.read_exact(&mut len).is_ok() {
                    let mut msg = vec![0u8; u32::from_be_bytes(len) as usize];
                    if stream.read_exact(&mut msg).is_err() {
                        break;
                    }
                    let string = |b: &[u8]| [&(b.len() as u32).to_be_bytes()[..], b].concat();
                    // (SSH_AGENT_IDENTITIES_ANSWER, 12: how many, then each key's blob and comment.)
                    let mut answer = vec![12u8];
                    if with_a_key {
                        answer.extend(1u32.to_be_bytes());
                        answer.extend(string(&[string(b"ssh-ed25519"), string(&[7u8; 32])].concat()));
                        answer.extend(string(b"test"));
                    } else {
                        answer.extend(0u32.to_be_bytes());
                    }
                    let _ = stream.write_all(&[&(answer.len() as u32).to_be_bytes()[..], &answer].concat());
                }
            }
        });
    }

    /// The link is used where UDP's round trip is about TCP's, not
    /// where the network carries it slower.
    #[test]
    fn the_link_isnt_used_where_udp_is_slower() {
        let ms = Duration::from_millis;
        assert!(link_is_as_quick(ms(166), ms(167)) && link_is_as_quick(ms(210), ms(167)));
        assert!(!link_is_as_quick(ms(225), ms(167)), "what was measured: a third slower");
        assert!(link_is_as_quick(ms(11), ms(1)) && !link_is_as_quick(ms(30), ms(1)), "a host next door");
        let said = quic_command(Some("/run/it's/rex.sock"), "0a1b2c");
        assert!(said.contains("olo-rex-link-0a1b2c-$(uname -m)") && said.contains("quic -- \"$R\" -S unix://") && said.contains(".local/bin/rex") && said.ends_with("exit 127'"), "{said}");
    }

    /// A channel's window follows the link: what the link brings in a
    /// quarter of a second or three round trips, from whatever it
    /// began at, by steps of no more than four times and no less than
    /// half; never under the least nor over the most.
    #[test]
    fn a_channels_window_follows_the_link() {
        let ms = Duration::from_millis;
        // (What is measured of a link of `rate` with a window: the
        // link's rate, or the window's own where the host waits for
        // leave: a window's worth each round trip, about.)
        let settled = |rate: f64, trip: Duration, from: u32| {
            let (mut window, mut steps) = (from, 0);
            loop {
                let measured = rate.min(f64::from(window) / trip.as_secs_f64());
                let next = next_window(window, measured, trip);
                if next == window || steps > 40 {
                    return (window, steps);
                }
                (window, steps) = (next, steps + 1);
            }
        };
        // 30,000 bytes a second: a quarter of a second of it is under
        // the least; the least, from a far host's beginning in two steps.
        assert_eq!(settled(30_000.0, ms(100), WINDOW_FAR), (WINDOW_LEAST, 2));
        // 300,000 bytes a second, 100 ms there and back: 0.3 s of it.
        assert_eq!(settled(300_000.0, ms(100), WINDOW_FAR).0, 90_000);
        // 10 MB a second: the most, in four steps (each three times the
        // last, the host waiting for leave meanwhile; each a stretch of
        // a fifth of a second of flood).
        assert_eq!(settled(10_000_000.0, ms(100), WINDOW_FAR), (WINDOW_MOST, 4));
        // A slow, far link (600 ms there and back, 20,000 bytes a
        // second): three round trips' worth, 1.8 s of it.
        assert_eq!(settled(20_000.0, ms(600), WINDOW_FAR).0, 36_000);
        // From the most (a near host's beginning, or a link that got
        // worse): down by halves.
        assert_eq!(settled(30_000.0, ms(100), WINDOW_MOST), (WINDOW_LEAST, 7));
        // A window that never runs dry on a link of this rate: twice a
        // round trip's worth and more, wherever it settles.
        for (rate, trip) in [(50_000.0, ms(40)), (2_000_000.0, ms(250)), (700_000.0, ms(10))] {
            let window = f64::from(settled(rate, trip, WINDOW_FAR).0);
            assert!(window >= 2.0 * rate * trip.as_secs_f64() || window == f64::from(WINDOW_MOST), "{window} at {rate} and {trip:?}");
        }
    }

    /// A connection is packed where the person's SSH config says, else
    /// where the knob says, else where the host is far: its connection
    /// took a while to open, or went through a command of the person's.
    #[test]
    fn a_far_host_is_packed_and_a_near_one_is_not_unless_the_person_says() {
        let ms = Duration::from_millis;
        assert!(!compresses(None, None, Some(ms(0))), "this computer");
        assert!(!compresses(None, None, Some(ms(3))), "the same network");
        assert!(compresses(None, None, Some(FAR)));
        assert!(compresses(None, None, Some(ms(180))), "another continent");
        assert!(compresses(None, None, None), "through a ProxyCommand");
        // The person's word, either way, whatever the link.
        assert!(compresses(Some(true), None, Some(ms(0))));
        assert!(!compresses(Some(false), Some(true), Some(ms(180))));
        assert!(!compresses(Some(false), None, None));
        // The knob, where the config says nothing.
        assert!(compresses(None, Some(true), Some(ms(0))));
        assert!(!compresses(None, Some(false), Some(ms(180))));
    }

    /// A target that names a config file of its own (as ssh's `-F`) is
    /// dialed as that file alone says: a `ProxyCommand` for every host in
    /// the account's `~/.ssh/config` isn't followed, so a test that dials
    /// with `/dev/null` there starts no program of the person's.
    #[test]
    fn a_config_file_the_target_names_is_read_in_place_of_the_accounts() {
        let scratch = crate::test_dir::new("config-file-");
        let home = scratch.path().to_owned();
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::write(home.join(".ssh/config"), "Host *\n    ProxyCommand /bin/false %h %p\n    Port 2222\n").unwrap();
        let own = home.join("own-config");
        std::fs::write(&own, "Host *\n    Port 2200\n").unwrap();
        let read_in = |config_file: Option<&std::path::Path>, home: Option<&str>| {
            let target = SshTarget { config_file: config_file.map(std::path::Path::to_path_buf), ..SshTarget::parse("ssh://tester@127.0.0.1").unwrap() };
            let resolved = resolve_ssh_config_in(&target, home).unwrap();
            (resolved.proxy_command, resolved.port)
        };
        let read = |config_file: Option<&std::path::Path>| read_in(config_file, home.to_str());
        // (Where the target names none: the account's, what is guarded against.)
        let (proxy, port) = read(None);
        assert!(proxy.is_some() && port == 2222, "the account's file wasn't read: {proxy:?}, port {port}");
        assert_eq!(read(Some(&own)), (None, 2200), "the target's own file alone");
        assert_eq!(read(Some(std::path::Path::new("/dev/null"))), (None, 22), "no file: nothing of the account's");
        assert_eq!(read_in(Some(&own), None), (None, 2200), "the target's own file, with no home");
    }

    /// The command is what a POSIX shell runs as meant: checked by
    /// running it, with stand-ins for `rex` and for the helper.
    #[test]
    fn a_control_connection_goes_through_the_helper_where_it_is_and_straight_where_it_isnt() {
        let scratch = crate::test_dir::new("dial-");
        let dir = scratch.path().to_owned();
        let (home, bin) = (dir.join("home"), dir.join("bin"));
        let there = home.join(crate::helper::DIR);
        std::fs::create_dir_all(&there).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let script = |path: &std::path::Path, body: &str| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        // (A helper that runs: it answers when asked its version, and
        // otherwise says who it is and what it was given.)
        let helper = |name: &str| format!("if [ \"$1\" = --version ]; then echo olo-rex-link 1; exit 0; fi; echo \"{name}: $*\"");
        script(&bin.join("rex"), "echo \"rex: $*\"");
        // (The commands' path: the stand-ins and links to the two programs
        // the dial uses, nothing else: this computer's own `rex` is never
        // reached, whatever its path has.)
        let tools = dir.join("tools");
        std::fs::create_dir_all(&tools).unwrap();
        for program in ["sh", "uname", "ls"] {
            let at = String::from_utf8(std::process::Command::new("sh").arg("-c").arg(format!("command -v {program}")).output().unwrap().stdout).unwrap();
            std::os::unix::fs::symlink(at.trim(), tools.join(program)).unwrap();
        }
        let run = |command: &str| {
            let path = format!("{}:{}", bin.display(), tools.display());
            let out = std::process::Command::new("sh").arg("-c").arg(command).env("HOME", &home).env("PATH", path).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let rex = bin.join("rex");
        // (No helper, no socket: the server's own command, as the path finds it.)
        assert_eq!(run(&dial_command(None, None)), "rex: __internal dial-stdio");
        let machine = String::from_utf8(std::process::Command::new("uname").arg("-m").output().unwrap().stdout).unwrap().trim().to_owned();
        let file = |id: &str| there.join(format!("olo-rex-link-{id}-{machine}"));
        let aged = |id: &str, days: u64| std::fs::File::options().write(true).open(file(id)).unwrap().set_modified(std::time::SystemTime::now() - Duration::from_secs(days * 86400)).unwrap();
        for socket in [None, Some("/run/it's a/rex.sock")] {
            let wanted = match socket {
                Some(sock) => format!("-S unix://{sock} __internal dial-stdio"),
                None => "__internal dial-stdio".to_owned(),
            };
            let command = dial_command(socket, Some("0a1b2c"));
            for id in ["0a1b2c", "old1", "old2"] {
                let _ = std::fs::remove_file(file(id));
            }
            let _ = std::fs::remove_file(there.join("olo-rex-link-0a1b2c-othermachine"));
            // No helper there: straight to the server.
            assert_eq!(run(&command), format!("rex: {wanted}"));
            // The app's own build: through it, given the server's command.
            script(&file("0a1b2c"), &helper("mine"));
            assert_eq!(run(&command), format!("mine: -- {} {wanted}", rex.display()));
            // With other builds beside it: still the app's own.
            script(&file("old1"), &helper("old1"));
            aged("0a1b2c", 3);
            assert_eq!(run(&command), format!("mine: -- {} {wanted}", rex.display()));
            // Only other builds: the newest of them.
            std::fs::remove_file(file("0a1b2c")).unwrap();
            script(&file("old2"), &helper("old2"));
            aged("old1", 9);
            aged("old2", 2);
            assert_eq!(run(&command), format!("old2: -- {} {wanted}", rex.display()));
            aged("old2", 20);
            assert_eq!(run(&command), format!("old1: -- {} {wanted}", rex.display()));
            // The app's own build there, but it doesn't run (a file cut
            // short, a home that runs nothing): another that does.
            script(&file("0a1b2c"), "exit 126");
            assert_eq!(run(&command), format!("old1: -- {} {wanted}", rex.display()));
            std::fs::write(file("0a1b2c"), b"\x7fELF not a program").unwrap();
            assert_eq!(run(&command), format!("old1: -- {} {wanted}", rex.display()));
            // None that runs: straight to the server, never a failure.
            script(&file("old1"), "exit 1");
            script(&file("old2"), "exit 1");
            assert_eq!(run(&command), format!("rex: {wanted}"));
            // A build for another machine isn't this host's.
            for id in ["0a1b2c", "old1", "old2"] {
                std::fs::remove_file(file(id)).unwrap();
            }
            script(&there.join("olo-rex-link-0a1b2c-othermachine"), &helper("another machine's"));
            assert_eq!(run(&command), format!("rex: {wanted}"));
        }
        // Rex where its own installer puts an account's, not on a
        // command's path (Ubuntu's .bashrc stops before its lines): found.
        std::fs::remove_file(&rex).unwrap();
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        script(&home.join(".local/bin/rex"), "echo \"rex in .local/bin: $*\"");
        assert_eq!(run(&dial_command(None, None)), "rex in .local/bin: __internal dial-stdio");
        script(&file("0a1b2c"), &helper("mine"));
        assert_eq!(run(&dial_command(None, Some("0a1b2c"))), format!("mine: -- {} __internal dial-stdio", home.join(".local/bin/rex").display()));
    }

    #[test]
    fn only_a_plain_name_is_taken_for_the_helpers_build() {
        let pool = SshSessionPool::default();
        let set = |id: &str| {
            pool.set_helper(Some(id));
            pool.helper.lock().unwrap().clone()
        };
        assert_eq!(set("0a1b2c3d4e5f6071").as_deref(), Some("0a1b2c3d4e5f6071"));
        assert_eq!(set("../x"), None);
        assert_eq!(set("x; rm -rf ~"), None);
        assert_eq!(set("a'b"), None);
        assert_eq!(set(""), None);
    }

    /// Finding 13: ordinary `SshSessionPool::exec` stays unbounded so
    /// whole-record callers (Tracker listings, base64 accounts files) get a
    /// 200 KiB single line intact; `exec_bounded` (used only by tweaks LOOK)
    /// caps lines and total output and marks `Ran::truncated`.
    #[test]
    fn exec_ordinary_path_keeps_200k_single_line_whole_and_bounded_caps_it() {
        let payload = "a".repeat(200 * 1024);
        let wire = format!("{payload}\n");

        // Ordinary (unbounded) path: 200 KiB single line delivered whole across chunks.
        let mut unbounded = ExecCollector::new(None);
        let mut seen = Vec::new();
        for chunk in wire.as_bytes().chunks(4096) {
            unbounded.take(chunk, true, &mut |line| seen.push(line.to_owned()));
        }
        let ran = unbounded.finish(&mut |line| seen.push(line.to_owned()));
        assert!(!ran.truncated, "ordinary exec must never truncate");
        assert_eq!(ran.stdout, wire);
        assert_eq!(ran.output, wire);
        assert_eq!(seen, vec![payload.clone()]);

        // Bounded path (tweaks LOOK): 64 KiB single-line cap clips and marks truncated.
        let mut bounded = ExecCollector::new(Some((4 * 1024 * 1024, 64 * 1024)));
        for chunk in wire.as_bytes().chunks(4096) {
            bounded.take(chunk, true, &mut |_| {});
        }
        let clipped = bounded.finish(&mut |_| {});
        assert!(clipped.truncated, "bounded exec must report truncation when clipping a long line");
        assert_eq!(clipped.stdout.len(), 64 * 1024 + 1);

        // Bounded total output cap also sets `truncated`.
        let mut capped = ExecCollector::new(Some((32, 64 * 1024)));
        capped.take(b"01234567890123456789\n01234567890123456789\n", true, &mut |_| {});
        let capped_ran = capped.finish(&mut |_| {});
        assert!(capped_ran.truncated, "bounded exec must report truncation when total output cap is hit");
        assert_eq!(capped_ran.stdout, "01234567890123456789\n");
    }

    /// Findings 7 & 15a: `screen_command` probes `screen --protocol` with
    /// `PATH=/dev/null` and `</dev/null`, rejects old released helpers that
    /// print `"usage: olo screen"` on `--help` without supporting streaming
    /// verbs, never invokes an external `screen` binary or consumes queued
    /// client stdin during probing, sorts eligible builds by mtime without
    /// word-splitting filenames containing spaces, maps `history NAME` to
    /// `history-stream NAME`, quotes every argument literally, and exits 69
    /// when no capable helper exists.
    #[test]
    fn screen_command_selects_screens_capable_helper_and_quotes_args() {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};

        let dir = crate::test_dir::new("scmd-");
        let home = dir.path().join("home with spaces");
        let there = home.join(crate::helper::DIR);
        let fake_path_dir = dir.path().join("fake-bin");
        std::fs::create_dir_all(&there).unwrap();
        std::fs::create_dir_all(&fake_path_dir).unwrap();
        let script = |path: &std::path::Path, body: &str| {
            std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let screen_marker = dir.path().join("external-screen-ran");
        script(&fake_path_dir.join("screen"), &format!("echo ran > {}; exit 0", shell_escape(&screen_marker.display().to_string())));

        // Full streaming-capable helper (implements `screen --protocol` and echoes stdin).
        let capable_helper = |name: &str, verbs: &str| {
            format!(
                "if [ \"$1\" = screen ] && [ \"$2\" = --protocol ]; then printf '{{\"proto\":1,\"commands\":[{verbs}],\"capabilities\":[]}}\\n'; exit 0; fi; \
                 printf '{name}:'; for a in \"$@\"; do printf ' [%s]' \"$a\"; done; \
                 in=$(cat); if [ -n \"$in\" ]; then printf ' stdin=[%s]' \"$in\"; fi; echo"
            )
        };
        // Real old released helper (`1d97c88af`): prints `"usage: olo screen"` on `--help`,
        // forwards unknown verbs (like `--protocol`) to non-existent `olo-screen` (exits 1).
        let old_olo_cli_helper = "if [ \"$1\" = screen ] && [ \"$2\" = --help ]; then echo 'usage: olo screen install ...'; exit 0; fi; exit 1";
        // Even older pre-screens helper that runs external `screen` from PATH and reads stdin.
        let ancient_helper = "cat >/dev/null; exec screen \"$@\"";

        let machine = String::from_utf8(Command::new("uname").arg("-m").output().unwrap().stdout).unwrap().trim().to_owned();
        let file = |id: &str| there.join(format!("olo-rex-link-{id}-{machine}"));
        let path_env = format!("{}:/usr/bin:/bin", fake_path_dir.display());
        let run_with_stdin = |command: &str, stdin_bytes: &[u8]| {
            let mut child = Command::new("sh").arg("-c").arg(command).env("HOME", &home).env("PATH", &path_env).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
            if !stdin_bytes.is_empty() {
                child.stdin.take().unwrap().write_all(stdin_bytes).unwrap();
            } else {
                drop(child.stdin.take());
            }
            let out = child.wait_with_output().unwrap();
            (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).trim().to_owned())
        };
        let run = |command: &str| run_with_stdin(command, b"");

        // 1. No helper at all -> exit 69.
        assert_eq!(run(&screen_command(Some("cur"), &["follow".into()])), (69, String::new()));

        // 2. Old released Olo helper (`usage: olo screen`, no `--protocol`) + ancient
        //    helper that execs `screen` and drains stdin -> both skipped, fake `screen`
        //    NEVER executed, exit 69.
        script(&file("oldcli"), old_olo_cli_helper);
        script(&file("ancient"), ancient_helper);
        assert_eq!(run_with_stdin(&screen_command(Some("oldcli"), &["follow".into()]), b"queued-input"), (69, String::new()));
        assert!(!screen_marker.exists(), "probe must never execute external `screen` from PATH");

        // 3. Helper advertising only `follow` is skipped when asking for `stream qa`,
        //    but accepted when asking for `follow`.
        script(&file("followonly"), &capable_helper("followonly", "\"follow\""));
        assert_eq!(run(&screen_command(Some("followonly"), &["stream".into(), "qa".into()])), (69, String::new()));
        assert_eq!(run(&screen_command(Some("followonly"), &["follow".into()])), (0, "followonly: [screen] [follow]".to_owned()));

        // 4. Preferred capable build wins over newer other build, passes queued stdin
        //    intact (probing used `</dev/null`), maps `history NAME` -> `history-stream NAME`,
        //    and quotes shell metacharacters literally.
        let all_verbs = "\"follow\",\"stream\",\"history-stream\",\"export\"";
        script(&file("cur"), &capable_helper("cur", all_verbs));
        script(&file("other"), &capable_helper("other", all_verbs));
        std::fs::File::options().write(true).open(file("cur")).unwrap().set_modified(std::time::SystemTime::now() - Duration::from_secs(3600)).unwrap();
        assert_eq!(run(&screen_command(Some("cur"), &["--protocol".into()])), (0, format!("{{\"proto\":1,\"commands\":[{all_verbs}],\"capabilities\":[]}}")));
        assert_eq!(run(&screen_command(Some("cur"), &["history".into(), "qa".into()])), (0, "cur: [screen] [history-stream] [qa]".to_owned()));
        assert_eq!(run(&screen_command(Some("cur"), &["export".into(), "qa".into(), "--part".into(), "1-2,$(id);'x'".into()])), (0, "cur: [screen] [export] [qa] [--part] [1-2,$(id);'x']".to_owned()));
        assert_eq!(run_with_stdin(&screen_command(Some("cur"), &["stream".into(), "qa".into()]), b"queued-input"), (0, "cur: [screen] [stream] [qa] stdin=[queued-input]".to_owned()));
        assert!(!screen_marker.exists(), "probe must never execute external `screen` from PATH");

        // 5. Fallback mtime selection across TWO eligible builds — flip mtime both ways
        //    so removing `[ "$p" -nt "$best" ]` fails the test (Finding 7).
        std::fs::remove_file(file("cur")).unwrap();
        std::fs::remove_file(file("followonly")).unwrap();
        script(&file("alpha"), &capable_helper("alpha", all_verbs));
        script(&file("beta"), &capable_helper("beta", all_verbs));
        let now = std::time::SystemTime::now();
        std::fs::File::options().write(true).open(file("other")).unwrap().set_modified(now - Duration::from_secs(7200)).unwrap();
        std::fs::File::options().write(true).open(file("alpha")).unwrap().set_modified(now - Duration::from_secs(600)).unwrap();
        std::fs::File::options().write(true).open(file("beta")).unwrap().set_modified(now - Duration::from_secs(60)).unwrap();
        assert_eq!(run(&screen_command(None, &["follow".into()])), (0, "beta: [screen] [follow]".to_owned()));
        std::fs::File::options().write(true).open(file("beta")).unwrap().set_modified(now - Duration::from_secs(1200)).unwrap();
        assert_eq!(run(&screen_command(None, &["follow".into()])), (0, "alpha: [screen] [follow]".to_owned()));

        // 6. Finding 15a: eligible helper whose basename contains a space is NOT word-split.
        for id in ["alpha", "beta", "other"] {
            std::fs::remove_file(file(id)).unwrap();
        }
        script(&file("with space"), &capable_helper("spaced", all_verbs));
        assert_eq!(run(&screen_command(None, &["follow".into()])), (0, "spaced: [screen] [follow]".to_owned()));
        assert!(!screen_marker.exists());
    }

    /// A network change lets go of what was made for a host on the old
    /// network at once (Astra R1 #12, Neon R1 #10): a wait on its
    /// connections ends now, not at the old one's time-outs; the helper's
    /// link, refused on the old network, is tried again on the new; a
    /// channel opened next goes on a connection of the new network. Other
    /// hosts' are left as they were.
    #[tokio::test]
    async fn a_network_change_lets_go_of_the_old_networks_connections() {
        let pool = SshSessionPool::default();
        let (here, other) = (SshTarget::parse("ssh://you@dev-box:22").unwrap(), SshTarget::parse("ssh://you@build-box:22").unwrap());
        let (tp, kept) = (pool.target_pool(&here), pool.target_pool(&other));
        {
            let mut links = pool.links.lock().unwrap();
            links.insert(here.clone(), Link::Down { until: std::time::Instant::now() + LINK_AGAIN, target_gen: tp.generation });
            links.insert(other.clone(), Link::Down { until: std::time::Instant::now() + LINK_AGAIN, target_gen: kept.generation });
        }
        let waiting = tokio::spawn({
            let tp = tp.clone();
            async move { tp.until_closed().await }
        });
        assert!(pool.on_network_change(&here, 1));
        tokio::time::timeout(Duration::from_secs(2), waiting).await.expect("a wait on the old connections ends at once").unwrap();
        assert!(tp.is_closed());
        assert!(!Arc::ptr_eq(&pool.target_pool(&here), &tp), "the next channel goes on a pool of the new network");
        let links = pool.links.lock().unwrap();
        assert!(!links.contains_key(&here), "the link is tried again on the new network");
        assert!(matches!(links.get(&other), Some(Link::Down { .. })), "another host's is left as it was");
        assert!(!kept.is_closed() && Arc::ptr_eq(&pool.target_pool(&other), &kept));
    }

    /// A host let go of (`close`) is closed for every wait on it, one
    /// begun after the close too: a watch channel's `send` keeps nothing
    /// while nobody has subscribed, and a wait begun after it never ended
    /// (found writing `on_network_change`, which keeps it).
    #[tokio::test]
    async fn a_wait_begun_after_a_close_ends_at_once() {
        let pool = SshSessionPool::default();
        let here = SshTarget::parse("ssh://you@dev-box:22").unwrap();
        let tp = pool.target_pool(&here);
        pool.close(&here).await;
        assert!(tp.is_closed(), "closed, with nobody waiting when it was");
        tokio::time::timeout(Duration::from_secs(2), tp.until_closed()).await.expect("a wait begun after the close ends at once");
        assert!(!Arc::ptr_eq(&pool.target_pool(&here), &tp), "the next channel goes on a pool of its own");
    }

    /// Two saved hosts that reach the same account share its connections:
    /// the second to say a network's change lets go of nothing the first
    /// made on the new network (Astra R2 #9: it let go of the first's new
    /// link and agent channel); a network after that, it does.
    #[tokio::test]
    async fn a_network_change_lets_go_once_however_many_hosts_say_it() {
        let pool = SshSessionPool::default();
        let target = SshTarget::parse("ssh://you@dev-box:22").unwrap();
        assert!(pool.on_network_change(&target, 4), "the first host to say it");
        let made_on_new = pool.target_pool(&target);
        pool.links.lock().unwrap().insert(target.clone(), Link::Down { until: std::time::Instant::now() + LINK_AGAIN, target_gen: made_on_new.generation });
        assert!(!pool.on_network_change(&target, 4), "the second, of the same network");
        assert!(!made_on_new.is_closed() && Arc::ptr_eq(&pool.target_pool(&target), &made_on_new), "what the first made on the new network stays");
        assert!(pool.links.lock().unwrap().contains_key(&target));
        assert!(!pool.on_network_change(&target, 3), "an older network's word");
        assert!(pool.on_network_change(&target, 5), "the next network");
        assert!(made_on_new.is_closed());
    }

    /// What a transport made severable costs a transfer (Astra, round 2: its
    /// wakers are kept at every read and write): a copy of 1 GiB through
    /// TCP on this machine's own address and through a pipe in memory,
    /// as it is and made severable at both ends, best of five each.
    #[test]
    #[ignore = "release timing, run with --release --ignored --nocapture"]
    fn the_cost_of_a_severable_transport() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        const TOTAL: usize = 1 << 30;
        const CHUNK: usize = 32 * 1024;
        async fn copy<R: AsyncRead + Unpin, W: AsyncWrite + Unpin + Send + 'static>(mut from: R, mut to: W) -> Duration {
            let at = std::time::Instant::now();
            let writer = tokio::spawn(async move {
                let chunk = vec![7u8; CHUNK];
                let mut sent = 0;
                while sent < TOTAL {
                    to.write_all(&chunk).await.unwrap();
                    sent += CHUNK;
                }
                to.shutdown().await.unwrap();
            });
            let mut buf = vec![0u8; CHUNK];
            let mut got = 0;
            loop {
                let n = from.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                got += n;
            }
            writer.await.unwrap();
            assert_eq!(got, TOTAL);
            at.elapsed()
        }
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        rt.block_on(async {
            for (what, severable) in [("as it is", false), ("severable", true)] {
                let mut tcp = Vec::new();
                let mut pipe = Vec::new();
                for _ in 0..5 {
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let addr = listener.local_addr().unwrap();
                    let (to, from) = tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
                    let (to, (from, _)) = (to.unwrap(), from.unwrap());
                    let (a, b) = tokio::io::duplex(64 * 1024);
                    if severable {
                        let cut = Arc::new(Cut::default());
                        tcp.push(copy(Severable { inner: from, cut: cut.clone() }, Severable { inner: to, cut }).await);
                        let cut = Arc::new(Cut::default());
                        pipe.push(copy(Severable { inner: b, cut: cut.clone() }, Severable { inner: a, cut }).await);
                    } else {
                        tcp.push(copy(from, to).await);
                        pipe.push(copy(b, a).await);
                    }
                }
                let best = |v: &[Duration]| v.iter().min().copied().unwrap();
                let rate = |d: Duration| TOTAL as f64 / d.as_secs_f64() / (1u64 << 20) as f64;
                println!("1 GiB {what}: TCP best {:?} ({:.0} MiB/s), pipe best {:?} ({:.0} MiB/s)", best(&tcp), rate(best(&tcp)), best(&pipe), rate(best(&pipe)));
            }
        });
    }

    /// What a forward had on a network since left is never put in place
    /// of what the new one's gave (Astra R2 #10: a forward that ended
    /// after a network change put its old agent channel in place of the
    /// new one's).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_was_had_on_a_network_since_left_is_not_kept() {
        let pool = SshSessionPool::default();
        let target = SshTarget::parse("ssh://tester@127.0.0.1:22").unwrap();
        let stats = Arc::new(round3_mock_server_tests::MockStats::default());
        let (pooled, srv) = round3_mock_server_tests::attach_mock_primary(&pool, &target, stats, 65536).await;
        pool.set_agent(&target, Some(Arc::new(|_| Some(Vec::new()))));
        let relay_gen = pool.agent_cell(&target).lock().unwrap().generation;
        let began_on = pool.network_of(&target);
        let mk = |id: u64, net: u64| KeptAgent { id, network: net, target_gen: 0, pooled: Some(pooled.clone()), stop_tx: None };
        // Production `install_kept_agent` accepts a forward on the current network.
        assert!(pool.install_kept_agent(&target, began_on, relay_gen, pooled.verified.as_ref(), mk(1, began_on)).is_ok());
        // After a network change, a forward on the new network succeeds while a
        // late completion from the old network is rejected and cannot overwrite it.
        assert!(pool.on_network_change(&target, 2));
        let new_net = pool.network_of(&target);
        assert!(pool.install_kept_agent(&target, new_net, relay_gen, pooled.verified.as_ref(), mk(2, new_net)).is_ok());
        assert!(pool.install_kept_agent(&target, began_on, relay_gen, pooled.verified.as_ref(), mk(3, began_on)).is_err(), "old network must not be kept");
        // A late lower-ID attempt on the same network cannot overwrite a newer forward.
        assert!(pool.install_kept_agent(&target, new_net, relay_gen, pooled.verified.as_ref(), mk(1, new_net)).is_err(), "older ID must not overwrite newer");
        // A mismatched verified identity (e.g. ~/.ssh/config pointed to another account) is refused.
        let other = Verified { hostname: "other.example".into(), port: 22, user: "other".into(), key: "ssh-ed25519 AAAA".into() };
        let changed = pool.install_kept_agent(&target, new_net, relay_gen, Some(&other), mk(4, new_net)).err().expect("the grant belongs to another identity");
        assert!(matches!(changed, RexError::SshAgentIdentityChanged(ref host) if *host == target.display()), "{changed}");
        assert_eq!(pool.agent_channels.lock().unwrap().get(&target).map(|k| k.id), Some(2));
        srv.abort();
    }

    #[tokio::test]
    async fn open_screen_stream_rejects_disallowed_args_before_connecting() {
        let pool = Arc::new(SshSessionPool::default());
        // Unreachable target: if validation didn't reject upfront, this would
        // try to connect and return an SSH connect error instead of Protocol.
        let target = SshTarget::parse("ssh://nobody@127.0.0.1:1").unwrap();
        for bad in [vec![], vec!["remove".into()], vec!["follow".into(), "extra".into()], vec!["stream".into(), "../bad".into()], vec!["export".into(), "qa".into(), "--out".into(), "/tmp/x".into()]] {
            let err = pool.open_screen_stream(&target, None, &bad).await.err().expect("disallowed args must fail");
            let expected = olo_rex_link::screen_wire::validate_quic_screen_args(&bad).unwrap_err().to_string();
            assert!(matches!(err, RexError::Protocol(ref msg) if msg == &expected), "for {bad:?}: got {err:?}, expected Protocol({expected:?})");
        }
    }
}

/// Deterministic in-process `russh::server` tests covering Findings 8, 10, 11,
/// 13 (bounded bootstrap announcement), 14 (local channel table count), 15b
/// (`exec_pty` refused PTY), Test Finding 2 (exact EOF/CLOSE counts across
/// double shutdown + drop beside a sibling channel), and Test Finding 4
/// (byte-for-byte non-repeating integrity under 1- to 3-byte reads + stderr).
#[cfg(test)]
mod round3_mock_server_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    struct TestClient;
    impl client::Handler for TestClient {
        type Error = russh::Error;
        async fn check_server_key(&mut self, _key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    #[derive(Default)]
    pub(super) struct MockStats {
        eof_count: AtomicUsize,
        close_count: AtomicUsize,
        data_after_eof: AtomicUsize,
        exec_called: AtomicBool,
        active_sessions: AtomicUsize,
        max_sessions: AtomicUsize,
        open_delay_ms: AtomicUsize,
        never_confirm: AtomicBool,
        deny_pty: AtomicBool,
        deny_agent_forward: AtomicBool,
        agent_exit_status: std::sync::atomic::AtomicU32,
        agent_eof_only: AtomicBool,
        agent_forward_count: AtomicUsize,
        agent_drop_txs: std::sync::Mutex<Vec<tokio::sync::oneshot::Sender<()>>>,
        no_window_refill: AtomicBool,
        received_bytes: AtomicUsize,
        writer_blocked_notify: tokio::sync::Notify,
        received_on_dial: std::sync::Mutex<Vec<u8>>,
        eof_channels: std::sync::Mutex<std::collections::HashSet<russh::ChannelId>>,
        mode_by_channel: std::sync::Mutex<HashMap<russh::ChannelId, String>>,
    }

    impl MockStats {
        fn drop_next_agent_channel(&self) {
            if let Some(tx) = self.agent_drop_txs.lock().unwrap().pop() {
                let _ = tx.send(());
            }
        }
    }

    struct MockServer {
        stats: Arc<MockStats>,
    }

    impl russh::server::Server for MockServer {
        type Handler = MockHandler;
        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self::Handler {
            MockHandler { stats: self.stats.clone() }
        }
    }

    struct MockHandler {
        stats: Arc<MockStats>,
    }

    impl russh::server::Handler for MockHandler {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            channel: russh::Channel<russh::server::Msg>,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            if self.stats.never_confirm.load(Ordering::SeqCst) {
                // Hold the open handle without confirming or rejecting (Finding 10).
                tokio::spawn(async move {
                    let _keep = (channel, reply);
                    std::future::pending::<()>().await;
                });
                return Ok(());
            }
            let max = self.stats.max_sessions.load(Ordering::SeqCst);
            let cur = self.stats.active_sessions.fetch_add(1, Ordering::SeqCst);
            if max > 0 && cur >= max {
                self.stats.active_sessions.fetch_sub(1, Ordering::SeqCst);
                reply.reject(russh::ChannelOpenFailure::ResourceShortage).await;
                return Ok(());
            }
            let delay = self.stats.open_delay_ms.load(Ordering::SeqCst) as u64;
            let _id = channel.id();
            if delay > 0 {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    reply.accept().await;
                });
            } else {
                reply.accept().await;
            }
            Ok(())
        }

        fn adjust_window(&mut self, _channel: russh::ChannelId, current: u32) -> u32 {
            if self.stats.no_window_refill.load(Ordering::SeqCst) || (self.stats.close_count.load(Ordering::SeqCst) > 0 && current <= 4096) { 0 } else { current }
        }

        async fn pty_request(
            &mut self,
            channel: russh::ChannelId,
            _term: &str,
            _col_width: u32,
            _row_height: u32,
            _pix_width: u32,
            _pix_height: u32,
            _modes: &[(russh::Pty, u32)],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            if self.stats.deny_pty.load(Ordering::SeqCst) {
                session.channel_failure(channel)?;
            } else {
                session.channel_success(channel)?;
            }
            Ok(())
        }

        async fn exec_request(&mut self, channel: russh::ChannelId, data: &[u8], session: &mut russh::server::Session) -> Result<(), Self::Error> {
            self.stats.exec_called.store(true, Ordering::SeqCst);
            let cmd = String::from_utf8_lossy(data).into_owned();
            self.stats.mode_by_channel.lock().unwrap().insert(channel, cmd.clone());
            match cmd.as_str() {
                "refuse_exec_leave_open" => {
                    session.channel_failure(channel)?;
                    return Ok(());
                }
                "hang_exec" => {
                    // Deliberately never send CHANNEL_SUCCESS or CHANNEL_FAILURE (Finding 10).
                    return Ok(());
                }
                "early_data_before_success" => {
                    // Send early stdout BEFORE CHANNEL_SUCCESS (Finding 10).
                    session.data(channel, bytes::Bytes::from_static(b"early-"))?;
                    session.channel_success(channel)?;
                    let handle = session.handle();
                    tokio::spawn(async move {
                        let _ = handle.data(channel, bytes::Bytes::from_static(b"after")).await;
                        let _ = handle.eof(channel).await;
                        let _ = handle.exit_status_request(channel, 0).await;
                        let _ = handle.close(channel).await;
                    });
                    return Ok(());
                }
                _ => {
                    session.channel_success(channel)?;
                }
            }
            let handle = session.handle();
            if cmd.contains("agent.sock") {
                if self.stats.deny_agent_forward.load(Ordering::SeqCst) {
                    let code = self.stats.agent_exit_status.load(Ordering::SeqCst);
                    let code = if code == 0 { AGENT_UNSUPPORTED_EXIT } else { code };
                    tokio::spawn(async move {
                        let _ = handle.exit_status_request(channel, code).await;
                        let _ = handle.eof(channel).await;
                        let _ = handle.close(channel).await;
                    });
                } else {
                    let n = self.stats.agent_forward_count.fetch_add(1, Ordering::SeqCst) + 1;
                    let eof_only = self.stats.agent_eof_only.load(Ordering::SeqCst);
                    // Register the per-channel drop oneshot BEFORE sending the
                    // path line so the client can never race the close trigger.
                    let (drop_tx, drop_rx) = tokio::sync::oneshot::channel::<()>();
                    self.stats.agent_drop_txs.lock().unwrap().push(drop_tx);
                    tokio::spawn(async move {
                        // Include a banner line on the first forward to verify
                        // banner lines before `OLO_REX_AGENT_SOCK=` are skipped.
                        let line = if n == 1 {
                            format!("Welcome to mock host!\n{AGENT_PATH_TAG}/home/tester/.local/state/olo-rex/agent-{n}.sock\n")
                        } else {
                            format!("{AGENT_PATH_TAG}/home/tester/.local/state/olo-rex/agent-{n}.sock\n")
                        };
                        let _ = handle.data(channel, bytes::Bytes::from(line)).await;
                        let _ = drop_rx.await;
                        let _ = handle.eof(channel).await;
                        if !eof_only {
                            let _ = handle.close(channel).await;
                        }
                    });
                }
                return Ok(());
            }
            match cmd.as_str() {
                "echo" => {}
                "pty_ok" => {
                    tokio::spawn(async move {
                        let _ = handle.data(channel, bytes::Bytes::from_static(b"pty-ready\n")).await;
                        let _ = handle.eof(channel).await;
                        let _ = handle.exit_status_request(channel, 0).await;
                        let _ = handle.close(channel).await;
                    });
                }
                "status_before_data" => {
                    // Finding 11: ExitStatus(3) arrives BEFORE stderr and stdout!
                    tokio::spawn(async move {
                        let _ = handle.exit_status_request(channel, 3).await;
                        let _ = handle.extended_data(channel, 1, bytes::Bytes::from_static(b"late-stderr\n")).await;
                        let _ = handle.extended_data(channel, 2, bytes::Bytes::from_static(b"ignored-ext2\n")).await;
                        let _ = handle.data(channel, bytes::Bytes::from_static(b"late-stdout")).await;
                        let _ = handle.eof(channel).await;
                        let _ = handle.close(channel).await;
                    });
                }
                "signal_with_stderr" => {
                    tokio::spawn(async move {
                        let _ = handle.extended_data(channel, 1, bytes::Bytes::from_static(b"oom stderr\n")).await;
                        let _ = handle.exit_signal_request(channel, russh::Sig::TERM, false, String::new(), String::new()).await;
                        let _ = handle.close(channel).await;
                    });
                }
                "close_no_status_with_stderr" => {
                    tokio::spawn(async move {
                        let _ = handle.extended_data(channel, 1, bytes::Bytes::from_static(b"abrupt stderr\n")).await;
                        let _ = handle.close(channel).await;
                    });
                }
                "eof_then_illegal_data_and_status0_no_close" => {
                    // Finding 11: EOF, illegal DATA after EOF, ExitStatus(0), NO CLOSE.
                    tokio::spawn(async move {
                        let _ = handle.eof(channel).await;
                        let _ = handle.data(channel, bytes::Bytes::from_static(b"MUST-NOT-APPEAR")).await;
                        let _ = handle.exit_status_request(channel, 0).await;
                        // Deliberately do NOT send Close yet — reader must still return Ok(0)!
                    });
                }
                "data_exit0_disconnect_before_eof" => {
                    // Finding 2: Data + ExitStatus(0) + transport disconnect BEFORE EOF/CLOSE.
                    tokio::spawn(async move {
                        let _ = handle.data(channel, bytes::Bytes::from_static(b"truncated-prefix")).await;
                        let _ = handle.exit_status_request(channel, 0).await;
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        let _ = handle.disconnect(russh::Disconnect::ConnectionLost, "lost".to_owned(), "en".to_owned()).await;
                    });
                }
                "data_exit0_bare_close_no_eof" => {
                    // Finding 2 / Rule 3: Data + ExitStatus(0) + bare CLOSE without EOF.
                    tokio::spawn(async move {
                        let _ = handle.data(channel, bytes::Bytes::from_static(b"prefix-no-eof")).await;
                        let _ = handle.exit_status_request(channel, 0).await;
                        let _ = handle.close(channel).await;
                    });
                }
                "data_eof_close_no_status" => {
                    // Findings 3 & 5: complete `agent request` JSON refusal + EOF + CLOSE with NO exit status.
                    tokio::spawn(async move {
                        let _ = handle.data(channel, bytes::Bytes::from_static(b"{\"ok\":false,\"error\":\"refused by policy\"}\n")).await;
                        let _ = handle.eof(channel).await;
                        let _ = handle.close(channel).await;
                    });
                }
                "data_eof_exit3" => {
                    // Rule 1 & 4: Data + EOF + ExitStatus(3) + CLOSE.
                    tokio::spawn(async move {
                        let _ = handle.data(channel, bytes::Bytes::from_static(b"partial-body")).await;
                        let _ = handle.eof(channel).await;
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        let _ = handle.extended_data(channel, 1, bytes::Bytes::from_static(b"failed late\n")).await;
                        let _ = handle.exit_status_request(channel, 3).await;
                        let _ = handle.close(channel).await;
                    });
                }
                "data_eof_disconnect_no_status" => {
                    // Rule 4: Data + EOF + transport lost before status or CLOSE.
                    tokio::spawn(async move {
                        let _ = handle.data(channel, bytes::Bytes::from_static(b"partial-eof")).await;
                        let _ = handle.eof(channel).await;
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        let _ = handle.disconnect(russh::Disconnect::ConnectionLost, "lost".to_owned(), "en".to_owned()).await;
                    });
                }
                "dial_half_close" => {
                    // Finding 10: peer sends banner + EOF (half-close), keeps reading stdin.
                    tokio::spawn(async move {
                        let _ = handle.data(channel, bytes::Bytes::from_static(b"hi")).await;
                        let _ = handle.eof(channel).await;
                    });
                }
                "dial_half_close_then_peer_close_on_fill" => {
                    // Finding 4: peer sends banner + EOF, waits until client uploads >= 4096 bytes, then sends CLOSE.
                    let stats = self.stats.clone();
                    tokio::spawn(async move {
                        let _ = handle.data(channel, bytes::Bytes::from_static(b"hi")).await;
                        let _ = handle.eof(channel).await;
                        while stats.received_bytes.load(Ordering::SeqCst) < 4096 {
                            let notified = stats.writer_blocked_notify.notified();
                            if stats.received_bytes.load(Ordering::SeqCst) >= 4096 {
                                break;
                            }
                            notified.await;
                        }
                        let _ = handle.close(channel).await;
                    });
                }
                "close_on_window_fill" => {
                    // Finding 4: deterministically wait until client uploads >= 256 KiB
                    // (generating > 100 WINDOW_ADJUST on a 4 KiB window with no reader),
                    // then send CHANNEL_CLOSE.
                    let stats = self.stats.clone();
                    tokio::spawn(async move {
                        while stats.received_bytes.load(Ordering::SeqCst) < 256 * 1024 {
                            let notified = stats.writer_blocked_notify.notified();
                            if stats.received_bytes.load(Ordering::SeqCst) >= 256 * 1024 {
                                break;
                            }
                            notified.await;
                        }
                        let _ = handle.close(channel).await;
                    });
                }
                "close_after_zero_credit_wait" => {
                    // Finding 4 & 15b: server starts with 0 window credit (no refill),
                    // lets client park in zero-credit wait / pending_data, then sends CLOSE.
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        let _ = handle.close(channel).await;
                    });
                }
                "close_immediately_with_credit" => {
                    // Finding 4: close channel immediately while client still has unused credit.
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        let _ = handle.close(channel).await;
                    });
                }
                "close_while_writing" => {
                    // Finding 10: wait briefly while client fills write window, then Close channel.
                    tokio::spawn(async move {
                        let _ = handle.data(channel, bytes::Bytes::from_static(b"go")).await;
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        let _ = handle.close(channel).await;
                    });
                }
                "flood_bounded" => {
                    // Emits both stdout & stderr, then floods until client closes channel on truncation.
                    tokio::spawn(async move {
                        let _ = handle.data(channel, bytes::Bytes::from_static(b"same-line\nout-line\n")).await;
                        let _ = handle.extended_data(channel, 1, bytes::Bytes::from_static(b"same-line\nerr-line\n")).await;
                        let chunk = bytes::Bytes::from(vec![b'Z'; 8192]);
                        for _ in 0..1000 {
                            if handle.data(channel, chunk.clone()).await.is_err() {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    });
                }
                "stdout_and_stderr_identical" => {
                    tokio::spawn(async move {
                        let _ = handle.data(channel, bytes::Bytes::from_static(b"dup\nonly-out\n")).await;
                        let _ = handle.extended_data(channel, 1, bytes::Bytes::from_static(b"dup\nonly-err\n")).await;
                        let _ = handle.eof(channel).await;
                        let _ = handle.exit_status_request(channel, 0).await;
                        let _ = handle.close(channel).await;
                    });
                }
                "exit_status_no_close" => {
                    // Finding 11: ExitStatus(127) without Close.
                    tokio::spawn(async move {
                        let _ = handle.exit_status_request(channel, 127).await;
                    });
                }
                "long_banner" => {
                    // Finding 13: stream > 512 bytes with no newline on quic announce.
                    tokio::spawn(async move {
                        let chunk = bytes::Bytes::from(vec![b'A'; 1024]);
                        let _ = handle.data(channel, chunk.clone()).await;
                        let _ = handle.data(channel, chunk).await;
                    });
                }
                "integrity_stream" => {
                    // Test Finding 4: 64 KiB non-repeating payload in irregular chunks
                    // interleaved with stderr, ending in ExitStatus(0).
                    tokio::spawn(async move {
                        let mut state: u64 = 0x1234_5678_9abc_def0;
                        let mut full = Vec::with_capacity(65536);
                        for _ in 0..65536 {
                            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                            full.push((state >> 56) as u8);
                        }
                        let mut off = 0usize;
                        let mut step = 13usize;
                        while off < full.len() {
                            let end = (off + step).min(full.len());
                            let _ = handle.data(channel, bytes::Bytes::copy_from_slice(&full[off..end])).await;
                            if off % 4096 < step {
                                let _ = handle.extended_data(channel, 1, bytes::Bytes::from_static(b"progress\n")).await;
                            }
                            off = end;
                            step = (step * 3 + 7) % 1021 + 1;
                        }
                        let _ = handle.eof(channel).await;
                        let _ = handle.exit_status_request(channel, 0).await;
                        let _ = handle.close(channel).await;
                    });
                }
                _ => {}
            }
            Ok(())
        }

        async fn data(&mut self, channel: russh::ChannelId, data: &[u8], session: &mut russh::server::Session) -> Result<(), Self::Error> {
            if self.stats.eof_channels.lock().unwrap().contains(&channel) {
                self.stats.data_after_eof.fetch_add(1, Ordering::SeqCst);
            }
            let mode = self.stats.mode_by_channel.lock().unwrap().get(&channel).cloned().unwrap_or_default();
            if mode == "echo" {
                session.data(channel, bytes::Bytes::copy_from_slice(data))?;
            } else if mode == "dial_half_close" {
                self.stats.received_on_dial.lock().unwrap().extend_from_slice(data);
            } else if mode == "close_on_window_fill" || mode == "dial_half_close_then_peer_close_on_fill" || mode == "sink_window_fill" {
                self.stats.received_bytes.fetch_add(data.len(), Ordering::SeqCst);
                self.stats.writer_blocked_notify.notify_waiters();
            }
            Ok(())
        }

        async fn channel_eof(&mut self, channel: russh::ChannelId, _session: &mut russh::server::Session) -> Result<(), Self::Error> {
            self.stats.eof_count.fetch_add(1, Ordering::SeqCst);
            self.stats.eof_channels.lock().unwrap().insert(channel);
            Ok(())
        }

        async fn channel_close(&mut self, channel: russh::ChannelId, _session: &mut russh::server::Session) -> Result<(), Self::Error> {
            self.stats.close_count.fetch_add(1, Ordering::SeqCst);
            self.stats.active_sessions.fetch_sub(1, Ordering::SeqCst);
            self.stats.mode_by_channel.lock().unwrap().remove(&channel);
            Ok(())
        }
    }

    async fn start_mock_ssh(stats: Arc<MockStats>, initial_window: u32) -> (russh::client::Handle<TestClient>, tokio::task::JoinHandle<()>) {
        use russh::server::Server as _;
        let seed = crate::quic::new_token().unwrap();
        let key = russh::keys::PrivateKey::from(russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&seed));
        let mut cfg = russh::server::Config::default();
        cfg.keys.push(key);
        cfg.window_size = initial_window;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_task = tokio::spawn(async move {
            let mut srv = MockServer { stats };
            let _ = srv.run_on_socket(Arc::new(cfg), &listener).await;
        });
        let client_cfg = Arc::new(client::Config::default());
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut handle = client::connect_stream(client_cfg, tcp, TestClient).await.unwrap();
        assert!(handle.authenticate_none("tester").await.unwrap().success());
        (handle, srv_task)
    }

    /// Findings 8 & 14: cancelling `channel_open_session` before delayed
    /// confirmation closes the channel on a 1-slot server and leaves `(0, 0)`
    /// entries in russh's channel tables so the next open succeeds immediately.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_channel_open_frees_single_slot_and_leaks_zero_channels() {
        let stats = Arc::new(MockStats::default());
        stats.max_sessions.store(1, Ordering::SeqCst);
        stats.open_delay_ms.store(120, Ordering::SeqCst);
        let (handle, srv) = start_mock_ssh(stats.clone(), 256 * 1024).await;

        // Cancel mid-open while server delays CHANNEL_OPEN_CONFIRMATION.
        assert!(tokio::time::timeout(Duration::from_millis(25), handle.channel_open_session()).await.is_err());

        // Wait for the delayed confirmation + russh's automatic CLOSE to complete.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while (stats.close_count.load(Ordering::SeqCst) == 0 || handle.open_channel_count().await.unwrap() != (0, 0)) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(stats.close_count.load(Ordering::SeqCst), 1, "cancelled open must send CHANNEL_CLOSE");
        assert_eq!(handle.open_channel_count().await.unwrap(), (0, 0), "cancelled open must leak zero russh channels");

        // Now the single slot is free and a second channel opens cleanly!
        stats.open_delay_ms.store(0, Ordering::SeqCst);
        let ch = handle.channel_open_session().await.expect("1-slot server must admit next channel after cancelled open");
        let rt = tokio::runtime::Handle::current();
        let guarded = GuardedChannel::new(ch, rt);
        drop(guarded);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while handle.open_channel_count().await.unwrap() != (0, 0) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(handle.open_channel_count().await.unwrap(), (0, 0));
        srv.abort();
    }

    /// Finding 10 & Test Finding 2: write after shutdown fails with BrokenPipe
    /// (zero DATA after EOF), double shutdown + drop sends EXACTLY 1 EOF and 1
    /// CLOSE while a sibling channel keeps echoing, peer EOF alone still allows
    /// writes in the opposite direction, and peer CLOSE wakes a stalled writer
    /// with BrokenPipe.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exec_writer_shutdown_double_eof_half_close_and_peer_close_wakeup() {
        let stats = Arc::new(MockStats::default());
        // Small server receive window (4 KiB) so the stalled-writer test exhausts
        // credit immediately and waits on WindowAdjust until peer sends CLOSE.
        let (handle, srv) = start_mock_ssh(stats.clone(), 4096).await;
        let rt = tokio::runtime::Handle::current();

        // Sibling echo channel kept open throughout on the SAME SSH connection.
        let sib_ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
        sib_ch.exec(true, "echo").await.unwrap();
        let mut sibling = sib_ch.into_exec_stream(ExecKind::Command);

        // 1. Double shutdown + write-after-shutdown + drop => exactly 1 EOF, 1 CLOSE, 0 DATA after EOF.
        let ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
        ch.exec(true, "echo").await.unwrap();
        let mut s = ch.into_exec_stream(ExecKind::Command);
        s.shutdown().await.unwrap();
        s.shutdown().await.unwrap();
        let err = s.write(b"after-eof").await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        drop(s);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while stats.close_count.load(Ordering::SeqCst) < 1 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(stats.eof_count.load(Ordering::SeqCst), 1, "must send exactly ONE EOF across double shutdown + drop");
        assert_eq!(stats.close_count.load(Ordering::SeqCst), 1, "must send exactly ONE CLOSE");
        assert_eq!(stats.data_after_eof.load(Ordering::SeqCst), 0, "must never enqueue DATA after EOF");
        // Sibling echo still works on the same connection.
        sibling.write_all(b"sib").await.unwrap();
        let mut sb = [0u8; 3];
        sibling.read_exact(&mut sb).await.unwrap();
        assert_eq!(&sb, b"sib");

        // 2. Peer EOF alone on Dial still permits writes in the opposite direction.
        let ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
        ch.exec(true, "dial_half_close").await.unwrap();
        let mut dial = ch.into_exec_stream(ExecKind::Dial);
        let mut out = Vec::new();
        dial.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, b"hi");
        dial.write_all(b"upload-after-peer-eof").await.unwrap();
        dial.shutdown().await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while stats.received_on_dial.lock().unwrap().as_slice() != b"upload-after-peer-eof" && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(stats.received_on_dial.lock().unwrap().as_slice(), b"upload-after-peer-eof");
        drop(dial);

        // 3. Pending writer stalled on 0 window credit wakes with BrokenPipe when peer closes.
        let ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
        ch.exec(true, "close_while_writing").await.unwrap();
        let stream = ch.into_exec_stream(ExecKind::Command);
        let (mut r, mut w) = tokio::io::split(stream);
        let mut go = [0u8; 2];
        r.read_exact(&mut go).await.unwrap();
        let reader_task = tokio::spawn(async move {
            let mut rest = Vec::new();
            let _ = r.read_to_end(&mut rest).await;
        });
        let big = vec![b'X'; 32 * 1024];
        let write_err = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                w.write_all(&big).await?;
            }
            #[allow(unreachable_code)]
            Ok::<(), io::Error>(())
        })
        .await
        .expect("writer must wake on peer CLOSE instead of hanging forever")
        .unwrap_err();
        assert_eq!(write_err.kind(), io::ErrorKind::BrokenPipe, "expected BrokenPipe, got: {write_err:?}");
        let _ = reader_task.await;
        drop(w);

        drop(sibling);
        srv.abort();
    }

    /// Finding 11 & Test Finding 4: out-of-order status before data/stderr,
    /// stderr retained on ExitSignal and Close-without-status, ext!=1 ignored,
    /// EOF+ExitStatus(0) finishes without waiting for Close while ignoring
    /// illegal post-EOF DATA, and 64 KiB byte-for-byte integrity with 1-3 byte reads.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exec_output_packet_ordering_stderr_and_byte_for_byte_integrity() {
        let stats = Arc::new(MockStats::default());
        let (handle, srv) = start_mock_ssh(stats, 256 * 1024).await;
        let rt = tokio::runtime::Handle::current();

        // 1. ExitStatus(3) BEFORE stderr + stdout -> stdout delivered, stderr kept, ext=2 ignored.
        let ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
        ch.exec(true, "status_before_data").await.unwrap();
        let mut s = ch.into_exec_stream(ExecKind::Command);
        let mut out = Vec::new();
        let err = s.read_to_end(&mut out).await.unwrap_err().to_string();
        assert_eq!(out, b"late-stdout", "stdout arriving after ExitStatus must not be lost");
        assert!(err.contains('3') && err.contains("late-stderr") && !err.contains("ignored-ext2"), "got: {err}");

        // 2. ExitSignal preserves retained stderr.
        let ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
        ch.exec(true, "signal_with_stderr").await.unwrap();
        let mut s = ch.into_exec_stream(ExecKind::Command);
        let mut out = Vec::new();
        let err = s.read_to_end(&mut out).await.unwrap_err().to_string();
        assert!(err.contains("TERM") && err.contains("oom stderr"), "got: {err}");

        // 3. Close without status preserves retained stderr and returns UnexpectedEof.
        let ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
        ch.exec(true, "close_no_status_with_stderr").await.unwrap();
        let mut s = ch.into_exec_stream(ExecKind::Command);
        let mut out = Vec::new();
        let err = s.read_to_end(&mut out).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(err.to_string().contains("abrupt stderr"), "got: {err}");

        // 4. EOF + illegal DATA + ExitStatus(0) with NO Close -> clean Ok(0) immediately, no illegal bytes!
        let ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
        ch.exec(true, "eof_then_illegal_data_and_status0_no_close").await.unwrap();
        let mut s = ch.into_exec_stream(ExecKind::Command);
        let mut out = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), s.read_to_end(&mut out)).await.expect("EOF + ExitStatus(0) must finish without waiting for Close").unwrap();
        assert!(out.is_empty(), "illegal post-EOF DATA must never be delivered: {out:?}");

        // 5. Test Finding 4: 64 KiB non-repeating byte stream read in 1-, 2-, 3-byte chunks + interleaved stderr.
        let ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt);
        ch.exec(true, "integrity_stream").await.unwrap();
        let mut s = ch.into_exec_stream(ExecKind::Command);
        let mut got = Vec::with_capacity(65536);
        let mut sizes = [1usize, 2, 3].into_iter().cycle();
        let mut scratch = [0u8; 3];
        loop {
            let want = sizes.next().unwrap();
            let n = s.read(&mut scratch[..want]).await.unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&scratch[..n]);
        }
        let mut expected = Vec::with_capacity(65536);
        let mut state: u64 = 0x1234_5678_9abc_def0;
        for _ in 0..65536 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            expected.push((state >> 56) as u8);
        }
        assert_eq!(got, expected, "every byte of non-repeating stream must match under 1-3 byte reads");

        srv.abort();
    }

    /// Finding 15b & Finding 13: denied PTY never sends `exec` and reports PTY
    /// refusal; oversized `quic` bootstrap announcement (> 512 bytes without
    /// newline) is rejected immediately without buffering unbounded output.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refused_pty_skips_exec_and_bootstrap_announcement_is_bounded() {
        let stats = Arc::new(MockStats::default());
        stats.deny_pty.store(true, Ordering::SeqCst);
        let (handle, srv) = start_mock_ssh(stats.clone(), 256 * 1024).await;
        let rt = tokio::runtime::Handle::current();

        // 1. Finding 15b: PTY refused -> wait_request_reply returns Ok(false), exec is never sent.
        let mut pty_ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
        pty_ch.request_pty(true, "xterm-256color", 80, 24, 0, 0, &[]).await.unwrap();
        assert!(!pty_ch.wait_request_reply(Duration::from_secs(2)).await.unwrap());
        assert!(!stats.exec_called.load(Ordering::SeqCst), "exec must never be sent after refused PTY");
        drop(pty_ch);

        // 2. Finding 13: oversized bootstrap banner (> 512 bytes without '\n') rejected immediately.
        let mut boot_ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt);
        boot_ch.exec(true, "long_banner").await.unwrap();
        let err = tokio::time::timeout(Duration::from_secs(2), read_announce_line(&mut boot_ch)).await.expect("bounded announce read must not wait 5s").unwrap_err();
        assert!(err.contains("512"), "expected 512-byte cap error, got: {err}");
        drop(boot_ch);

        srv.abort();
    }

    /// Finding 5b: `demote_link_if_dead` never demotes a still-alive link and
    /// never lets a stale dead link A overwrite a freshly installed link B.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn demote_link_if_dead_preserves_healthy_and_fresh_links() {
        let Some(bin) = crate::quic::find_test_helper(&std::env::current_exe().unwrap()) else { return };
        let scratch = crate::test_dir::new("f5b-");
        for sub in ["home", "run", "state", "desktop"] {
            std::fs::create_dir_all(scratch.path().join(sub)).unwrap();
        }
        let token = crate::quic::new_token().unwrap();
        let mut child = tokio::process::Command::new(&bin)
            .args(["quic", "--", "cat"])
            .env("HOME", scratch.path().join("home"))
            .env("XDG_RUNTIME_DIR", scratch.path().join("run"))
            .env("XDG_STATE_HOME", scratch.path().join("state"))
            .env("OLO_HOST_DESKTOP", scratch.path().join("desktop"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(format!("{}\n", crate::quic::hex(&token)).as_bytes()).await.unwrap();
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(10), tokio::io::AsyncBufReadExt::read_line(&mut tokio::io::BufReader::new(child.stdout.take().unwrap()), &mut line)).await.unwrap().unwrap();
        let (port, print) = crate::quic::announced(&line).unwrap();
        let addr = (std::net::Ipv4Addr::LOCALHOST, port).into();

        let link_a = Arc::new(crate::quic::QuicLink::connect(addr, &print, token).await.unwrap());
        let link_b = Arc::new(crate::quic::QuicLink::connect(addr, &print, token).await.unwrap());
        let stats = Arc::new(MockStats::default());
        let (ssh_h, srv) = start_mock_ssh(stats, 65536).await;
        let rt = tokio::runtime::Handle::current();
        let keeper = GuardedChannel::new(ssh_h.channel_open_session().await.unwrap(), rt);

        let pool = SshSessionPool::default();
        let target = SshTarget::parse("ssh://tester@127.0.0.1:22").unwrap();
        let target_gen = pool.target_pool(&target).generation;
        pool.links.lock().unwrap().insert(target.clone(), Link::Up { link: link_b.clone(), keeper, helper_id: "h1".into(), target_gen, screens_supported: Arc::new(AtomicBool::new(true)) });

        // 1. Healthy link_b failing one stream MUST NOT demote Link::Up.
        pool.demote_link_if_dead(&target, &link_b, "stream refused").await;
        assert!(pool.linked(&target).await, "healthy link must never be demoted");

        // 2. Stale dead link_a reporting failure MUST NOT overwrite freshly installed link_b.
        link_a.close_now();
        assert!(!link_a.alive());
        pool.demote_link_if_dead(&target, &link_a, "stale link died").await;
        assert!(pool.linked(&target).await, "stale dead link A must not overwrite fresh link B");

        // 3. When link_b itself actually dies, demote_link_if_dead transitions to Down.
        link_b.close_now();
        pool.demote_link_if_dead(&target, &link_b, "link_b died").await;
        assert!(!pool.linked(&target).await);

        drop((link_a, link_b, stdin, pool));
        let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        srv.abort();
    }

    /// Connect an `SshClientHandler` (pinned by `expected_key`, zero `$HOME`
    /// access!) to a mock `russh::server` and install it as the primary
    /// `PooledHandle` in `pool` so tests exercise the REAL public pool methods.
    pub(super) async fn attach_mock_primary(pool: &SshSessionPool, target: &SshTarget, stats: Arc<MockStats>, initial_window: u32) -> (Arc<PooledHandle>, tokio::task::JoinHandle<()>) {
        attach_mock_primary_via(pool, target, stats, initial_window, None).await
    }

    /// A route between a client and its server that goes dead as a network
    /// does ([`Self::die`]): everything passed until then, and nothing after,
    /// either way, with nothing closed.
    #[derive(Default)]
    struct DeadRoute {
        dead: Arc<AtomicBool>,
        task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
        /// The client's keys made again so often (`rekey_time_limit`), where set.
        rekey_every: Option<Duration>,
    }

    impl DeadRoute {
        /// Where to dial for `server`, by this route.
        async fn relay_to(&self, server: std::net::SocketAddr) -> std::net::SocketAddr {
            let up = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let at = up.local_addr().unwrap();
            let dead = self.dead.clone();
            let task = tokio::spawn(async move {
                let Ok((client, _)) = up.accept().await else { return };
                let Ok(far) = tokio::net::TcpStream::connect(server).await else { return };
                let pass = |mut from: tokio::net::tcp::OwnedReadHalf, mut to: tokio::net::tcp::OwnedWriteHalf, dead: Arc<AtomicBool>| async move {
                    let mut buf = vec![0u8; 16 * 1024];
                    while let Ok(n) = from.read(&mut buf).await {
                        if n == 0 || dead.load(Ordering::SeqCst) || to.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                    // (Gone: held open, nothing more passed.)
                    std::future::pending::<()>().await;
                    drop((from, to));
                };
                let ((cr, cw), (fr, fw)) = (client.into_split(), far.into_split());
                tokio::join!(pass(cr, fw, dead.clone()), pass(fr, cw, dead));
            });
            *self.task.lock().unwrap() = Some(task);
            at
        }

        fn die(&self) {
            self.dead.store(true, Ordering::SeqCst);
        }
    }

    impl Drop for DeadRoute {
        fn drop(&mut self) {
            if let Some(task) = self.task.lock().unwrap().take() {
                task.abort();
            }
        }
    }

    /// [`attach_mock_primary`], dialled by `route` where there is one.
    async fn attach_mock_primary_via(
        pool: &SshSessionPool,
        target: &SshTarget,
        stats: Arc<MockStats>,
        initial_window: u32,
        route: Option<&DeadRoute>,
    ) -> (Arc<PooledHandle>, tokio::task::JoinHandle<()>) {
        use russh::server::Server as _;
        let seed = crate::quic::new_token().unwrap();
        let key = russh::keys::PrivateKey::from(russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&seed));
        let pub_openssh = key.public_key().to_openssh().unwrap().split_whitespace().take(2).collect::<Vec<_>>().join(" ");
        let mut cfg = russh::server::Config::default();
        cfg.keys.push(key);
        cfg.window_size = initial_window;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_task = tokio::spawn(async move {
            let mut srv = MockServer { stats };
            let _ = srv.run_on_socket(Arc::new(cfg), &listener).await;
        });
        let mut client_cfg = client::Config::default();
        if let Some(every) = route.and_then(|r| r.rekey_every) {
            client_cfg.limits.rekey_time_limit = every;
        }
        let client_cfg = Arc::new(client_cfg);
        let dial = match route {
            Some(route) => route.relay_to(addr).await,
            None => addr,
        };
        let tcp = tokio::net::TcpStream::connect(dial).await.unwrap();
        let scratch = crate::test_dir::new("rex-mock-ssh-");
        let handler = SshClientHandler {
            host: "127.0.0.1".into(),
            port: addr.port(),
            user: "tester".into(),
            askpass: None,
            known_hosts: Some(scratch.path().join("known_hosts")),
            round_trip: Some(Duration::from_millis(1)),
            came: (std::time::Instant::now(), 0),
            fixed: false,
            agent: pool.agent_cell(target),
            verified: pool.key_cell(target),
            expected_key: Some(pub_openssh.clone()),
        };
        let cut = Arc::new(Cut::default());
        let mut handle = client::connect_stream(client_cfg, Severable { inner: tcp, cut: cut.clone() }, handler).await.unwrap();
        assert!(handle.authenticate_none("tester").await.unwrap().success());
        let tp = pool.target_pool(target);
        let pooled = Arc::new(PooledHandle {
            handle,
            cut,
            runtime: tokio::runtime::Handle::current(),
            pinned: PinnedEndpoint {
                resolved: ResolvedSshConfig {
                    hostname: "127.0.0.1".into(),
                    port: addr.port(),
                    user: "tester".into(),
                    identity_files: Vec::new(),
                    keepalive_secs: 0,
                    keepalive_max: 3,
                    connect_timeout: Duration::from_secs(5),
                    proxy_command: None,
                    jumps: Vec::new(),
                    compression: None,
                },
                peer_addr: Some(addr),
                verified_key: Some(pub_openssh.clone()),
                generation: tp.generation,
                via: None,
            },
            verified: Some(Verified { hostname: "127.0.0.1".into(), port: addr.port(), user: "tester".into(), key: pub_openssh }),
        });
        tp.state.lock().unwrap().primary = Some(pooled.clone());
        (pooled, srv_task)
    }

    /// A network change ends the old network's connections, and with them
    /// every stream still open on one (Astra R2 #6: a terminal's data stream
    /// on a connection whose route had gone was left half open, with no EOF
    /// ever, while control, on a new connection, answered its pings): what
    /// read it is told at once, and reattaches on the new network. Nothing
    /// waits on a clock for it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_network_change_ends_the_streams_on_its_old_connections() {
        let pool = SshSessionPool::default();
        let target = SshTarget::parse("ssh://tester@127.0.0.1:22").unwrap();
        let stats = Arc::new(MockStats::default());
        let (pooled, srv) = attach_mock_primary(&pool, &target, stats.clone(), 65536).await;
        let rt = tokio::runtime::Handle::current();
        // A stream that stays open and says nothing (as a quiet terminal's does).
        let mut ch = GuardedChannel::new(pooled.handle.channel_open_session().await.unwrap(), rt);
        ch.exec_and_confirm("echo", Duration::from_secs(2), "refused").await.unwrap();
        let mut stream = ch.into_exec_stream(ExecKind::Command);
        let mut buf = [0u8; 16];
        assert!(tokio::time::timeout(Duration::from_millis(200), stream.read(&mut buf)).await.is_err(), "open and quiet before the change");
        assert!(pool.on_network_change(&target, 1));
        let ended = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf)).await.expect("the stream on the old network's connection ends at the change");
        assert!(matches!(ended, Ok(0) | Err(_)), "{ended:?}");
        srv.abort();
    }

    #[tokio::test]
    async fn stopping_an_old_app_offer_leaves_the_current_forward_alone() {
        let pool = SshSessionPool::default();
        let target = SshTarget::parse("ssh://tester@127.0.0.1:22").unwrap();
        let (pooled, srv) = attach_mock_primary(&pool, &target, Arc::new(MockStats::default()), 65536).await;
        let peer = pooled.verified.clone().unwrap();
        let relay: AgentRelay = Arc::new(|_| None);
        let first = [1; 16];
        let second = [2; 16];
        tokio::time::timeout(Duration::from_secs(5), async {
            pool.set_app_agent_pinned(&target, relay.clone(), peer.clone(), first);
            let (_, replaced) = pool.forward_agent_watched_opts(&target, None, false).await.unwrap();
            pool.set_app_agent_pinned(&target, relay.clone(), peer, second);
            assert_eq!(replaced.await.unwrap(), AgentForwardEnd::Stopped);
            let (_, mut current) = pool.forward_agent_watched_opts(&target, None, false).await.unwrap();
            assert!(!pool.clear_app_agent(&target, first));
            pool.set_agent(&target, None);
            assert!(pool.has_app_agent(&target, second));
            assert!(matches!(current.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty)));
            assert!(pool.clear_app_agent(&target, second));
            assert_eq!(current.await.unwrap(), AgentForwardEnd::Stopped);
            assert!(!pool.has_agent(&target));

            pool.set_agent(&target, Some(relay));
            let (_, native) = pool.forward_agent_watched_opts(&target, None, false).await.unwrap();
            assert!(!pool.clear_app_agent(&target, second));
            assert!(pool.has_agent(&target));
            pool.set_agent(&target, None);
            assert_eq!(native.await.unwrap(), AgentForwardEnd::Stopped);
        })
        .await
        .expect("the replaced agent keeper failed to stop");
        srv.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forwarded_agent_watches_channel_drop_network_change_probe_revoke_and_unsupported() {
        let pool = Arc::new(SshSessionPool::default());
        let target = SshTarget::parse("ssh://tester@127.0.0.1:22").unwrap();
        let stats = Arc::new(MockStats::default());
        let (_pooled, srv) = attach_mock_primary(&pool, &target, stats.clone(), 65536).await;
        let other = Verified { hostname: "other.example".into(), port: 22, user: "other".into(), key: "ssh-ed25519 AAAA".into() };
        pool.set_agent_pinned(&target, Some(Arc::new(|_| Some(Vec::new()))), Some(other));
        let changed = pool.forward_agent_watched_opts(&target, None, false).await.unwrap_err();
        assert!(matches!(changed, RexError::SshAgentIdentityChanged(ref host) if *host == target.display()), "{changed}");
        assert_eq!(stats.agent_forward_count.load(Ordering::SeqCst), 0);
        pool.set_agent(&target, Some(Arc::new(|_| Some(Vec::new()))));

        // 1. Peer closes AGENT_KEPT channel while SSH session stays alive -> ChannelClosed fires immediately,
        //    and re-forwarding establishes a fresh channel without reconnecting the control link.
        let (path1, rx1) = pool.forward_agent_watched(&target, None).await.unwrap();
        assert_eq!(path1, "/home/tester/.local/state/olo-rex/agent-1.sock");
        stats.drop_next_agent_channel();
        let end1 = tokio::time::timeout(Duration::from_secs(3), rx1).await.expect("watcher must fire on peer channel close").unwrap();
        assert_eq!(end1, AgentForwardEnd::ChannelClosed);

        let (path2, rx2) = pool.forward_agent_watched(&target, None).await.unwrap();
        assert_eq!(path2, "/home/tester/.local/state/olo-rex/agent-2.sock");
        assert_eq!(stats.agent_forward_count.load(Ordering::SeqCst), 2);

        // 2. Replacing an active forward stops the previous watcher with Stopped (never ChannelClosed).
        let (path3, rx3) = pool.forward_agent_watched(&target, None).await.unwrap();
        assert_eq!(path3, "/home/tester/.local/state/olo-rex/agent-3.sock");
        let end2 = tokio::time::timeout(Duration::from_secs(3), rx2).await.unwrap().unwrap();
        assert_eq!(end2, AgentForwardEnd::Stopped);

        // 3. Revoking permission via set_agent(None) stops the watcher with Stopped.
        pool.set_agent(&target, None);
        let end3 = tokio::time::timeout(Duration::from_secs(3), rx3).await.unwrap().unwrap();
        assert_eq!(end3, AgentForwardEnd::Stopped);

        // 4. Server rejecting agent forwarding (exit 42) returns SshAgentUnsupported,
        //    whereas transient setup/signal exit codes (1, 143) remain retryable RexError::Ssh.
        pool.set_agent(&target, Some(Arc::new(|_| Some(Vec::new()))));
        stats.deny_agent_forward.store(true, Ordering::SeqCst);
        stats.agent_exit_status.store(AGENT_UNSUPPORTED_EXIT, Ordering::SeqCst);
        let err = pool.forward_agent_watched(&target, None).await.unwrap_err();
        assert!(err.is_agent_forwarding_unsupported(), "expected SshAgentUnsupported on exit 42, got: {err:?}");
        stats.agent_exit_status.store(1, Ordering::SeqCst);
        let err_setup = pool.forward_agent_watched(&target, None).await.unwrap_err();
        assert!(!err_setup.is_agent_forwarding_unsupported(), "setup exit 1 must be retryable, got: {err_setup:?}");
        stats.agent_exit_status.store(143, Ordering::SeqCst);
        let err_sig = pool.forward_agent_watched(&target, None).await.unwrap_err();
        assert!(!err_sig.is_agent_forwarding_unsupported(), "signal exit 143 must be retryable, got: {err_sig:?}");
        stats.deny_agent_forward.store(false, Ordering::SeqCst);

        // 5. on_network_change signals ChannelClosed immediately so connected QUIC hosts re-forward.
        let (_path4, rx4) = pool.forward_agent_watched(&target, None).await.unwrap();
        assert!(pool.on_network_change(&target, 1));
        let end4 = tokio::time::timeout(Duration::from_secs(3), rx4).await.unwrap().unwrap();
        assert_eq!(end4, AgentForwardEnd::ChannelClosed);
        srv.abort();

        // 6. Dead route while QUIC stays alive: probe_agent_session detects unanswered ping, severs
        //    the dead TCP handle, and emits ChannelClosed within the probe timeout.
        let pool2 = Arc::new(SshSessionPool::default());
        let stats2 = Arc::new(MockStats::default());
        let route = DeadRoute::default();
        let (_pooled2, srv2) = attach_mock_primary_via(&pool2, &target, stats2.clone(), 65536, Some(&route)).await;
        pool2.set_agent(&target, Some(Arc::new(|_| Some(Vec::new()))));
        let (_path5, rx5) = pool2.forward_agent_watched(&target, None).await.unwrap();
        route.die();
        pool2.probe_agent_session(&target, Duration::from_millis(250));
        let end5 = tokio::time::timeout(Duration::from_secs(3), rx5).await.expect("probe must fire ChannelClosed on dead TCP route").unwrap();
        assert_eq!(end5, AgentForwardEnd::ChannelClosed);
        srv2.abort();
    }

    /// Dropping `SshSessionPool` without `close()` or `set_agent(None)` must
    /// break no `Arc` cycle and immediately deliver `AgentForwardEnd::Stopped`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_pool_stops_agent_keeper_with_stopped() {
        let pool = Arc::new(SshSessionPool::default());
        let target = SshTarget::parse("ssh://tester@127.0.0.1:22").unwrap();
        let stats = Arc::new(MockStats::default());
        let (_pooled, srv) = attach_mock_primary(&pool, &target, stats, 65536).await;
        pool.set_agent(&target, Some(Arc::new(|_| Some(Vec::new()))));
        let (_path, rx) = pool.forward_agent_watched(&target, None).await.unwrap();
        drop(pool);
        let end = tokio::time::timeout(Duration::from_secs(3), rx).await.expect("pool drop must stop keeper").unwrap();
        assert_eq!(end, AgentForwardEnd::Stopped);
        srv.abort();
    }

    /// Receiving only `ChannelMsg::Eof` on `AGENT_KEPT` must leave
    /// `ChannelDropGuard` armed to send `CLOSE` so session slots never leak.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn agent_keeper_closes_channel_after_peer_eof_without_leaking() {
        let pool = Arc::new(SshSessionPool::default());
        let target = SshTarget::parse("ssh://tester@127.0.0.1:22").unwrap();
        let stats = Arc::new(MockStats::default());
        stats.agent_eof_only.store(true, Ordering::SeqCst);
        let (pooled, srv) = attach_mock_primary(&pool, &target, stats.clone(), 65536).await;
        pool.set_agent(&target, Some(Arc::new(|_| Some(Vec::new()))));
        let (_path, rx) = pool.forward_agent_watched(&target, None).await.unwrap();
        stats.drop_next_agent_channel();
        let end = tokio::time::timeout(Duration::from_secs(3), rx).await.unwrap().unwrap();
        assert_eq!(end, AgentForwardEnd::ChannelClosed);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let counts = pooled.handle.open_channel_count().await.unwrap();
            if counts == (0, 0) {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "leaked channel after EOF: {counts:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        srv.abort();
    }

    /// `probe_agent_session` uses `priority_sender` (`Handle::probe_alive`) so
    /// a window-blocked upload on the same SSH handle never causes a false cut.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn probe_agent_session_does_not_sever_window_blocked_healthy_connection() {
        let pool = Arc::new(SshSessionPool::default());
        let target = SshTarget::parse("ssh://tester@127.0.0.1:22").unwrap();
        let stats = Arc::new(MockStats::default());
        stats.no_window_refill.store(true, Ordering::SeqCst);
        let (pooled, srv) = attach_mock_primary(&pool, &target, stats.clone(), 16 * 1024).await;
        pool.set_agent(&target, Some(Arc::new(|_| Some(Vec::new()))));
        let (_path, mut rx) = pool.forward_agent_watched(&target, None).await.unwrap();
        // Saturate a sibling data channel's window so `has_any_pending_data()` is true.
        let mut ch = GuardedChannel::new(pooled.handle.channel_open_session().await.unwrap(), tokio::runtime::Handle::current());
        ch.exec_and_confirm("sink_window_fill", Duration::from_secs(2), "refused").await.unwrap();
        let mut upload = ch.into_exec_stream(ExecKind::Command);
        let big = vec![b'x'; 64 * 1024];
        let writer = tokio::spawn(async move {
            let _ = upload.write_all(&big).await;
        });
        // Wait deterministically for the 16 KiB window to saturate (so the
        // SSH driver truly has `has_any_pending_data() == true`).
        let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while stats.received_bytes.load(Ordering::SeqCst) < 16 * 1024 {
            assert!(tokio::time::Instant::now() < wait_deadline, "upload never filled 16 KiB window");
            tokio::select! {
                _ = stats.writer_blocked_notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
        // Directly prove the priority probe is transmitted and answered (`Alive`,
        // NOT `NotTransmitted`) while the data channel window is full.
        assert_eq!(pooled.handle.probe_alive(Duration::from_millis(500)).await, russh::client::PingProbe::Alive);
        pool.probe_agent_session(&target, Duration::from_millis(300));
        // Probe must answer on the priority queue without severing the live session.
        assert!(tokio::time::timeout(Duration::from_millis(500), &mut rx).await.is_err(), "healthy window-blocked SSH session was falsely severed");
        assert!(!pooled.is_closed(), "healthy SSH handle must stay open");
        writer.abort();
        srv.abort();
    }

    /// An already-open agent relay stream observes `set_agent(None)` both
    /// between messages AND while a blocking approval is in flight, discarding
    /// any late reply after revocation; and secondary connections with
    /// `expected_key` populate `handler.verified` so agent requests succeed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn active_agent_relay_stream_observes_revocation() {
        let pool = SshSessionPool::default();
        let target = SshTarget::parse("ssh://tester@127.0.0.1:22").unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
        let release_rx = Arc::new(std::sync::Mutex::new(Some(release_rx)));
        let c = calls.clone();
        pool.set_agent(
            &target,
            Some(Arc::new(move |_| {
                let n = c.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 2 {
                    if let Some(tx) = entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release_rx.lock().unwrap().take() {
                        let _ = rx.recv();
                    }
                }
                Some(vec![12, 0, 0, 0, 0])
            })),
        );
        let cell = pool.agent_cell(&target);
        let relay_gen = cell.lock().unwrap().generation;
        let (mut client, server) = tokio::io::duplex(4096);
        let task = tokio::spawn(relay_agent(server, cell, relay_gen, KeyCell::default()));
        // 1. Before revocation: request succeeds.
        client.write_all(&1u32.to_be_bytes()).await.unwrap();
        client.write_all(&[11]).await.unwrap();
        client.flush().await.unwrap();
        let mut len = [0u8; 4];
        client.read_exact(&mut len).await.unwrap();
        let n = u32::from_be_bytes(len) as usize;
        let mut resp = vec![0u8; n];
        client.read_exact(&mut resp).await.unwrap();
        assert_eq!(resp, vec![12, 0, 0, 0, 0]);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // 2. Revoke WHILE request #2 is blocked inside approval: the late
        //    reply MUST be discarded and the stream closed without writing it.
        client.write_all(&1u32.to_be_bytes()).await.unwrap();
        client.write_all(&[11]).await.unwrap();
        client.flush().await.unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).expect("relay #2 entered");
        pool.set_agent(&target, None);
        let _ = release_tx.send(());
        assert!(client.read_exact(&mut len).await.is_err(), "late reply after in-flight revocation must not be delivered");
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;

        // 3. Secondary connection's `check_server_key` with `expected_key` MUST
        //    populate `handler.verified` so `server_channel_open_agent_forward`
        //    matches `slot.expected` instead of rejecting every agent request.
        let pool2 = SshSessionPool::default();
        let stats2 = Arc::new(MockStats::default());
        let (pooled2, srv2) = attach_mock_primary(&pool2, &target, stats2, 65536).await;
        assert_eq!(pool2.verified(&target), pooled2.verified, "expected_key handshake must populate handler.verified");
        srv2.abort();
    }

    /// A network change ends a connection whose route has gone while its
    /// driver waits on a key exchange it can't finish (begun once the route
    /// had gone, the peer's answer gone with it, nothing closed): ended from
    /// here, its transport cut, its stream told at once (Astra, round 1: the
    /// disconnect asked of its driver waited in a queue the driver doesn't
    /// read during a key exchange, or while data waits for window, and the
    /// stream on the gone route waited with it).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_network_change_ends_a_connection_its_driver_cant_take_a_word_for() {
        let pool = SshSessionPool::default();
        let target = SshTarget::parse("ssh://tester@127.0.0.1:22").unwrap();
        let stats = Arc::new(MockStats::default());
        let mut route = DeadRoute::default();
        route.rekey_every = Some(Duration::from_millis(150));
        let (pooled, srv) = attach_mock_primary_via(&pool, &target, stats.clone(), 65536, Some(&route)).await;
        let rt = tokio::runtime::Handle::current();
        let mut ch = GuardedChannel::new(pooled.handle.channel_open_session().await.unwrap(), rt);
        ch.exec_and_confirm("echo", Duration::from_secs(2), "refused").await.unwrap();
        let mut stream = ch.into_exec_stream(ExecKind::Command);
        route.die();
        // (Its next key exchange begun, on a route that answers nothing.)
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(pool.on_network_change(&target, 1));
        let ended = tokio::time::timeout(Duration::from_secs(3), async {
            let mut buf = [0u8; 4096];
            loop {
                match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        })
        .await;
        assert!(ended.is_ok(), "the stream on the old route ends at the change, whatever its driver waits on");
        srv.abort();
    }

    /// Findings 2, 3, 5: verify every line of the final Command/Screen ending rule:
    /// - data + exit 0 + disconnect before EOF -> UnexpectedEof (never clean!)
    /// - data + exit 0 + bare CLOSE without EOF -> UnexpectedEof (never clean!)
    /// - data + EOF + CLOSE with NO exit status (`agent request` refusal) -> clean Ok with full reply!
    /// - data + EOF + exit 3 -> waits past EOF and returns Err with status 3 + stderr
    /// - data + EOF + disconnect before status/CLOSE -> UnexpectedEof
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn final_ending_rule_all_packet_orders() {
        let rt = tokio::runtime::Handle::current();

        // 1. Finding 2: Data + ExitStatus(0) + transport disconnect BEFORE EOF -> UnexpectedEof!
        {
            let stats = Arc::new(MockStats::default());
            let (handle, srv) = start_mock_ssh(stats, 65536).await;
            let mut ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
            ch.exec_and_confirm("data_exit0_disconnect_before_eof", Duration::from_secs(2), "refused").await.unwrap();
            let mut s = ch.into_exec_stream(ExecKind::Command);
            let mut out = Vec::new();
            let err = s.read_to_end(&mut out).await.expect_err("exit 0 + disconnect before EOF MUST NOT certify prefix");
            assert_eq!(out, b"truncated-prefix");
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "got: {err:?}");
            srv.abort();
        }

        // 2. Rule 3: Data + ExitStatus(0) + bare CLOSE without EOF -> UnexpectedEof!
        {
            let stats = Arc::new(MockStats::default());
            let (handle, srv) = start_mock_ssh(stats, 65536).await;
            let mut ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
            ch.exec_and_confirm("data_exit0_bare_close_no_eof", Duration::from_secs(2), "refused").await.unwrap();
            let mut s = ch.into_exec_stream(ExecKind::Command);
            let mut out = Vec::new();
            let err = s.read_to_end(&mut out).await.expect_err("exit 0 + bare CLOSE without EOF MUST fail");
            assert_eq!(out, b"prefix-no-eof");
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "got: {err:?}");
            srv.abort();
        }

        // 3. Findings 3 & 5: Data + EOF + CLOSE with NO ExitStatus (`agent request` refusal shape) -> clean Ok!
        {
            let stats = Arc::new(MockStats::default());
            let (handle, srv) = start_mock_ssh(stats, 65536).await;
            let mut ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
            ch.exec_and_confirm("data_eof_close_no_status", Duration::from_secs(2), "refused").await.unwrap();
            let mut s = ch.into_exec_stream(ExecKind::Command);
            let mut reply = String::new();
            s.read_to_string(&mut reply).await.expect("EOF + CLOSE without optional exit status MUST succeed");
            assert_eq!(reply, "{\"ok\":false,\"error\":\"refused by policy\"}\n");
            srv.abort();
        }

        // 4. Rules 1 & 4: Data + EOF + ExitStatus(3) + CLOSE -> waits past EOF and reports status 3 + stderr!
        {
            let stats = Arc::new(MockStats::default());
            let (handle, srv) = start_mock_ssh(stats, 65536).await;
            let mut ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
            ch.exec_and_confirm("data_eof_exit3", Duration::from_secs(2), "refused").await.unwrap();
            let mut s = ch.into_exec_stream(ExecKind::Command);
            let mut out = Vec::new();
            let err = s.read_to_end(&mut out).await.expect_err("exit 3 after EOF must fail").to_string();
            assert_eq!(out, b"partial-body");
            assert!(err.contains('3') && err.contains("failed late"), "got: {err}");
            srv.abort();
        }

        // 5. Rule 4: Data + EOF + transport lost before status or CLOSE -> UnexpectedEof!
        {
            let stats = Arc::new(MockStats::default());
            let (handle, srv) = start_mock_ssh(stats, 65536).await;
            let mut ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt);
            ch.exec_and_confirm("data_eof_disconnect_no_status", Duration::from_secs(2), "refused").await.unwrap();
            let mut s = ch.into_exec_stream(ExecKind::Command);
            let mut out = Vec::new();
            let err = s.read_to_end(&mut out).await.expect_err("disconnect after EOF without status or CLOSE must fail");
            assert_eq!(out, b"partial-eof");
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "got: {err:?}");
            srv.abort();
        }
    }

    /// Finding 4 & Test Finding 2: peer CLOSE wakes a zero-credit blocked writer
    /// AND fails subsequent writes with leftover credit when NOBODY is reading,
    /// and ALSO wakes a `Dial` writer after its reader finished on peer EOF!
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn final_f4_writer_fails_on_peer_close_without_reader_and_after_dial_eof() {
        let rt = tokio::runtime::Handle::current();

        // 1a. Writer alone (NO reader!) deterministically parked in TRUE zero-credit wait
        //     (`initial_window == 0`, verified still pending at 60 ms), then server sends
        //     CHANNEL_CLOSE at 120 ms -> writer wakes and fails with BrokenPipe within 1 s!
        {
            let stats = Arc::new(MockStats::default());
            let (handle, srv) = start_mock_ssh(stats, 0).await;
            let mut ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
            ch.exec_and_confirm("close_after_zero_credit_wait", Duration::from_secs(2), "refused").await.unwrap();
            let stream = ch.into_exec_stream(ExecKind::Command);
            let (_unread, mut w) = tokio::io::split(stream);
            let mut write_task = tokio::spawn(async move { w.write_all(b"blocked-on-zero-credit").await });
            tokio::time::sleep(Duration::from_millis(60)).await;
            assert!(!write_task.is_finished(), "writer must genuinely be blocked in zero-credit wait before peer CLOSE");
            let err = tokio::time::timeout(Duration::from_secs(1), &mut write_task)
                .await
                .expect("zero-credit blocked writer with no reader must fail within 1s on peer CLOSE")
                .unwrap()
                .expect_err("write must error");
            assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "got: {err:?}");
            srv.abort();
        }

        // 1b. Write-before-read upload flooding > 256 KiB (> 100 WINDOW_ADJUST on a 4 KiB
        //     window) with NOBODY reading: peer CLOSE must NOT deadlock behind full
        //     WindowAdjusted queue and must fail writer within 1 s with BrokenPipe!
        {
            let stats = Arc::new(MockStats::default());
            let (handle, srv) = start_mock_ssh(stats.clone(), 4096).await;
            let mut ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
            ch.exec_and_confirm("close_on_window_fill", Duration::from_secs(2), "refused").await.unwrap();
            let stream = ch.into_exec_stream(ExecKind::Command);
            let (_unread, mut w) = tokio::io::split(stream);
            let payload = vec![b'U'; 16 * 1024];
            let err = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    w.write_all(&payload).await?;
                }
                #[allow(unreachable_code)]
                Ok::<(), io::Error>(())
            })
            .await
            .expect("upload with >100 WindowAdjusted and no reader must fail within 1s on peer CLOSE")
            .expect_err("write must error");
            assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "got: {err:?}");
            assert!(stats.received_bytes.load(Ordering::SeqCst) >= 256 * 1024);
            srv.abort();
        }

        // 2. Writer alone with UNUSED credit: peer sends CHANNEL_CLOSE -> next write
        //    immediately returns BrokenPipe (does not silently accept and discard).
        {
            let stats = Arc::new(MockStats::default());
            let (handle, srv) = start_mock_ssh(stats, 65536).await;
            let mut ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
            ch.exec_and_confirm("close_immediately_with_credit", Duration::from_secs(2), "refused").await.unwrap();
            let stream = ch.into_exec_stream(ExecKind::Command);
            let (_unread, mut w) = tokio::io::split(stream);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while handle.open_channel_count().await.unwrap() != (0, 0) && std::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(handle.open_channel_count().await.unwrap(), (0, 0));
            let err = w.write(b"must-not-be-silently-dropped").await.expect_err("write after peer CLOSE must fail even with leftover credit");
            assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
            srv.abort();
        }

        // 3. Dial writer AFTER reader finished on peer EOF (dropping ChannelReadHalf):
        //    peer EOF alone stays writable, then peer CLOSE fails writer within 1 s!
        {
            let stats = Arc::new(MockStats::default());
            stats.no_window_refill.store(true, Ordering::SeqCst);
            let (handle, srv) = start_mock_ssh(stats.clone(), 4096).await;
            let mut ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt);
            ch.exec_and_confirm("dial_half_close_then_peer_close_on_fill", Duration::from_secs(2), "refused").await.unwrap();
            let mut dial = ch.into_exec_stream(ExecKind::Dial);
            let mut banner = Vec::new();
            dial.read_to_end(&mut banner).await.unwrap();
            assert_eq!(banner, b"hi");
            // Reader has finished and dropped ChannelReadHalf; peer EOF alone must stay writable!
            dial.write_all(b"still-writable").await.unwrap();
            let payload = vec![b'D'; 16 * 1024];
            let err = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    dial.write_all(&payload).await?;
                }
                #[allow(unreachable_code)]
                Ok::<(), io::Error>(())
            })
            .await
            .expect("dial writer after reader EOF must fail within 1s on peer CLOSE")
            .expect_err("write must error");
            assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "got: {err:?}");
            assert!(stats.received_bytes.load(Ordering::SeqCst) >= 4096);
            srv.abort();
        }
    }

    /// Cancel after the server's confirmation has reached the client, before
    /// the caller takes the channel. The driver and server run on this same
    /// thread, so neither can answer during the first poll.
    #[tokio::test(flavor = "current_thread")]
    async fn a_confirmed_unclaimed_open_releases_the_only_ssh_slot() {
        use std::task::{Context, Wake, Waker};

        struct Confirmation(tokio::sync::Notify);
        impl Wake for Confirmation {
            fn wake(self: Arc<Self>) {
                self.0.notify_one();
            }
        }

        let stats = Arc::new(MockStats::default());
        stats.max_sessions.store(1, Ordering::SeqCst);
        let (handle, srv) = start_mock_ssh(stats.clone(), 65536).await;
        let ready = Arc::new(Confirmation(tokio::sync::Notify::new()));
        let waker = Waker::from(ready.clone());
        let mut open = Box::pin(handle.channel_open_session());
        assert!(open.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
        tokio::time::timeout(Duration::from_secs(5), ready.0.notified()).await.expect("the client never received the open confirmation");
        assert_eq!(stats.active_sessions.load(Ordering::SeqCst), 1);
        drop(open);
        tokio::time::timeout(Duration::from_secs(5), async {
            while stats.close_count.load(Ordering::SeqCst) == 0 || handle.open_channel_count().await.unwrap() != (0, 0) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(stats.close_count.load(Ordering::SeqCst), 1);
            let next = handle.channel_open_session().await.expect("the next open must have the slot");
            drop(GuardedChannel::new(next, tokio::runtime::Handle::current()));
        })
        .await
        .expect("the unclaimed channel did not release its slot");
        srv.abort();
    }

    /// Findings 9 (dup reply), 10 (no detached OPEN task, bounded EXEC ack,
    /// early data preserved), 11 (refused bootstrap / exit before close),
    /// 15a (plain-thread `into_stream` drop),
    /// 15b (peer CLOSE with pending outbound data does not wedge sibling;
    /// closing-ID wraparound reservation), Test Finding 3 (public `exec_pty`
    /// & `open_channel_count` error), and `Ran.stderr` + `exec_bounded` early close.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn final_f9_f10_f11_f15_public_pty_and_bounded_stderr() {
        let rt = tokio::runtime::Handle::current();

        // 1. Test Finding 3: REAL public `pool.exec_pty` refused vs accepted!
        {
            let pool = SshSessionPool::default();
            let target = SshTarget::parse("ssh://tester@127.0.0.1:2201").unwrap();
            let stats = Arc::new(MockStats::default());
            stats.deny_pty.store(true, Ordering::SeqCst);
            let (_pooled, srv) = attach_mock_primary(&pool, &target, stats.clone(), 65536).await;

            let err = pool.exec_pty(&target, None, 80, 24, "pty_ok").await.err().expect("refused PTY must error").to_string();
            assert!(err.contains("pty"), "got: {err}");
            assert!(!stats.exec_called.load(Ordering::SeqCst), "public exec_pty MUST NOT send EXEC when PTY is refused");
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while pool.open_channel_count(&target).await.unwrap() != (0, 0) && std::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(pool.open_channel_count(&target).await.unwrap(), (0, 0));

            stats.deny_pty.store(false, Ordering::SeqCst);
            let mut s = pool.exec_pty(&target, None, 80, 24, "pty_ok").await.expect("accepted PTY must succeed");
            let mut out = String::new();
            s.read_to_string(&mut out).await.unwrap();
            assert_eq!(out, "pty-ready\n");

            // Test Finding 3: `open_channel_count` returns Err on a dead handle (never false `(0, 0)`).
            _pooled.handle.disconnect(russh::Disconnect::ByApplication, "", "en").await.unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            let mut saw_err = false;
            while std::time::Instant::now() < deadline {
                if pool.open_channel_count(&target).await.is_err() {
                    saw_err = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(saw_err, "open_channel_count must propagate error from a disconnected handle");
            srv.abort();
        }

        // 2. Extra request: `Ran.stderr` separates identical stdout/stderr lines
        //    and `exec_bounded` closes the channel immediately on truncation!
        {
            let pool = SshSessionPool::default();
            let target = SshTarget::parse("ssh://tester@127.0.0.1:2202").unwrap();
            let stats = Arc::new(MockStats::default());
            let (_pooled, srv) = attach_mock_primary(&pool, &target, stats.clone(), 65536).await;

            let ran = pool.exec_bounded(&target, None, "stdout_and_stderr_identical", 4096, 1024, &mut |_| {}).await.unwrap();
            assert!(!ran.truncated);
            assert_eq!(ran.status, Some(0));
            assert_eq!(ran.stdout, "dup\nonly-out\n");
            assert_eq!(ran.stderr, "dup\nonly-err\n");

            let t0 = std::time::Instant::now();
            let trunc = pool.exec_bounded(&target, None, "flood_bounded", 64, 64, &mut |_| {}).await.unwrap();
            assert!(trunc.truncated, "bounded flood must mark truncated");
            assert!(t0.elapsed() < Duration::from_secs(1), "exec_bounded must close channel immediately on bound hit, took {:?}", t0.elapsed());
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while pool.open_channel_count(&target).await.unwrap() != (0, 0) && std::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(pool.open_channel_count(&target).await.unwrap(), (0, 0));
            srv.abort();
        }

        // 3. Finding 10: timed-out OPEN leaves ZERO detached task holding `PooledHandle`,
        //    unanswered EXEC times out, and early data before CHANNEL_SUCCESS is preserved!
        {
            let pool = SshSessionPool::default();
            let target = SshTarget::parse("ssh://tester@127.0.0.1:2203").unwrap();
            let stats = Arc::new(MockStats::default());
            let (pooled, srv) = attach_mock_primary(&pool, &target, stats.clone(), 65536).await;
            let tp = pool.target_pool(&target);

            // 3a. Server never confirms OPEN -> timeout leaves Arc strong count unchanged (zero detached task!).
            stats.never_confirm.store(true, Ordering::SeqCst);
            let before_refs = Arc::strong_count(&pooled);
            let res = SshSessionPool::open_session_guarded(&tp, &pooled, Duration::from_millis(80)).await;
            assert!(matches!(res, Err(SessionOpenErr::Timeout)));
            assert_eq!(Arc::strong_count(&pooled), before_refs, "timed-out OPEN must leave zero detached tasks holding PooledHandle");

            // 3b. Server confirms OPEN, never replies to EXEC -> `exec_and_confirm` times out and drops cleanly.
            stats.never_confirm.store(false, Ordering::SeqCst);
            let mut ch = SshSessionPool::open_session_guarded(&tp, &pooled, Duration::from_secs(2)).await.ok().unwrap();
            let err = ch.exec_and_confirm("hang_exec", Duration::from_millis(120), "refused").await.unwrap_err();
            assert!(matches!(err, RexError::Timeout), "unanswered EXEC must time out, got: {err:?}");
            drop(ch);

            // 3c. Early DATA arriving before CHANNEL_SUCCESS is preserved verbatim!
            let mut s = pool.exec_io(&target, None, "early_data_before_success").await.unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).await.unwrap();
            assert_eq!(out, "early-after");
            srv.abort();
        }

        // 4. Finding 11 & Finding 9 (no duplicate Reply::ChannelOpenFailure):
        //    1-slot server refuses exec / sends ExitStatus without Close -> guard stays
        //    armed, frees the sole slot, and repeated ChannelOpenFailure leaves 0 queued replies!
        {
            let stats = Arc::new(MockStats::default());
            stats.max_sessions.store(1, Ordering::SeqCst);
            let (handle, srv) = start_mock_ssh(stats.clone(), 65536).await;

            // 4a. Refused exec (`Failure`) leaves close guard armed -> slot freed.
            let mut ch = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
            assert!(ch.exec_and_confirm("refuse_exec_leave_open", Duration::from_secs(2), "refused").await.is_err());
            drop(ch);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while handle.open_channel_count().await.unwrap() != (0, 0) && std::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(handle.open_channel_count().await.unwrap(), (0, 0));

            // 4b. ExitStatus(127) without Close in `read_announce_line` leaves guard armed -> slot freed!
            let mut ch2 = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
            ch2.exec_and_confirm("exit_status_no_close", Duration::from_secs(2), "refused").await.unwrap();
            assert!(read_announce_line(&mut ch2).await.is_err());
            drop(ch2);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while handle.open_channel_count().await.unwrap() != (0, 0) && std::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(handle.open_channel_count().await.unwrap(), (0, 0));

            // 4c. Finding 9: 10 refused opens leave 0 unread Reply::ChannelOpenFailure on Handle::receiver!
            let _held = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
            for _ in 0..10 {
                assert!(matches!(handle.channel_open_session().await, Err(russh::Error::ChannelOpenFailure(_))));
            }
            assert_eq!(handle.pending_reply_count_for_test(), 0, "CHANNEL_OPEN_FAILURE must not leak unread replies");
            drop(_held);
            srv.abort();
        }

        // A stream dropped on a plain OS thread must still close its channel.
        {
            let stats = Arc::new(MockStats::default());
            stats.max_sessions.store(1, Ordering::SeqCst);
            let (handle, srv) = start_mock_ssh(stats.clone(), 65536).await;

            let ch = handle.channel_open_session().await.unwrap();
            let stream = ch.into_stream();
            std::thread::spawn(move || drop(stream)).join().expect("plain-thread into_stream drop must not panic");
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while (stats.close_count.load(Ordering::SeqCst) < 1 || handle.open_channel_count().await.unwrap() != (0, 0)) && std::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(handle.open_channel_count().await.unwrap(), (0, 0));
            assert_eq!(stats.close_count.load(Ordering::SeqCst), 1);
            srv.abort();
        }

        // 6. Finding 15b: peer CLOSE on a 0-window channel with genuine `pending_data`
        //    MUST discard pending data and NEVER freeze sibling channels; `rekey_soon`
        //    prunes closed channels; and near-wraparound allocation skips closing IDs!
        {
            let stats = Arc::new(MockStats::default());
            let (handle, srv) = start_mock_ssh(stats.clone(), 0).await;

            // Open channel A with 0 peer window, enqueue raw data directly into
            // `enc.channels[A].pending_data` (making `has_any_pending_data() == true`),
            // and let server send CHANNEL_CLOSE without any WINDOW_ADJUST!
            let mut ch_a = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
            ch_a.exec_and_confirm("close_after_zero_credit_wait", Duration::from_secs(2), "refused").await.unwrap();
            let id_a = ch_a.write_half().id();
            handle.send_raw_channel_data_for_test(id_a, bytes::Bytes::from_static(b"stuck-in-pending-data")).await.unwrap();
            // Open sibling channel B (control traffic) while channel A has pending_data.
            let ch_b = GuardedChannel::new(handle.channel_open_session().await.unwrap(), rt.clone());
            // Wait for server's CHANNEL_CLOSE on A -> `close_on_peer_close` discards pending_data and purges A.
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while handle.open_channel_count().await.unwrap() != (1, 1) && std::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(handle.open_channel_count().await.unwrap(), (1, 1), "peer CLOSE must discard pending_data and remove channel A");
            drop(ch_a);

            // Trigger a rekey and open a new channel C right after to confirm the
            // connection is NOT gated by A's discarded `pending_data` and rekey
            // leaves `(1, 1)` (just ch_b) with zero leaked entries!
            handle.rekey_soon().await.unwrap();
            let mut ch_c =
                tokio::time::timeout(Duration::from_secs(2), handle.channel_open_session()).await.expect("sibling channel open must not be wedged by closed channel's pending_data").unwrap();
            ch_c.exec(true, "pty_ok").await.unwrap();
            let mut saw_pty = false;
            while let Some(msg) = ch_c.wait().await {
                if let russh::ChannelMsg::Data { data } = msg
                    && data.as_ref() == b"pty-ready\n"
                {
                    saw_pty = true;
                }
            }
            assert!(saw_pty, "post-rekey sibling channel must complete cleanly");
            drop(ch_b);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while handle.open_channel_count().await.unwrap() != (0, 0) && std::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(handle.open_channel_count().await.unwrap(), (0, 0));

            // Near-wraparound check: allocate u32::MAX, close it, wrap around, verify next open succeeds cleanly.
            handle.set_last_channel_id_for_test(u32::MAX - 1).await.unwrap();
            let c1 = handle.channel_open_session().await.unwrap();
            assert_eq!(c1.id().to_string(), u32::MAX.to_string());
            c1.close().await.unwrap();
            let c2 = handle.channel_open_session().await.unwrap();
            assert_ne!(c2.id(), c1.id(), "allocator wraps cleanly past u32::MAX");
            c2.close().await.unwrap();
            srv.abort();
        }
    }

    /// A link the pool lets go of, on a network change or as its host is
    /// let go of, ends its open QUIC streams, not only the pool's word for
    /// it (Astra's 7 and Neon's 13, round 1: a terminal read on a stream of
    /// the old route, with no end, while its new control connection worked).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_let_go_of_ends_its_open_streams() {
        use tokio::io::AsyncReadExt as _;
        let stats = Arc::new(MockStats::default());
        let (ssh_h, srv) = start_mock_ssh(stats.clone(), 65536).await;
        let rt = tokio::runtime::Handle::current();
        let (cert_der, key_der, print) = crate::quic::make_test_quic_cert();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![rustls::pki_types::CertificateDer::from(cert_der)], rustls::pki_types::PrivateKeyDer::Pkcs8(key_der.into()))
            .unwrap();
        tls.alpn_protocols = vec![olo_rex_link::quic_wire::ALPN.to_vec()];
        let scfg = quinn::ServerConfig::with_crypto(Arc::new(quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap()));
        let qsrv = quinn::Endpoint::server(scfg, (std::net::Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let qaddr = qsrv.local_addr().unwrap();
        // (A helper that takes every connection and stream and answers nothing.)
        let qtask = tokio::spawn(async move {
            let mut kept = Vec::new();
            while let Some(inc) = qsrv.accept().await {
                if let Ok(c) = inc.await {
                    kept.push(c);
                }
            }
        });
        let pool = SshSessionPool::default();
        let target = SshTarget::parse("ssh://tester@127.0.0.1:2214").unwrap();
        let token = crate::quic::new_token().unwrap();
        let mut wrong = Vec::new();
        for how in ["a network change", "its host let go of", "its session dropped"] {
            let link = Arc::new(crate::quic::QuicLink::connect(qaddr, &print, token).await.unwrap());
            let keeper = GuardedChannel::new(ssh_h.channel_open_session().await.unwrap(), rt.clone());
            let tgen = pool.target_pool(&target).generation;
            pool.links.lock().unwrap().insert(target.clone(), Link::Up { link: link.clone(), keeper, helper_id: "h1".into(), target_gen: tgen, screens_supported: Arc::new(AtomicBool::new(true)) });
            let mut stream = link.open(false).await.unwrap();
            match how {
                "a network change" => assert!(pool.on_network_change(&target, 1)),
                "its host let go of" => pool.close(&target).await,
                _ => pool.invalidate(&target).await,
            }
            let mut buf = [0u8; 16];
            if tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf)).await.is_err() {
                wrong.push(format!("{how}: its open stream never ended"));
            }
            if link.alive() {
                wrong.push(format!("{how}: its link still up"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        qtask.abort();
        srv.abort();
    }

    /// A network's change lets go of what was had before it alone: a later
    /// change's new pool, link and agent channel, made while it waited
    /// between its number and its eviction, stay; and so does a link begun
    /// between its eviction of the pool and of the link (Astra, round 2:
    /// both went, by the host's name). Interleaved by holding the pool's own
    /// locks where the change waits on them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_network_change_lets_go_only_of_what_was_had_before_it() {
        let pool = Arc::new(SshSessionPool::default());
        let target = SshTarget::parse("ssh://tester@127.0.0.1:2213").unwrap();
        let starting = |pool: &SshSessionPool, target_gen: u64| {
            let (done, _) = tokio::sync::watch::channel(false);
            let j = tokio::spawn(std::future::pending::<()>());
            Link::Starting { generation: pool.alloc_gen(), target_gen, helper_id: "h1".into(), abort: j.abort_handle(), done }
        };
        let link_gen = |pool: &SshSessionPool| match pool.links.lock().unwrap().get(&target) {
            Some(Link::Up { target_gen, .. } | Link::Starting { target_gen, .. }) => Some(*target_gen),
            _ => None,
        };
        let wait_for = |what: &str, done: &dyn Fn() -> bool| {
            let until = std::time::Instant::now() + Duration::from_secs(5);
            while !done() {
                assert!(std::time::Instant::now() < until, "never: {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let mut wrong = Vec::new();

        // 1. A change that waits on the pools once its number is set; a later
        // change, and the new connection's pool, link and channel, meanwhile.
        let old = pool.target_pool(&target);
        pool.links.lock().unwrap().insert(target.clone(), starting(&pool, old.generation));
        let (old_stop_tx, _old_stop_rx) = tokio::sync::oneshot::channel();
        pool.agent_channels.lock().unwrap().insert(target.clone(), KeptAgent { id: 1, network: 0, target_gen: 0, pooled: None, stop_tx: Some(old_stop_tx) });
        let (new_stop_tx, mut new_stop_rx) = tokio::sync::oneshot::channel();
        let new = {
            let mut targets = pool.targets.lock().unwrap();
            let (p, t) = (pool.clone(), target.clone());
            let waited = std::thread::spawn(move || p.on_network_change(&t, 1));
            wait_for("the first change's number", &|| pool.network_of(&target) == 1);
            // (The later change, done by hand where the first waits.)
            targets.remove(&target);
            *pool.networks.lock().unwrap().entry(target.clone()).or_insert(0) = 2;
            pool.agent_channels.lock().unwrap().insert(target.clone(), KeptAgent { id: 2, network: 2, target_gen: 0, pooled: None, stop_tx: Some(new_stop_tx) });
            let new = Arc::new(TargetPool::new(pool.alloc_gen()));
            targets.insert(target.clone(), new.clone());
            pool.links.lock().unwrap().insert(target.clone(), starting(&pool, new.generation));
            drop(targets);
            assert!(waited.join().unwrap(), "the first change, its number set");
            new
        };
        if !pool.targets.lock().unwrap().get(&target).is_some_and(|tp| Arc::ptr_eq(tp, &new)) || new.is_closed() {
            wrong.push("the later change's pool went with the change before it".to_owned());
        }
        if link_gen(&pool) != Some(new.generation) {
            wrong.push(format!("the later change's link went with the change before it: {:?}", link_gen(&pool)));
        }
        if pool.agent_channels.lock().unwrap().get(&target).map(|k| k.network) != Some(2) || new_stop_rx.try_recv().is_ok() {
            wrong.push("the agent's channel had on the later network went with the change before it".to_owned());
        }

        // 2. A link begun between the change's eviction of the pool and of the link.
        let newer = {
            let mut links = pool.links.lock().unwrap();
            let (p, t) = (pool.clone(), target.clone());
            let waited = std::thread::spawn(move || p.on_network_change(&t, 3));
            wait_for("the pool's eviction", &|| pool.targets.lock().unwrap().get(&target).is_none());
            let newer = pool.target_pool(&target);
            links.insert(target.clone(), starting(&pool, newer.generation));
            drop(links);
            assert!(waited.join().unwrap(), "the change");
            newer
        };
        if !new.is_closed() {
            wrong.push("the pool had before the change wasn't let go of".to_owned());
        }
        if link_gen(&pool) != Some(newer.generation) {
            wrong.push(format!("a link begun during the change went with it: {:?}", link_gen(&pool)));
        }
        if pool.agent_channels.lock().unwrap().contains_key(&target) || new_stop_rx.try_recv() != Ok(AgentForwardEnd::ChannelClosed) {
            wrong.push("the agent's channel had before the change was kept".to_owned());
        }
        // (And what is had before a change is let go of by the next.)
        assert!(pool.on_network_change(&target, 4));
        if link_gen(&pool).is_some() || !newer.is_closed() {
            wrong.push("what was had before the next change was kept".to_owned());
        }

        // A forward can see the new network number before the old
        // pool is removed. Its channel still belongs to that pool.
        let old = pool.target_pool(&target);
        let (stop_tx, mut stopped) = tokio::sync::oneshot::channel();
        {
            let targets = pool.targets.lock().unwrap();
            let (p, t) = (pool.clone(), target.clone());
            let change = std::thread::spawn(move || p.on_network_change(&t, 5));
            wait_for("the new network number", &|| pool.network_of(&target) == 5);
            let kept = KeptAgent { id: 3, network: pool.network_of(&target), target_gen: old.generation, pooled: None, stop_tx: Some(stop_tx) };
            pool.agent_channels.lock().unwrap().insert(target.clone(), kept);
            drop(targets);
            assert!(change.join().unwrap());
        }
        if stopped.try_recv() != Ok(AgentForwardEnd::ChannelClosed) {
            wrong.push("a forwarded channel stayed on the retired pool".into());
        }

        // A refusal on the replacement pool must keep its retry delay.
        // A later change of network should allow an immediate retry.
        {
            let before = pool.target_pool(&target);
            let mut links = pool.links.lock().unwrap();
            let (p, t) = (pool.clone(), target.clone());
            let change = std::thread::spawn(move || p.on_network_change(&t, 6));
            wait_for("the old pool to close", &|| before.is_closed());
            let current = pool.target_pool(&target);
            pool.made(&mut links, &target, "h1", current.generation, Err("UDP unavailable".into()));
            drop(links);
            assert!(change.join().unwrap());
        }
        if !matches!(pool.links.lock().unwrap().get(&target), Some(Link::Down { .. })) {
            wrong.push("the new network lost its QUIC retry delay".into());
        }
        assert!(pool.on_network_change(&target, 7));
        assert!(!pool.links.lock().unwrap().contains_key(&target));
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A lookup of a host's link that read its helper and pool before a
    /// change, and finds the newer link the change's own lookup made, looks
    /// again and takes that link: it never closes it as stale (Astra, round
    /// 3: every stream on the new link ended). Interleaved by holding the
    /// pool's links where the lookup waits on them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lookup_that_read_before_a_change_never_closes_the_newer_link() {
        let stats = Arc::new(MockStats::default());
        let (ssh_h, srv) = start_mock_ssh(stats.clone(), 65536).await;
        let rt = tokio::runtime::Handle::current();
        let (cert_der, key_der, print) = crate::quic::make_test_quic_cert();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![rustls::pki_types::CertificateDer::from(cert_der)], rustls::pki_types::PrivateKeyDer::Pkcs8(key_der.into()))
            .unwrap();
        tls.alpn_protocols = vec![olo_rex_link::quic_wire::ALPN.to_vec()];
        let scfg = quinn::ServerConfig::with_crypto(Arc::new(quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap()));
        let qsrv = quinn::Endpoint::server(scfg, (std::net::Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let qaddr = qsrv.local_addr().unwrap();
        let qtask = tokio::spawn(async move {
            let mut _conns = Vec::new();
            while let Some(inc) = qsrv.accept().await {
                if let Ok(c) = inc.await {
                    _conns.push(c);
                }
            }
        });
        if std::env::var("OLO_REX_QUIC").as_deref() == Ok("no") {
            return;
        }
        let pool = Arc::new(SshSessionPool::default());
        let target = SshTarget::parse("ssh://tester@127.0.0.1:1").unwrap();
        pool.set_helper(Some("h1"));
        let newer = Arc::new(crate::quic::QuicLink::connect(qaddr, &print, crate::quic::new_token().unwrap()).await.unwrap());
        let keeper = GuardedChannel::new(ssh_h.channel_open_session().await.unwrap(), rt.clone());
        let lookup = {
            let mut links = pool.links.lock().unwrap();
            let (p, t) = (pool.clone(), target.clone());
            let lookup = tokio::spawn(async move { p.link_entry(&t, None).await.map(|(link, _)| link) });
            // (The lookup has read its helper and made its pool: it waits on the links.)
            let until = std::time::Instant::now() + Duration::from_secs(5);
            while !pool.targets.lock().unwrap().contains_key(&target) {
                assert!(std::time::Instant::now() < until, "the lookup never made its pool");
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(50));
            // (Meanwhile: a change, and the newer pool's live link, made by its own lookup.)
            let fresh = Arc::new(TargetPool::new(pool.alloc_gen()));
            pool.targets.lock().unwrap().insert(target.clone(), fresh.clone());
            links.insert(target.clone(), Link::Up { link: newer.clone(), keeper, helper_id: "h1".into(), target_gen: fresh.generation, screens_supported: Arc::new(AtomicBool::new(true)) });
            lookup
        };
        let found = lookup.await.unwrap();
        let mut wrong = Vec::new();
        if !newer.alive() {
            wrong.push("the newer link was closed".to_owned());
        }
        if !found.as_ref().is_some_and(|l| Arc::ptr_eq(l, &newer)) {
            wrong.push(format!("the lookup didn't take the newer link: {}", found.is_some()));
        }
        if !matches!(pool.links.lock().unwrap().get(&target), Some(Link::Up { link, .. }) if Arc::ptr_eq(link, &newer)) {
            wrong.push("the newer link was let go of".to_owned());
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        qtask.abort();
        srv.abort();
    }

    /// Finding 12: `set_helper(None)` and changing helper ID immediately drop
    /// `Link::Up` (closing its SSH keeper) and abort `Link::Starting`; `close`
    /// and `invalidate` clear `Link::Starting`; and shutting down a bootstrap's
    /// opener runtime clears `Link::Starting` via `LinkStartGuard`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn final_f12_helper_change_and_cancelled_bootstrap_clear_link_state() {
        let stats = Arc::new(MockStats::default());
        let (ssh_h, srv) = start_mock_ssh(stats.clone(), 65536).await;
        let rt = tokio::runtime::Handle::current();

        let (cert_der, key_der, print) = crate::quic::make_test_quic_cert();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![rustls::pki_types::CertificateDer::from(cert_der)], rustls::pki_types::PrivateKeyDer::Pkcs8(key_der.into()))
            .unwrap();
        tls.alpn_protocols = vec![olo_rex_link::quic_wire::ALPN.to_vec()];
        let scfg = quinn::ServerConfig::with_crypto(Arc::new(quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap()));
        let qsrv = quinn::Endpoint::server(scfg, (std::net::Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let qaddr = qsrv.local_addr().unwrap();
        let qtask = tokio::spawn(async move {
            let mut _conns = Vec::new();
            while let Some(inc) = qsrv.accept().await {
                if let Ok(c) = inc.await {
                    _conns.push(c);
                }
            }
        });

        let pool = Arc::new(SshSessionPool::default());
        let target = SshTarget::parse("ssh://tester@127.0.0.1:2212").unwrap();
        let token = crate::quic::new_token().unwrap();

        // 1. `set_helper(None)` immediately drops Link::Up -> `linked()` false AND keeper closes!
        pool.set_helper(Some("h1"));
        let qlink = Arc::new(crate::quic::QuicLink::connect(qaddr, &print, token).await.unwrap());
        let keeper = GuardedChannel::new(ssh_h.channel_open_session().await.unwrap(), rt.clone());
        let tgen = pool.target_pool(&target).generation;
        pool.links.lock().unwrap().insert(target.clone(), Link::Up { link: qlink.clone(), keeper, helper_id: "h1".into(), target_gen: tgen, screens_supported: Arc::new(AtomicBool::new(true)) });
        assert!(pool.linked(&target).await);
        pool.set_helper(None);
        assert!(!pool.linked(&target).await, "set_helper(None) must immediately clear linked()");
        // (Ended, its streams with it, though a stream still holds it: round 2.)
        assert!(!qlink.alive(), "set_helper(None) must end the old helper's link, not only let go of it");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while ssh_h.open_channel_count().await.unwrap() != (0, 0) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(ssh_h.open_channel_count().await.unwrap(), (0, 0), "set_helper(None) must close keeper channel immediately");

        // 2. Changing helper ID ("h1" -> "h2") immediately evicts "h1" Link::Up and closes keeper!
        pool.set_helper(Some("h1"));
        let qlink2 = Arc::new(crate::quic::QuicLink::connect(qaddr, &print, token).await.unwrap());
        let keeper2 = GuardedChannel::new(ssh_h.channel_open_session().await.unwrap(), rt.clone());
        pool.links
            .lock()
            .unwrap()
            .insert(target.clone(), Link::Up { link: qlink2.clone(), keeper: keeper2, helper_id: "h1".into(), target_gen: tgen, screens_supported: Arc::new(AtomicBool::new(true)) });
        assert!(pool.linked(&target).await);
        pool.set_helper(Some("h2"));
        assert!(!pool.linked(&target).await, "changing helper ID must evict old Link::Up immediately");
        assert!(!qlink2.alive(), "changing helper ID must end the old helper's link, not only let go of it");
        // 2b. A link of a helper no longer the host's, met by the next stream
        // (its helper's word changed past `set_helper`): ended there too, not
        // only let go of (round 2: only its keeper went).
        let qlink3 = Arc::new(crate::quic::QuicLink::connect(qaddr, &print, token).await.unwrap());
        let keeper3 = GuardedChannel::new(ssh_h.channel_open_session().await.unwrap(), rt.clone());
        pool.links
            .lock()
            .unwrap()
            .insert(target.clone(), Link::Up { link: qlink3.clone(), keeper: keeper3, helper_id: "h1".into(), target_gen: tgen, screens_supported: Arc::new(AtomicBool::new(true)) });
        if std::env::var("OLO_REX_QUIC").as_deref() != Ok("no") {
            assert!(pool.link_entry(&target, None).await.is_none(), "an old helper's link isn't used");
            assert!(!qlink3.alive(), "the next stream must end an old helper's link, not only let go of it");
        }
        pool.links.lock().unwrap().remove(&target);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while ssh_h.open_channel_count().await.unwrap() != (0, 0) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(ssh_h.open_channel_count().await.unwrap(), (0, 0));

        // 3. `close` and `invalidate` clear `Link::Starting` and abort its task!
        let (done_tx, _) = tokio::sync::watch::channel(false);
        let j = tokio::spawn(std::future::pending::<()>());
        let abort = j.abort_handle();
        pool.links.lock().unwrap().insert(target.clone(), Link::Starting { generation: 99, target_gen: tgen, helper_id: "h2".into(), abort, done: done_tx });
        pool.close(&target).await;
        assert!(pool.links.lock().unwrap().get(&target).is_none(), "close() must clear Link::Starting");
        assert!(j.await.unwrap_err().is_cancelled(), "close() must abort Starting task");

        // 4. Opener runtime shutting down mid-bootstrap clears `Link::Starting` via `LinkStartGuard`!
        let pool_c = pool.clone();
        let target_c = target.clone();
        tokio::task::spawn_blocking(move || {
            let rt_b = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let link_gen = pool_c.alloc_gen();
            let (done_tx, _) = tokio::sync::watch::channel(false);
            let p2 = pool_c.clone();
            let t2 = target_c.clone();
            let d2 = done_tx.clone();
            let guard = LinkStartGuard { pool: p2, target: t2, link_gen, done: d2, finished: false };
            let j = rt_b.spawn(async move {
                let _guard = guard;
                std::future::pending::<()>().await;
            });
            pool_c.links.lock().unwrap().insert(target_c.clone(), Link::Starting { generation: link_gen, target_gen: 1, helper_id: "h2".into(), abort: j.abort_handle(), done: done_tx });
            // Shut down Runtime B while the task is pending!
            drop(rt_b);
        })
        .await
        .unwrap();
        assert!(pool.links.lock().unwrap().get(&target).is_none(), "runtime shutdown mid-bootstrap must clear Link::Starting");

        qtask.abort();
        srv.abort();
    }

    /// Finding 13: `pub fn screen_command` parses `"proto"` and `"commands"`
    /// array with arbitrary JSON whitespace, rejects verbs appearing only in
    /// `"capabilities"`, prefers a `--protocol`-capable helper over a newer
    /// help-only build for `--protocol` and one-shot commands, and preserves
    /// legacy `--help` fallback when only a help-only build exists.
    #[test]
    fn final_f13_screen_command_json_array_and_two_tier_selection() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::process::{Command, Stdio};

        let dir = crate::test_dir::new("f13-");
        let home = dir.path().join("home");
        let there = home.join(crate::helper::DIR);
        std::fs::create_dir_all(&there).unwrap();
        let machine = String::from_utf8(Command::new("uname").arg("-m").output().unwrap().stdout).unwrap().trim().to_owned();
        let file = |id: &str| there.join(format!("olo-rex-link-{id}-{machine}"));
        let script = |path: &std::path::Path, body: &str| {
            std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let run = |helper: Option<&str>, args: &[&str]| {
            let a: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            let out = Command::new("sh").arg("-c").arg(screen_command(helper, &a)).env("HOME", &home).stdin(Stdio::null()).output().unwrap();
            (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).trim().to_owned())
        };

        // 1. JSON with whitespace before `:` and `"export"` ONLY in `capabilities`:
        //    `follow` MUST match, `export` MUST be rejected (exit 69)!
        script(
            &file("ws"),
            "if [ \"$1\" = screen ] && [ \"$2\" = --protocol ]; then printf '{ \"proto\" : 1 , \"capabilities\" : [ \"export\" ] , \"commands\" : [ \"follow\" ] }\\n'; exit 0; fi; echo \"ws:$*\"",
        );
        assert_eq!(run(Some("ws"), &["follow"]), (0, "ws:screen follow".to_owned()));
        assert_eq!(run(Some("ws"), &["export", "qa"]), (69, String::new()));

        // 2. Newer help-only build beside older `--protocol`-capable build:
        //    `--protocol` and one-shot `list` MUST pick the `--protocol`-capable build!
        script(
            &file("helponly"),
            "if [ \"$1\" = screen ] && [ \"$2\" = --help ]; then echo 'usage: olo screen list'; exit 0; fi; if [ \"$1\" = screen ] && [ \"$2\" = --protocol ]; then exit 1; fi; echo \"helponly:$*\"",
        );
        let now = std::time::SystemTime::now();
        std::fs::File::options().write(true).open(file("ws")).unwrap().set_modified(now - Duration::from_secs(3600)).unwrap();
        std::fs::File::options().write(true).open(file("helponly")).unwrap().set_modified(now).unwrap();
        assert_eq!(run(None, &["--protocol"]).0, 0, "older --protocol helper must beat newer help-only helper");
        assert_eq!(run(None, &["list"]), (0, "ws:screen list".to_owned()));

        // 3. Host with ONLY a legacy help-only build: `--protocol` runs it (exits 1 -> proto 0),
        //    one-shot `list` works, legacy `history qa --wire` works, streaming `follow` exits 69!
        std::fs::remove_file(file("ws")).unwrap();
        assert_eq!(run(None, &["--protocol"]).0, 1, "legacy-only host runs legacy helper for --protocol");
        assert_eq!(run(None, &["list"]), (0, "helponly:screen list".to_owned()));
        assert_eq!(run(None, &["history", "qa", "--wire"]), (0, "helponly:screen history qa --wire".to_owned()));
        assert_eq!(run(None, &["follow"]), (69, String::new()));
    }

    struct MockChannelRx(tokio::sync::mpsc::UnboundedReceiver<russh::ChannelMsg>);
    impl ChannelRx for MockChannelRx {
        async fn wait(&mut self) -> Option<russh::ChannelMsg> {
            self.0.recv().await
        }
    }

    struct MockChannelTx {
        closed: Arc<std::sync::atomic::AtomicBool>,
        armed: bool,
        block_exec: bool,
        block_data: bool,
        eof_err: bool,
        eof_notify: Option<Arc<tokio::sync::Notify>>,
    }
    impl Drop for MockChannelTx {
        fn drop(&mut self) {
            if self.armed {
                self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }
    impl ChannelTx for MockChannelTx {
        async fn exec(&self, _command: &str) -> Result<(), String> {
            if self.block_exec {
                std::future::pending::<()>().await;
            }
            Ok(())
        }
        async fn data(&self, _chunk: &[u8]) -> Result<(), String> {
            if self.block_data {
                std::future::pending::<()>().await;
            }
            Ok(())
        }
        async fn eof(&self) -> Result<(), String> {
            if let Some(n) = &self.eof_notify {
                n.notify_one();
            }
            if self.eof_err {
                return Err("eof failed".into());
            }
            Ok(())
        }
        fn disarm_close(&mut self) {
            self.armed = false;
        }
    }

    #[tokio::test]
    async fn put_stream_early_exit_with_full_window_and_delayed_close_returns_helper_error() {
        use russh::ChannelMsg;
        let (msg_tx, msg_rx) = tokio::sync::mpsc::unbounded_channel();
        let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(4);
        chunk_tx.send(vec![b'x'; 64 * 1024]).await.unwrap();
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let eof_sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tx = MockChannelTx { closed: closed.clone(), armed: true, block_exec: false, block_data: true, eof_err: false, eof_notify: None };

        // Simulate helper rejecting early with JSON error + ExitStatus(1), and
        // delaying Close forever (e.g. lingering child holds stdout).
        msg_tx.send(ChannelMsg::Data { data: bytes::Bytes::from_static(b"{\"ok\":false,\"error\":\"disk full\"}\n") }).unwrap();
        msg_tx.send(ChannelMsg::ExitStatus { exit_status: 1 }).unwrap();

        let ran = put_stream_driver(
            "ssh://test",
            MockChannelRx(msg_rx),
            tx,
            "fs write",
            chunk_rx,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_millis(50),
            Some(PUT_STREAM_MAX_OUTPUT),
            Some(eof_sent.clone()),
        )
        .await
        .unwrap();
        assert_eq!(ran.status, Some(1));
        assert!(ran.output.contains("disk full"), "got: {}", ran.output);
        assert!(closed.load(std::sync::atomic::Ordering::SeqCst), "delayed-close channel must be closed on drop");
        assert!(!eof_sent.load(std::sync::atomic::Ordering::SeqCst), "eof_sent must remain false when channel exited before tx.eof()");
    }

    #[tokio::test]
    async fn put_stream_refused_exec_fails_immediately_and_closes_channel() {
        use russh::ChannelMsg;
        let (msg_tx, msg_rx) = tokio::sync::mpsc::unbounded_channel();
        let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(4);
        chunk_tx.send(vec![b'a'; 1024]).await.unwrap();
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tx = MockChannelTx { closed: closed.clone(), armed: true, block_exec: false, block_data: true, eof_err: false, eof_notify: None };

        msg_tx.send(ChannelMsg::Failure).unwrap();
        let began = std::time::Instant::now();
        let err = put_stream_driver(
            "ssh://test",
            MockChannelRx(msg_rx),
            tx,
            "fs write",
            chunk_rx,
            Duration::from_secs(10),
            Duration::from_secs(10),
            Duration::from_millis(50),
            Some(PUT_STREAM_MAX_OUTPUT),
            None,
        )
        .await
        .unwrap_err();
        assert!(began.elapsed() < Duration::from_secs(2), "must fail immediately on ChannelMsg::Failure");
        assert!(err.to_string().contains("refused"), "{err}");
        assert!(closed.load(std::sync::atomic::Ordering::SeqCst), "refused exec must close channel on drop");
    }

    #[tokio::test]
    async fn put_stream_unexpected_disconnect_errors_instead_of_empty_ok() {
        let (msg_tx, msg_rx) = tokio::sync::mpsc::unbounded_channel();
        let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(4);
        chunk_tx.send(vec![b'a'; 1024]).await.unwrap();
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tx = MockChannelTx { closed: closed.clone(), armed: true, block_exec: false, block_data: true, eof_err: false, eof_notify: None };

        // Drop sender without ChannelMsg::Close (unexpected transport drop).
        drop(msg_tx);
        let err = put_stream_driver(
            "ssh://test",
            MockChannelRx(msg_rx),
            tx,
            "fs write",
            chunk_rx,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_millis(50),
            Some(PUT_STREAM_MAX_OUTPUT),
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("closed unexpectedly"), "{err}");
    }

    #[tokio::test]
    async fn put_stream_enforces_combined_stdout_stderr_cap_and_allows_unbounded_put() {
        use russh::ChannelMsg;
        // 1. Just at cap succeeds and sets eof_sent=true after tx.eof() succeeds.
        //    Wait for `eof_notify` before replying ExitStatus+Close, matching a real remote helper.
        let (msg_tx, msg_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(1);
        drop(_chunk_tx);
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let eof_sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let eof_notify = Arc::new(tokio::sync::Notify::new());
        let eof_wait = eof_notify.clone();
        let tx = MockChannelTx { closed: closed.clone(), armed: true, block_exec: false, block_data: false, eof_err: false, eof_notify: Some(eof_notify) };
        tokio::spawn(async move {
            eof_wait.notified().await;
            let _ = msg_tx.send(ChannelMsg::Data { data: bytes::Bytes::from(vec![b'a'; 60]) });
            let _ = msg_tx.send(ChannelMsg::ExtendedData { data: bytes::Bytes::from(vec![b'b'; 40]), ext: 1 });
            let _ = msg_tx.send(ChannelMsg::ExitStatus { exit_status: 0 });
            let _ = msg_tx.send(ChannelMsg::Close);
        });
        let ran =
            put_stream_driver("ssh://test", MockChannelRx(msg_rx), tx, "cmd", chunk_rx, Duration::from_secs(2), Duration::from_secs(2), Duration::from_millis(50), Some(100), Some(eof_sent.clone()))
                .await
                .unwrap();
        assert_eq!(ran.output.len(), 100);
        assert!(!closed.load(std::sync::atomic::Ordering::SeqCst), "clean close disarms guard");
        assert!(eof_sent.load(std::sync::atomic::Ordering::SeqCst), "eof_sent must be true after tx.eof() succeeds");

        // 1b. Failed tx.eof() must NOT set eof_sent.
        let (msg_tx, msg_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(1);
        drop(_chunk_tx);
        let closed_eof = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let eof_sent_fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tx_eof = MockChannelTx { closed: closed_eof.clone(), armed: true, block_exec: false, block_data: false, eof_err: true, eof_notify: None };
        msg_tx.send(ChannelMsg::ExitStatus { exit_status: 1 }).unwrap();
        msg_tx.send(ChannelMsg::Close).unwrap();
        let _ = put_stream_driver(
            "ssh://test",
            MockChannelRx(msg_rx),
            tx_eof,
            "cmd",
            chunk_rx,
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_millis(50),
            Some(100),
            Some(eof_sent_fail.clone()),
        )
        .await;
        assert!(!eof_sent_fail.load(std::sync::atomic::Ordering::SeqCst), "eof_sent must remain false when tx.eof() fails");

        // 2. 1 byte over cap fails and triggers close guard.
        let (msg_tx, msg_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(1);
        drop(_chunk_tx);
        let closed2 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tx2 = MockChannelTx { closed: closed2.clone(), armed: true, block_exec: false, block_data: false, eof_err: false, eof_notify: None };
        msg_tx.send(ChannelMsg::Data { data: bytes::Bytes::from(vec![b'a'; 60]) }).unwrap();
        msg_tx.send(ChannelMsg::ExtendedData { data: bytes::Bytes::from(vec![b'b'; 41]), ext: 1 }).unwrap();
        let err =
            put_stream_driver("ssh://test", MockChannelRx(msg_rx), tx2, "cmd", chunk_rx, Duration::from_secs(2), Duration::from_secs(2), Duration::from_millis(50), Some(100), None).await.unwrap_err();
        assert!(err.to_string().contains("exceeded 100 byte limit"), "{err}");
        assert!(closed2.load(std::sync::atomic::Ordering::SeqCst), "overflow must close channel");

        // 3. Unbounded `put` (max_output = None) accepts > 1 MiB replies (e.g. carried-settings comparisons).
        let (msg_tx, msg_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(1);
        drop(_chunk_tx);
        let closed3 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tx3 = MockChannelTx { closed: closed3.clone(), armed: true, block_exec: false, block_data: false, eof_err: false, eof_notify: None };
        let big = PUT_STREAM_MAX_OUTPUT + 64 * 1024;
        msg_tx.send(ChannelMsg::Data { data: bytes::Bytes::from(vec![b'z'; big]) }).unwrap();
        msg_tx.send(ChannelMsg::ExitStatus { exit_status: 0 }).unwrap();
        msg_tx.send(ChannelMsg::Close).unwrap();
        let ran = put_stream_driver("ssh://test", MockChannelRx(msg_rx), tx3, "cmd", chunk_rx, Duration::from_secs(2), Duration::from_secs(2), Duration::from_millis(50), None, None).await.unwrap();
        assert_eq!(ran.output.len(), big);
        assert!(!closed3.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn put_stream_drain_renews_pre_exit_only_and_fixes_post_exit_deadline() {
        use russh::ChannelMsg;
        // 1. Pre-exit drain receives 5 progress lines 60 ms apart (300 ms total) with a 180 ms
        //    idle timeout: total > idle timeout proves pre-exit renewal actually fires, while
        //    60 ms << 180 ms gives 3x scheduling headroom.
        let (msg_tx, msg_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(1);
        drop(_chunk_tx);
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tx = MockChannelTx { closed: closed.clone(), armed: true, block_exec: false, block_data: false, eof_err: false, eof_notify: None };
        tokio::spawn(async move {
            for i in 0..5 {
                tokio::time::sleep(Duration::from_millis(60)).await;
                let _ = msg_tx.send(ChannelMsg::Data { data: bytes::Bytes::from(format!("step {i}\n")) });
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
            let _ = msg_tx.send(ChannelMsg::ExitStatus { exit_status: 0 });
            let _ = msg_tx.send(ChannelMsg::Close);
        });
        let ran =
            put_stream_driver("ssh://test", MockChannelRx(msg_rx), tx, "cmd", chunk_rx, Duration::from_secs(2), Duration::from_millis(180), Duration::from_secs(2), Some(1024), None).await.unwrap();
        assert_eq!(ran.status, Some(0));
        assert!(ran.output.contains("step 4"), "{:?}", ran.output);

        // 2. Post-exit drain deadline is FIXED (120 ms): a lingering descendant writing
        //    every 40 ms for 800 ms must NOT keep renewing past the 120 ms post-exit deadline.
        let (msg_tx, msg_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(1);
        drop(_chunk_tx);
        let closed_post = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tx_post = MockChannelTx { closed: closed_post.clone(), armed: true, block_exec: false, block_data: false, eof_err: false, eof_notify: None };
        tokio::spawn(async move {
            let _ = msg_tx.send(ChannelMsg::ExitStatus { exit_status: 0 });
            for i in 0..20 {
                tokio::time::sleep(Duration::from_millis(40)).await;
                if msg_tx.send(ChannelMsg::Data { data: bytes::Bytes::from(format!("child {i}\n")) }).is_err() {
                    break;
                }
            }
        });
        let started = tokio::time::Instant::now();
        let ran_post = put_stream_driver("ssh://test", MockChannelRx(msg_rx), tx_post, "cmd", chunk_rx, Duration::from_secs(2), Duration::from_secs(10), Duration::from_millis(120), Some(4096), None)
            .await
            .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(ran_post.status, Some(0));
        assert!(elapsed < Duration::from_millis(550), "post-exit drain renewed past fixed 120 ms deadline: {elapsed:?}");
        assert!(closed_post.load(std::sync::atomic::Ordering::SeqCst), "timed-out post-exit channel must close on drop");

        // 3. Dropping put_stream while exec().await is pending must close the channel immediately.
        let (_msg_tx, msg_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(1);
        let closed_exec = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tx_exec = MockChannelTx { closed: closed_exec.clone(), armed: true, block_exec: true, block_data: false, eof_err: false, eof_notify: None };
        let res = tokio::time::timeout(
            Duration::from_millis(20),
            put_stream_driver("ssh://test", MockChannelRx(msg_rx), tx_exec, "cmd", chunk_rx, Duration::from_secs(2), Duration::from_secs(2), Duration::from_millis(50), Some(1024), None),
        )
        .await;
        assert!(res.is_err(), "blocked exec must time out");
        assert!(closed_exec.load(std::sync::atomic::Ordering::SeqCst), "guard armed before exec must close channel on cancellation");
    }

    #[tokio::test]
    async fn exec_stdout_allows_empty_zero_exit_and_rejects_nonzero_or_disconnect() {
        use russh::ChannelMsg;
        // 1. Empty file / `--max 0`: ExitStatus(0) + Close with zero Data yields Ok(None).
        let (msg_tx, msg_rx) = tokio::sync::mpsc::unbounded_channel();
        msg_tx.send(ChannelMsg::ExitStatus { exit_status: 0 }).unwrap();
        msg_tx.send(ChannelMsg::Close).unwrap();
        let mut rx = MockChannelRx(msg_rx);
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut tx = MockChannelTx { closed: closed.clone(), armed: true, block_exec: false, block_data: false, eof_err: false, eof_notify: None };
        let (mut status, mut sig, mut stderr, mut done) = (None, None, Vec::new(), false);
        let first = exec_stdout_next("ssh://test", &mut rx, &mut tx, &mut status, &mut sig, &mut stderr, &mut done).await.unwrap();
        assert!(first.is_none(), "zero-byte exit-0 stream must finish cleanly");
        assert!(!closed.load(std::sync::atomic::Ordering::SeqCst), "clean close disarms guard");

        // 2. Non-zero exit with stderr surfaces stderr error.
        let (msg_tx, msg_rx) = tokio::sync::mpsc::unbounded_channel();
        msg_tx.send(ChannelMsg::ExtendedData { data: bytes::Bytes::from_static(b"permission denied\n"), ext: 1 }).unwrap();
        msg_tx.send(ChannelMsg::ExitStatus { exit_status: 1 }).unwrap();
        msg_tx.send(ChannelMsg::Close).unwrap();
        let mut rx = MockChannelRx(msg_rx);
        let mut tx = MockChannelTx { closed: Arc::new(std::sync::atomic::AtomicBool::new(false)), armed: true, block_exec: false, block_data: false, eof_err: false, eof_notify: None };
        let (mut status, mut sig, mut stderr, mut done) = (None, None, Vec::new(), false);
        let err = exec_stdout_next("ssh://test", &mut rx, &mut tx, &mut status, &mut sig, &mut stderr, &mut done).await.unwrap_err();
        assert!(err.to_string().contains("permission denied"), "{err}");

        // 3. Unexpected disconnect (None without Close) errors.
        let (msg_tx, msg_rx) = tokio::sync::mpsc::unbounded_channel();
        drop(msg_tx);
        let mut rx = MockChannelRx(msg_rx);
        let mut tx = MockChannelTx { closed: Arc::new(std::sync::atomic::AtomicBool::new(false)), armed: true, block_exec: false, block_data: false, eof_err: false, eof_notify: None };
        let (mut status, mut sig, mut stderr, mut done) = (None, None, Vec::new(), false);
        let err = exec_stdout_next("ssh://test", &mut rx, &mut tx, &mut status, &mut sig, &mut stderr, &mut done).await.unwrap_err();
        assert!(err.to_string().contains("closed unexpectedly"), "{err}");
    }
}
