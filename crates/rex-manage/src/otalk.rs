use std::{
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use rustix::{
    io::Errno,
    net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType},
};
use serde::{Deserialize, Serialize};
use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory as _};

use super::{Ask, Do, Tell, socket_path};

const SINCE: u32 = 5;
const MAX_LINE: usize = 64 * 1024;
const MAX_PROMPT: usize = 24 * 1024;
const REQUEST_ID: u64 = 1;

/// Text for the local chooser. Only the person can choose an agent and
/// start it. The folder becomes its working directory after that choice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Otalk {
    pub title: String,
    pub prompt: String,
    pub folder: PathBuf,
}

fn printable(c: char) -> bool {
    // Unicode's Other group includes terminal and bidirectional controls.
    c.general_category_group() != GeneralCategoryGroup::Other && !matches!(c, '\u{2028}' | '\u{2029}')
}

impl Otalk {
    /// Check the request on both sides without opening the folder.
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=100).contains(&self.title.len()) || !self.title.chars().all(printable) {
            return Err("Use a one-line title of 1 to 100 bytes.".into());
        }
        if self.prompt.len() > MAX_PROMPT || !self.prompt.chars().all(|c| c == '\n' || printable(c)) {
            return Err("Use up to 24 KiB of plain text with line breaks for the otalk request.".into());
        }
        if self.folder.as_os_str().len() > MAX_LINE
            || !self.folder.is_absolute()
            || self.folder.components().any(|c| c == Component::ParentDir)
            || !self.folder.to_str().is_some_and(|path| path.chars().all(printable))
        {
            return Err("Choose an absolute folder path without control characters or “..” components.".into());
        }
        Ok(())
    }

    fn line(self) -> Result<Vec<u8>, String> {
        self.validate()?;
        let ask = Ask::Do { id: REQUEST_ID, what: Do::Otalk(Box::new(self)) };
        let mut line = serde_json::to_vec(&ask).map_err(|_| "Couldn’t encode the otalk request.")?;
        if line.len() > MAX_LINE {
            return Err("The otalk request is too long for Olo Rex Client.".into());
        }
        line.push(b'\n');
        Ok(line)
    }
}

/// Ask Olo Rex Client to show the otalk chooser. Call from a worker.
/// Only a missing socket or a refused connection returns Ok(false).
/// After sending the request, a lost reply cannot safely be retried.
pub fn choose_otalk_agent(request: Otalk, cancel: &AtomicBool) -> Result<bool, String> {
    choose_otalk_agent_at(&socket_path(), request, cancel)
}

/// Like choose_otalk_agent, using a specific desktop's manage socket.
pub fn choose_otalk_agent_at(path: &Path, request: Otalk, cancel: &AtomicBool) -> Result<bool, String> {
    let wait = Wait { cancel, until: Instant::now() + Duration::from_secs(5) };
    let line = request.line()?;
    let Some(socket) = wait.connect(path)? else { return Ok(false) };
    wait.ask(&socket, &line)?;
    Ok(true)
}

struct Wait<'a> {
    cancel: &'a AtomicBool,
    until: Instant,
}

impl Wait<'_> {
    fn remaining(&self) -> Result<Duration, String> {
        if self.cancel.load(Ordering::Acquire) {
            return Err("The otalk request was cancelled.".into());
        }
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("Olo Rex Client did not answer in time.".into());
        }
        Ok(left.min(Duration::from_millis(50)))
    }

    fn io<T>(&self, mut operation: impl FnMut(Duration) -> io::Result<T>) -> Result<T, String> {
        loop {
            let result = operation(self.remaining()?);
            self.remaining()?;
            match result {
                Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
                Err(e) => return Err(format!("Couldn’t reach Olo Rex Client. {e}")),
                Ok(value) => return Ok(value),
            }
        }
    }

    fn connect(&self, path: &Path) -> Result<Option<UnixStream>, String> {
        let address = SocketAddrUnix::new(path).map_err(|_| "Invalid Olo Rex Client socket path.")?;
        self.io(|timeout| {
            let stream = UnixStream::from(net::socket_with(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::CLOEXEC, None)?);
            // On Linux the send timeout also bounds a connect to a full accept queue.
            stream.set_write_timeout(Some(timeout))?;
            match net::connect(&stream, &address) {
                Ok(()) => Ok(Some(stream)),
                Err(Errno::NOENT | Errno::CONNREFUSED) => Ok(None),
                Err(e) => Err(e.into()),
            }
        })
    }

    // A fresh connection has no page subscriptions. Expect one greeting
    // and one answer, each on its own line, under the same deadline.
    fn receive(&self, mut socket: &UnixStream) -> Result<Tell, String> {
        let mut line = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let n = self.io(|timeout| {
                socket.set_read_timeout(Some(timeout))?;
                socket.read(&mut chunk)
            })?;
            if n == 0 {
                return Err("Olo Rex Client closed the connection before replying.".into());
            }
            if line.len() + n > MAX_LINE {
                return Err("The reply from Olo Rex Client was too long.".into());
            }
            line.extend_from_slice(&chunk[..n]);
            if chunk[..n].contains(&b'\n') {
                if !line.ends_with(b"\n") {
                    return Err("Unexpected data from Olo Rex Client.".into());
                }
                let reply = serde_json::from_slice(&line).map_err(|_| "Invalid reply from Olo Rex Client.")?;
                self.remaining()?;
                return Ok(reply);
            }
        }
    }

    fn ask(&self, mut socket: &UnixStream, mut line: &[u8]) -> Result<(), String> {
        let peer = net::sockopt::socket_peercred(socket).map_err(|_| "Couldn’t verify the Olo Rex Client account.")?;
        if peer.uid != rustix::process::geteuid() {
            return Err("Olo Rex Client belongs to another account.".into());
        }
        match self.receive(socket)? {
            Tell::Hello { protocol, .. } if protocol >= SINCE => {}
            Tell::Hello { .. } => return Err("Update Olo Rex Client to choose an agent for otalk.".into()),
            _ => return Err("Olo Rex Client did not send its protocol version.".into()),
        }
        while !line.is_empty() {
            let n = self.io(|timeout| {
                socket.set_write_timeout(Some(timeout))?;
                socket.write(line)
            })?;
            if n == 0 {
                return Err("Olo Rex Client closed the connection during the request.".into());
            }
            line = &line[n..];
        }
        match self.receive(socket)? {
            Tell::Done { id: REQUEST_ID } => Ok(()),
            Tell::Failed { id: REQUEST_ID, title, why } => {
                let message = match why {
                    Some(why) if !why.is_empty() => format!("{title}\n{why}"),
                    _ => title,
                };
                if message.chars().all(|c| c == '\n' || printable(c)) { Err(message) } else { Err("Olo Rex Client refused the request.".into()) }
            }
            _ => Err("Unexpected reply to the otalk request.".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        net::Shutdown,
        os::unix::{ffi::OsStringExt, net::UnixListener},
        thread,
    };

    const HELLO: &[u8] = b"{\"hello\":{\"protocol\":5,\"version\":\"test\"}}\n";
    const GUARD: Duration = Duration::from_secs(10);

    fn draft() -> Otalk {
        Otalk { title: "Hours".into(), prompt: "Show “café” totals.\nKeep $HOME as text.".into(), folder: "/home/rae/Hours".into() }
    }

    #[test]
    fn the_chooser_accepts_only_its_three_text_fields() {
        let mut request = draft();
        request.title = "é".repeat(50);
        request.prompt = "\n".repeat(MAX_PROMPT);
        assert!(request.validate().is_ok());
        request.prompt.push('x');
        assert!(request.validate().is_err());
        request = draft();
        request.title = "é".repeat(51);
        assert!(request.validate().is_err());
        request.title.clear();
        assert!(request.validate().is_err());
        for control in ['\0', '\t', '\r', '\x1b', '\u{009b}', '\u{061c}', '\u{200e}', '\u{2028}', '\u{202e}', '\u{2066}', '\u{e0001}'] {
            assert!(Otalk { title: format!("A{control}"), ..draft() }.validate().is_err());
            assert!(Otalk { prompt: format!("A{control}"), ..draft() }.validate().is_err());
            assert!(Otalk { folder: format!("/tmp/{control}").into(), ..draft() }.validate().is_err());
        }
        for folder in ["relative", "/tmp/../Hours", "/tmp/\nHours"] {
            assert!(Otalk { folder: folder.into(), ..draft() }.validate().is_err());
        }
        let folder = std::ffi::OsString::from_vec(vec![b'/', 0xff]).into();
        assert!(Otalk { folder, ..draft() }.validate().is_err());
        for field in ["host", "agent", "command", "send"] {
            let mut ask: serde_json::Value = serde_json::from_slice(&draft().line().unwrap()).unwrap();
            ask["do"]["what"]["otalk"][field] = true.into();
            assert!(serde_json::from_value::<Ask>(ask).is_err());
        }
    }

    fn exchange(reply: &[u8], cancel_after_send: bool) -> Result<bool, String> {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("manage");
        let listener = UnixListener::bind(&path).unwrap();
        net::sockopt::set_socket_timeout(&listener, net::sockopt::Timeout::Recv, Some(GUARD)).unwrap();
        let cancel = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                let (mut socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(GUARD)).unwrap();
                socket.write_all(HELLO).unwrap();
                let mut line = String::new();
                BufReader::new(&socket).read_line(&mut line).unwrap();
                assert_eq!(serde_json::from_str::<Ask>(&line).unwrap(), Ask::Do { id: 1, what: Do::Otalk(Box::new(draft())) });
                if cancel_after_send {
                    cancel.store(true, Ordering::Release);
                } else {
                    socket.write_all(reply).unwrap();
                }
            });
            choose_otalk_agent_at(&path, draft(), &cancel)
        })
    }

    #[test]
    fn a_sent_request_never_asks_the_caller_to_start_rex_or_retry() {
        assert_eq!(exchange(b"{\"done\":{\"id\":1}}\n", false), Ok(true));
        let failure = exchange(b"{\"failed\":{\"id\":1,\"title\":\"Closed\",\"why\":\"Try later.\"}}\n", false);
        assert_eq!(failure, Err("Closed\nTry later.".into()));
        assert!(exchange(b"{\"done\":{\"id\":9}}\n", false).is_err());
        assert!(exchange(b"{\"done\":{\"id\":1}}", false).is_err());
        assert!(exchange(b"", false).is_err());
        assert!(exchange(b"", true).unwrap_err().contains("cancelled"));
    }

    #[test]
    fn an_older_or_invalid_greeting_receives_no_private_text() {
        for hello in [r#"{"hello":{"protocol":4,"version":"old"}}"#, r#"{"done":{"id":1}}"#, "invalid"] {
            let (client, mut peer) = UnixStream::pair().unwrap();
            writeln!(peer, "{hello}").unwrap();
            peer.shutdown(Shutdown::Write).unwrap();
            let wait = Wait { cancel: &AtomicBool::new(false), until: Instant::now() + GUARD };
            assert!(wait.ask(&client, &draft().line().unwrap()).is_err());
            drop(client);
            assert_eq!(peer.read(&mut [0; 1]).unwrap(), 0);
        }
    }

    #[test]
    fn an_unterminated_greeting_cannot_grow_without_limit() {
        let (client, mut peer) = UnixStream::pair().unwrap();
        peer.set_write_timeout(Some(GUARD)).unwrap();
        let writer = thread::spawn(move || {
            peer.write_all(&vec![b' '; MAX_LINE + 1]).unwrap();
        });
        let wait = Wait { cancel: &AtomicBool::new(false), until: Instant::now() + GUARD };
        assert!(wait.ask(&client, &draft().line().unwrap()).unwrap_err().contains("too long"));
        writer.join().unwrap();
    }

    #[test]
    fn only_a_missing_or_refused_socket_can_trigger_startup() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("manage");
        let cancel = AtomicBool::new(false);
        assert_eq!(choose_otalk_agent_at(&path, draft(), &cancel), Ok(false));
        drop(UnixListener::bind(&path).unwrap());
        assert_eq!(choose_otalk_agent_at(&path, draft(), &cancel), Ok(false));
        cancel.store(true, Ordering::Release);
        assert!(choose_otalk_agent_at(&path, draft(), &cancel).is_err());
    }

    #[test]
    fn the_deadline_covers_connect_greeting_and_blocked_writes() {
        let cancel = AtomicBool::new(false);
        let short = || Wait { cancel: &cancel, until: Instant::now() + Duration::from_millis(100) };
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("manage");
        let listener = UnixListener::bind(&path).unwrap();
        net::listen(&listener, 0).unwrap();
        let _first = UnixStream::connect(&path).unwrap();
        assert!(short().connect(&path).unwrap_err().contains("in time"));
        let (client, mut peer) = UnixStream::pair().unwrap();
        let line = Otalk { prompt: "\n".repeat(MAX_PROMPT), ..draft() }.line().unwrap();
        assert!(short().ask(&client, &line).unwrap_err().contains("in time"));
        net::sockopt::set_socket_send_buffer_size(&client, 4096).unwrap();
        peer.write_all(HELLO).unwrap();
        assert!(short().ask(&client, &line).unwrap_err().contains("in time"));
    }
}
