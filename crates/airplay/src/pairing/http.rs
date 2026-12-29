//! The pairing's messages to a receiver: HTTP on its AirPlay port, one
//! connection kept, enciphered from pair-verify on ([`Http::encipher`]).

use std::{
    io::{ErrorKind, Read as _, Write as _},
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};

use super::{Cipher, Error, Post};

pub struct Http {
    stream: TcpStream,
    host: String,
    wait: Duration,
    cipher: Option<Cipher>,
    /// What has come (deciphered) and isn't a whole answer yet.
    came: Vec<u8>,
    pending_reply: bool,
}

fn io(e: std::io::Error) -> Error {
    match e.kind() {
        ErrorKind::WouldBlock | ErrorKind::TimedOut => Error::Silent,
        _ => Error::Io(e.to_string()),
    }
}

impl Http {
    /// Connect to a receiver's AirPlay port, waiting `wait` at most for
    /// that and for each answer.
    pub fn connect(to: SocketAddr, wait: Duration) -> Result<Http, Error> {
        let stream = TcpStream::connect_timeout(&to, wait).map_err(io)?;
        let _ = stream.set_nodelay(true);
        Ok(Http { stream, wait, host: to.to_string(), cipher: None, came: Vec::new(), pending_reply: false })
    }

    /// From here on what is sent and read is enciphered (after
    /// [`super::verify`]: `Session::control`).
    pub fn encipher(&mut self, cipher: Cipher) {
        self.cipher = Some(cipher);
    }

    /// A request and its answer: the status and the body.
    pub fn request(&mut self, method: &str, path: &str, content_type: &str, body: &[u8]) -> Result<(u16, Vec<u8>), Error> {
        let host = self.host.clone();
        let head = [
            ("Host", host.as_str()),
            ("User-Agent", "AirPlay/320.20"),
            ("Connection", "keep-alive"),
            ("X-Apple-HKP", "3"),
            ("Content-Type", content_type),
            ("Content-Length", &body.len().to_string()),
        ];
        let answer = self.exchange(&format!("{method} {path} HTTP/1.1"), &head, body)?;
        Ok((answer.status, answer.body))
    }

    /// A message as given (its first line, "SETUP rtsp://… RTSP/1.0",
    /// its headers and its body) and the receiver's answer to it.
    pub fn exchange(&mut self, first: &str, head: &[(&str, &str)], body: &[u8]) -> Result<Answer, Error> {
        self.exchange_since(Instant::now(), first, head, body)
    }

    /// A password challenge and the reply to it share one deadline.
    pub(crate) fn exchange_since(&mut self, since: Instant, first: &str, head: &[(&str, &str)], body: &[u8]) -> Result<Answer, Error> {
        // After an incomplete exchange a late reply could be mistaken
        // for the answer to the next request on this connection.
        if self.pending_reply {
            return Err(Error::Unexpected("incomplete answer"));
        }
        self.pending_reply = true;
        let mut message = String::from(first);
        for (name, value) in head {
            message.push_str(&format!("\r\n{name}: {value}"));
        }
        message.push_str("\r\n\r\n");
        let mut message = message.into_bytes();
        message.extend(body);
        let message = match &mut self.cipher {
            Some(cipher) => cipher.seal(&message),
            None => message,
        };
        let mut rest = message.as_slice();
        while !rest.is_empty() {
            self.stream.set_write_timeout(Some(self.remaining(since)?)).map_err(io)?;
            match self.stream.write(rest) {
                Ok(0) => return Err(Error::Io("it closed the connection".into())),
                Ok(n) => rest = &rest[n..],
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(io(e)),
            }
        }
        let mut interim = 0;
        let response = loop {
            if let Some(head) = parse_head(&self.came, first.starts_with("HEAD "))? {
                if head.status >= 200 {
                    break head;
                }
                interim += 1;
                if head.status == 101 || interim > 16 {
                    return Err(Error::Unexpected("unexpected informational response"));
                }
                self.came.drain(..head.from);
            } else if !self.read_more(since)? {
                return Err(Error::Io("it closed the connection".into()));
            }
        };
        let end = if let Some(end) = response.end {
            while self.came.len() < end {
                if !self.read_more(since)? {
                    return Err(Error::Unexpected("incomplete answer"));
                }
            }
            end
        } else {
            // HTTP without a length ends at EOF. A timeout cannot turn a
            // partial pairing reply into an offer to pair without a key.
            loop {
                if self.came.len() - response.from > BODY {
                    return Err(Error::Unexpected("answer too long"));
                }
                if !self.read_more(since)? {
                    break self.came.len();
                }
            }
        };
        let body = self.came[response.from..end].to_vec();
        self.came.drain(..end);
        self.pending_reply = false;
        Ok(Answer { status: response.status, head: response.fields, body })
    }

    fn remaining(&self, since: Instant) -> Result<Duration, Error> {
        self.wait.checked_sub(since.elapsed()).filter(|left| !left.is_zero()).ok_or(Error::Silent)
    }

    fn read_more(&mut self, since: Instant) -> Result<bool, Error> {
        let mut buf = [0u8; 4096];
        self.stream.set_read_timeout(Some(self.remaining(since)?)).map_err(io)?;
        let n = match self.stream.read(&mut buf) {
            Ok(0) => return Ok(false),
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => return Ok(true),
            Err(e) => return Err(io(e)),
        };
        match &mut self.cipher {
            Some(cipher) => self.came.extend(cipher.open(&buf[..n]).map_err(|_| Error::Imposter)?),
            None => self.came.extend_from_slice(&buf[..n]),
        }
        Ok(true)
    }

    /// This end's address on the connection: the one the receiver
    /// reaches this computer by.
    pub fn local(&self) -> Option<SocketAddr> {
        self.stream.local_addr().ok()
    }

    /// The receiver's address.
    pub fn peer(&self) -> Option<SocketAddr> {
        self.stream.peer_addr().ok()
    }

    /// How long an answer is waited for from here on.
    pub fn wait(&mut self, wait: Duration) {
        self.wait = wait;
    }

    /// Something to close the connection with from another thread (a
    /// request waiting on it then ends with [`Error::Io`]).
    pub fn closer(&self) -> Option<Closer> {
        self.stream.try_clone().ok().map(Closer)
    }
}

/// Closes a connection from elsewhere ([`Http::closer`]).
pub struct Closer(TcpStream);

impl Closer {
    pub fn close(&self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

/// A receiver's answer to a request.
#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    pub status: u16,
    /// Its headers, names in lower case.
    pub head: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Answer {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.head.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

const BODY: usize = 8 * 1024 * 1024;

#[derive(Debug)]
struct Head {
    status: u16,
    fields: Vec<(String, String)>,
    from: usize,
    /// First byte of the next answer, or None for a body that ends at EOF.
    end: Option<usize>,
}

fn parse_head(came: &[u8], head_only: bool) -> Result<Option<Head>, Error> {
    const HEADER: usize = 16 * 1024;
    let Some(head_end) = came[..came.len().min(HEADER)].windows(4).position(|w| w == b"\r\n\r\n") else {
        return if came.len() >= HEADER { Err(Error::Unexpected("no end to its answer's head")) } else { Ok(None) };
    };
    let text = String::from_utf8_lossy(&came[..head_end]);
    let mut lines = text.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let rtsp = match first.next() {
        Some("HTTP/1.0" | "HTTP/1.1") => false,
        Some("RTSP/1.0" | "RTSP/2.0") => true,
        _ => return Err(Error::Unexpected("not HTTP or RTSP")),
    };
    let status = first.next().filter(|s| s.len() == 3).and_then(|s| s.parse::<u16>().ok()).filter(|n| (100..600).contains(n)).ok_or(Error::Unexpected("invalid status"))?;
    let mut fields = Vec::new();
    let mut length = None;
    for line in lines {
        let (name, value) = line.split_once(':').ok_or(Error::Unexpected("invalid header"))?;
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        match name.as_str() {
            "content-length" => {
                // HTTP forbids even a zero length on these replies (RFC 9110 §8.6).
                if (!rtsp && (status < 200 || status == 204)) || length.is_some() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(Error::Unexpected("invalid content length"));
                }
                length = Some(value.parse::<usize>().map_err(|_| Error::Unexpected("invalid content length"))?);
            }
            "transfer-encoding" => return Err(Error::Unexpected("unsupported transfer encoding")),
            _ => {}
        }
        fields.push((name, value.to_owned()));
    }
    let from = head_end + 4;
    let end = if head_only || status < 200 || matches!(status, 204 | 304) {
        Some(from)
    } else if let Some(n) = length {
        Some(from.checked_add(n).filter(|_| n <= BODY).ok_or(Error::Unexpected("answer too long"))?)
    } else {
        // RTSP defines an absent length as zero, unlike HTTP.
        rtsp.then_some(from)
    };
    Ok(Some(Head { status, fields, from, end }))
}

impl Post for Http {
    fn post(&mut self, path: &str, body: &[u8]) -> Result<Vec<u8>, Error> {
        match self.request("POST", path, "application/octet-stream", body)? {
            (status, body) if status < 400 || !body.is_empty() => Ok(body),
            (status, _) => Err(Error::Status(status)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(bytes: &[u8]) -> Result<Answer, Error> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut http = Http::connect(listener.local_addr().unwrap(), crate::cast::fake::HANG).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        peer.write_all(bytes).unwrap();
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        http.exchange("GET / HTTP/1.1", &[], &[])
    }

    #[test]
    fn control_answers_have_separate_header_and_body_limits() {
        let answer = |length: &str| parse_head(format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n").as_bytes(), false);
        let head = answer("65536").unwrap().unwrap();
        assert_eq!(head.end, Some(head.from + 65536));
        for length in ["x", "-1", "1\r\nContent-Length: 0", "8388609", &usize::MAX.to_string()] {
            assert!(answer(length).is_err(), "{length}");
        }
        assert!(parse_head(format!("HTTP/1.1 200 OK\r\nX: {}\r\n\r\n", "a".repeat(16384)).as_bytes(), false).is_err());
    }

    #[test]
    fn an_answer_is_whole_when_its_body_is() {
        let answer = b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\ncontent-length: 5\r\n\r\nhelloHTTP/1.1";
        assert!(parse_head(&answer[..20], false).unwrap().is_none());
        assert!(read(&answer[..answer.len() - 10]).is_err());
        let got = read(answer).unwrap();
        let end = parse_head(answer, false).unwrap().unwrap().end.unwrap();
        assert_eq!((got.status, got.body.as_slice(), &answer[end..]), (200, &b"hello"[..], &b"HTTP/1.1"[..]));
        assert_eq!(got.header("content-type"), Some("application/octet-stream"));
        let got = read(b"RTSP/1.0 470 Connection Authorization Required\r\nCSeq: 3\r\n\r\n").unwrap();
        assert_eq!((got.status, got.header("cseq"), got.body.len()), (470, Some("3"), 0));
        assert!(read(b"gibberish\r\n\r\n").is_err());
    }

    #[test]
    fn only_a_final_reply_can_answer_the_request() {
        for line in ["wrong 200 OK", "HTTP/1.1 20", "HTTP/1.1 2000", "HTTP/1.1 999", "HTTP/1.1 101 Switching Protocols"] {
            assert!(read(format!("{line}\r\n\r\n").as_bytes()).is_err());
        }
        assert!(read(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nTransfer-Encoding: chunked\r\n\r\n").is_err());
        assert!(read(b"HTTP/1.1 100 Continue\r\n\r\n").is_err());
        let got = read(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\n\r\nHTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n").unwrap();
        assert_eq!((got.status, got.body.len()), (403, 0));
        assert_eq!(read(b"HTTP/1.0 200 OK\r\n\r\nbody").unwrap().body, b"body");
        assert_eq!(read(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap().body.len(), 0);
        assert!(read(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n").is_err());
        assert!(read(b"HTTP/1.1 103 Early Hints\r\nContent-Length: 3\r\n\r\nHTTP/1.1 204 No Content\r\n\r\n").is_err());
        assert_eq!(read(b"HTTP/1.1 304 Not Modified\r\nContent-Length: 42\r\n\r\n").unwrap().body.len(), 0);
    }

    #[test]
    fn a_close_delimited_body_has_the_same_limit() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut http = Http::connect(listener.local_addr().unwrap(), crate::cast::fake::HANG).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        http.came.extend_from_slice(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
        http.came.resize(http.came.len() + BODY, 0);
        peer.write_all(&[1]).unwrap();
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(http.exchange("GET / HTTP/1.1", &[], &[]), Err(Error::Unexpected("answer too long")));
    }

    #[test]
    fn a_fragment_does_not_restart_the_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut http = Http::connect(listener.local_addr().unwrap(), crate::cast::fake::HANG).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        peer.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n").unwrap();
        assert!(http.read_more(Instant::now()).unwrap());
        peer.write_all(b"body").unwrap();
        http.wait(Duration::from_secs(2));
        assert_eq!(http.read_more(Instant::now() - Duration::from_secs(3)), Err(Error::Silent));
    }
}
