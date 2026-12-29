//! Unified Rex transport layer supporting:
//! - Local Rex Unix socket (auto-discovered + optional `rex server start` autostart)
//! - Explicit `unix:///path` Unix sockets
//! - Plain `http://host:port` TCP connections
//! - `https://host[:port]` and Tailscale MagicDNS TLS connections (`tokio-rustls` +
//!   `rustls-platform-verifier`)
//! - Native Rust `ssh://[user@]host[:port][/socket]` connections via [`crate::ssh`]
//!   with SSH session multiplexing (so data connections reuse the live SSH session!).

use std::{
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use rustls::{ClientConfig, pki_types::ServerName};
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpStream, UnixStream},
};
use tokio_rustls::TlsConnector;

use crate::{
    error::RexError,
    ssh::{SshAskpass, SshSessionPool, SshTarget},
};

mod bytes;
mod local;
mod proxy;
pub use bytes::{Relay, RelayRoute};

#[cfg(test)]
mod route_tests;

pub(crate) fn offer(protocol: &str, account: Option<&str>) -> Result<String, RexError> {
    let Some(account) = account else { return Ok(protocol.to_owned()) };
    check_account(account)?;
    Ok(format!("{protocol},rex.as.{account}"))
}

fn check_account(account: &str) -> Result<(), RexError> {
    if !(1..=128).contains(&account.len()) || !account.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b)) {
        return Err(RexError::InvalidEndpoint("Expected an account name without a password.".into()));
    }
    Ok(())
}

fn login_authority(value: &str) -> Result<(Option<String>, &str), RexError> {
    let Some((user, rest)) = value.split_once('@') else { return Ok((None, value)) };
    check_account(user)?;
    if rest.contains('@') {
        return Err(RexError::InvalidEndpoint("Expected a single login account.".into()));
    }
    Ok((Some(user.to_owned()), rest))
}

fn user_label(account: Option<&str>) -> String {
    account.map_or_else(String::new, |name| format!("{name}@"))
}

/// Parsed Rex server endpoint.
#[derive(Debug, Clone)]
pub enum RexEndpoint {
    Local { autostart: bool },
    Unix(PathBuf),
    Http { host: String, port: u16, account: Option<String>, system_proxy: bool },
    Https { host: String, port: u16, account: Option<String>, system_proxy: bool },
    Via(Relay),
    Ssh { target: SshTarget, pool: Arc<SshSessionPool>, askpass: Option<Arc<dyn SshAskpass>> },
}

pub(crate) fn authority_host(host: &str) -> String {
    if host.contains(':') { format!("[{host}]") } else { host.to_owned() }
}

impl RexEndpoint {
    /// Explicit login accounts require matching control and data upgrades.
    /// Existing clients which don't send that selector keep using parse().
    pub fn parse_login(raw: &str, ssh_pool: Arc<SshSessionPool>, askpass: Option<Arc<dyn SshAskpass>>) -> Result<Self, RexError> {
        let raw = raw.trim();
        if let Some((scheme @ ("https" | "http"), authority)) = raw.split_once("://") {
            let (login, address) = login_authority(authority)?;
            let mut endpoint = Self::parse(&format!("{scheme}://{address}"), ssh_pool, askpass)?;
            if let Self::Http { account, system_proxy, .. } | Self::Https { account, system_proxy, .. } = &mut endpoint {
                *system_proxy = true;
                *account = login;
            }
            return Ok(endpoint);
        }
        let address = raw.strip_prefix("ssh://").unwrap_or(raw).split('/').next().unwrap_or_default();
        if let Some((user, _)) = address.rsplit_once('@')
            && user.contains(':')
        {
            return Err(RexError::InvalidEndpoint("Do not include a password in an SSH address.".into()));
        }
        let mut ep = Self::parse(raw, ssh_pool, askpass)?;
        match &mut ep {
            Self::Ssh { target, .. } => target.allow_proxy_jump = true,
            Self::Http { system_proxy, .. } | Self::Https { system_proxy, .. } => *system_proxy = true,
            _ => {}
        }
        Ok(ep)
    }

    /// Interpret a saved plugin address exactly as the client does, without
    /// checking the installed plugins or opening a connection.
    pub fn saved_relay(address: &str) -> Result<Option<(RelayRoute, Option<String>)>, RexError> {
        let Some((scheme, _)) = address.trim().split_once("://") else { return Ok(None) };
        if matches!(scheme, "http" | "https" | "ssh" | "unix" | "pair") || scheme.starts_with("tailnet+") || scheme.starts_with("net+") {
            return RexEndpoint::parse_relay(address);
        }
        if matches!(scheme, "rex" | "ws" | "wss" | "file" | "local" | "data" | "mailto") {
            return Err(RexError::InvalidEndpoint("Choose a network address for a saved host.".into()));
        }
        // Native plugin locators and net+ locators need the same authorized
        // plugin on this computer. Neither is an executable name.
        RexEndpoint::parse_relay(&format!("net+{}", address.trim()))
    }

    /// Validate a saved network host and identify any selected account.
    /// Local sockets belong to this computer’s own Rex entry.
    pub fn saved_account(address: &str) -> Result<Option<String>, RexError> {
        if let Some((_, account)) = Self::saved_relay(address)? {
            return Ok(account);
        }
        let endpoint = RexEndpoint::parse_login(address, Default::default(), None)?;
        match &endpoint {
            RexEndpoint::Ssh { target, .. } => Ok(target.user.clone()),
            RexEndpoint::Local { .. } | RexEndpoint::Unix(_) => Err(RexError::InvalidEndpoint("Choose a network address for a saved host.".into())),
            _ => Ok(endpoint.account().map(str::to_owned)),
        }
    }

    pub fn account(&self) -> Option<&str> {
        match self {
            Self::Http { account, .. } | Self::Https { account, .. } => account.as_deref(),
            Self::Via(route) => route.account.as_deref(),
            _ => None,
        }
    }

    /// Parse a Rex address string (`local`, `unix:///...`, `http://...`,
    /// `https://...`, `ssh://...`, `user@host`, `host.tail.ts.net`, or `host:port`).
    pub fn parse(raw: &str, ssh_pool: Arc<SshSessionPool>, askpass: Option<Arc<dyn SshAskpass>>) -> Result<Self, RexError> {
        let s = raw.trim();
        if s.is_empty() || s.eq_ignore_ascii_case("local") {
            return Ok(Self::Local { autostart: true });
        }
        if let Some(path) = s.strip_prefix("unix://") {
            if !path.starts_with('/') {
                return Err(RexError::InvalidEndpoint("expected an absolute Unix socket path".into()));
            }
            return Ok(Self::Unix(PathBuf::from(path)));
        }
        if s.starts_with('/') {
            return Ok(Self::Unix(PathBuf::from(s)));
        }
        if let Some(rest) = s.strip_prefix("ssh://") {
            let target = SshTarget::parse(rest)?;
            return Ok(Self::Ssh { target, pool: ssh_pool, askpass });
        }
        let http = s.strip_prefix("http://");
        let https = s.strip_prefix("https://");
        let explicit = http.or(https);
        if explicit.is_none() && s.contains("://") {
            return Err(RexError::InvalidEndpoint("unsupported endpoint scheme".into()));
        }
        if explicit.is_none() && (s.contains('@') || !s.contains(['.', ':', '['])) {
            return Ok(Self::Ssh { target: SshTarget::parse(s)?, pool: ssh_pool, askpass });
        }
        let raw_authority = explicit.unwrap_or(s);
        let authority = raw_authority.strip_suffix('/').unwrap_or(raw_authority);
        if authority.contains(['@', '/', '?', '#', '\\']) {
            return Err(RexError::InvalidEndpoint("expected an HTTP host and optional port".into()));
        }
        let target = SshTarget::parse(authority)?;
        let host = match url::Host::parse(&authority_host(&target.host)).map_err(|e| RexError::InvalidEndpoint(e.to_string()))? {
            url::Host::Ipv6(ip) => ip.to_string(),
            host => host.to_string(),
        };
        if http.is_some() || explicit.is_none() && target.port.is_some() {
            Ok(Self::Http { host, port: target.port.unwrap_or(7297), account: None, system_proxy: false })
        } else {
            Ok(Self::Https { host, port: target.port.unwrap_or(443), account: None, system_proxy: false })
        }
    }

    /// Display label for UI/diagnostics.
    pub fn display(&self) -> String {
        match self {
            Self::Local { .. } => "Local".to_owned(),
            Self::Unix(p) => format!("unix://{}", p.display()),
            Self::Via(route) => route.display(),
            Self::Http { host, port, .. } => format!("http://{}{}:{port}", user_label(self.account()), authority_host(host)),
            Self::Https { host, port, .. } => {
                if *port == 443 {
                    format!("https://{}{}", user_label(self.account()), authority_host(host))
                } else {
                    format!("https://{}{}:{port}", user_label(self.account()), authority_host(host))
                }
            }
            Self::Ssh { target, .. } => target.display(),
        }
    }

    /// [`Self::connect_stream`] for the control connection: over SSH it
    /// goes through Olo's helper on the host where that is installed
    /// ([`SshSessionPool::set_helper`]), which the connection then says
    /// (`ControlClient::keeps_typing_in_order`). The same stream
    /// everywhere else.
    pub async fn connect_control_stream(&self) -> Result<(RexStream, String), RexError> {
        match self {
            Self::Ssh { target, pool, askpass } => {
                let chan = pool.open_rex_channel(target, askpass.clone(), true).await?;
                // (What is sent a host over SSH goes under a mask of
                // nothing, so that SSH can pack it: `plain`.)
                Ok((RexStream::Boxed(Box::pin(crate::plain::PlainMask::new(chan))), "localhost".to_owned()))
            }
            _ => self.connect_stream().await,
        }
    }

    /// [`Self::connect_control_stream`], and the Unix socket the
    /// connection was made on, where it was one: this computer's own
    /// server's (`Local`: which of the places its socket can be,
    /// `rex/server.sock` or `rex/rex.sock`, is found as it connects), or the
    /// one named (`Unix`). What the app says of its own panes' owners goes by
    /// the socket it is truly connected to, not the first a guess would
    /// name (Astra's Step 7 review, its 24). None over SSH or the web.
    pub async fn connect_control_stream_on(&self) -> Result<(RexStream, String, Option<PathBuf>), RexError> {
        match self {
            Self::Local { autostart } => {
                let sock = discover_or_start_local_socket(*autostart).await?;
                let stream = UnixStream::connect(&sock).await.map_err(|e| RexError::ServerUnavailable(format!("connect {}: {e}", sock.display())))?;
                Ok((RexStream::Unix(stream), "localhost".to_owned(), Some(sock)))
            }
            Self::Unix(path) => {
                let stream = UnixStream::connect(path).await?;
                Ok((RexStream::Unix(stream), "localhost".to_owned(), Some(path.clone())))
            }
            _ => self.connect_control_stream().await.map(|(stream, host)| (stream, host, None)),
        }
    }

    /// The host is reached, as far as that can be said before a stream
    /// is opened to it: over SSH, connected and signed in to (the
    /// person asked what there is to ask, once). After it, streams
    /// opened side by side ([`Self::connect_control_stream`],
    /// [`Self::connect_stream`]) each cost a channel and nothing more,
    /// and none of them asks the person anything.
    pub async fn reach(&self) -> Result<(), RexError> {
        match self {
            Self::Ssh { target, pool, askpass } => pool.reach(target, askpass.clone()).await,
            _ => Ok(()),
        }
    }

    /// Whether a control connection's hello and first requests may be
    /// sent in one flight with its upgrade
    /// ([`ControlClient::connect_asking`](crate::ControlClient::connect_asking)):
    /// where nothing between here and the Rex server reads HTTP (its
    /// own socket, or an SSH channel to it). Not through a web server
    /// in front of it, which may not pass on what comes behind an
    /// upgrade's request before its answer.
    pub fn takes_a_flight(&self) -> bool {
        matches!(self, Self::Local { .. } | Self::Unix(_) | Self::Ssh { .. })
    }

    /// Open a connected [`RexStream`] and the HTTP `Host` header value to use for
    /// WebSocket upgrade on `/api/control` or `/api/data`.
    ///
    /// Over SSH the stream is for a WebSocket connection and nothing
    /// else: what is written to it is read as an upgrade's request and
    /// then frames, whose masks are taken off ([`crate::plain`]).
    pub async fn connect_stream(&self) -> Result<(RexStream, String), RexError> {
        match self {
            Self::Local { autostart } => {
                let sock = discover_or_start_local_socket(*autostart).await?;
                let stream = UnixStream::connect(&sock).await.map_err(|e| RexError::ServerUnavailable(format!("connect {}: {e}", sock.display())))?;
                Ok((RexStream::Unix(stream), "localhost".to_owned()))
            }
            Self::Unix(path) => {
                let stream = UnixStream::connect(path).await?;
                Ok((RexStream::Unix(stream), "localhost".to_owned()))
            }
            Self::Via(route) => route.connect().await,
            Self::Http { host, port, system_proxy, .. } => {
                let tcp = tokio::time::timeout(Duration::from_secs(10), proxy::dial(host, *port, false, *system_proxy)).await.map_err(|_| RexError::Timeout)??;
                let _ = tcp.set_nodelay(true);
                Ok((RexStream::Tcp(tcp), format!("{}:{port}", authority_host(host))))
            }
            Self::Https { host, port, system_proxy, .. } => {
                let tcp = tokio::time::timeout(Duration::from_secs(10), proxy::dial(host, *port, true, *system_proxy)).await.map_err(|_| RexError::Timeout)??;
                let _ = tcp.set_nodelay(true);
                let tls_cfg = build_tls_config()?;
                let connector = TlsConnector::from(Arc::new(tls_cfg));
                let server_name = ServerName::try_from(host.clone()).map_err(|e| RexError::Tls(format!("invalid server name {host}: {e}")))?;
                let tls = tokio::time::timeout(Duration::from_secs(10), connector.connect(server_name, tcp)).await.map_err(|_| RexError::Timeout)?.map_err(|e| tls_handshake_failed(host, *port, e))?;
                let host_hdr = if *port == 443 { authority_host(host) } else { format!("{}:{port}", authority_host(host)) };
                Ok((RexStream::Tls(Box::new(tls)), host_hdr))
            }
            Self::Ssh { target, pool, askpass } => {
                let chan = pool.open_rex_channel(target, askpass.clone(), false).await?;
                Ok((RexStream::Boxed(Box::pin(crate::plain::PlainMask::new(chan))), "localhost".to_owned()))
            }
        }
    }
}

/// A TLS handshake's failure, as what it is: one of the way there (the
/// connection reset, or ended mid-handshake: an I/O error, tried again
/// by whoever retries a stream) apart from one of TLS itself (a
/// certificate, a name, a protocol it won't speak: `Tls`, which no retry
/// mends). Both were `Tls`, and a pane whose stream met a reset as its
/// handshake began was never tried again.
fn tls_handshake_failed(host: &str, port: u16, e: std::io::Error) -> RexError {
    let of_tls = e.kind() == std::io::ErrorKind::InvalidData || e.get_ref().is_some_and(|inner| inner.is::<rustls::Error>());
    if of_tls { RexError::Tls(format!("TLS handshake with {host}:{port} failed: {e}")) } else { RexError::Io(e) }
}

/// Unified async stream over Unix sockets, TCP, TLS, or SSH channels.
pub enum RexStream {
    Unix(UnixStream),
    Tcp(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
    Boxed(Pin<Box<dyn AsyncReadWrite + Send>>),
}

pub trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin {}
impl<T: AsyncRead + AsyncWrite + Unpin> AsyncReadWrite for T {}

impl AsyncRead for RexStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Unix(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
            Self::Boxed(s) => s.as_mut().poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for RexStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Unix(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
            Self::Boxed(s) => s.as_mut().poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Unix(s) => Pin::new(s).poll_flush(cx),
            Self::Tcp(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
            Self::Boxed(s) => s.as_mut().poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Unix(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
            Self::Boxed(s) => s.as_mut().poll_shutdown(cx),
        }
    }
}

fn build_tls_config() -> Result<ClientConfig, RexError> {
    let provider = Arc::new(olo_pqc::tls::provider());
    let platform = ClientConfig::builder_with_provider(provider.clone()).with_safe_default_protocol_versions().and_then(|b| b.with_platform_verifier()).map(|b| b.with_no_client_auth());
    platform
        .or_else(|_| {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            Ok::<ClientConfig, rustls::Error>(ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions()?.with_root_certificates(roots).with_no_client_auth())
        })
        .map_err(|e| RexError::Tls(format!("tls config failed: {e}")))
}

/// Candidate Unix socket paths for the local Rex server.
pub fn local_socket_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(env_sock) = std::env::var("REX_SERVER_SOCKET")
        && !env_sock.is_empty()
    {
        return vec![PathBuf::from(env_sock.strip_prefix("unix://").unwrap_or(&env_sock))];
    }
    if let Ok(xdg_rt) = std::env::var("XDG_RUNTIME_DIR")
        && !xdg_rt.is_empty()
    {
        let rt = PathBuf::from(&xdg_rt);
        out.push(rt.join("rex/rex.sock"));
        out.push(rt.join("rex/server.sock"));
        out.push(rt.join("rex.sock"));
    }
    if let Ok(home) = std::env::var("HOME") {
        let h = PathBuf::from(home);
        out.push(h.join(".local/state/rex/rex.sock"));
        out.push(h.join(".local/state/rex/server.sock"));
        out.push(h.join(".rex/rex.sock"));
    }
    let uid = unsafe { libc::geteuid() };
    out.push(PathBuf::from(format!("/run/user/{uid}/rex/rex.sock")));
    out.push(PathBuf::from(format!("/tmp/rex-{uid}/rex.sock")));
    out
}

/// Discover the local Rex Unix socket, optionally autostarting `rex server start`
/// if no live local server is listening yet.
pub async fn discover_or_start_local_socket(autostart: bool) -> Result<PathBuf, RexError> {
    for path in local_socket_candidates() {
        if is_live_unix_socket(&path).await {
            return Ok(path);
        }
    }

    if std::env::var_os("REX_SERVER_SOCKET").is_some_and(|s| !s.is_empty()) {
        return Err(RexError::ServerUnavailable("no listener at REX_SERVER_SOCKET".to_owned()));
    }

    local::discover(autostart).await
}

async fn is_live_unix_socket(path: &Path) -> bool {
    path.exists() && UnixStream::connect(path).await.is_ok()
}

pub fn find_rex_binary() -> PathBuf {
    for candidate in ["/usr/bin/rex", "/usr/local/bin/rex"] {
        let p = PathBuf::from(candidate);
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from("rex")
}

#[cfg(test)]
mod handshake_tests {
    use super::*;

    /// A connection over a Unix socket says which socket it was made on.
    #[test]
    fn a_unix_connection_says_its_socket() {
        let scratch = crate::test_dir::with_limit("rx-", 107 - "/server.sock".len());
        let dir = scratch.path().to_owned();
        let sock = dir.join("server.sock");
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let _listener = tokio::net::UnixListener::bind(&sock).unwrap();
            let (_, host, on) = RexEndpoint::Unix(sock.clone()).connect_control_stream_on().await.expect("connected");
            assert_eq!((host.as_str(), on.as_deref()), ("localhost", Some(sock.as_path())));
        });
    }

    #[test]
    fn a_handshake_cut_short_is_the_ways_not_tls() {
        use std::io::{Error, ErrorKind};
        for kind in [ErrorKind::ConnectionReset, ErrorKind::UnexpectedEof, ErrorKind::BrokenPipe, ErrorKind::ConnectionAborted] {
            assert!(matches!(tls_handshake_failed("dev-box", 443, Error::new(kind, "cut")), RexError::Io(_)), "{kind:?}");
        }
        let refused = Error::new(ErrorKind::InvalidData, rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidForName));
        assert!(matches!(tls_handshake_failed("dev-box", 443, refused), RexError::Tls(_)));
    }
}
