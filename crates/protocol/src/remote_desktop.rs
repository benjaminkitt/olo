//! Remote Desktop's private socket (issue #152): how
//! `olo-remote-desktop`, the person's own Remote Desktop service, asks
//! app_server for the display a connected device sees (`REMOTE-1`) and
//! gives it the device's keys and pointer.
//!
//! Only the app_server that holds the seat offers the socket, never a
//! test desktop or an Agent Screen, and it takes one client at a time.
//! That client is the service, either a program that the session which
//! started app_server started too, or a process of the person's
//! `olo-remote-desktop.service`. In both cases it runs
//! `olo-remote-desktop` from beside app_server, as the same user.
//! Anyone else is refused. One JSON line goes each way per message, as
//! on app_server's IPC.
//!
//! The order of what happens is the security story:
//!
//! - On `Enter`, app_server locks the session and holds off the
//!   computer's own keyboard, pointer and touch. It puts its displays to
//!   sleep and adds REMOTE-1 with every window on it. Only then does it
//!   answer `Entered`. The service captures REMOTE-1 after that, never
//!   before.
//! - When the socket closes for any reason, or on `Leave`, app_server
//!   locks the session, gives the windows back to the computer's
//!   displays, removes REMOTE-1 and lets the computer's input through to
//!   the lock screen.
//!
//! Before sign-in the login screen's app_server takes the device instead
//! (`olo_greet::remote`). It has no socket in a runtime folder: it
//! inherits a listening socket from `olo-login` ([`LISTEN_FD_ENV`]),
//! which only root can reach, and `olo-login` passes each connection on
//! to the person's service. The first line on such a connection is
//! [`Said::Capture`], with a Wayland connection of the service's own
//! beside it: the service can't reach the login screen's direct socket,
//! which is in another account's runtime folder.

use std::{
    io::{self, IoSlice, IoSliceMut},
    mem::MaybeUninit,
    os::fd::{AsFd, OwnedFd},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

/// The display a connected device sees.
pub const OUTPUT: &str = "REMOTE-1";
/// The program that may connect: beside app_server.
pub const PROGRAM: &str = "olo-remote-desktop";
/// The person's systemd user unit that runs it before sign-in.
pub const UNIT: &str = "olo-remote-desktop.service";

/// REMOTE-1 is never smaller than this, in points.
pub const LEAST_POINTS: (u32, u32) = (1280, 800);
/// REMOTE-1 is never larger than this, in pixels.
pub const MOST_PIXELS: (u32, u32) = (3840, 2160);

/// Where app_server offers the socket, in the runtime folder (mode 0600).
pub fn socket(runtime: &Path, display: &str) -> PathBuf {
    runtime.join(format!("olo-{display}-remote"))
}

/// The note in the runtime folder that a remote session holds `display`,
/// with the session's process id in it. An app_server of that session
/// that starts and finds it comes back locked, dark and held. app_server
/// writes it as a device enters; `olo-session` writes it before the first
/// app_server of a session signed in to over Remote Desktop.
pub fn restart_marker(runtime: &Path, display: &str) -> PathBuf {
    runtime.join(format!("olo-remote-{display}"))
}

/// The display whose socket `path` is ([`socket`]'s name read back).
pub fn display_of(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    name.strip_prefix("olo-")?.strip_suffix("-remote").filter(|d| !d.is_empty()).map(str::to_owned)
}

/// The descriptor of the listening socket the login screen's app_server
/// inherits from `olo-login` (through `olo-session`).
pub const LISTEN_FD_ENV: &str = "OLO_REMOTE_DESKTOP_FD";
/// Set by `olo-login` for a session begun from a login at the login
/// screen over Remote Desktop: its first app_server starts dark and held,
/// waiting for the service.
pub const HELD_ENV: &str = "OLO_REMOTE_HELD";

/// Who is connected, as the computer tells the person at it (the
/// curtain on its own displays).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    /// Its name from Tailscale, else its address. Never the name an RDP
    /// client claims for itself.
    pub name: String,
    /// The network it came over, as Remote Desktop's panel names it
    /// ("Tailscale", "Wi-Fi “Harbor”").
    pub network: String,
}

/// REMOTE-1's size in pixels and its scale.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Size {
    pub width: u32,
    pub height: u32,
    pub scale: f64,
}

impl Size {
    /// The size REMOTE-1 takes for what a device asked: its scale rounded
    /// to 1, 1.25, 1.5, 1.75 or 2, at least [`LEAST_POINTS`] (a smaller
    /// scale first, then more pixels in the same shape), at most
    /// [`MOST_PIXELS`] (a smaller scale again where fewer pixels leave
    /// too few points), each side even. A shape that no size within both
    /// has (a strip one pixel high) takes the nearest that one does.
    pub fn fitted(self) -> Size {
        let scale = if self.scale.is_finite() { ((self.scale * 4.0).round() / 4.0).clamp(1.0, 2.0) } else { 1.0 };
        let (mut w, mut h) = (self.width.max(1) as f64, self.height.max(1) as f64);
        let (least_w, least_h) = (LEAST_POINTS.0 as f64, LEAST_POINTS.1 as f64);
        let (most_w, most_h) = (MOST_PIXELS.0 as f64, MOST_PIXELS.1 as f64);
        (w, h) = (w.max(h * least_w / most_h), h.max(w * least_h / most_w));
        let mut scale = scale;
        while scale > 1.0 && (w / scale < least_w || h / scale < least_h) {
            scale -= 0.25;
        }
        let grow = (least_w * scale / w).max(least_h * scale / h).max(1.0);
        (w, h) = (w * grow, h * grow);
        let shrink = (w / most_w).max(h / most_h).max(1.0);
        (w, h) = (w / shrink, h / shrink);
        let even = |v: f64, most: u32| ((v.round() as u32).div_ceil(2) * 2).min(most);
        let (width, height) = (even(w, MOST_PIXELS.0), even(h, MOST_PIXELS.1));
        while scale > 1.0 && (f64::from(width) / scale < least_w || f64::from(height) / scale < least_h) {
            scale -= 0.25;
        }
        Size { width, height, scale }
    }
}

/// What the service asks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Ask {
    /// A device has passed the Remote Desktop password: lock the session,
    /// hold off the computer's own input, darken its displays and add
    /// REMOTE-1 at `size`. Answered with `Entered` once it is all done.
    Enter { device: Device, size: Size },
    /// The device's display changed size (Display Control). Answered
    /// with `Resized`.
    Resize { size: Size },
    /// The device's keys and pointer, in order.
    Input { events: Vec<Input> },
    /// The device has gone. Closing the socket does the same.
    Leave,
}

/// One of the device's keys or pointer movements.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Input {
    /// The pointer to (x, y) in REMOTE-1's pixels.
    Pointer { x: f64, y: f64 },
    /// An evdev button (0x110 left, 0x111 right, 0x112 middle, 0x113 and
    /// 0x114 back and forward).
    Button { button: u32, pressed: bool },
    /// An evdev key, typed on the session's own keyboard layout.
    Key { key: u32, pressed: bool },
    /// A character by its keysym, for devices that send characters
    /// rather than keys (phones and tablets).
    Keysym { keysym: u32, pressed: bool },
    /// A wheel turned by whole notches (positive: down, right).
    Wheel { dx: i32, dy: i32 },
}

/// What app_server tells the service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Said {
    /// The login screen's first line on a connection, with a Wayland
    /// connection to it beside it (SCM_RIGHTS): REMOTE-1 is captured over
    /// that once `Entered`. A plain client of the login screen, made for
    /// this connection alone, and closed with it.
    Capture,
    /// REMOTE-1 is there at `size`, the session locked and the computer's
    /// own input held off: capture it now.
    Entered { size: Size },
    /// REMOTE-1 now has `size`.
    Resized { size: Size },
    /// Whether the session is locked: after `Entered`, and whenever it
    /// changes while a device is connected.
    Locked { locked: bool },
    /// app_server ended the remote session itself: disconnect the device.
    Ended { why: Ending },
    /// The request can't be done (`message` says why). A refused
    /// connection gets this before the socket closes.
    Refused { message: String },
}

/// Why app_server ended a remote session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ending {
    /// Someone pressed Return at the computer.
    Console,
}

/// The port Remote Desktop answers on (RDP's own; there is no other).
pub const PORT: u16 = 3389;

/// A network Remote Desktop can answer on, as Listen On names it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Network {
    /// The computer's Tailscale address (its interface, or an address in
    /// Tailscale's ranges).
    Tailscale,
    /// One Wi-Fi network, by its name: ticked at home, it answers nowhere
    /// else.
    Wifi { ssid: String },
    /// Any wired link.
    Ethernet,
}

/// The person's choices for Remote Desktop
/// (`~/.config/olo/remote-desktop.json`): Preferences writes them, the
/// service follows them. An upgrade from a release without the file
/// finds Remote Desktop off.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// “Allow Remote Desktop connections to this computer”.
    pub enabled: bool,
    /// The networks ticked under Listen On. None until the person first
    /// chooses: Tailscale, where there is one.
    pub networks: Option<Vec<Network>>,
    /// “Allow connections before sign-in”.
    pub before_sign_in: bool,
    /// “Play sound on the other device”.
    pub sound: bool,
    /// “Share the clipboard’s text”.
    pub clipboard: bool,
    /// “Keep this computer awake while Remote Desktop is on”.
    pub keep_awake: bool,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings { enabled: false, networks: None, before_sign_in: false, sound: true, clipboard: true, keep_awake: true }
    }
}

impl Settings {
    pub fn path() -> PathBuf {
        olo_xdg::config_dir().join("remote-desktop.json")
    }

    /// The choices in the file, or the defaults where it is missing or
    /// unreadable.
    pub fn load() -> Settings {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &Path) -> Settings {
        Self::read_from(path).unwrap_or_default()
    }

    /// The choices in the file, the defaults when there is none, and Err
    /// when it can't be read or isn't settings: for a change that must
    /// start from what the person chose (`olo-remote-desktop --off`).
    pub fn read_from(path: &Path) -> io::Result<Settings> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Settings::default()),
            Err(e) => Err(e),
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&Self::path())
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        save_json(path, self)
    }

    /// The networks ticked: the first choice, Tailscale, until the
    /// person makes one.
    pub fn ticked(&self) -> Vec<Network> {
        self.networks.clone().unwrap_or_else(|| vec![Network::Tailscale])
    }
}

/// Where the service keeps its certificate, its recent connections and
/// its sound marker (`~/.local/state/olo/remote-desktop`).
pub fn kept_dir() -> PathBuf {
    olo_xdg::state_dir().join("remote-desktop")
}

/// What NLA checks before sign-in, while the keyring is closed: the
/// Remote Desktop password's NT hash, readable by the person alone
/// (`kept_dir()/nla`). Only while “Allow connections before sign-in” is
/// on.
pub fn nla_path() -> PathBuf {
    kept_dir().join("nla")
}

/// Send one line on `socket` with descriptor `pass` beside it
/// (SCM_RIGHTS), all at once.
pub fn send_with_fd(socket: impl AsFd, line: &[u8], pass: impl AsFd) -> io::Result<()> {
    use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
    let pass = [pass.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = SendAncillaryBuffer::new(&mut space);
    if !ancillary.push(SendAncillaryMessage::ScmRights(&pass)) {
        return Err(io::Error::other("no room for the descriptor"));
    }
    let n = rustix::net::sendmsg(socket, &[IoSlice::new(line)], &mut ancillary, SendFlags::NOSIGNAL)?;
    if n != line.len() {
        return Err(io::Error::new(io::ErrorKind::WriteZero, "the line went in part"));
    }
    Ok(())
}

/// Read one line (up to `\n`, which is left off) from `socket`, a byte at
/// a time so nothing after it is taken, and the descriptor that came with
/// it, close-on-exec. For a peer that sends nothing more until it is
/// answered. Blocks as the socket does (its read timeout is the hang
/// guard).
pub fn read_line_with_fd(socket: impl AsFd, most: usize) -> io::Result<(Vec<u8>, Option<OwnedFd>)> {
    use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags};
    let socket = socket.as_fd();
    let mut line = Vec::new();
    let mut passed: Option<OwnedFd> = None;
    loop {
        let mut byte = [0u8; 1];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut ancillary = RecvAncillaryBuffer::new(&mut space);
        let msg = rustix::net::recvmsg(socket, &mut [IoSliceMut::new(&mut byte)], &mut ancillary, RecvFlags::CMSG_CLOEXEC)?;
        for part in ancillary.drain() {
            if let RecvAncillaryMessage::ScmRights(fds) = part {
                for fd in fds {
                    // (One descriptor a line; any more are closed here.)
                    if passed.is_none() {
                        passed = Some(fd);
                    }
                }
            }
        }
        if msg.bytes == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if byte[0] == b'\n' {
            return Ok((line, passed));
        }
        if line.len() >= most {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "a line too long"));
        }
        line.push(byte[0]);
    }
}

/// What the service is doing, for Preferences, Deskbar and `olo
/// remote-desktop status` to read (`$XDG_RUNTIME_DIR/olo-remote-desktop.json`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// The service's process. A file whose process has gone is read as
    /// off.
    pub pid: u32,
    pub status: Status,
    /// The addresses it answers on now.
    pub listening: Vec<Listening>,
    /// Every network the computer is on now, ticked or not, for Listen
    /// On's rows.
    pub networks: Vec<Present>,
    /// This computer's name on Tailscale ("studio.tail1a2b.ts.net").
    pub tailscale_name: Option<String>,
    /// The account's user name, which a device signs in with.
    pub user: String,
    /// The certificate's SHA-256, as `AA:BB:…`.
    pub fingerprint: Option<String>,
    /// The device connected, if one is.
    pub connected: Option<Connected>,
    /// The Remote Desktop password could not be read from the keyring.
    pub password_unreadable: bool,
    /// “Allow connections before sign-in” is ticked, but its service
    /// (`olo-remote-desktop.service`) couldn't be started or has stopped, or
    /// the password's file for it couldn't be written, so the session's
    /// copy answers instead and nothing answers before sign-in. Only the
    /// session's copy sets it, and it is false again once the unit serves
    /// or the box is unticked.
    pub before_sign_in_failed: bool,
}

/// Whether Remote Desktop answers, and why not.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Status {
    /// Turned off: nothing listens.
    #[default]
    Off,
    /// On, with no network ticked.
    NoNetwork,
    /// On, and no ticked network is here now (Tailscale not connected).
    Waiting { network: Network },
    /// On, answering on `State::listening`.
    Listening,
    /// On, and a ticked network's address can't be listened on.
    CantListen { address: String, why: CantListen },
    /// On, and nothing listens because no password can be checked: the
    /// Remote Desktop password or the certificate can't be read.
    CantStart { why: CantStart },
    /// This kind of screen (an Agent Screen, a test desktop) has no
    /// Remote Desktop.
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CantListen {
    /// Another program has the port.
    PortTaken,
    /// Anything else the system refused.
    Refused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CantStart {
    /// The keyring is locked or can't be read (`State::password_unreadable`
    /// says the same), or, before sign-in, the password's file isn't there.
    Password,
    /// The certificate or its key can't be read or made.
    Certificate,
}

/// An address Remote Desktop answers on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listening {
    pub network: Network,
    pub address: String,
}

/// A network the computer is on now, with its addresses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Present {
    pub network: Network,
    pub addresses: Vec<String>,
}

/// The device connected now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connected {
    /// This connection's own number, the same as its row's in
    /// [`Recent`] (`Connection::id`). The lock screen names it with each
    /// wrong password ([`tell_wrong_at_lock`]).
    #[serde(default)]
    pub id: u64,
    /// Its name from Tailscale, else its address.
    pub name: String,
    pub address: String,
    pub network: Network,
    /// When it passed the Remote Desktop password (seconds since the
    /// epoch).
    pub since: u64,
    /// The computer's speakers are silent now: its sound plays on the
    /// device, or nowhere because the device asked for none or opened no
    /// sound channel (design 4.12). False while “Play sound on the other
    /// device” is unticked, while the device asked for the sound to stay at
    /// the computer, and at the login screen.
    #[serde(default)]
    pub speakers_silent: bool,
    /// Whether this connection can take the computer's sound as soon as
    /// “Play sound on the other device” is ticked: false when the device
    /// asked for the sound to stay at the computer, or for none. While it
    /// can't, a ticked box waits for the next connection. (Clipboard text
    /// always follows its box at once.)
    #[serde(default = "yes")]
    pub takes_sound: bool,
}

fn yes() -> bool {
    true
}

impl State {
    pub fn path() -> PathBuf {
        crate::runtime::dir().join("olo-remote-desktop.json")
    }

    /// What the service published, if its process is still there; off
    /// otherwise.
    pub fn load() -> State {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &Path) -> State {
        let state: State = std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        if state.pid != 0 && Path::new("/proc").join(state.pid.to_string()).exists() { state } else { State::default() }
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        save_json(path, self)
    }
}

/// The connections of late, newest last
/// (`~/.local/state/olo/remote-desktop/recent.json`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Recent {
    pub connections: Vec<Connection>,
}

/// One connection, or one refusal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connection {
    /// A connection's own number ([`Connected::id`]), so its row is found
    /// again when it ends. 0 on a row of wrong passwords or a refusal, and
    /// on rows from before numbers were kept.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub id: u64,
    /// When (seconds since the epoch).
    pub at: u64,
    /// Its name from Tailscale, else its address.
    pub from: String,
    pub address: String,
    pub network: Network,
    /// When it ended, once it has.
    #[serde(default)]
    pub ended: Option<u64>,
    /// Why it was turned away, if it was.
    #[serde(default)]
    pub refused: Option<Refusal>,
    /// It never reached a session: it came before sign-in and ended at the
    /// login screen, or it was turned away (`turned_away`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub did_not_sign_in: bool,
    /// It passed the Remote Desktop password and was turned away before it
    /// was given a screen: the device before it didn't give the computer
    /// back, or, before sign-in, `olo-login` gave no login screen (another
    /// device was there, there is no Olo session to sign in to, or it
    /// couldn't be reached). Its row says it didn't sign in, and no notice
    /// says it was connected.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub turned_away: bool,
    /// Wrong passwords given without passing, on a row of their own
    /// (“3 failed sign-ins”); the fifth makes the refusal's row instead.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failed: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// Five wrong passwords: its address is refused for ten minutes.
    WrongPasswords,
    /// It passed the Remote Desktop password before sign-in while someone
    /// else was signed in at the computer.
    SomeoneSignedIn,
}

impl Recent {
    /// The most kept.
    pub const MOST: usize = 200;

    pub fn path() -> PathBuf {
        kept_dir().join("recent.json")
    }

    pub fn load() -> Recent {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &Path) -> Recent {
        Self::read_from(path).unwrap_or_default()
    }

    /// The connections in the file, none when there is no file, and Err
    /// when it can't be read or isn't connections: for a change that must
    /// start from what is there, so a file that can't be read now isn't
    /// written over with less.
    pub fn read_from(path: &Path) -> io::Result<Recent> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Recent::default()),
            Err(e) => Err(e),
        }
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        save_json(path, self)
    }
}

/// When the person last came back to the computer: unlocked it with no
/// device connected, or signed in (seconds since the epoch, in
/// `kept_dir()/seen`). The lock screen's line and the notices tell of
/// the connections and refusals since.
pub fn seen_path() -> PathBuf {
    kept_dir().join("seen")
}

/// The mark in `path` ([`seen_path`]), if there is one.
pub fn seen_at(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// The person came back to the computer at `at`.
pub fn mark_seen(path: &Path, at: u64) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("new");
    std::fs::write(&tmp, at.to_string())?;
    std::fs::rename(tmp, path)
}

/// Where the lock screen tells the service of each wrong password while
/// a device is connected: a line added for each, naming the connection
/// that was there when the password was typed ([`Connected::id`]), so
/// none is lost however quickly they come and none counts against a
/// device that connected later (`$XDG_RUNTIME_DIR/olo-remote-desktop-wrong`).
/// The service counts them against that device, as it counts its own.
pub fn lock_wrong_path() -> PathBuf {
    crate::runtime::dir().join("olo-remote-desktop-wrong")
}

/// Tell the service of a wrong password at the lock screen, typed while
/// connection `connection` was there ([`lock_wrong_path`]). Only a wrong
/// password counts: never a refusal for another reason (an expired
/// account, a locked one).
pub fn tell_wrong_at_lock(path: &Path, connection: u64) -> std::io::Result<()> {
    use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _};
    // (One write of one line: appends of a line this short never mix.)
    std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(path)?.write_all(format!("{connection}\n").as_bytes())
}

/// The wrong passwords the lock screen told of after byte `from` of
/// `path` ([`lock_wrong_path`]), each by the connection it was typed
/// against, and where the next read starts: after the last whole line, so
/// a line still being written is read next time.
pub fn wrong_at_lock_since(path: &Path, from: u64) -> (Vec<u64>, u64) {
    use std::io::{Read as _, Seek as _};
    let Ok(mut f) = std::fs::File::open(path) else { return (Vec::new(), 0) };
    let len = f.metadata().map_or(0, |m| m.len());
    // (Shorter than when last read: made again, so read from its start.)
    let from = if len < from { 0 } else { from };
    let mut text = Vec::new();
    if f.seek(io::SeekFrom::Start(from)).is_err() || f.take(1 << 20).read_to_end(&mut text).is_err() {
        return (Vec::new(), from);
    }
    let whole = text.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let ids = text[..whole].split(|&b| b == b'\n').filter_map(|l| std::str::from_utf8(l).ok()?.trim().parse().ok()).collect();
    (ids, from + whole as u64)
}

/// Where Preferences tells the service that it has stored a new Remote
/// Desktop password in the keyring, so the service reads it again
/// (`$XDG_RUNTIME_DIR/olo-remote-desktop-password`). Only the moment it
/// changed is written, never the password.
pub fn new_password_path() -> PathBuf {
    crate::runtime::dir().join("olo-remote-desktop-password")
}

/// Tell the service of a new password ([`new_password_path`]).
pub fn tell_new_password(path: &Path) -> std::io::Result<()> {
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let tmp = path.with_extension("new");
    std::fs::write(&tmp, at.to_string())?;
    std::fs::rename(tmp, path)
}

/// Written whole and then moved into place, so a reader never sees half.
fn save_json(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.new");
    std::fs::write(&tmp, serde_json::to_vec(value).map_err(std::io::Error::other)?)?;
    std::fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fit(width: u32, height: u32, scale: f64) -> (u32, u32, f64) {
        let s = Size { width, height, scale }.fitted();
        (s.width, s.height, s.scale)
    }

    // What a device's display gets: its own size where that is room
    // enough, a scale that leaves 1280 × 800 points, never a larger
    // picture than 4K.
    #[test]
    fn a_devices_display_gets_room_for_the_desktop() {
        assert_eq!(fit(2880, 1800, 2.0), (2880, 1800, 2.0), "a MacBook's display as it is");
        assert_eq!(fit(1920, 1080, 1.3), (1920, 1080, 1.25), "the scale rounded to a quarter");
        assert_eq!(fit(1920, 1200, 2.0), (1920, 1200, 1.5), "2x would leave 960 × 600 points");
        assert_eq!(fit(1024, 768, 1.0), (1280, 960, 1.0), "too small: more pixels in the same shape");
        assert_eq!(fit(5120, 2880, 2.0), (3840, 2160, 2.0), "a 5K display sent as 4K");
        assert_eq!(fit(1365, 1025, 1.0), (1366, 1026, 1.0), "each side even, for the encoder");
        assert_eq!(fit(1920, 1080, f64::NAN), (1920, 1080, 1.0), "no scale given");
        assert_eq!(fit(5120, 1600, 2.0), (3840, 1200, 1.5), "sent as 4K wide, 2x would leave 600 points high");
        assert_eq!(fit(1, 8192, 1.0), (1280, 2160, 1.0), "a line of pixels: as tall and narrow as can be");
        assert_eq!(fit(8192, 1, 2.0), (3840, 800, 1.0), "a strip: as wide and low as can be");
    }
}
