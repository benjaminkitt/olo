//! One bounded request and reply per connection. Neither peer waits on a kit looper.

use anyhow::{Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

const VERSION: u32 = 1;
const MAX: usize = 1024 * 1024;

pub fn local_pid(socket: &UnixStream) -> Result<libc::pid_t> {
    let mut uid = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the socket stays open while getsockopt writes up to len
    // bytes. Read the credentials only on a complete successful result.
    let code = unsafe { libc::getsockopt(socket.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, uid.as_mut_ptr().cast(), &mut len) };
    ensure!(code == 0 && len as usize == size_of::<libc::ucred>(), "Could not identify the requesting app.");
    let peer = unsafe { uid.assume_init() };
    ensure!(peer.pid > 0 && peer.uid == unsafe { libc::geteuid() }, "The editor and the requester must belong to the same account.");
    Ok(peer.pid)
}

pub fn configure(stream: &UnixStream) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(8)))?;
    stream.set_write_timeout(Some(Duration::from_secs(8)))?;
    Ok(())
}

pub fn send<T: Serialize>(mut stream: &UnixStream, payload: &T) -> Result<()> {
    write_packet(&mut stream, payload)
}

pub fn write_packet<T: Serialize>(stream: &mut impl Write, payload: &T) -> Result<()> {
    let bytes = serde_json::to_vec(payload)?;
    ensure!(bytes.len() <= MAX, "Message exceeds the 1 MiB limit.");
    stream.write_all(&VERSION.to_be_bytes())?;
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(&bytes)?;
    stream.flush()?;
    Ok(())
}

pub fn receive<T: DeserializeOwned>(mut stream: &UnixStream) -> Result<T> {
    read_packet(&mut stream)
}

pub fn read_packet<T: DeserializeOwned>(stream: &mut impl Read) -> Result<T> {
    let mut word = [0; 4];
    stream.read_exact(&mut word)?;
    ensure!(u32::from_be_bytes(word) == VERSION, "Incompatible otalk host. Close the older host and retry.");
    stream.read_exact(&mut word)?;
    let len = u32::from_be_bytes(word) as usize;
    ensure!(len <= MAX, "Message exceeds the 1 MiB limit.");
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Check for a full hangup, optionally waiting for a provider. A caller
/// can finish writing and still read its reply. The listener shuts down
/// when the last workspace exits, even if the app stays to serve the clipboard.
pub fn connected(caller: &UnixStream, listener: &impl AsRawFd, wait: Option<(&UnixStream, Instant)>) -> Result<(), String> {
    monitor(caller, listener.as_raw_fd(), wait)
}

pub fn reviewing(caller: &UnixStream, wait: Option<(&UnixStream, Instant)>) -> Result<()> {
    monitor(caller, -1, wait).map_err(anyhow::Error::msg)
}

fn monitor(caller: &UnixStream, listener: std::os::fd::RawFd, wait: Option<(&UnixStream, Instant)>) -> Result<(), String> {
    let descriptors = [caller.as_raw_fd(), listener, wait.map_or(-1, |(signal, _)| signal.as_raw_fd())];
    let mut fds = descriptors.map(|fd| libc::pollfd { fd, events: 0, revents: 0 });
    if listener < 0 {
        fds[2].events = libc::POLLIN;
    }
    loop {
        let millis = if let Some((_, until)) = wait {
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("The app didn’t finish in time. Check the window before trying again.".into());
            }
            remaining.as_millis().clamp(1, i32::MAX as u128) as i32
        } else {
            0
        };
        // SAFETY: The borrowed descriptors stay open. poll ignores a negative
        // descriptor when there is no completion signal to wait for.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, millis) } < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.to_string());
        }
        if fds[0].revents != 0 {
            return Err("The caller disconnected.".into());
        }
        if fds[1].revents != 0 {
            return Err("The workspace closed.".into());
        }
        if wait.is_none() || fds[2].revents != 0 {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_a_review_panel_wins_over_an_unread_allow_reply() -> Result<()> {
        let (window, owner) = UnixStream::pair()?;
        let (helper, response) = UnixStream::pair()?;
        let deadline = Instant::now() + Duration::from_secs(2);
        send(&helper, &true)?;
        reviewing(&owner, Some((&response, deadline)))?;
        assert!(receive::<bool>(&response)?);
        send(&helper, &true)?;
        window.shutdown(std::net::Shutdown::Both)?;
        assert!(reviewing(&owner, Some((&response, deadline))).is_err());
        assert!(reviewing(&owner, None).is_err());
        Ok(())
    }

    #[test]
    fn startup_packet_arrives_before_the_writer_is_dropped() -> Result<()> {
        let (a, b) = UnixStream::pair()?;
        b.set_read_timeout(Some(Duration::from_secs(1)))?;
        let mut writer = std::io::BufWriter::new(a);
        write_packet(&mut writer, &serde_json::Value::Null)?;
        assert_eq!(receive::<serde_json::Value>(&b)?, serde_json::Value::Null);
        Ok(())
    }

    #[test]
    fn rejects_newer_protocol_and_long_read_before_allocating() -> Result<()> {
        for (v, n) in [(2_u32, 0_u32), (VERSION, u32::MAX)] {
            let (mut a, b) = UnixStream::pair()?;
            a.write_all(&v.to_be_bytes())?;
            a.write_all(&n.to_be_bytes())?;
            assert!(receive::<String>(&b).is_err());
        }
        let (a, b) = UnixStream::pair()?;
        send(&a, &"Hours")?;
        assert_eq!(receive::<String>(&b)?, "Hours");
        assert!(send(&a, &"x".repeat(MAX)).is_err());
        Ok(())
    }
}
