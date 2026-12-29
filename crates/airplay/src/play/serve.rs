//! The film's file, served to the receiver for the length of the play:
//! the receiver is given an address and fetches the file itself, in
//! pieces (it asks for ranges, and seeks by them), so what it plays is
//! the file's own picture and sound.
//!
//! A fresh 128-bit random path names each play. Anyone who sees the
//! address can fetch the media while the server runs. The receiver
//! fetches it over plain HTTP. Older AirPlay also sends the address in
//! the clear when asking the receiver to play.
//!
//! What's served needn't be a file ([`Gives`]): a screen shown live on an
//! older AirPlay receiver goes this way too, in pieces of a second.

use std::{
    fs::File,
    io::{Read as _, Write as _},
    net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream},
    os::{fd::AsRawFd as _, unix::fs::FileExt as _},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use super::media::Kind;
use crate::pairing::hap::random;

const CONNECTIONS: usize = 16;
const MAX_HEAD: usize = 16 * 1024;
const REQUEST_TIME: Duration = Duration::from_secs(30);

/// What is served, by name, in a folder nobody could guess.
pub(crate) trait Gives: Send + Sync {
    /// A request answered on the connection it came on; how many bytes of
    /// what was asked for went out.
    fn give(&self, stream: &mut TcpStream, asked: &Asked) -> std::io::Result<u64>;
}

/// A request: its method, what in the folder it's for, and its Range.
pub(crate) struct Asked<'a> {
    pub method: &'a str,
    pub name: &'a str,
    pub range: Option<&'a str>,
}

/// One file.
struct Film {
    file: File,
    name: String,
    kind: Kind,
    headers: &'static str,
}

pub(crate) struct Served {
    /// Where the receiver fetches it.
    pub url: String,
    listener: Arc<TcpListener>,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

struct Shared {
    stop: AtomicBool,
    /// How many bytes of the file have gone out.
    sent: AtomicU64,
    /// It was asked for, if only once and whatever came of it.
    came: AtomicBool,
    headers: &'static str,
}

impl Served {
    /// Serving `file` from a port of this address until dropped, with
    /// `headers` (whole lines) of the receiver's own needing in every
    /// answer that has some of it.
    pub fn start(file: File, kind: Kind, ip: IpAddr, headers: &'static str) -> std::io::Result<Served> {
        let name = format!("film.{}", kind.ext);
        Served::giving(ip, &name.clone(), Arc::new(Film { file, name, kind, headers }), headers)
    }

    /// Serving what `gives` has, whose beginning is called `name`.
    pub fn giving(ip: IpAddr, name: &str, gives: Arc<dyn Gives>, headers: &'static str) -> std::io::Result<Served> {
        let listener = Arc::new(TcpListener::bind((ip, 0))?);
        let at = listener.local_addr()?;
        let folder = format!("/{}/", random::<16>().iter().map(|b| format!("{b:02x}")).collect::<String>());
        let url = match at {
            SocketAddr::V4(a) => format!("http://{a}{folder}{name}"),
            SocketAddr::V6(a) => format!("http://[{}]:{}{folder}{name}", a.ip(), a.port()),
        };
        let shared = Arc::new(Shared { stop: AtomicBool::new(false), sent: AtomicU64::new(0), came: AtomicBool::new(false), headers });
        let theirs = shared.clone();
        let accept = listener.clone();
        let thread = std::thread::Builder::new().name("airplay-file".into()).spawn(move || {
            // One owner admits connections and joins every worker. A stop
            // during accept or spawn also closes the last connection.
            let mut workers: Vec<(TcpStream, JoinHandle<()>)> = Vec::new();
            for stream in accept.incoming() {
                if theirs.stop.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut stream) = stream else { continue };
                for i in (0..workers.len()).rev() {
                    if workers[i].1.is_finished() {
                        let _ = workers.swap_remove(i).1.join();
                    }
                }
                if workers.len() == CONNECTIONS {
                    continue;
                }
                let Ok(kept) = stream.try_clone() else { continue };
                let (shared, gives, folder) = (theirs.clone(), gives.clone(), folder.clone());
                let worker = std::thread::Builder::new().name("airplay-file-conn".into()).spawn(move || {
                    connection(&mut stream, &*gives, &folder, &shared);
                    let _ = stream.shutdown(Shutdown::Both);
                });
                if let Ok(worker) = worker {
                    workers.push((kept, worker));
                }
            }
            for (stream, _) in &workers {
                let _ = stream.shutdown(Shutdown::Both);
            }
            for (_, worker) in workers {
                let _ = worker.join();
            }
        })?;
        Ok(Served { url, listener, shared, thread: Some(thread) })
    }

    /// How many bytes of the file the receiver has taken.
    pub fn sent(&self) -> u64 {
        self.shared.sent.load(Ordering::Relaxed)
    }

    /// Whether the receiver has come for the file, to be asked at any
    /// time, by another thread too.
    pub fn came(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let shared = self.shared.clone();
        move || shared.came.load(Ordering::Relaxed)
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        // Wake accept even if the interface lost its address mid-play.
        // SAFETY: the listener owns this socket throughout shutdown.
        unsafe { libc::shutdown(self.listener.as_raw_fd(), libc::SHUT_RDWR) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Read one request within a single deadline. Keep any following
/// request in `came` for the next call.
fn read_head(stream: &mut TcpStream, came: &mut Vec<u8>, deadline: Instant) -> Option<String> {
    let mut buf = [0u8; 2048];
    let mut start = 0;
    loop {
        let left = deadline.checked_duration_since(Instant::now())?;
        if let Some(end) = came[start..].windows(4).position(|w| w == b"\r\n\r\n") {
            let end = start + end;
            let head = String::from_utf8_lossy(&came[..end]).into_owned();
            came.drain(..end + 4);
            return Some(head);
        }
        let room = (MAX_HEAD - came.len()).min(buf.len());
        if room == 0 {
            return None;
        }
        stream.set_read_timeout(Some(left)).ok()?;
        start = came.len().saturating_sub(3);
        let n = stream.read(&mut buf[..room]).ok()?;
        if n == 0 {
            return None;
        }
        came.extend(&buf[..n]);
    }
}

/// The media server accepts no request bodies. Close on ambiguous
/// framing so leftover bytes never become another request.
fn bodyless<'a>(lines: impl Iterator<Item = &'a str>) -> bool {
    let mut length = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { return false };
        if name.trim().eq_ignore_ascii_case("transfer-encoding") {
            return false;
        }
        if name.trim().eq_ignore_ascii_case("content-length") {
            if length || value.trim() != "0" {
                return false;
            }
            length = true;
        }
    }
    true
}

fn connection(stream: &mut TcpStream, gives: &dyn Gives, folder: &str, shared: &Shared) {
    if stream.set_write_timeout(Some(Duration::from_secs(120))).is_err() {
        return;
    }
    let mut came = Vec::new();
    while let Some(head) = read_head(stream, &mut came, Instant::now() + REQUEST_TIME) {
        let mut lines = head.split("\r\n");
        let mut first = lines.next().unwrap_or_default().split(' ');
        let (method, asked) = (first.next().unwrap_or_default(), first.next().unwrap_or_default());
        if !bodyless(lines.clone()) {
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
            return;
        }
        let range = lines.filter_map(|l| l.split_once(':')).find(|(k, _)| k.trim().eq_ignore_ascii_case("range")).map(|(_, v)| v.trim());
        if shared.stop.load(Ordering::Relaxed) {
            return;
        }
        let went = match asked.strip_prefix(folder) {
            Some(name) => {
                shared.came.store(true, Ordering::Relaxed);
                gives.give(stream, &Asked { method, name, range })
            }
            None => plain(stream, "404 Not Found", shared.headers),
        };
        match went {
            Ok(sent) => shared.sent.fetch_add(sent, Ordering::Relaxed),
            Err(_) => return,
        };
    }
}

pub(crate) fn plain(stream: &mut TcpStream, status: &str, more: &str) -> std::io::Result<u64> {
    let length = if status.starts_with("204 ") { "" } else { "Content-Length: 0\r\n" };
    stream.write_all(format!("HTTP/1.1 {status}\r\n{length}{more}Connection: keep-alive\r\n\r\n").as_bytes()).map(|()| 0)
}

impl Gives for Film {
    fn give(&self, stream: &mut TcpStream, &Asked { method, name, range }: &Asked) -> std::io::Result<u64> {
        let (kind, headers) = (self.kind, self.headers);
        if name != self.name {
            return plain(stream, "404 Not Found", headers);
        }
        // (A web page's player asks first whether it may ask for a part.)
        if method == "OPTIONS" && !headers.is_empty() {
            return plain(
                stream,
                "204 No Content",
                &format!("{}Access-Control-Allow-Methods: GET, HEAD\r\nAccess-Control-Allow-Headers: *, Range\r\nAccess-Control-Allow-Private-Network: true\r\n", headers),
            );
        }
        if method != "GET" && method != "HEAD" {
            return plain(stream, "405 Method Not Allowed", "Allow: GET, HEAD\r\n");
        }
        let len = self.file.metadata()?.len();
        let (status, from, to) = match part(range, len) {
            Ok(Some((from, to))) => ("206 Partial Content", from, to),
            Ok(None) => ("200 OK", 0, len.saturating_sub(1)),
            Err(()) => return plain(stream, "416 Range Not Satisfiable", &format!("{}Content-Range: bytes */{len}\r\n", headers)),
        };
        let count = if len == 0 { 0 } else { to - from + 1 };
        let mut head = format!("HTTP/1.1 {status}\r\nContent-Type: {}\r\nContent-Length: {count}\r\nAccept-Ranges: bytes\r\nConnection: keep-alive\r\n{}", kind.mime, headers);
        if status.starts_with("206") {
            head.push_str(&format!("Content-Range: bytes {from}-{to}/{len}\r\n"));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes())?;
        if method == "HEAD" || count == 0 {
            return Ok(0);
        }
        // Several requests can be reading different parts of this file at once.
        let mut buf = vec![0; count.min(64 * 1024) as usize];
        let mut sent = 0;
        while sent < count {
            let n = (count - sent).min(buf.len() as u64) as usize;
            self.file.read_exact_at(&mut buf[..n], from + sent)?;
            stream.write_all(&buf[..n])?;
            sent += n as u64;
        }
        Ok(sent)
    }
}

/// The part of a file of `len` bytes a Range header asks for (first and
/// last byte); None: all of it (no header, or more than one range, which
/// may be answered with the whole); Err: none of it is there.
pub(crate) fn part(range: Option<&str>, len: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(spec) = range.and_then(|r| r.trim().strip_prefix("bytes=")) else { return Ok(None) };
    if spec.contains(',') {
        return Ok(None);
    }
    let Some((from, to)) = spec.split_once('-') else { return Ok(None) };
    let (from, to) = (from.trim(), to.trim());
    let last = len.checked_sub(1).ok_or(())?;
    match (from.parse::<u64>(), to.parse::<u64>()) {
        // "-500": the last 500.
        (Err(_), Ok(n)) if from.is_empty() => {
            if n == 0 {
                Err(())
            } else {
                Ok(Some((len.saturating_sub(n), last)))
            }
        }
        (Ok(a), _) if a > last => Err(()),
        (Ok(a), Ok(b)) if b >= a => Ok(Some((a, b.min(last)))),
        (Ok(a), Err(_)) if to.is_empty() => Ok(Some((a, last))),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_part_asked_for() {
        assert_eq!(part(None, 100), Ok(None));
        assert_eq!(part(Some("bytes=0-1"), 100), Ok(Some((0, 1))));
        assert_eq!(part(Some("bytes=10-"), 100), Ok(Some((10, 99))));
        assert_eq!(part(Some("bytes=90-500"), 100), Ok(Some((90, 99))));
        assert_eq!(part(Some("bytes=-30"), 100), Ok(Some((70, 99))));
        assert_eq!(part(Some("bytes=-300"), 100), Ok(Some((0, 99))));
        assert_eq!(part(Some("bytes=100-"), 100), Err(()));
        assert_eq!(part(Some("bytes=-0"), 100), Err(()));
        assert_eq!(part(Some("bytes=0-0"), 0), Err(()));
        // Not understood, or several: the whole.
        assert_eq!(part(Some("bytes=0-1,5-6"), 100), Ok(None));
        assert_eq!(part(Some("bytes=5-2"), 100), Ok(None));
        assert_eq!(part(Some("lines=1-2"), 100), Ok(None));
    }

    fn ask(at: &str, request: &str) -> (String, Vec<u8>) {
        let mut stream = TcpStream::connect(at).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        stream.shutdown(Shutdown::Write).unwrap();
        let mut all = Vec::new();
        stream.read_to_end(&mut all).unwrap();
        let end = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        (String::from_utf8_lossy(&all[..end]).into_owned(), all[end + 4..].to_vec())
    }

    #[test]
    fn an_expired_request_stays_expired_when_more_bytes_arrive() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut sender = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        sender.write_all(b"\r\n\r\n").unwrap();
        let mut partial = b"GET / HTTP/1.1".to_vec();
        assert!(read_head(&mut stream, &mut partial, Instant::now() - Duration::from_secs(1)).is_none());
        assert_eq!(read_head(&mut stream, &mut partial, Instant::now() + REQUEST_TIME).as_deref(), Some("GET / HTTP/1.1"));
    }

    #[test]
    fn the_server_limits_connections_and_joins_every_reader() {
        let dir = crate::test_dir::new("olo-airplay-serve-");
        let file = dir.path().join("film.mp4");
        std::fs::write(&file, "film").unwrap();
        let served = Served::start(File::open(file).unwrap(), Kind { mime: "video/mp4", ext: "mp4" }, "127.0.0.1".parse().unwrap(), "").unwrap();
        let at = served.listener.local_addr().unwrap();
        let mut open = Vec::new();
        for _ in 0..CONNECTIONS {
            let mut stream = TcpStream::connect(at).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            stream.write_all(b"HEAD / HTTP/1.1\r\n\r\n").unwrap();
            let mut response = Vec::new();
            assert!(read_head(&mut stream, &mut response, Instant::now() + REQUEST_TIME).unwrap().starts_with("HTTP/1.1 404"));
            open.push(stream);
        }
        let mut extra = TcpStream::connect(at).unwrap();
        extra.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        assert_eq!(extra.read(&mut [0]).unwrap(), 0);
        let shared = served.shared.clone();
        drop(served);
        assert_eq!(Arc::strong_count(&shared), 1);
        for mut stream in open {
            assert_eq!(stream.read(&mut [0]).unwrap(), 0);
        }
    }

    #[test]
    fn the_media_server_accepts_only_bodyless_requests() {
        let dir = crate::test_dir::new("olo-airplay-serve-");
        let file = dir.path().join("film.mp4");
        std::fs::write(&file, "film").unwrap();
        let served = Served::start(File::open(file).unwrap(), Kind { mime: "video/mp4", ext: "mp4" }, "127.0.0.1".parse().unwrap(), "").unwrap();
        let (at, path) = served.url.strip_prefix("http://").unwrap().split_once('/').unwrap();
        for header in ["Content-Length: 1", "content-length: x", "Content-Length: 0\r\nContent-Length: 3", "Transfer-Encoding: chunked"] {
            let (head, bytes) = ask(at, &format!("GET /{path} HTTP/1.1\r\n{header}\r\n\r\n"));
            assert!(head.starts_with("HTTP/1.1 400") && head.contains("Connection: close") && bytes.is_empty(), "{head}");
        }
        assert!(!served.came()());
        let request = format!("GET /{path} HTTP/1.1\r\nContent-Length: 0\r\n\r\n");
        let (_, body) = ask(at, &request.repeat(2));
        assert!(body.starts_with(b"filmHTTP/1.1 200") && body.ends_with(b"film"));
    }

    /// The whole, a part, its head alone, what isn't there, and
    /// anything that isn't the film; and nothing once it's dropped.
    #[test]
    fn served_whole_and_in_parts_to_who_has_the_address() {
        let dir = crate::test_dir::new("olo-airplay-serve-");
        let source = dir.path().join("a film.mp4");
        let film: Vec<u8> = (0..50_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&source, &film).unwrap();
        let served = Served::start(File::open(&source).unwrap(), Kind { mime: "video/mp4", ext: "mp4" }, "127.0.0.1".parse().unwrap(), "X-Asked-For: yes\r\n").unwrap();
        let (at, path) = served.url.strip_prefix("http://").unwrap().split_once('/').map(|(a, p)| (a.to_owned(), format!("/{p}"))).unwrap();
        assert!(path.ends_with("/film.mp4") && path.len() == "/film.mp4".len() + 33, "{path}");
        // Whoever asks for something else hasn't come for the film. One
        // who asks and leaves has.
        let came = served.came();
        assert!(ask(&at, "GET / HTTP/1.1\r\n\r\n").0.starts_with("HTTP/1.1 404") && !came());
        assert!(ask(&at, &format!("OPTIONS {path} HTTP/1.1\r\n\r\n")).0.starts_with("HTTP/1.1 204") && came());

        let (head, body) = ask(&at, &format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n"));
        assert!(head.starts_with("HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 50000\r\nAccept-Ranges: bytes"), "{head}");
        assert!(head.contains("\r\nX-Asked-For: yes"), "{head}");
        assert_eq!(body, film);
        // Seeking still reads the original film after another file takes its name.
        let replacement = dir.path().join("replacement");
        std::fs::write(&replacement, "different film").unwrap();
        std::fs::rename(replacement, source).unwrap();
        // Two on one connection: a part, then the end.
        let (head, body) = ask(&at, &format!("GET {path} HTTP/1.1\r\nRange: bytes=100-199\r\n\r\nGET {path} HTTP/1.1\r\nrange: bytes=-10\r\n\r\n"));
        assert!(head.starts_with("HTTP/1.1 206 Partial Content") && head.contains("Content-Range: bytes 100-199/50000") && head.contains("Content-Length: 100"), "{head}");
        assert_eq!(&body[..100], &film[100..200]);
        let rest = String::from_utf8_lossy(&body[100..]).into_owned();
        assert!(rest.contains("Content-Range: bytes 49990-49999/50000"), "{rest}");
        assert_eq!(&body[body.len() - 10..], &film[49990..]);
        assert_eq!(served.sent(), 50_000 + 100 + 10);

        let (head, body) = ask(&at, &format!("HEAD {path} HTTP/1.1\r\n\r\n"));
        assert!(head.contains("Content-Length: 50000") && body.is_empty(), "{head}");
        let (head, _) = ask(&at, &format!("GET {path} HTTP/1.1\r\nRange: bytes=50000-\r\n\r\n"));
        assert!(head.starts_with("HTTP/1.1 416") && head.contains("X-Asked-For: yes"), "{head}");
        // (A web page's player asks before it asks for a part.)
        let (head, _) = ask(&at, &format!("OPTIONS {path} HTTP/1.1\r\nAccess-Control-Request-Headers: range\r\n\r\n"));
        assert!(head.starts_with("HTTP/1.1 204") && head.contains("X-Asked-For: yes") && head.contains("Access-Control-Allow-Headers: *, Range"), "{head}");
        assert!(!head.to_ascii_lowercase().contains("\r\ncontent-length:"), "{head}");
        assert!(ask(&at, &format!("POST {path} HTTP/1.1\r\n\r\n")).0.starts_with("HTTP/1.1 405"));
        // Not the film: the folder, the file by its name, another's guess.
        for other in ["/", "/a%20film.mp4", "/00000000000000000000000000000000/film.mp4", "/../../etc/passwd"] {
            assert!(ask(&at, &format!("GET {other} HTTP/1.1\r\n\r\n")).0.starts_with("HTTP/1.1 404"), "{other}");
        }
        drop(served);
        assert!(TcpStream::connect(&at).is_err());
    }
}
