//! The session's app_server, over its private Remote Desktop socket
//! (`olo_protocol::remote_desktop`): REMOTE-1 asked for once a device
//! has passed the password, the device's keys and pointer passed on, and
//! what app_server says back (the lock, a new size, the session ended at
//! the computer). Closing the socket gives the session back, locked.
//!
//! Before sign-in it is the login screen's app_server, over a connection
//! `olo-login` passed: its first line hands over a Wayland connection of
//! its own for the capture (`Said::Capture`), and there's no lock.

use std::{
    os::fd::{AsFd as _, AsRawFd as _, OwnedFd},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::Duration,
};

use olo_protocol::remote_desktop::{self as rd, Ask, Device, Input, Said, Size};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
    net::UnixStream,
    sync::{mpsc, watch},
};

/// How long app_server may take to lock, darken and add REMOTE-1: only
/// a hang guard.
const ENTER_GUARD: Duration = Duration::from_secs(30);
/// Asks waiting to be written to app_server, at most (each a batch of
/// input): past that, app_server isn't reading.
const ASKS: usize = 256;
/// Input events in one line, at most: app_server reads lines of up to
/// 1 MiB, and 4096 events stay far under that.
const MOST_EVENTS: usize = 4096;
/// Bytes gathered from the asks waiting before they are written.
const WRITE_MOST: usize = 256 * 1024;

/// A remote session in app_server, until dropped (or [`Desktop::leave`]).
pub struct Desktop {
    asks: mpsc::Sender<Ask>,
    /// The size the device asked for last, written once app_server reads
    /// again: never dropped with a full queue.
    size: watch::Sender<Option<Size>>,
    /// The device has gone: Leave is written next, ahead of any input
    /// still waiting, which is dropped.
    leaving: watch::Sender<bool>,
    /// The socket, to close it both ways ([`Desktop::cut`]).
    socket: OwnedFd,
    locked: watch::Receiver<bool>,
    /// app_server has said the session is unlocked, once: the device
    /// passed the lock screen. True for good once it is.
    passed: Arc<AtomicBool>,
    /// True once app_server has ended the session or gone.
    over: watch::Receiver<Option<Over>>,
}

/// Why the session in app_server is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Over {
    /// Someone pressed Return at the computer.
    AtTheComputer,
    /// app_server closed the socket (it restarted, or refused).
    Gone,
}

impl Desktop {
    /// Ask app_server for REMOTE-1 at `size` for `device`: it locks the
    /// session, holds off the computer's own input, darkens its displays
    /// and adds REMOTE-1 before it answers. Returns REMOTE-1's size.
    pub async fn enter(path: &Path, device: Device, size: Size) -> Result<(Desktop, Size), String> {
        let stream = UnixStream::connect(path).await.map_err(|e| format!("app_server's Remote Desktop socket ({}): {e}", path.display()))?;
        Self::enter_on(stream, device, size).await
    }

    /// The same at the login screen, over the connection `olo-login`
    /// passed; with the Wayland connection the login screen made for the
    /// capture.
    pub async fn enter_login_screen(stream: std::os::unix::net::UnixStream, device: Device, size: Size) -> Result<(Desktop, Size, std::os::unix::net::UnixStream), String> {
        let (stream, wayland) = tokio::task::spawn_blocking(move || {
            stream.set_read_timeout(Some(ENTER_GUARD)).map_err(|e| e.to_string())?;
            let (line, fd) = rd::read_line_with_fd(&stream, 4096).map_err(|e| format!("the login screen: {e}"))?;
            match (serde_json::from_slice::<Said>(&line), fd) {
                (Ok(Said::Capture), Some(fd)) => {
                    stream.set_read_timeout(None).map_err(|e| e.to_string())?;
                    stream.set_nonblocking(true).map_err(|e| e.to_string())?;
                    Ok((stream, std::os::unix::net::UnixStream::from(fd)))
                }
                _ => Err("the login screen gave no connection for the capture".to_owned()),
            }
        })
        .await
        .map_err(|e| e.to_string())??;
        let stream = UnixStream::from_std(stream).map_err(|e| e.to_string())?;
        let (desktop, size) = Self::enter_on(stream, device, size).await?;
        Ok((desktop, size, wayland))
    }

    async fn enter_on(stream: UnixStream, device: Device, size: Size) -> Result<(Desktop, Size), String> {
        let socket = stream.as_fd().try_clone_to_owned().map_err(|e| e.to_string())?;
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut ask = serde_json::to_string(&Ask::Enter { device, size }).map_err(|e| e.to_string())?;
        ask.push('\n');
        write.write_all(ask.as_bytes()).await.map_err(|e| format!("app_server: {e}"))?;
        let entered = tokio::time::timeout(ENTER_GUARD, async {
            loop {
                let Some(line) = lines.next_line().await.map_err(|e| format!("app_server: {e}"))? else {
                    return Err("app_server closed the Remote Desktop socket".to_owned());
                };
                match serde_json::from_str::<Said>(&line) {
                    Ok(Said::Entered { size }) => return Ok(size),
                    Ok(Said::Refused { message }) => return Err(format!("app_server refused: {message}")),
                    _ => {}
                }
            }
        })
        .await
        .map_err(|_| "app_server didn't add REMOTE-1".to_owned())??;

        let (asks, mut asked) = mpsc::channel::<Ask>(ASKS);
        let (size_tx, mut sized) = watch::channel(None);
        let (leaving, mut leave) = watch::channel(false);
        // (Locked until app_server says otherwise: it locks on Enter.)
        let (locked_tx, locked) = watch::channel(true);
        let passed = Arc::new(AtomicBool::new(false));
        let passing = Arc::clone(&passed);
        let (over_tx, over) = watch::channel(None);
        tokio::spawn(async move {
            // Each message a line; input that queued up meanwhile goes in
            // as few messages as fit a line, and the newest size after it.
            // A write app_server doesn't take is given up as the device
            // goes, which leaves half a line: no Leave after it, only the
            // socket's end, which app_server takes the same way.
            let mut torn = false;
            loop {
                let first = tokio::select! {
                    biased;
                    // (Also when the Desktop is dropped: its socket closes.)
                    _ = leave.wait_for(|l| *l) => break,
                    a = asked.recv() => match a {
                        Some(a) => Some(a),
                        None => break,
                    },
                    r = sized.changed() => match r {
                        Ok(()) => None,
                        Err(_) => break,
                    },
                };
                let mut resized = first.is_none();
                let mut out = Vec::new();
                let mut input = Vec::new();
                let mut next = first;
                while let Some(a) = next.take().or_else(|| (out.len() < WRITE_MOST && !*leave.borrow()).then(|| asked.try_recv().ok()).flatten()) {
                    match a {
                        Ask::Input { events } => {
                            input.extend(events);
                            while input.len() >= MOST_EVENTS {
                                let rest = input.split_off(MOST_EVENTS);
                                line(&mut out, &Ask::Input { events: std::mem::replace(&mut input, rest) });
                            }
                        }
                        other => {
                            if !input.is_empty() {
                                line(&mut out, &Ask::Input { events: std::mem::take(&mut input) });
                            }
                            line(&mut out, &other);
                        }
                    }
                }
                if !input.is_empty() {
                    line(&mut out, &Ask::Input { events: input });
                }
                resized |= sized.has_changed().unwrap_or(false);
                if resized && let Some(size) = *sized.borrow_and_update() {
                    line(&mut out, &Ask::Resize { size });
                }
                let wrote = tokio::select! {
                    biased;
                    w = write.write_all(&out) => w.is_ok(),
                    _ = leave.wait_for(|l| *l) => {
                        torn = true;
                        false
                    }
                };
                if !wrote {
                    break;
                }
            }
            if *leave.borrow() && !torn {
                let mut out = Vec::new();
                line(&mut out, &Ask::Leave);
                // (Not waited for: one app_server doesn't take now, the
                // socket's end says as well.)
                let _ = write.try_write(&out);
            }
            let _ = write.shutdown().await;
        });
        tokio::spawn(async move {
            let why = loop {
                match lines.next_line().await {
                    Ok(Some(line)) => match serde_json::from_str::<Said>(&line) {
                        Ok(Said::Locked { locked }) => {
                            if !locked {
                                passing.store(true, SeqCst);
                            }
                            let _ = locked_tx.send(locked);
                        }
                        // (A new size reaches the capture by itself.)
                        Ok(Said::Ended { why: rd::Ending::Console }) => break Over::AtTheComputer,
                        _ => {}
                    },
                    _ => break Over::Gone,
                }
            };
            let _ = locked_tx.send(true);
            let _ = over_tx.send(Some(why));
        });
        Ok((Desktop { asks, size: size_tx, leaving, locked, passed, over, socket }, entered))
    }

    /// The device's keys and pointer, in order. False when app_server
    /// has stopped reading them (its queue is full).
    pub fn input(&self, events: Vec<Input>) -> bool {
        events.is_empty() || !matches!(self.asks.try_send(Ask::Input { events }), Err(mpsc::error::TrySendError::Full(_)))
    }

    /// The device's display changed size: REMOTE-1 follows, the newest
    /// size once app_server reads again.
    pub fn resize(&self, size: Size) {
        self.size.send_replace(Some(size));
    }

    /// Whether the session is locked, as it changes.
    pub fn locked(&self) -> watch::Receiver<bool> {
        self.locked.clone()
    }

    /// Whether the device has passed the lock screen: true for good
    /// once app_server has said the session is unlocked. Every line it
    /// sent is in once [`Desktop::over`] is set.
    pub fn passed(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.passed)
    }

    /// Whether app_server has ended the session, and why.
    pub fn over(&self) -> watch::Receiver<Option<Over>> {
        self.over.clone()
    }

    /// The device has gone: app_server locks the session and gives the
    /// computer back. (Dropping does the same, when the socket closes.)
    pub fn leave(&self) {
        self.leaving.send_replace(true);
    }

    /// Close the socket both ways at once, for an app_server that didn't
    /// close it after Leave: the session's task never says the computer is
    /// free while app_server could still be holding this socket.
    pub fn cut(&self) {
        // SAFETY: shutdown on our own copy of the socket.
        unsafe { libc::shutdown(self.socket.as_raw_fd(), libc::SHUT_RDWR) };
    }
}

fn line(out: &mut Vec<u8>, ask: &Ask) {
    if let Ok(text) = serde_json::to_string(ask) {
        out.extend_from_slice(text.as_bytes());
        out.push(b'\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, Write as _};

    const HANG_GUARD: Duration = Duration::from_secs(75);
    const SIZE: Size = Size { width: 1600, height: 1000, scale: 1.0 };

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
    }

    /// A session entered in an app_server that answers Enter and then
    /// reads nothing (busy, or stuck), and app_server's end of the socket.
    async fn entered_and_not_reading() -> (Desktop, std::os::unix::net::UnixStream) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let theirs = theirs.into_std().unwrap();
        theirs.set_nonblocking(false).unwrap();
        let answered = tokio::task::spawn_blocking(move || {
            let mut enter = Vec::new();
            std::io::BufReader::new(&theirs).read_until(b'\n', &mut enter).unwrap();
            let mut entered = serde_json::to_vec(&Said::Entered { size: SIZE }).unwrap();
            entered.push(b'\n');
            (&theirs).write_all(&entered).unwrap();
            theirs
        });
        let (desktop, _) = Desktop::enter_on(ours, Device { name: "test".into(), network: "Ethernet".into() }, SIZE).await.unwrap();
        (desktop, answered.await.unwrap())
    }

    /// The device's input, until app_server's queue is full.
    async fn fill(desktop: &Desktop) {
        for _ in 0..100_000 {
            if !desktop.input(vec![Input::Pointer { x: 1.0, y: 1.0 }; 64]) {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("app_server's queue never filled");
    }

    /// app_server stops reading a while (busy) as the device's input fills
    /// its queue, and the device's display changes size meanwhile. Once
    /// app_server reads again, REMOTE-1 gets the newest size, though
    /// nothing else comes from the device after it.
    #[test]
    fn the_newest_size_reaches_app_server_once_it_reads_again() {
        runtime().block_on(async {
            let (desktop, theirs) = entered_and_not_reading().await;
            fill(&desktop).await;
            let newest = Size { width: 1280, height: 800, scale: 1.0 };
            desktop.resize(Size { width: 1024, height: 768, scale: 1.0 });
            desktop.resize(newest);

            let reading = tokio::task::spawn_blocking(move || {
                let mut lines = std::io::BufReader::new(&theirs).lines();
                while let Some(Ok(line)) = lines.next() {
                    if serde_json::from_str::<Ask>(&line).unwrap() == (Ask::Resize { size: newest }) {
                        return;
                    }
                }
                panic!("the socket closed before the newest size");
            });
            tokio::time::timeout(HANG_GUARD, reading).await.expect("hit the hang guard: the newest size never reached app_server").unwrap();
            drop(desktop);
        });
    }

    /// The device goes while app_server has stopped reading. app_server's
    /// end of the socket hears so at once (closed for writing, with lines
    /// it hasn't read left behind), not only once it reads again. Cut off,
    /// the socket is over for the session's task too.
    #[test]
    fn leaving_reaches_an_app_server_that_has_stopped_reading() {
        runtime().block_on(async {
            let (desktop, theirs) = entered_and_not_reading().await;
            fill(&desktop).await;
            desktop.leave();

            let hearing = tokio::task::spawn_blocking(move || {
                let mut fd = libc::pollfd { fd: theirs.as_raw_fd(), events: libc::POLLRDHUP, revents: 0 };
                // SAFETY: one valid pollfd, on app_server's end.
                let woke = unsafe { libc::poll(&raw mut fd, 1, HANG_GUARD.as_millis() as libc::c_int) };
                (woke == 1 && fd.revents & libc::POLLRDHUP != 0, theirs)
            });
            let (heard, theirs) = hearing.await.unwrap();
            assert!(heard, "hit the hang guard: app_server's end never heard the device go");

            let mut over = desktop.over();
            desktop.cut();
            tokio::time::timeout(HANG_GUARD, over.wait_for(Option::is_some)).await.expect("hit the hang guard: the socket cut off isn't over").unwrap();
            drop(theirs);
        });
    }
}
