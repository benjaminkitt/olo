//! A cancellable RDP connection. All network and decoding work runs on the
//! connection's thread. Dropping the client also cancels a pending sign-in.

mod connect;
mod input;
mod session;

use sha2::{Digest as _, Sha256};
use std::net::{IpAddr, SocketAddr};
use tokio::sync::{mpsc, oneshot, watch};
use zeroize::Zeroizing;

/// The computer and account from the native form and the certificate
/// from the approved TLS connection. Empty domain means a plain username.
#[derive(Clone, PartialEq, Eq)]
pub struct LoginTarget {
    pub hostname: String,
    pub port: u16,
    pub domain: String,
    pub user: String,
    pub certificate: [u8; 32],
}

/// A single use of a login for this target. Keep the secret sealed until
/// the last connection and permission checks, including after reconnect.
pub struct SavedLogin {
    target: LoginTarget,
    take: Box<dyn FnOnce() -> Result<Zeroizing<String>, &'static str> + Send>,
}

impl SavedLogin {
    pub fn new(target: LoginTarget, take: impl FnOnce() -> Result<Zeroizing<String>, &'static str> + Send + 'static) -> Self {
        Self { target, take: Box::new(take) }
    }
}

type Selection = std::pin::Pin<Box<dyn Future<Output = Result<Option<SavedLogin>, &'static str>> + Send>>;

enum SignIn {
    Typed(Zeroizing<String>),
    Choose(Box<dyn FnOnce(LoginTarget) -> Selection + Send>),
}

struct Computer {
    host: String,
    port: u16,
    width: u16,
    height: u16,
}

pub struct Options {
    computer: Computer,
    username: String,
    sign_in: SignIn,
    authorization: Option<Box<dyn Fn() -> bool + Send + Sync>>,
}

fn check_password(password: &str) -> Result<(), &'static str> {
    if password.is_empty() || password.len() > 4096 || password.contains('\0') {
        return Err("Enter the Remote Desktop password.");
    }
    Ok(())
}

fn endpoint(address: &str) -> Result<(String, u16), String> {
    let invalid = "Enter a computer name or IP address. Use a port from 1 to 65535.";
    let (host, port) = if let Ok(socket) = address.parse::<SocketAddr>() {
        (socket.ip().to_string(), socket.port())
    } else if let Ok(ip) = address.parse::<IpAddr>() {
        (ip.to_string(), 3389)
    } else if let Some(ip) = address.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        (ip.parse::<std::net::Ipv6Addr>().map_err(|_| invalid)?.to_string(), 3389)
    } else {
        let (host, port) = match address.split_once(':') {
            Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => (host, port.parse().map_err(|_| invalid)?),
            Some(_) => return Err(invalid.into()),
            None => (address, 3389),
        };
        if rustls::pki_types::ServerName::try_from(host).is_err() {
            return Err(invalid.into());
        }
        (host.to_owned(), port)
    };
    if port == 0 {
        return Err(invalid.into());
    }
    Ok((host, port))
}

/// Bind a certificate approval to the exact spelling shown at sign-in
/// and the actual port. A short fingerprint in a menu is never a match.
pub fn certificate_id(address: &str, fingerprint: &str) -> Option<String> {
    if !address.is_ascii() || address.len() > 320 {
        return None;
    }
    let (_, port) = endpoint(address).ok()?;
    if fingerprint.len() != 95 || !fingerprint.bytes().enumerate().all(|(i, b)| if i % 3 == 2 { b == b':' } else { b.is_ascii_digit() || (b'A'..=b'F').contains(&b) }) {
        return None;
    }
    let digest = Sha256::new().chain_update(address.as_bytes()).chain_update(port.to_be_bytes()).chain_update(fingerprint.as_bytes()).finalize();
    Some(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

impl Options {
    /// Accept a host name or IP address, optionally followed by a port.
    /// Use brackets around IPv6 addresses with a port.
    pub fn new(address: &str, username: &str, password: String, width: u16, height: u16) -> Result<Self, String> {
        Self::prepare(address, username, SignIn::Typed(Zeroizing::new(password)), width, height)
    }

    /// Ask the native sign-in provider once, after certificate approval.
    /// Returning None cancels the connection without a sign-in attempt.
    pub fn with_saved_login<F>(address: &str, username: &str, width: u16, height: u16, choose: impl FnOnce(LoginTarget) -> F + Send + 'static) -> Result<Self, String>
    where
        F: Future<Output = Result<Option<SavedLogin>, &'static str>> + Send + 'static,
    {
        Self::prepare(address, username, SignIn::Choose(Box::new(move |target| Box::pin(choose(target)))), width, height)
    }

    fn prepare(address: &str, username: &str, sign_in: SignIn, width: u16, height: u16) -> Result<Self, String> {
        let address = address.trim();
        let username = username.trim();
        let (host, port) = endpoint(address)?;
        if username.is_empty() || username.len() > 512 || username.chars().any(char::is_control) || username.split('\\').any(str::is_empty) || username.matches('\\').count() > 1 {
            return Err("Enter a user name or a domain and user name separated by a backslash.".into());
        }
        if let SignIn::Typed(password) = &sign_in {
            check_password(password)?;
        }
        if !(200..=8192).contains(&width) || !(200..=8192).contains(&height) || u32::from(width) * u32::from(height) > 16_777_216 {
            return Err("Choose a supported desktop size.".into());
        }
        Ok(Self { computer: Computer { host, port, width, height }, username: username.to_owned(), sign_in, authorization: None })
    }

    /// Recheck a revocable decision on the connection worker after any
    /// TLS reconnect and before releasing credentials to the peer.
    pub fn before_sign_in(mut self, authorized: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.authorization = Some(Box::new(authorized));
        self
    }
}

/// Rows run from top to bottom, with four bytes per pixel and no padding.
pub struct Frame {
    pub width: u16,
    pub height: u16,
    pub bgra: Vec<u8>,
}

/// Coordinates are remote desktop pixels. Key and button numbers are evdev
/// codes. Wheel deltas are in 120ths of a notch, positive right and down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    Pointer { x: u16, y: u16 },
    Button { x: u16, y: u16, button: u32, pressed: bool },
    Wheel { x: u16, y: u16, dx: i16, dy: i16 },
    Key { key: u32, pressed: bool },
    Character { ch: char, pressed: bool },
}

pub enum Event {
    /// Compare with the remote computer's SHA-256 fingerprint before
    /// approving. Dropping the reply rejects the connection.
    Certificate {
        fingerprint: String,
        reply: oneshot::Sender<bool>,
    },
    Authenticating,
    /// Also sent when the server changes the desktop size.
    Connected {
        width: u16,
        height: u16,
    },
    Frame(Frame),
    CursorHidden(bool),
    Disconnected(Result<(), String>),
}

pub struct Client {
    input: mpsc::Sender<Input>,
    shown: watch::Sender<bool>,
    _cancel: oneshot::Sender<()>,
}

impl Client {
    /// Return immediately. The callback runs on the worker thread and
    /// should hand the event to the view without waiting for it to draw.
    pub fn start(options: Options, mut emit: impl FnMut(Event) + Send + 'static) -> Result<Self, String> {
        let (input, receiver) = mpsc::channel(256);
        let (shown, sight) = watch::channel(true);
        let (cancel, mut cancelled) = oneshot::channel();
        std::thread::Builder::new()
            .name("rdp-client".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
                let result = runtime.map_err(|e| e.to_string()).and_then(|runtime| {
                    let result = runtime.block_on(async {
                        let connected = tokio::select! {
                            biased;
                            _ = &mut cancelled => return Ok(()),
                            result = connect::connect(options, &mut emit) => result?,
                        };
                        let Some((stream, connection)) = connected else { return Ok(()) };
                        let session = session::run(stream, connection, receiver, sight, &mut emit);
                        tokio::pin!(session);
                        // Closing the input channel asks the server to disconnect.
                        // Bound the wait if a write or resize is already stuck.
                        tokio::select! {
                            _ = cancelled => {
                                let _ = tokio::time::timeout(std::time::Duration::from_millis(250), session).await;
                                Ok(())
                            }
                            outcome = &mut session => outcome,
                        }
                    });
                    // A cancelled system name lookup can take longer than the connection.
                    runtime.shutdown_background();
                    result
                });
                emit(Event::Disconnected(result));
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { input, shown, _cancel: cancel })
    }

    /// Say whether anyone can see the desktop, which a new client assumes.
    /// Out of sight, the worker sends no frames and asks the server to
    /// stop drawing. On the return, a frame follows at once if the screen
    /// changed meanwhile. This never waits for the network.
    pub fn set_shown(&self, shown: bool) {
        self.shown.send_if_modified(|current| std::mem::replace(current, shown) != shown);
    }

    /// End the connection on failure. Dropping a key release alone can
    /// leave a modifier held on the remote computer.
    pub fn send(&self, input: Input) -> Result<(), String> {
        self.input.try_send(input).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => "The remote computer stopped accepting input.".into(),
            mpsc::error::TrySendError::Closed(_) => "The remote computer disconnected.".into(),
        })
    }
}
