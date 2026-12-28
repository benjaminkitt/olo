//! Remote Desktop in app_server (issue #152; the protocol and its order:
//! `olo_protocol::remote_desktop`). The person's own service,
//! `olo-remote-desktop`, speaks RDP to another device; here a device that
//! has passed the Remote Desktop password gets a display of its own,
//! `REMOTE-1`, at its own size, and every window moves onto it. The
//! computer's own displays leave the layout as a closed lid's panel does,
//! dark, and their keyboard, pointer and touch reach no program. A key
//! pressed there shows the curtain for a minute, and Return ends the
//! remote session. The session is locked whenever it changes hands.
//!
//! - The socket (`olo-DISPLAY-remote`, mode 0600) is offered only by the
//!   app_server that holds the seat in the person's own session (never
//!   a test desktop's or an Agent Screen's), and takes one connection at
//!   a time: `olo-remote-desktop` from beside app_server, as the same
//!   user, and either started by the session that started app_server or
//!   in the person's `olo-remote-desktop.service`.
//! - When the connection closes for any reason, app_server leaves the
//!   remote state, locked.
//! - While a device is connected a marker file says so beside the lock's
//!   (`olo-remote-DISPLAY`): an app_server that restarts comes back
//!   locked with its displays dark and its input held, waiting for the
//!   service ([`HOLD_GUARD`] at most). So does one started with
//!   `OLO_REMOTE_HELD=1`, the session begun from a login at the login
//!   screen over Remote Desktop.
//! - The login screen's app_server has no socket of its own: it listens
//!   on one it inherited from `olo-login` (`OLO_REMOTE_DESKTOP_FD`),
//!   which only root can reach, and takes connections from root alone
//!   (`olo-login`, which passes each to the enrolled person's service).
//!   On each it first sends a Wayland connection made for that
//!   connection alone (`Said::Capture`), a plain client like any other,
//!   ended when the connection closes. There's no lock there to take:
//!   the login screen is what the device sees.

use std::{
    collections::HashMap,
    io::{ErrorKind, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    time::Duration,
};

use olo_protocol::{
    SyntheticEvent as S,
    remote_desktop::{self as rd, Ask, Device, Ending, Input, Said, Size},
};
use smithay::{
    backend::{
        allocator::Fourcc,
        input::{ButtonState, InputBackend, InputEvent, KeyState, KeyboardKeyEvent, PointerButtonEvent, TabletToolTipEvent, TabletToolTipState},
        renderer::{
            ImportMem, Renderer,
            element::{Id, Kind, memory::MemoryRenderBuffer, solid::SolidColorRenderElement},
            utils::CommitCounter,
        },
    },
    output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        calloop::{
            Interest, Mode as Trigger, PostAction, RegistrationToken,
            generic::{Generic, NoIoDrop},
            timer::{TimeoutAction, Timer},
        },
        wayland_server::backend::{ClientId, DisconnectReason},
    },
    utils::{Buffer, Rectangle, Size as SmithaySize, Transform},
};
use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap};
use tracing::{info, warn};

use crate::{
    desktop::OutputGlobal,
    render::CustomRenderElements,
    state::{AnvilState, Backend},
};

/// How long the curtain shows after a press at the computer.
const CURTAIN: Duration = Duration::from_secs(60);
/// How long the console stays dark and held for a service that hasn't
/// come (a restart's, a remote login's): a hang guard, never a wait.
pub const HOLD_GUARD: Duration = Duration::from_secs(60);
/// Return and the keypad's Enter (evdev).
const KEY_ENTER: u32 = 28;
const KEY_KPENTER: u32 = 96;
/// The most keys and buttons a device may hold down at once.
const MOST_HELD: usize = 256;
/// The longest line the service may send.
const MOST_LINE: usize = 1 << 20;
/// Why a program can't set the brightness of the computer's own displays
/// or its keyboard's light while a device is connected (`ipc`).
pub(crate) const KEPT_DARK: &str = "The computer's own displays are kept dark while a remote device is connected.";
/// How long the socket rests after `accept` fails, at first and at most
/// (doubling each time in between), as olo-login's accept loop does.
const ACCEPT_PAUSE: (Duration, Duration) = (Duration::from_millis(10), Duration::from_secs(1));
/// A headless test's stand-in for the service: the program that may
/// connect, by its path (never read by the session's app_server).
pub const TEST_PEER_ENV: &str = "OLO_REMOTE_DESKTOP_TEST_PEER";
/// Set by `olo-login` for a session begun from a login over Remote
/// Desktop: start dark and held, waiting for the service.
pub const HELD_ENV: &str = rd::HELD_ENV;

static START_HELD: AtomicBool = AtomicBool::new(false);
/// The listening socket inherited from `olo-login` (-1: none).
static INHERITED: AtomicI32 = AtomicI32::new(-1);

/// Start dark and held (`OLO_REMOTE_HELD`, taken out of the environment
/// by `main` before any thread starts).
pub fn start_held() {
    START_HELD.store(true, Ordering::Relaxed);
}

/// The listening socket `olo-login` gave the login screen
/// (`OLO_REMOTE_DESKTOP_FD`, taken out of the environment by `main`
/// before any thread starts): kept only if it is one, and never passed
/// on to what app_server starts.
pub fn inherited_listener(fd: &str) {
    let Ok(fd) = fd.parse::<i32>() else { return };
    let int = |name| {
        let mut value: libc::c_int = 0;
        let mut len = size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: an int option into an int of ours.
        (unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, name, (&raw mut value).cast(), &mut len) } == 0).then_some(value)
    };
    if fd > 2 && int(libc::SO_DOMAIN) == Some(libc::AF_UNIX) && int(libc::SO_ACCEPTCONN) == Some(1) {
        // SAFETY: a descriptor of ours, inherited.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        INHERITED.store(fd, Ordering::Relaxed);
    }
}

fn take_inherited() -> Option<UnixListener> {
    use std::os::fd::FromRawFd;
    let fd = INHERITED.swap(-1, Ordering::Relaxed);
    // SAFETY: checked as a listening socket of ours at start, taken once.
    (fd >= 0).then(|| unsafe { UnixListener::from_raw_fd(fd) })
}

/// Who may connect.
#[derive(Debug)]
enum Allowed {
    /// `olo-remote-desktop` from beside app_server.
    Service,
    /// `olo-login`, as root: the login screen's.
    Login,
    /// A headless test's stand-in, by its path.
    Test(PathBuf),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Phase {
    #[default]
    Off,
    /// Dark and held, the session locked, waiting for the service.
    Held,
    /// A device is connected: REMOTE-1 is the only display.
    On,
}

#[derive(Debug)]
struct Client {
    id: u64,
    stream: UnixStream,
    /// The login screen's Wayland connection made for it, ended with it.
    capture: Option<ClientId>,
}

/// The curtain's picture for one display, at its scale and width.
struct Picture {
    key: (u64, i32, CurtainWords),
    buffer: MemoryRenderBuffer,
    size: (i32, i32),
}

#[derive(Default)]
pub struct RemoteDesktop {
    socket: Option<crate::sockfile::Owned>,
    /// The listening socket's source, and how long it last rested after
    /// `accept` failed (none: not since the last connection it took).
    listener: Option<RegistrationToken>,
    accept_pause: Option<Duration>,
    allowed: Option<Allowed>,
    client: Option<Client>,
    next_id: u64,
    phase: Phase,
    /// The computer's own displays, out of the layout while a device is
    /// connected.
    pub(crate) hidden: Vec<Output>,
    output: Option<Output>,
    size: Option<Size>,
    device: Device,
    /// When the device connected, seconds since the epoch.
    since: i64,
    curtain: Option<RegistrationToken>,
    hold: Option<RegistrationToken>,
    /// The session began from a login over Remote Desktop
    /// (`OLO_REMOTE_HELD`): the device that signed in enters it unlocked,
    /// once.
    enter_unlocked: bool,
    /// What the device holds down: keys, the keysyms it types (a
    /// letter's Shift with it), buttons.
    keys: Vec<u32>,
    keysyms: Vec<u32>,
    buttons: Vec<u32>,
    /// Keys pressed at the computer whose release must reach nobody.
    swallowed: Vec<u32>,
    told_locked: Option<bool>,
    /// `Entered` has been said to the service (`Locked` comes after it).
    entered: bool,
    pictures: HashMap<String, Picture>,
    ids: HashMap<String, Id>,
}

impl std::fmt::Debug for RemoteDesktop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteDesktop").field("phase", &self.phase).field("client", &self.client.as_ref().map(|c| c.id)).field("hidden", &self.hidden.len()).finish()
    }
}

impl RemoteDesktop {
    /// The computer's own keyboard, pointer and touch reach no program.
    pub fn holds(&self) -> bool {
        self.phase != Phase::Off
    }

    /// The computer's own displays stay dark (the curtain aside).
    pub fn darkens(&self) -> bool {
        self.holds() && self.curtain.is_none()
    }

    /// The curtain is up on the computer's own displays.
    pub fn curtain_up(&self) -> bool {
        self.curtain.is_some()
    }

    /// A hidden display whose connector went. It isn't brought back when
    /// the device leaves: if the monitor comes back, udev gives it a new
    /// output. Brought back, it stood beside that one as a second output of
    /// the same name, and the lock screen, covering each output by name,
    /// asked to cover one of them twice and was ended for it (2026-12-22).
    pub(crate) fn forget(&mut self, output: &Output) {
        self.hidden.retain(|o| o != output);
        // (A monitor plugged in again under its name may be another.)
        self.pictures.remove(&output.name());
        self.ids.remove(&output.name());
    }

    /// The curtain shows on `output`, one of the computer's own displays.
    pub fn curtained(&self, output: &Output) -> bool {
        self.phase == Phase::On && self.curtain.is_some() && self.hidden.contains(output)
    }

    /// REMOTE-1, while a device is connected.
    pub fn output(&self) -> Option<&Output> {
        self.output.as_ref()
    }

    /// REMOTE-1's scale, which the device chose (never the person's
    /// saved display settings).
    pub fn scale_of(&self, output: &Output) -> Option<f64> {
        self.output.as_ref().filter(|o| *o == output).and(self.size).map(|s| s.scale)
    }

    /// Tell the service `said`. The socket never blocks app_server: a
    /// service that doesn't read is let go, as if it had closed the
    /// connection (and app_server leaves the remote state, locked).
    fn tell(&mut self, said: &Said) {
        let Some(client) = self.client.as_mut() else { return };
        let mut line = serde_json::to_vec(said).unwrap_or_default();
        line.push(b'\n');
        if let Err(e) = client.stream.write_all(&line) {
            warn!(?e, "remote desktop: the service can't be told: letting it go");
            let _ = client.stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

fn marker() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    let display = std::env::var("WAYLAND_DISPLAY").ok()?;
    Some(rd::restart_marker(Path::new(&dir), &display))
}

fn session_id() -> String {
    std::env::var("OLO_SESSION_PID").unwrap_or_default()
}

/// The peer's user and process (`SO_PEERCRED`).
fn peer(stream: &UnixStream) -> Option<(u32, i32)> {
    use std::os::fd::AsRawFd;
    // SAFETY: an all-zero ucred is valid, and getsockopt writes at most
    // `len` bytes into it.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let got = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) };
    (got == 0).then_some((cred.uid, cred.pid))
}

/// `pid`'s parent, from `/proc/PID/stat` (its name may hold spaces and
/// parentheses: the fields after the last `)`).
fn parent_of(pid: i32) -> Option<i32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
}

/// Whether the process at the other end may enter the remote state: the
/// same user, the program allowed, and started by the session that
/// started app_server (a sibling) or in the person's unit. At the login
/// screen: root (`olo-login`, which connected).
fn may_connect(allowed: &Allowed, stream: &UnixStream) -> bool {
    let Some((uid, pid)) = peer(stream) else { return false };
    if let Allowed::Login = allowed {
        return uid == 0;
    }
    // SAFETY: getuid and getppid can't fail.
    let (me, parent) = unsafe { (libc::getuid(), libc::getppid()) };
    if uid != me {
        return false;
    }
    let program = match allowed {
        Allowed::Login => false,
        Allowed::Service => olo_protocol::passwords_link::sibling(pid, &[rd::PROGRAM]),
        Allowed::Test(path) => std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| {
            let exe = exe.to_string_lossy();
            *exe.strip_suffix(" (deleted)").unwrap_or(&exe) == *path.to_string_lossy()
        }),
    };
    // (An app_server whose session has gone is init's child, as every
    // orphan is: no sibling then.)
    let started_for_it = match allowed {
        Allowed::Login => false,
        Allowed::Service => (parent > 1 && parent_of(pid) == Some(parent)) || olo_system::systemd::user_unit_of(pid).as_deref() == Some(rd::UNIT),
        // (A headless test's stand-in is the test that started this
        // app_server.)
        Allowed::Test(_) => parent > 1 && pid == parent,
    };
    program && started_for_it
}

impl<B: Backend + 'static> AnvilState<B> {
    /// Offer the socket, where this app_server may (at start): the
    /// person's session's in its runtime folder, the login screen's the
    /// one it inherited from `olo-login`.
    pub fn remote_desktop_listen(&mut self) {
        let greeter = crate::desktop::greeter_session();
        let allowed = if !B::IS_SESSION {
            std::env::var_os(TEST_PEER_ENV).map(|p| Allowed::Test(PathBuf::from(p)))
        } else if greeter {
            Some(Allowed::Login)
        } else {
            olo_system::env::at_the_computer().then_some(Allowed::Service)
        };
        let Some(allowed) = allowed else { return };
        let (listener, path) = if greeter {
            let Some(listener) = take_inherited() else { return };
            (listener, None)
        } else {
            let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") else { return };
            let display = self.socket_name.clone().unwrap_or_else(olo_xdg::display_name);
            let path = rd::socket(Path::new(&runtime), &display);
            // (Left by an app_server before this one: only one holds the
            // display at a time.)
            let _ = std::fs::remove_file(&path);
            let listener = match UnixListener::bind(&path) {
                Ok(l) => l,
                Err(e) => {
                    warn!(path = %path.display(), "remote desktop: can't listen: {e}");
                    return;
                }
            };
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            }
            (listener, Some(path))
        };
        let _ = listener.set_nonblocking(true);
        let inserted = self.handle.insert_source(Generic::new(listener, Interest::READ, Trigger::Level), |_, listener, state| {
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        state.remote_desktop.accept_pause = None;
                        state.remote_desktop_accept(stream);
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    // (A caller gone before it was taken, or a signal: the
                    // next.)
                    Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::ConnectionAborted) => {}
                    // Out of descriptors or memory (EMFILE, ENFILE, ENOBUFS,
                    // ENOMEM), `accept` fails again at once until something
                    // is closed, and the socket, still readable, woke the
                    // loop again at once: it spun. It rests instead, a
                    // little longer each time.
                    Err(e) => {
                        let remote = &mut state.remote_desktop;
                        if remote.accept_pause.is_none() {
                            warn!(?e, "remote desktop: a connection couldn't be taken");
                        }
                        let pause = remote.accept_pause.map_or(ACCEPT_PAUSE.0, |p| (p * 2).min(ACCEPT_PAUSE.1));
                        remote.accept_pause = Some(pause);
                        let rest = state.handle.insert_source(Timer::from_duration(pause), |_, _, state| {
                            if let Some(token) = state.remote_desktop.listener {
                                let _ = state.handle.enable(&token);
                            }
                            TimeoutAction::Drop
                        });
                        // (Without its timer it would never wake again:
                        // better to spin than to stop listening.)
                        return Ok(if rest.is_ok() { PostAction::Disable } else { PostAction::Continue });
                    }
                }
            }
            Ok(PostAction::Continue)
        });
        match inserted {
            Ok(token) => self.remote_desktop.listener = Some(token),
            Err(e) => {
                warn!("remote desktop: can't listen: {e}");
                return;
            }
        }
        match path {
            Some(path) => {
                info!(path = %path.display(), "remote desktop: listening");
                self.remote_desktop.socket = Some(crate::sockfile::Owned::new(&path));
            }
            None => info!("remote desktop: listening on the socket olo-login gave the login screen"),
        }
        self.remote_desktop.allowed = Some(allowed);
    }

    /// At start: dark and held if a remote session was going on before a
    /// restart (the marker), or if this session began from a login over
    /// Remote Desktop (`OLO_REMOTE_HELD`).
    pub fn remote_desktop_start(&mut self) {
        let session = session_id();
        let marked = !session.is_empty() && marker().and_then(|p| std::fs::read_to_string(p).ok()).is_some_and(|s| s == session);
        let signed_in = START_HELD.swap(false, Ordering::Relaxed);
        if marked || signed_in {
            info!(marked, signed_in, "remote desktop: dark and held, waiting for the service");
            // (A restart comes back locked; a session the device has
            // just signed in to waits for it unlocked. Only the first
            // app_server of that session is told so, and `olo-session`
            // writes the marker before it starts it: one that ends before
            // it is up is followed by one that comes back locked.)
            self.remote_desktop.enter_unlocked = signed_in;
            self.remote_hold();
        }
    }

    fn remote_desktop_accept(&mut self, stream: UnixStream) {
        let refuse = |stream: &mut UnixStream, message: &str| {
            let mut line = serde_json::to_vec(&Said::Refused { message: message.into() }).unwrap_or_default();
            line.push(b'\n');
            let _ = stream.write_all(&line);
        };
        let mut stream = stream;
        let Some(allowed) = self.remote_desktop.allowed.as_ref() else { return };
        if !may_connect(allowed, &stream) {
            warn!(peer = ?peer(&stream), "remote desktop: a connection from another program, refused");
            refuse(&mut stream, "Only Olo's Remote Desktop service may connect.");
            return;
        }
        if self.remote_desktop.client.is_some() {
            warn!("remote desktop: a second connection, refused");
            refuse(&mut stream, "Remote Desktop's service is connected already.");
            return;
        }
        let Ok(read_half) = stream.try_clone() else { return };
        // The login screen's own Wayland connection for it, first.
        let capture = if crate::desktop::greeter_session() {
            match self.remote_capture_client(&stream) {
                Ok(id) => Some(id),
                Err(e) => {
                    warn!("remote desktop: no capture for the login screen: {e}");
                    return;
                }
            }
        } else {
            None
        };
        // (Both halves: one open file.)
        if stream.set_nonblocking(true).is_err() {
            if let Some(id) = capture {
                self.display_handle.backend_handle().kill_client(id, DisconnectReason::ConnectionClosed);
            }
            return;
        }
        let id = self.remote_desktop.next_id;
        self.remote_desktop.next_id += 1;
        let mut buf = Vec::<u8>::new();
        // (Where to look for the next line's end: `buf` has none before.)
        let mut searched = 0;
        let token = self.handle.insert_source(Generic::new(read_half, Interest::READ, Trigger::Level), move |_, stream: &mut NoIoDrop<UnixStream>, state| {
            // One read a turn of the loop, however fast the service
            // writes: what it hasn't read yet wakes it again (the source
            // is level triggered), and the rest of the loop goes on
            // between.
            let mut chunk = [0u8; 64 * 1024];
            // SAFETY: we only read; the fd stays registered until we return Remove.
            let ended = match unsafe { stream.get_mut() }.read(&mut chunk) {
                Ok(0) => true,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    false
                }
                Err(e) => !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted),
            };
            // Each whole line, read where it lies, then all of them taken
            // off the front in one go.
            let (mut start, mut too_long) = (0, false);
            while let Some(end) = buf[searched..].iter().position(|&b| b == b'\n').map(|at| searched + at) {
                let line = &buf[start..end];
                (start, searched) = (end + 1, end + 1);
                if line.len() > MOST_LINE {
                    too_long = true;
                    break;
                }
                match serde_json::from_slice::<Ask>(line) {
                    Ok(ask) => state.remote_ask(ask),
                    Err(e) if !line.trim_ascii().is_empty() => warn!("remote desktop: a line not understood: {e}"),
                    Err(_) => {}
                }
            }
            buf.drain(..start);
            searched = buf.len();
            // (A line not ended yet counts too.)
            too_long |= buf.len() > MOST_LINE;
            if too_long {
                warn!("remote desktop: a line too long from the service: letting it go");
            }
            if ended || too_long {
                state.remote_client_gone(id);
                return Ok(PostAction::Remove);
            }
            Ok(PostAction::Continue)
        });
        match token {
            Ok(_) => {
                info!(id, "remote desktop: the service connected");
                self.remote_desktop.client = Some(Client { id, stream, capture });
            }
            Err(e) => {
                warn!("remote desktop: can't read the service: {e}");
                if let Some(id) = capture {
                    self.display_handle.backend_handle().kill_client(id, DisconnectReason::ConnectionClosed);
                }
            }
        }
    }

    /// A Wayland connection for the service, sent on `control` with the
    /// first line (`Said::Capture`): a plain client, which Olo's own
    /// protocols don't offer themselves to, and which the service's own
    /// connection to the login screen can't be (its direct socket is the
    /// login screen's account's).
    fn remote_capture_client(&mut self, control: &UnixStream) -> Result<ClientId, String> {
        let (ours, theirs) = UnixStream::pair().map_err(|e| e.to_string())?;
        let client = self.display_handle.insert_client(ours, Arc::new(crate::state::ClientState::default())).map_err(|e| e.to_string())?;
        let mut line = serde_json::to_vec(&Said::Capture).unwrap_or_default();
        line.push(b'\n');
        if let Err(e) = rd::send_with_fd(control, &line, &theirs) {
            self.display_handle.backend_handle().kill_client(client.id(), DisconnectReason::ConnectionClosed);
            return Err(format!("the service can't be told: {e}"));
        }
        Ok(client.id())
    }

    /// A test's stand-in for the service, in process: what app_server
    /// says goes to `stream`, and it asks with `remote_ask`.
    #[cfg(test)]
    pub(crate) fn remote_test_client(&mut self, stream: UnixStream) {
        self.remote_desktop.client = Some(Client { id: u64::MAX, stream, capture: None });
    }

    fn remote_client_gone(&mut self, id: u64) {
        if self.remote_desktop.client.as_ref().is_none_or(|c| c.id != id) {
            return;
        }
        info!(id, "remote desktop: the service's connection closed");
        if let Some(capture) = self.remote_desktop.client.take().and_then(|c| c.capture) {
            self.display_handle.backend_handle().kill_client(capture, DisconnectReason::ConnectionClosed);
        }
        self.remote_leave(None);
    }

    /// One request of the service's.
    pub(crate) fn remote_ask(&mut self, ask: Ask) {
        match ask {
            Ask::Enter { device, size } => self.remote_enter(device, size),
            Ask::Resize { size } if self.remote_desktop.phase == Phase::On => self.remote_resize(size),
            Ask::Resize { .. } => self.remote_desktop.tell(&Said::Refused { message: "No device is connected.".into() }),
            Ask::Input { events } if self.remote_desktop.phase == Phase::On => self.remote_input(events),
            Ask::Input { .. } => {}
            Ask::Leave => self.remote_leave(None),
        }
    }

    /// Dark and held, waiting for the service (`HOLD_GUARD` at most):
    /// locked, unless the device has just signed in to this session.
    fn remote_hold(&mut self) {
        // (Usually there already: the marker this start found, or the one
        // `olo-session` wrote before it started this app_server.) Where it
        // can't be written, a session the device has just signed in to is
        // locked as well: an app_server that ended then would come back
        // with no marker and nothing locked, the desktop on the computer's
        // own displays. The device signs in at the lock screen instead.
        if let Err(e) = self.remote_write_marker() {
            warn!("remote desktop: the restart marker can't be written: {e}");
            self.remote_desktop.enter_unlocked = false;
        }
        if !self.remote_desktop.enter_unlocked {
            self.remote_lock();
        }
        self.remote_desktop.phase = Phase::Held;
        self.remote_take_console();
        self.backend_data.set_displays_on(false);
        let token = self.handle.insert_source(Timer::from_duration(HOLD_GUARD), |_, _, state| {
            state.remote_desktop.hold = None;
            if state.remote_desktop.phase == Phase::Held {
                warn!("remote desktop: the service didn't come: the computer's own displays back");
                state.remote_leave(None);
            }
            TimeoutAction::Drop
        });
        self.remote_desktop.hold = token.ok();
        // The power status goes out once `phase` has changed, without the
        // computer's own lights (a lock above sent it with them).
        self.power_changed();
    }

    /// A device passed the Remote Desktop password: lock, hold off the
    /// computer's own input, darken its displays, then REMOTE-1 with
    /// every window on it, and only then `Entered`. A second device takes
    /// the first's place, the session locked between. (The device that
    /// has just signed in to this session at the login screen finds it
    /// unlocked: `OLO_REMOTE_HELD`.)
    fn remote_enter(&mut self, device: Device, size: Size) {
        let size = size.fitted();
        if !std::mem::take(&mut self.remote_desktop.enter_unlocked) {
            self.remote_lock();
        }
        // Noted on disk before anything of the session can reach the
        // device: an app_server that restarts from here on comes back
        // locked, dark and held (security invariant 7). Where that can't
        // be promised, the device is refused.
        if let Err(e) = self.remote_write_marker() {
            warn!("remote desktop: the restart marker can't be written: {e}");
            self.remote_desktop.tell(&Said::Refused { message: "This computer can't note the remote session for a restart.".into() });
            self.remote_leave(None);
            return;
        }
        let was = self.remote_desktop.phase;
        self.remote_desktop.phase = Phase::On;
        self.remote_desktop.entered = false;
        if let Some(token) = self.remote_desktop.hold.take() {
            self.handle.remove(token);
        }
        if was == Phase::Off {
            self.remote_take_console();
        }
        self.remote_release_device();
        if self.remote_desktop.curtain.is_none() {
            self.backend_data.set_displays_on(false);
        }
        let output = match self.remote_desktop.output.clone() {
            Some(output) => {
                // A second device can take over without a Leave. Only
                // Resize keeps the first device's recording and cursor.
                self.end_display_captures(&output);
                self.remote_set_size(&output, size).map(|()| output)
            }
            None => self.remote_add_output(size),
        };
        let output = match output {
            Ok(output) => output,
            Err(message) => {
                warn!(message, "remote desktop: no display for the device");
                self.remote_desktop.tell(&Said::Refused { message });
                self.remote_leave(None);
                return;
            }
        };
        self.remote_desktop.device = device;
        self.remote_desktop.since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        self.remote_desktop.pictures.clear();
        self.remote_hide_others();
        self.displays_settled();
        info!(output = output.name(), width = size.width, height = size.height, scale = size.scale, "remote desktop: a device connected");
        self.remote_desktop.tell(&Said::Entered { size });
        self.remote_desktop.entered = true;
        self.remote_desktop.told_locked = None;
        // The power status goes out once `phase` has changed, without the
        // computer's own lights (a lock above sent it with them, or sent
        // nothing). It tells the service whether the session is locked,
        // too.
        self.power_changed();
    }

    /// REMOTE-1, made and in the layout at `size`.
    fn remote_add_output(&mut self, size: Size) -> Result<Output, String> {
        let output =
            Output::new(rd::OUTPUT.into(), PhysicalProperties { size: (0, 0).into(), subpixel: Subpixel::Unknown, make: "Olo".into(), model: "Remote Desktop".into(), serial_number: String::new() });
        let mode = Mode { size: (size.width as i32, size.height as i32).into(), refresh: 60_000 };
        output.add_mode(mode);
        output.set_preferred(mode);
        output.change_current_state(Some(mode), Some(Transform::Normal), Some(Scale::Fractional(size.scale)), Some((0, 0).into()));
        self.backend_data.add_remote_output(&output)?;
        let global = output.create_global::<Self>(&self.display_handle);
        output.user_data().insert_if_missing(|| OutputGlobal(Some(global).into()));
        self.remote_desktop.size = Some(size);
        self.remote_desktop.output = Some(output.clone());
        self.space.map_output(&output, (0, 0));
        Ok(output)
    }

    /// REMOTE-1 at `size`. What it is drawn into is made first: where the
    /// graphics memory has no room for it, REMOTE-1 stays as it was.
    fn remote_set_size(&mut self, output: &Output, size: Size) -> Result<(), String> {
        self.backend_data.resize_remote_output(output, (size.width as i32, size.height as i32))?;
        self.remote_desktop.size = Some(size);
        let mode = Mode { size: (size.width as i32, size.height as i32).into(), refresh: 60_000 };
        output.add_mode(mode);
        output.set_preferred(mode);
        output.change_current_state(Some(mode), None, None, None);
        // (Only the size it has: a device resized again and again offers
        // programs no list of its old ones.)
        for old in output.modes().into_iter().filter(|m| *m != mode) {
            output.delete_mode(old);
        }
        self.set_output_scale(output, size.scale, None);
        Ok(())
    }

    /// The device's display changed size. (Where REMOTE-1 can't follow,
    /// it keeps the size it has, and the capture goes on at it.)
    fn remote_resize(&mut self, size: Size) {
        let size = size.fitted();
        let Some(output) = self.remote_desktop.output.clone() else { return };
        if let Err(message) = self.remote_set_size(&output, size) {
            warn!(message, "remote desktop: the device's display can't be followed");
            self.remote_desktop.tell(&Said::Refused { message });
            return;
        }
        self.displays_settled();
        self.remote_desktop.tell(&Said::Resized { size });
    }

    /// The computer's own displays (in the layout, mirroring, switched
    /// off) out of it, their windows onto REMOTE-1, each onto the
    /// workspace of the same number, as a closed lid's panel's go to a
    /// monitor (`move_off_display`). Also from `displays_changed`, while
    /// a device is connected: a display plugged in or a lid opened stays
    /// out.
    pub(crate) fn remote_hide_others(&mut self) {
        if self.remote_desktop.phase != Phase::On {
            return;
        }
        let Some(to) = self.remote_desktop.output.clone() else { return };
        let others: Vec<Output> = self.space.outputs().chain(self.mirrors.iter()).filter(|o| **o != to).cloned().collect();
        if others.is_empty() {
            return;
        }
        for o in &others {
            if self.space.output_geometry(o).is_some() {
                self.move_off_display(o, &to);
                self.clear_leftover_fullscreen(o);
                self.space.unmap_output(o);
            }
            crate::render::set_mirror_source(o, None);
            o.leave_all();
            if let Some(id) = o.user_data().get::<OutputGlobal>().and_then(|g| g.0.borrow_mut().take()) {
                self.display_handle.remove_global::<Self>(id);
            }
        }
        self.mirrors.retain(|o| !others.contains(o));
        self.space.refresh();
        self.move_auto_layers(&others);
        info!(displays = others.len(), "remote desktop: the computer's own displays out of the layout");
        self.remote_desktop.hidden.extend(others);
    }

    /// The device's keys and pointer, as input that wakes none of the
    /// computer's displays (`power_activity`, `set_displays_on`).
    fn remote_input(&mut self, events: Vec<Input>) {
        let Some(output) = self.remote_desktop.output.clone() else { return };
        let Some(area) = self.space.output_geometry(&output) else { return };
        let scale = output.current_scale().fractional_scale();
        for event in events {
            let made = match event {
                Input::Pointer { x, y } => {
                    let (w, h) = (area.size.w as f64, area.size.h as f64);
                    let (x, y) = ((x / scale).clamp(0.0, (w - 1.0).max(0.0)), (y / scale).clamp(0.0, (h - 1.0).max(0.0)));
                    S::Move { x: area.loc.x as f64 + x, y: area.loc.y as f64 + y }
                }
                Input::Button { button, pressed } => {
                    if !held(&mut self.remote_desktop.buttons, button, pressed) {
                        continue;
                    }
                    S::Button { button, pressed }
                }
                Input::Key { key, pressed } => {
                    if !held(&mut self.remote_desktop.keys, key, pressed) {
                        continue;
                    }
                    S::Key { key, pressed }
                }
                Input::Keysym { keysym, pressed } => {
                    if !held(&mut self.remote_desktop.keysyms, keysym, pressed) {
                        continue;
                    }
                    S::Keysym { keysym, pressed }
                }
                Input::Wheel { dx, dy } => S::Wheel { dx, dy },
            };
            self.synthetic_input(made);
        }
    }

    /// Let go of what the device holds down: as it leaves, or as another
    /// takes its place. (A keysym's release lets go of the Shift it took,
    /// too: `keysym_input`.)
    fn remote_release_device(&mut self) {
        for key in std::mem::take(&mut self.remote_desktop.keys) {
            self.synthetic_input(S::Key { key, pressed: false });
        }
        for keysym in std::mem::take(&mut self.remote_desktop.keysyms) {
            self.synthetic_input(S::Keysym { keysym, pressed: false });
        }
        for button in std::mem::take(&mut self.remote_desktop.buttons) {
            self.synthetic_input(S::Button { button, pressed: false });
        }
    }

    /// As a device takes the session from the computer, what is held down
    /// at the computer is let go of, as if its keyboard and mouse were
    /// unplugged. Their releases are swallowed (`remote_console_event`):
    /// a mouse button left down kept the device's clicks from reaching any
    /// window, and the power button's hold went on to shut the computer
    /// down. The keymap lets go of the keys too (`release_every_key`).
    fn remote_take_console(&mut self) {
        self.release_every_key();
        self.asus_rows.forget_modifiers();
        self.buttons_gone(None);
        self.power_button_forget();
    }

    /// Leave the remote state: lock, the computer's own displays and
    /// windows back and REMOTE-1 gone, then its input let through, to the
    /// lock screen. `why`, when app_server ends it itself, is told to the
    /// service.
    pub(crate) fn remote_leave(&mut self, why: Option<Ending>) {
        if self.remote_desktop.phase == Phase::Off {
            return;
        }
        self.remote_release_device();
        self.remote_desktop.enter_unlocked = false;
        self.remote_lock();
        for token in [self.remote_desktop.curtain.take(), self.remote_desktop.hold.take()].into_iter().flatten() {
            self.handle.remove(token);
        }
        // (Off first: `displays_changed` hides no display now.)
        self.remote_desktop.phase = Phase::Off;
        self.remote_desktop.entered = false;
        // The computer's displays back, and the windows to their homes
        // (`windows_back_home`), before REMOTE-1 goes: its own leaving
        // would give them new ones.
        let hidden = std::mem::take(&mut self.remote_desktop.hidden);
        for o in &hidden {
            if let Some(global) = o.user_data().get::<OutputGlobal>() {
                *global.0.borrow_mut() = Some(o.create_global::<Self>(&self.display_handle));
            }
            crate::shell::map_beside_desktop(&mut self.space, o);
        }
        if !hidden.is_empty() {
            self.displays_settled();
            // (Those the curtain was last drawn on draw again.)
            self.backend_data.wake(Some(&hidden));
        }
        if let Some(output) = self.remote_desktop.output.take() {
            self.test_display_gone(&output);
            self.backend_data.remove_remote_output(&output);
            // (A window opened on it has no home there: REMOTE-1 is made
            // again for the next device, and every window goes to it then.)
            let key = crate::desktop::display_key(&output);
            for w in self.all_windows() {
                if w.meta().away.borrow().as_ref().is_some_and(|(home, _)| *home == key) {
                    w.meta().away.replace(None);
                }
            }
            self.displays_settled();
        }
        self.remote_desktop.size = None;
        self.remote_desktop.pictures.clear();
        self.remote_desktop.ids.clear();
        // (One left behind makes the next app_server start dark and
        // locked for `HOLD_GUARD`: the safe way round.)
        if let Some(p) = marker()
            && let Err(e) = std::fs::remove_file(p)
            && e.kind() != ErrorKind::NotFound
        {
            warn!("remote desktop: the restart marker can't be removed: {e}");
        }
        info!(?why, "remote desktop: the computer's own displays and input back, locked");
        if let Some(why) = why {
            self.remote_desktop.tell(&Said::Ended { why });
        }
        // To the lock screen, lit.
        self.power_activity();
        self.backend_data.set_displays_on(true);
        // The power status goes out once `phase` is Off, with the
        // computer's own lights again (a lock above sent it without them,
        // or sent nothing).
        self.power_changed();
    }

    /// Lock the session, which the login screen hasn't: what the device
    /// sees there is the login screen itself.
    fn remote_lock(&mut self) {
        if !crate::desktop::greeter_session() {
            self.lock_screen();
        }
    }

    /// The marker an app_server that restarts finds (`remote_desktop_start`).
    /// None to write at the login screen, whose app_server restarted has
    /// no device to wait for (its connection went with it), nor for an
    /// app_server that `olo-session` didn't start. Written whole beside
    /// it, then put in its place: a write that fails, or an app_server
    /// that ends during one, leaves the marker that was there (truncated
    /// in place, it read as no marker).
    fn remote_write_marker(&self) -> std::io::Result<()> {
        if crate::desktop::greeter_session() {
            return Ok(());
        }
        let session = session_id();
        match marker().filter(|_| !session.is_empty()) {
            Some(p) => olo_xdg::replace_file(&p, session.as_bytes()),
            None => Ok(()),
        }
    }

    /// Tell the service whether the session is locked, when that changed
    /// (from `power_changed`, which every lock and unlock calls).
    pub(crate) fn remote_desktop_follow_lock(&mut self) {
        if self.remote_desktop.phase != Phase::On || !self.remote_desktop.entered {
            return;
        }
        // (The login screen is no session: never open to the clipboard.)
        let locked = self.lock.locked() || crate::desktop::greeter_session();
        if self.remote_desktop.told_locked != Some(locked) {
            self.remote_desktop.told_locked = Some(locked);
            self.remote_desktop.pictures.clear();
            self.remote_desktop.tell(&Said::Locked { locked });
            // (The curtain's title says whether the device has signed in.)
            if self.remote_desktop.curtain_up() {
                self.backend_data.wake(Some(&self.remote_desktop.hidden.clone()));
            }
        }
    }

    /// One of the computer's own input events (`process_input_event`):
    /// true if it is taken here, while a remote device has the session,
    /// and reaches no program. Devices coming and going and switches (the
    /// lid) go on as ever.
    pub fn remote_console_event<I: InputBackend>(&mut self, event: &InputEvent<I>) -> bool {
        if !self.remote_desktop.holds() && self.remote_desktop.swallowed.is_empty() {
            return false;
        }
        match event {
            InputEvent::DeviceAdded { .. } | InputEvent::DeviceRemoved { .. } | InputEvent::SwitchToggle { .. } | InputEvent::Special(_) => false,
            InputEvent::Keyboard { event } => {
                let key = event.key_code().raw().saturating_sub(8);
                self.remote_console_input(Some((key, event.state() == KeyState::Pressed)), false)
            }
            InputEvent::PointerButton { event } => self.remote_console_input(None, event.state() == ButtonState::Pressed),
            InputEvent::TouchDown { .. } => self.remote_console_input(None, true),
            InputEvent::TabletToolTip { event } => self.remote_console_input(None, event.tip_state() == TabletToolTipState::Down),
            _ => self.remote_console_input(None, false),
        }
    }

    /// A key, button or touch at the computer itself while it is held:
    /// `key` with whether it went down, or another press (`pressed`). True
    /// if it is taken here and reaches no program. A press shows the
    /// curtain for a minute; Return ends the remote session.
    pub fn remote_console_input(&mut self, key: Option<(u32, bool)>, pressed: bool) -> bool {
        if self.remote_desktop.phase == Phase::Off {
            match key {
                // (The release of a key pressed while the device had the
                // session: Return's, which ended it.)
                Some((k, false)) => {
                    if let Some(i) = self.remote_desktop.swallowed.iter().position(|s| *s == k) {
                        self.remote_desktop.swallowed.swap_remove(i);
                        return true;
                    }
                }
                // (Pressed again: its release went by unseen, its keyboard
                // unplugged, so this press's release is let through.)
                Some((k, true)) => self.remote_desktop.swallowed.retain(|s| *s != k),
                None => {}
            }
            return false;
        }
        match key {
            Some((k, true)) => {
                if !self.remote_desktop.swallowed.contains(&k) {
                    self.remote_desktop.swallowed.push(k);
                }
                if k == KEY_ENTER || k == KEY_KPENTER {
                    self.remote_leave(Some(Ending::Console));
                    return true;
                }
                self.remote_show_curtain();
            }
            Some((k, false)) => self.remote_desktop.swallowed.retain(|s| *s != k),
            None if pressed => self.remote_show_curtain(),
            None => {}
        }
        true
    }

    /// The curtain on the computer's own displays for a minute (from the
    /// last press).
    fn remote_show_curtain(&mut self) {
        if self.remote_desktop.phase != Phase::On {
            return;
        }
        let was_up = match self.remote_desktop.curtain.take() {
            Some(token) => {
                self.handle.remove(token);
                true
            }
            None => false,
        };
        let token = self.handle.insert_source(Timer::from_duration(CURTAIN), |_, _, state| {
            state.remote_curtain_down();
            TimeoutAction::Drop
        });
        self.remote_desktop.curtain = token.ok();
        self.backend_data.set_displays_on(true);
        if !was_up {
            self.curtain_backlight(true);
        }
        self.backend_data.wake(Some(&self.remote_desktop.hidden.clone()));
    }

    /// The curtain's minute is up: the computer's displays dark again.
    fn remote_curtain_down(&mut self) {
        self.remote_desktop.curtain = None;
        if self.remote_desktop.darkens() {
            self.backend_data.set_displays_on(false);
        }
        self.curtain_backlight(false);
    }

    /// Tests: as if the curtain's minute were up.
    #[cfg(test)]
    pub(crate) fn test_curtain_time_up(&mut self) {
        if let Some(token) = self.remote_desktop.curtain.take() {
            self.handle.remove(token);
            self.remote_curtain_down();
        }
    }

    /// What the curtain says, its three lines.
    pub(crate) fn curtain_words(&self) -> CurtainWords {
        use olo_kit_base::words::{fill, lookup};
        let tr = |s: &'static str| lookup(s).unwrap_or(s);
        let device = &self.remote_desktop.device;
        let title = if self.lock.locked() { tr("{} is signing in") } else { tr("{} is using this computer") };
        let local = olo_kit_base::clock::local(self.remote_desktop.since);
        let time = olo_kit_base::clock::time(local.hour as u32, local.minute as u32, None, self.settings.clock.twenty_four_hour);
        let since = fill(tr("Connected over {} since {}."), &[&device.network, &time]);
        let action = if crate::desktop::greeter_session() { tr("Press Return to disconnect it.") } else { tr("Press Return to disconnect it and lock this computer.") };
        CurtainWords { title: title.to_owned(), name: device.name.clone(), since, action: action.to_owned() }
    }
}

/// What the curtain says: its title (a pattern the device's name goes
/// into), the line under it, and what to press.
#[derive(Clone, Debug, PartialEq)]
pub struct CurtainWords {
    pub title: String,
    pub name: String,
    pub since: String,
    pub action: String,
}

impl RemoteDesktop {
    /// What `output`, one of the computer's own displays, shows while the
    /// curtain is up: who is connected and how to end it (`words`, from
    /// `curtain_words`), over black.
    pub fn curtain_elements<R>(&mut self, renderer: &mut R, output: &Output, words: &CurtainWords) -> Vec<CustomRenderElements<R>>
    where
        R: Renderer + ImportMem,
        R::TextureId: Send + Clone + 'static,
    {
        let Some(mode) = output.current_mode() else { return Vec::new() };
        let size = output.current_transform().transform_size(mode.size);
        let scale = output.current_scale().fractional_scale();
        // (Its lines are cut to the display's width: a new mode at the same
        // scale needs a new picture.)
        let key = ((scale * 1000.0).round() as u64, size.w, words.clone());
        let name = output.name();
        if self.pictures.get(&name).is_none_or(|p| p.key != key)
            && let Some(pm) = curtain_picture(words, scale, size.w)
        {
            let (w, h) = (pm.width() as i32, pm.height() as i32);
            let buffer = MemoryRenderBuffer::from_slice(pm.data(), Fourcc::Abgr8888, SmithaySize::<i32, Buffer>::from((w, h)), 1, Transform::Normal, None);
            self.pictures.insert(name.clone(), Picture { key, buffer, size: (w, h) });
        }
        let mut out = Vec::new();
        if let Some(p) = self.pictures.get(&name) {
            let (w, h) = p.size;
            // A little above the middle, on whole pixels.
            let at = (((size.w - w) / 2) as f64, ((size.h - h) * 19 / 40) as f64);
            if let Some(e) = crate::render::picture(renderer, at.into(), &p.buffer, (w, h), None, Kind::Unspecified) {
                out.push(CustomRenderElements::Overlay(e));
            }
        }
        let id = self.ids.entry(name).or_insert_with(Id::new).clone();
        out.push(CustomRenderElements::Warm(SolidColorRenderElement::new(id, Rectangle::from_size(size), CommitCounter::default(), crate::lock::BACKGROUND, Kind::Unspecified)));
        out
    }
}

/// Note `code` going down or up in `held`. False where it can't be
/// made: one more than [`MOST_HELD`] down, or a release of something not
/// down (a key the device let go of twice, or held before it came).
fn held(held: &mut Vec<u32>, code: u32, pressed: bool) -> bool {
    match (pressed, held.iter().position(|c| *c == code)) {
        (true, Some(_)) => true,
        (true, None) if held.len() < MOST_HELD => {
            held.push(code);
            true
        }
        (true, None) => false,
        (false, Some(i)) => {
            held.swap_remove(i);
            true
        }
        (false, None) => false,
    }
}

/// The curtain's parts in points, from its design: the monitor's side,
/// the gaps under it and under each line, the lines' sizes.
const MONITOR: f32 = 48.0;
const UNDER_MONITOR: f32 = 14.0;
const UNDER_TITLE: f32 = 8.0;
const UNDER_SINCE: f32 = 16.0;
const TITLE: f32 = 16.0;
const LINE: f32 = 12.0;
/// The slate of a dark panel's icons, the primary and secondary inks on
/// black.
const SLATE: [u8; 4] = [0x8C, 0x9D, 0xB3, 0xFF];
const INK: [u8; 4] = [0xE9, 0xED, 0xF2, 0xFF];
const SECONDARY: [u8; 4] = [0x94, 0xA2, 0xB0, 0xFF];

/// The curtain's picture at `scale`: the monitor, then the lines, each
/// centred and cut short to fit `screen` pixels across (a long name in its
/// middle, so the title still says what is happening); whole device pixels.
pub(crate) fn curtain_picture(words: &CurtainWords, scale: f64, screen: i32) -> Option<Pixmap> {
    let s = scale as f32;
    let px = |pt: f32| (pt * s).round();
    let sizes = [TITLE * s, LINE * s, LINE * s];
    let bold = [true, false, false];
    let inks = [INK, SECONDARY, INK];
    let room = (screen as f32 - px(48.0)).max(px(160.0));
    let titled = |name: &str| olo_kit_base::words::fill(&words.title, &[&name]);
    let rest = crate::text::measure(&titled(""), sizes[0], true).ceil() as i32;
    let name = crate::text::middle(&words.name, sizes[0], true, room as i32 - rest);
    let lines: Vec<String> = [titled(&name), words.since.clone(), words.action.clone()].iter().enumerate().map(|(i, l)| crate::text::ellipsize(l, sizes[i], bold[i], room)).collect();
    let widest = lines.iter().enumerate().map(|(i, l)| crate::text::measure(l, sizes[i], bold[i]).ceil()).fold(px(MONITOR), f32::max);
    let width = (widest + px(8.0)) as u32;
    // Each line's box: its size and a quarter.
    let boxes = sizes.map(|size| (size * 1.25).ceil());
    let tops = {
        let t0 = px(MONITOR) + px(UNDER_MONITOR);
        let t1 = t0 + boxes[0] + px(UNDER_TITLE);
        let t2 = t1 + boxes[1] + px(UNDER_SINCE);
        [t0, t1, t2]
    };
    let height = (tops[2] + boxes[2]).ceil() as u32;
    let mut pm = Pixmap::new(width, height)?;
    draw_monitor(&mut pm, ((width as f32 - px(MONITOR)) / 2.0).round(), 0.0, s);
    for (i, line) in lines.iter().enumerate() {
        let w = crate::text::measure(line, sizes[i], bold[i]);
        let top = crate::text::top_for_centre(tops[i] + boxes[i] / 2.0, sizes[i], bold[i]);
        crate::text::draw(&mut pm, line, ((width as f32 - w) / 2.0).round(), top, (sizes[i], scale), bold[i], inks[i]);
    }
    Some(pm)
}

/// The slate monitor in a [`MONITOR`]-point square at (x, y): its screen
/// a frame, its neck and its foot, edges on whole device pixels.
fn draw_monitor(pm: &mut Pixmap, x: f32, y: f32, s: f32) {
    let at = |v: f32| (v * s).round();
    let rect = |pb: &mut PathBuilder, l: f32, t: f32, r: f32, b: f32| {
        if let Some(rect) = tiny_skia::Rect::from_ltrb(x + at(l), y + at(t), x + at(r), y + at(b)) {
            pb.push_rect(rect);
        }
    };
    let mut pb = PathBuilder::new();
    // The screen: a frame 3.75 points thick round its glass.
    rect(&mut pb, 4.5, 7.0, 43.5, 33.5);
    rect(&mut pb, 8.25, 10.75, 39.75, 29.75);
    // The neck and the foot.
    rect(&mut pb, 19.5, 33.5, 28.5, 37.5);
    rect(&mut pb, 13.5, 37.5, 34.5, 40.5);
    let Some(path) = pb.finish() else { return };
    let mut paint = Paint::default();
    paint.set_color_rgba8(SLATE[0], SLATE[1], SLATE[2], SLATE[3]);
    paint.anti_alias = false;
    pm.fill_path(&path, &paint, FillRule::EvenOdd, tiny_skia::Transform::identity(), None);
}

#[cfg(all(test, feature = "udev"))]
#[test]
fn takeover_forgets_the_computers_modifier_keys() {
    use crate::{
        asus_keys::{KEY_LEFTMETA, N_KEY, Route},
        keymap::swap_alt_super,
        test_panels::{Rig, isolated},
    };

    isolated("remote_desktop::takeover_forgets_the_computers_modifier_keys", || {
        let mut rig = Rig::start();
        let state = &mut rig.state;
        let keys = &mut state.asus_rows;
        assert!(keys.add("laptop".into(), N_KEY, 0x0b05));
        // Both keyboards hold Alt at the seat. The laptop swaps Alt and Super.
        const ALT: u32 = 56;
        assert_eq!(keys.route(|| "external".into(), ALT, true, 0, true, |k| k), Route::Modifier(ALT));
        assert_eq!(keys.route(|| "laptop".into(), KEY_LEFTMETA, true, 100, true, swap_alt_super), Route::Swallow);
        assert_eq!(keys.route(|| "laptop".into(), ALT, true, 200, true, swap_alt_super), Route::Modifier(KEY_LEFTMETA));

        state.remote_desktop.phase = Phase::On;
        state.remote_take_console();
        for key in [ALT, KEY_LEFTMETA, ALT] {
            assert!(state.remote_console_input(Some((key, false)), false));
        }
        state.remote_desktop.phase = Phase::Off;
        assert!(!state.remote_console_input(Some((ALT, true)), false));
        let keys = &mut state.asus_rows;
        assert!(keys.has_asus());
        for pressed in [true, false] {
            assert_eq!(keys.route(|| "external".into(), ALT, pressed, 800, true, |k| k), Route::Modifier(ALT));
            assert_eq!(keys.route(|| "laptop".into(), ALT, pressed, 900, true, swap_alt_super), Route::Modifier(KEY_LEFTMETA));
        }
        // This P must not pair with the Super from before the takeover.
        assert_eq!(keys.route(|| "laptop".into(), 25, true, 1100, true, swap_alt_super), Route::Pass);
        for pressed in [true, false] {
            assert_eq!(keys.route(|| "laptop".into(), KEY_LEFTMETA, pressed, 2000, true, swap_alt_super), Route::Modifier(ALT));
        }
    });
}
