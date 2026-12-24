//! Remote Desktop before sign-in (issue #152): how the person's own
//! `olo-remote-desktop` reaches the login screen through `olo-login`.
//!
//! One person per computer may connect before sign-in. An administrator
//! enrols them once, which writes their user name in a file only root
//! can change ([`ENROLLED`]). Their service, a systemd user unit, asks
//! on [`SOCKET`] for the login screen once a device has passed the
//! Remote Desktop password ([`ToLogin`]). `olo-login` checks the
//! caller's user by the socket's peer credentials against the enrolled
//! name, and refuses anyone else. It connects to the listening socket
//! the login screen's app_server inherited from it, which only root can
//! reach, and passes that connection to the service with
//! [`FromLogin::Attached`]. It passes sockets and counts, and never reads
//! the Remote Desktop password.
//!
//! While a device is attached, the login screen offers the enrolled
//! person alone and Olo's session alone ([`crate::sessions::OLO`], the
//! one with Olo's socket for the device), and `olo-login` begins no
//! login for anyone else and starts no other session. Each wrong
//! password is told to the service ([`FromLogin::WrongPassword`]),
//! which counts it toward its limit; a refusal of the account after a
//! right password isn't one. When the person's password passes,
//! `olo-login` starts their session held (`OLO_REMOTE_HELD=1`), and
//! once it has started says [`FromLogin::SignedIn`] for the service to
//! carry the device into it.
//!
//! The login screen's app_server goes before that (the greeter quits
//! for the person's session), so the end of the connection to it never
//! says by itself how the device's time at the login screen ended:
//! `olo-login`'s connection does, with [`FromLogin::SignedIn`], or by
//! closing without it when the device is let go (the login screen gone,
//! or the session failing to start).

use std::{
    io,
    os::{
        fd::{AsRawFd, BorrowedFd},
        unix::fs::MetadataExt,
    },
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

/// Where `olo-login` answers the person's service.
pub const SOCKET: &str = "/run/olo-login/remote-desktop.sock";
/// Where the login screen's app_server listens for `olo-login` alone
/// (root's, mode 0600). Made again for each of the login screen's
/// sessions, which inherits it.
pub const GREETER_SOCKET: &str = "/run/olo-login/remote-greeter.sock";
/// The enrolled person's user name, under the system's root (root's,
/// mode 0644).
pub const ENROLLED: &str = "etc/olo/remote-desktop-before-sign-in";
/// The longest line either side sends.
pub const MOST_LINE: usize = 4096;
/// The descriptor of the login screen's listening socket, in its
/// session's environment; and the mark of a session begun from a login
/// over Remote Desktop. The same names as `olo_protocol::remote_desktop`'s,
/// which `olo-session` and app_server read.
pub const LISTEN_FD_ENV: &str = "OLO_REMOTE_DESKTOP_FD";
pub const HELD_ENV: &str = "OLO_REMOTE_HELD";

/// The person enrolled to connect before sign-in, from `root`'s
/// [`ENROLLED`]. With `strict` (the system's own) only a file that root
/// owns and nobody else may write counts.
pub fn enrolled(root: &Path, strict: bool) -> Option<String> {
    let path = enrolled_path(root);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || (strict && (meta.uid() != 0 || meta.mode() & 0o022 != 0)) {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    let name = text.lines().next()?.trim();
    valid_name(name).then(|| name.to_owned())
}

pub fn enrolled_path(root: &Path) -> PathBuf {
    root.join(ENROLLED)
}

/// A user name as Linux takes one: letters, digits, `_`, `-` and `.`,
/// at most 32, never starting with `-`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 32 && !name.starts_with('-') && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

/// The device at the login screen, as the login screen names it: its
/// name from Tailscale, else its address, and the network it came over.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDevice {
    pub name: String,
    pub network: String,
}

/// What the person's service asks `olo-login`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToLogin {
    /// `device` has passed the Remote Desktop password: the login screen,
    /// please. The connection stays open while the device is there.
    LoginScreen { device: RemoteDevice },
}

/// What `olo-login` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromLogin {
    /// A connection to the login screen's app_server goes with this line
    /// (SCM_RIGHTS).
    Attached,
    /// No login screen for this device, and why. The connection closes.
    Refused { why: Refusal },
    /// A wrong password at the login screen.
    WrongPassword,
    /// The person's password passed and their session has started, held
    /// for the device. The connection closes after this.
    SignedIn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// The caller isn't the enrolled person, or nobody is enrolled.
    NotEnrolled,
    /// Someone is signed in at the computer.
    SomeoneSignedIn,
    /// The login screen isn't up, or can't be reached.
    NoLoginScreen,
    /// Another device is at the login screen, or a sign-in there is
    /// starting its session.
    Busy,
    /// There's no Olo session to sign in to ([`crate::sessions::OLO`]):
    /// a device signs in to nothing else.
    NoOloSession,
}

/// One line, `\n` added.
pub fn line(value: &impl Serialize) -> Vec<u8> {
    let mut line = serde_json::to_vec(value).unwrap_or_default();
    line.push(b'\n');
    line
}

/// Send `line` on `socket` with descriptor `pass` beside it (SCM_RIGHTS),
/// all at once or not at all.
pub fn send_with_fd(socket: BorrowedFd<'_>, line: &[u8], pass: BorrowedFd<'_>) -> io::Result<()> {
    let fd = pass.as_raw_fd();
    let space = unsafe { libc::CMSG_SPACE(size_of::<libc::c_int>() as u32) } as usize;
    let mut control = vec![0u8; space];
    let mut iov = libc::iovec { iov_base: line.as_ptr() as *mut libc::c_void, iov_len: line.len() };
    // SAFETY: a zeroed msghdr is valid; it points at our buffers, which
    // outlive the call, and the one control message is written within
    // `control` by the CMSG macros.
    let sent = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(size_of::<libc::c_int>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::c_int>(), fd);
        libc::sendmsg(socket.as_raw_fd(), &msg, libc::MSG_NOSIGNAL)
    };
    match sent {
        n if n < 0 => Err(io::Error::last_os_error()),
        n if n as usize != line.len() => Err(io::Error::new(io::ErrorKind::WriteZero, "the line went in part")),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Invariant 12 (#152): only the enrolled person may reach the login
    // screen, and only root can name them. A file that someone else
    // could have written names nobody.
    #[test]
    fn only_a_root_owned_file_names_the_enrolled_person() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = PathBuf::from(format!("/var/tmp/olo-greet-enrolled-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(enrolled(&dir, false), None, "nobody until enrolled");
        let path = enrolled_path(&dir);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "sam\n").unwrap();
        assert_eq!(enrolled(&dir, false).as_deref(), Some("sam"));
        // (Others may write it: refused whoever owns it, root too, so
        // this holds whoever runs the test.)
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o646)).unwrap();
        assert_eq!(enrolled(&dir, true), None, "a file others may write names nobody");
        // SAFETY: geteuid has no failure.
        if unsafe { libc::geteuid() } != 0 {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(enrolled(&dir, true), None, "a file root doesn't own names nobody");
        }
        std::fs::write(&path, "-rf\n").unwrap();
        assert_eq!(enrolled(&dir, false), None, "not a user name");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
