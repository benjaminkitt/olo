//! SSH stdio bridge (`olo-armadad bridge MODE`, and `stdio-bridge --mode MODE` with the
//! person in its flags, which an older app starts) used as an automatic
//! firewall-friendly fallback when direct UDP QUIC cannot reach the host
//! (e.g. hosts behind TCP-22-only cloud security groups or loopback-only
//! `quic-bridge` policies). `bridge` is told its person in its first line of input
//! ([`read_hello`]), never on its command line.
//!
//! Runs over an already-authenticated SSH exec channel with these modes:
//! - `--mode rpc`: reads newline-delimited `RpcEnvelope` JSON from stdin,
//!   stamps the SSH-authenticated `UserIdentity`, forwards to the local
//!   `olo-armadad` Unix socket, and writes newline-delimited `RpcReply` JSON
//!   to stdout.
//! - `--mode push`: subscribes to the local daemon's live `ServerPush` stream
//!   and writes newline-delimited `ServerPush` JSON to stdout until EOF.
//! - `--mode present`: a person's app's presence channel (a push stream that
//!   makes them present, `olo_armada_proto::presence`), as this bridge's person.
//! - `--mode keys`, `--mode files`, `--mode folders`: the app run's keys channel, a file's
//!   stream, a person's file manager over the host's home; each header's person this
//!   bridge's, whatever the app said.

use std::io::{self, Write};
use std::path::PathBuf;

pub(crate) use olo_armada_core::endpoints::write_all_by_deadline;
use olo_armada_proto::{AuthLevel, RpcEnvelope, RpcReply, UserIdentity};

use crate::server::unix_rpc_at;

/// Open the local end of the keys bridge before relaying either direction.
fn open_keys_channel(sock_path: &std::path::Path, writer: &str, deadline: std::time::Instant) -> Result<std::os::unix::net::UnixStream, String> {
    if !olo_armada_proto::keys::writer_ok(writer) {
        return Err("no writer id for the keys channel".into());
    }
    let mut daemon = connect_unix_by_deadline(sock_path, deadline).map_err(|e| format!("cannot reach the daemon at {}: {e}", sock_path.display()))?;
    let line = format!("{} {writer}\n", olo_armada_proto::keys::KEYS_HEADER);
    write_all_by_deadline(&mut daemon, line.as_bytes(), deadline).map_err(|e| e.to_string())?;
    Ok(daemon)
}

/// Send the relay header and consume only its acknowledgment. The helper
/// can send its first bytes in the same packet.
fn screen_header(daemon: &mut std::os::unix::net::UnixStream, line: &[u8], deadline: std::time::Instant) -> Result<(), String> {
    write_all_by_deadline(daemon, line, deadline).map_err(|e| e.to_string())?;
    let no_answer = "the daemon didn’t answer";
    let mut answer = Vec::new();
    let mut byte = [0u8; 1];
    while answer.len() < 4096 {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() || daemon.set_read_timeout(Some(left)).is_err() {
            return Err(no_answer.into());
        }
        match std::io::Read::read(daemon, &mut byte) {
            Ok(1) if byte[0] == b'\n' => break,
            Ok(1) => answer.push(byte[0]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            _ => return Err(no_answer.into()),
        }
    }
    let answer = String::from_utf8_lossy(&answer).into_owned();
    if answer != "OK" {
        return Err(answer.strip_prefix("ERR ").unwrap_or(&answer).to_owned());
    }
    daemon.set_read_timeout(None).map_err(|e| e.to_string())
}

/// `olo-armadad screen-relay [--once] RUN HELPER-ID ARGS...`: a command of Olo's helper on
/// an agent's screens, run in its run by the daemon, its input and output this one's;
/// `once`, run to its end, ending as it ended (its exit code; what it said on its output
/// and errors, on this one's), as a command run on the host itself would. The exit code.
pub fn screen_relay(sock_path: &std::path::Path, run: &str, helper: &str, args: &[String], once: bool) -> Result<i32, String> {
    use olo_armada_core::endpoints::{SCREEN_HEADER, SCREEN_ONCE_HEADER};
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut daemon = connect_unix_by_deadline(sock_path, deadline).map_err(|e| format!("cannot reach the daemon at {}: {e}", sock_path.display()))?;
    let args = serde_json::to_string(args).map_err(|e| e.to_string())?;
    let header = if once { SCREEN_ONCE_HEADER } else { SCREEN_HEADER };
    screen_header(&mut daemon, format!("{header} {run} {helper} {args}\n").as_bytes(), deadline)?;
    if !once {
        // A stream can last as long as its screen is followed.
        return relay(daemon, false).map(|()| 0);
    }
    // (One line, how it went: the supervisor keeps 4 MiB of each of what it says, so it is
    // no longer than that, escaped; and within the two minutes the command is given, with
    // room for its answer to come, never waited on past that.)
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(135);
    let mut said = Vec::new();
    let mut buf = [0u8; 64 * 1024];
    while !said.contains(&b'\n') && said.len() < 32 * 1024 * 1024 {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() || daemon.set_read_timeout(Some(left)).is_err() {
            return Err("the agent’s run didn’t say in time how the command ended".into());
        }
        match std::io::Read::read(&mut daemon, &mut buf) {
            Ok(0) => break,
            Ok(n) => said.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => return Err("the agent’s run didn’t say in time how the command ended".into()),
            Err(e) => return Err(e.to_string()),
        }
    }
    let line = said.split(|b| *b == b'\n').next().unwrap_or_default();
    let ended: olo_armada_pty::SuperviseAnswer = serde_json::from_slice(line).map_err(|_| "the agent’s run didn’t say how the command ended".to_owned())?;
    let _ = io::stdout().lock().write_all(ended.stdout.as_bytes());
    let _ = io::stderr().lock().write_all(ended.stderr.as_bytes());
    // (-1: it couldn't be run, or ran out of time; what it said says which.)
    Ok(if (0..=255).contains(&ended.code) { ended.code } else { 1 })
}

/// A forwarded TCP port can finish its output while it still reads the request.
fn relay(mut daemon: std::os::unix::net::UnixStream, port: bool) -> Result<(), String> {
    use std::io::Read as _;
    let mut to_daemon = daemon.try_clone().map_err(|e| e.to_string())?;
    let answers = std::thread::spawn(move || {
        let mut input = io::stdin().lock();
        let mut buf = vec![0u8; 64 * 1024];
        while let Ok(n) = input.read(&mut buf) {
            if n == 0 || to_daemon.write_all(&buf[..n]).is_err() {
                break;
            }
        }
        // (Only what goes to it ends: what the helper says after its input ends, as a
        // command given none says all it says then, still comes.)
        let _ = to_daemon.shutdown(std::net::Shutdown::Write);
    });
    let mut out = io::stdout().lock();
    let mut buf = vec![0u8; 64 * 1024];
    while let Ok(n) = daemon.read(&mut buf) {
        if n == 0 && port {
            use std::os::fd::AsRawFd as _;
            // SSH sends EOF once both output pipes close. Dropping the stdout
            // lock alone leaves the pipe open until this process exits.
            let sink = std::fs::File::options().write(true).open("/dev/null").map_err(|e| e.to_string())?;
            for fd in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
                // SAFETY: this process serves only this port. Replace each
                // descriptor atomically so the standard handles stay valid.
                if unsafe { libc::dup2(sink.as_raw_fd(), fd) } < 0 {
                    return Err(io::Error::last_os_error().to_string());
                }
            }
            let _ = answers.join();
            return Ok(());
        }
        if n == 0 || out.write_all(&buf[..n]).is_err() || out.flush().is_err() {
            break;
        }
    }
    let _ = daemon.shutdown(std::net::Shutdown::Both);
    drop(answers);
    Ok(())
}

/// The modes of a stdio bridge.
pub const MODES: [&str; 11] = ["helm", "helm-preview", "login", "port", "rpc", "push", "present", "keys", "files", "folders", "joblog"];

pub(crate) fn support(version: u8, bridge: Option<u16>) -> olo_armada_proto::ports::Support {
    let ssh = std::env::var("SSH_CONNECTION").ok().and_then(|value| value.split_whitespace().nth(3)?.parse().ok());
    olo_armada_proto::ports::Support { version, ssh, bridge }
}

/// The hello line `olo-armadad bridge` is told its person in ([`olo_armada_proto::bridge`]),
/// read from its standard input a byte at a time, so that what follows it is there still
/// for its mode, read as the bridges before it read it: within `BRIDGE_HELLO_WAIT`, of
/// `MAX_BRIDGE_HELLO` bytes at most. Why not, where there is none.
pub fn read_hello() -> Result<olo_armada_proto::bridge::BridgeHello, String> {
    use olo_armada_proto::bridge::{BRIDGE_HELLO_WAIT, BridgeHello, MAX_BRIDGE_HELLO};
    let deadline = std::time::Instant::now() + BRIDGE_HELLO_WAIT;
    let mut line = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(format!("no hello line within {} s", BRIDGE_HELLO_WAIT.as_secs()));
        }
        let mut ready = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
        // SAFETY: one pollfd of ours, for the time left (at least a millisecond).
        let polled = unsafe { libc::poll(&mut ready, 1, left.as_millis().clamp(1, i32::MAX as u128) as i32) };
        if polled < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("its input can’t be read: {e}"));
        }
        if polled == 0 {
            continue;
        }
        let mut byte = 0u8;
        // SAFETY: a byte of ours, read from this process's standard input.
        let read = unsafe { libc::read(0, (&raw mut byte).cast(), 1) };
        if read < 0 {
            let e = io::Error::last_os_error();
            if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) {
                continue;
            }
            return Err(format!("its input can’t be read: {e}"));
        }
        if read == 0 {
            return Err("its input ended before a hello line".into());
        }
        if byte == b'\n' {
            return BridgeHello::read(&line);
        }
        line.push(byte);
        if line.len() >= MAX_BRIDGE_HELLO {
            return Err(format!("its first line is longer than a hello’s {MAX_BRIDGE_HELLO} bytes"));
        }
    }
}

/// The header line this program reads first, of at most `most` bytes; none where it
/// isn't one.
fn header_line(most: usize) -> Result<Vec<u8>, String> {
    use std::io::{BufRead as _, Read as _};
    let mut input = io::stdin().lock();
    let mut line = Vec::new();
    input.by_ref().take(most as u64 + 1).read_until(b'\n', &mut line).map_err(|e| e.to_string())?;
    if line.len() > most || !line.ends_with(b"\n") {
        return Err("no header".into());
    }
    Ok(line)
}

/// `header` said to the daemon after `word`, then the bytes both ways.
fn stream_to_daemon(sock_path: &std::path::Path, word: &str, header: &impl serde::Serialize) -> Result<(), String> {
    let mut daemon = std::os::unix::net::UnixStream::connect(sock_path).map_err(|e| format!("{}: {e}", sock_path.display()))?;
    let json = serde_json::to_string(header).map_err(|e| e.to_string())?;
    daemon.write_all(format!("{word} {json}\n").as_bytes()).map_err(|e| e.to_string())?;
    relay(daemon, word == olo_armada_proto::ports::HEADER)
}

/// A file's bytes (`--mode files`, [`olo_armada_proto::files`]): the header this program
/// reads first, the person in it the one this bridge was started as, whatever the app
/// said; then the bytes both ways.
fn files_channel(sock_path: &std::path::Path, identity: UserIdentity) -> Result<(), String> {
    let said = header_line(olo_armada_proto::files::MAX_FILES_HEADER).map_err(|_| "no file's header".to_owned())?;
    let mut header: olo_armada_proto::files::FileHeader = serde_json::from_slice(&said).map_err(|e| format!("not a file's header: {e}"))?;
    header.user = Some(identity);
    stream_to_daemon(sock_path, olo_armada_proto::files::FILES_HEADER, &header)
}

/// A person's file manager over the host's home (`--mode folders`,
/// [`olo_armada_proto::folders`]): as a file's stream, its header's person this bridge's.
fn folders_channel(sock_path: &std::path::Path, identity: UserIdentity) -> Result<(), String> {
    use olo_armada_proto::folders::{FOLDERS_HEADER, FolderHeader, MAX_HEADER};
    let said = header_line(MAX_HEADER).map_err(|_| "no folders stream's header".to_owned())?;
    let mut header: FolderHeader = serde_json::from_slice(&said).map_err(|e| format!("not a folders stream's header: {e}"))?;
    header.user = Some(identity);
    stream_to_daemon(sock_path, FOLDERS_HEADER, &header)
}

/// A job's log (`--mode joblog`, [`olo_armada_proto::job_log`]): the ask this program reads
/// first, then the log's first line and bytes out, as `oa job log` has them on the host.
fn job_log_channel(sock_path: &std::path::Path) -> Result<(), String> {
    use olo_armada_proto::job_log::{JOB_LOG_HEADER, JobLogAsk, MAX_ASK};
    let said = header_line(MAX_ASK).map_err(|_| "no job log's ask".to_owned())?;
    let ask: JobLogAsk = serde_json::from_slice(&said).map_err(|e| format!("not a job log's ask: {e}"))?;
    stream_to_daemon(sock_path, JOB_LOG_HEADER, &ask)
}

/// A person's app's presence channel (`--mode present`, [`olo_armada_proto::presence`]):
/// the header this program reads first, as the app wrote it, of which only the channel it
/// replaces is the app's to say; who is present is the person this bridge was started as,
/// come by SSH, whatever the app said. Then pushes out and where it is in, till either ends.
fn present_channel(sock_path: &std::path::Path, identity: UserIdentity) -> Result<(), String> {
    use olo_armada_proto::presence::{PRESENT_HEADER, PresenceVia, Presenting};
    let said = olo_armada_core::endpoints::read_line_bounded(&mut io::stdin().lock(), 4096).ok_or("no presence header")?;
    let app: Presenting = serde_json::from_slice(&said).unwrap_or_default();
    let header = Presenting {
        ports: crate::stdio_bridge::support(app.ports.version, None),
        quick: olo_armada_proto::quick::supported(app.quick),
        wire: app.wire,
        user: Some(identity),
        via: Some(PresenceVia::Ssh),
        replaces: app.replaces,
        draws: app.draws,
        scoped_pty: app.scoped_pty,
    };
    let json = serde_json::to_string(&header).map_err(|e| e.to_string())?;
    let mut daemon = std::os::unix::net::UnixStream::connect(sock_path).map_err(|e| format!("cannot reach the daemon at {}: {e}", sock_path.display()))?;
    daemon.write_all(format!("{PRESENT_HEADER} {json}\n").as_bytes()).map_err(|e| e.to_string())?;
    relay(daemon, false)
}

/// Checks whether an idle persistent Unix socket is still open and free of unexpected
/// unread bytes before writing a new RPC request. Uses `MSG_PEEK | MSG_DONTWAIT` so zero
/// bytes are consumed; returns `false` on peer EOF, error, or buffered/pending protocol
/// desync so the bridge reconnects before writing any bytes.
pub(crate) fn unix_stream_alive(fd: std::os::unix::io::RawFd, buffered_bytes: usize) -> bool {
    if buffered_bytes > 0 {
        return false;
    }
    let mut byte = 0u8;
    // SAFETY: nonblocking 1-byte peek on an open stream descriptor owned by the caller.
    let n = unsafe { libc::recv(fd, (&raw mut byte).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
    if n < 0 {
        let err = io::Error::last_os_error();
        return matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted);
    }
    false
}

pub(crate) const BRIDGE_HANDSHAKE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

pub(crate) enum BridgeOpen<T> {
    Ready(T),
    Unsupported,
    Transient(String),
}

pub(crate) fn classify_bridge_ack(n: usize, ack: &str) -> BridgeOpen<()> {
    if n == 0 || !ack.ends_with('\n') {
        BridgeOpen::Transient("daemon closed connection during bridge handshake".into())
    } else if ack.trim() == "OK" {
        BridgeOpen::Ready(())
    } else if ack.contains("invalid_json") {
        BridgeOpen::Unsupported
    } else {
        BridgeOpen::Transient(format!("bridge handshake rejected: {}", ack.trim()))
    }
}

/// Read one `\n`-terminated UTF-8 line from `reader` before `deadline`, updating `SO_RCVTIMEO`
/// before each underlying read so trickling bytes cannot defeat the absolute timeout.
pub(crate) fn read_line_by_deadline(reader: &mut io::BufReader<std::os::unix::net::UnixStream>, out: &mut String, deadline: std::time::Instant) -> io::Result<usize> {
    use std::io::BufRead as _;
    let mut raw = Vec::new();
    loop {
        let rem = deadline.saturating_duration_since(std::time::Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "daemon reply timed out"));
        }
        reader.get_ref().set_read_timeout(Some(rem))?;
        match reader.fill_buf() {
            Ok(&[]) => break,
            Ok(buf) => {
                if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    raw.extend_from_slice(&buf[..=pos]);
                    reader.consume(pos + 1);
                    break;
                }
                let n = buf.len();
                raw.extend_from_slice(buf);
                reader.consume(n);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "daemon reply timed out"));
            }
            Err(e) => return Err(e),
        }
    }
    let s = String::from_utf8(raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let n = s.len();
    out.push_str(&s);
    Ok(n)
}

#[derive(Debug)]
enum BridgeCall {
    Reply(String),
    Fallback,
    Unreachable(String),
}

/// Connect to a Unix domain stream socket before `deadline`. Handles both `EINPROGRESS`
/// (via `poll(POLLOUT)` + `SO_ERROR`) and Linux `AF_UNIX` full-backlog `EAGAIN` (with a
/// 5 ms capped sleep between retries so we neither wedge indefinitely nor hot-spin CPU).
pub(crate) fn connect_unix_by_deadline(path: &std::path::Path, deadline: std::time::Instant) -> io::Result<std::os::unix::net::UnixStream> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::net::UnixStream;

    let bytes = path.as_os_str().as_bytes();
    // SAFETY: zeroed sockaddr_un is valid for AF_UNIX initialization.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid unix socket path"));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    // SAFETY: bounds checked above (`bytes.len() < addr.sun_path.len()`), leaving trailing NUL.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr().cast::<libc::c_char>(), addr.sun_path.as_mut_ptr(), bytes.len());
    }
    let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;

    // SAFETY: creates a new non-blocking cloexec AF_UNIX stream socket wrapped immediately in OwnedFd.
    let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a fresh valid file descriptor just returned by `socket`.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };

    loop {
        // SAFETY: `fd` is open and `addr` is a valid `sockaddr_un` of length `addr_len`.
        let rc = unsafe { libc::connect(fd.as_raw_fd(), (&raw const addr).cast::<libc::sockaddr>(), addr_len) };
        if rc == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            if deadline.saturating_duration_since(std::time::Instant::now()).is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "daemon connect timed out"));
            }
            continue;
        }
        if err.raw_os_error() == Some(libc::EINPROGRESS) {
            loop {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                if rem.is_zero() {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "daemon connect timed out"));
                }
                let timeout_ms = rem.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
                let mut pfd = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
                // SAFETY: `pfd` points to one valid pollfd struct for an open descriptor.
                let pr = unsafe { libc::poll(&raw mut pfd, 1, timeout_ms) };
                if pr == 0 {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "daemon connect timed out"));
                }
                if pr < 0 {
                    let pe = io::Error::last_os_error();
                    if pe.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(pe);
                }
                let mut so_err: libc::c_int = 0;
                let mut so_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                // SAFETY: `fd` is open and `so_err` has length `so_len`.
                if unsafe { libc::getsockopt(fd.as_raw_fd(), libc::SOL_SOCKET, libc::SO_ERROR, (&raw mut so_err).cast(), &raw mut so_len) } != 0 {
                    return Err(io::Error::last_os_error());
                }
                if so_err == 0 {
                    break;
                }
                return Err(io::Error::from_raw_os_error(so_err));
            }
            break;
        }
        if err.kind() == io::ErrorKind::WouldBlock {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            if rem.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "daemon connect timed out"));
            }
            std::thread::sleep(rem.min(std::time::Duration::from_millis(5)));
            continue;
        }
        return Err(err);
    }

    let stream = UnixStream::from(fd);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

fn open_bridge_with_timeout(sock: &std::path::Path, ident_json: &str, timeout: std::time::Duration) -> BridgeOpen<(io::BufReader<std::os::unix::net::UnixStream>, std::os::unix::net::UnixStream)> {
    let deadline = std::time::Instant::now() + timeout;
    let mut stream = match connect_unix_by_deadline(sock, deadline) {
        Ok(s) => s,
        Err(e) => return BridgeOpen::Transient(format!("{}: {e}", sock.display())),
    };
    let hs = format!("{} {ident_json}\n", olo_armada_proto::bridge::BRIDGE_RPC_HEADER);
    if let Err(e) = write_all_by_deadline(&mut stream, hs.as_bytes(), deadline) {
        return BridgeOpen::Transient(e.to_string());
    }
    let read = match stream.try_clone() {
        Ok(r) => r,
        Err(e) => return BridgeOpen::Transient(e.to_string()),
    };
    let mut reader = io::BufReader::with_capacity(64 * 1024, read);
    let mut ack = String::new();
    match read_line_by_deadline(&mut reader, &mut ack, deadline) {
        Ok(n) => match classify_bridge_ack(n, &ack) {
            BridgeOpen::Ready(()) => BridgeOpen::Ready((reader, stream)),
            BridgeOpen::Unsupported => BridgeOpen::Unsupported,
            BridgeOpen::Transient(msg) => BridgeOpen::Transient(msg),
        },
        Err(e) => BridgeOpen::Transient(e.to_string()),
    }
}

fn bridge_rpc_call(
    sock_path: &std::path::Path,
    ident_json: &str,
    trimmed: &str,
    persistent: &mut Option<(io::BufReader<std::os::unix::net::UnixStream>, std::os::unix::net::UnixStream)>,
    bridge_supported: &mut Option<bool>,
    handshake_wait: std::time::Duration,
    rpc_wait: std::time::Duration,
) -> BridgeCall {
    use std::os::unix::io::AsRawFd as _;
    if let Some((reader, _)) = persistent.as_ref()
        && !unix_stream_alive(reader.get_ref().as_raw_fd(), reader.buffer().len())
    {
        *persistent = None;
    }
    if persistent.is_none() {
        match open_bridge_with_timeout(sock_path, ident_json, handshake_wait) {
            BridgeOpen::Ready(pair) => {
                *bridge_supported = Some(true);
                *persistent = Some(pair);
            }
            BridgeOpen::Unsupported => {
                *bridge_supported = Some(false);
                return BridgeCall::Fallback;
            }
            BridgeOpen::Transient(e) => {
                return BridgeCall::Unreachable(e);
            }
        }
    }
    let Some((reader, writer)) = persistent.as_mut() else {
        return BridgeCall::Unreachable("daemon unreachable".into());
    };
    let deadline = std::time::Instant::now() + rpc_wait;
    let mut line_bytes = Vec::with_capacity(trimmed.len() + 1);
    line_bytes.extend_from_slice(trimmed.as_bytes());
    line_bytes.push(b'\n');
    if let Err(e) = write_all_by_deadline(writer, &line_bytes, deadline) {
        *persistent = None;
        return BridgeCall::Unreachable(e.to_string());
    }
    let mut ans = String::new();
    match read_line_by_deadline(reader, &mut ans, deadline) {
        Ok(n) if n > 0 && ans.ends_with('\n') => BridgeCall::Reply(ans),
        Ok(n) if n > 0 => {
            *persistent = None;
            BridgeCall::Unreachable("daemon closed connection mid-reply".into())
        }
        Ok(_) => {
            *persistent = None;
            BridgeCall::Unreachable("daemon closed connection".into())
        }
        Err(e) => {
            *persistent = None;
            BridgeCall::Unreachable(e.to_string())
        }
    }
}

pub fn run_stdio_bridge(sock_path: PathBuf, mode: &str, user_handle: String, user_email: String, display_name: String, key_fingerprint: Option<String>, writer: Option<String>) -> Result<(), String> {
    let env_fp = std::env::var("OLO_ARMADA_KEY_FP").ok().filter(|s| !s.is_empty());
    let auth_level = match key_fingerprint.or(env_fp) {
        Some(fp) => AuthLevel::VerifiedKey { fingerprint: fp },
        None => AuthLevel::ClaimedHandle { handle: user_handle.clone(), email: user_email.clone() },
    };
    let identity = UserIdentity { handle: user_handle, email: user_email, display_name, auth_level };

    match mode {
        "push" => {
            use std::io::Read as _;
            let mut daemon = std::os::unix::net::UnixStream::connect(&sock_path).map_err(|e| format!("cannot reach the daemon at {}: {e}", sock_path.display()))?;
            daemon.write_all(b"SUBSCRIBE_PUSH\n").map_err(|e| e.to_string())?;
            daemon.flush().map_err(|e| e.to_string())?;
            let stdout = io::stdout();
            let mut out = stdout.lock();
            let mut buf = vec![0u8; 64 * 1024];
            while let Ok(n) = daemon.read(&mut buf) {
                if n == 0 || out.write_all(&buf[..n]).is_err() || out.flush().is_err() {
                    break;
                }
            }
            Ok(())
        }
        "rpc" => {
            use std::io::BufReader;
            use std::os::unix::net::UnixStream;
            let stdin = io::stdin();
            let stdout = io::stdout();
            let mut out = stdout.lock();
            let mut input = stdin.lock();
            let ident_json = serde_json::to_string(&identity).map_err(|e| e.to_string())?;
            let mut persistent: Option<(BufReader<UnixStream>, UnixStream)> = None;
            let mut bridge_supported: Option<bool> = None;
            // (Each request as long as the daemon takes, and no longer: read whole, one with no
            // end grew this bridge with whatever was sent.)
            while let Some(line) = olo_armada_core::endpoints::read_line_bounded(&mut input, olo_armada_core::endpoints::MAX_REQUEST_LINE) {
                let line = String::from_utf8_lossy(&line);
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if !trimmed.starts_with('{') {
                    let reply = RpcReply::err(0, "invalid_json", "malformed RPC envelope: expected JSON object");
                    if let Ok(resp) = serde_json::to_string(&reply)
                        && (writeln!(out, "{resp}").is_err() || out.flush().is_err())
                    {
                        break;
                    }
                    continue;
                }
                // Try persistent BRIDGE_RPC raw-line relay first (1 Unix connection for the
                // whole session, zero double JSON parse/serialize). Probe idle sockets before
                // writing so hot-upgrades reconnect cleanly without ever replaying an RPC that
                // was already written to a live socket.
                if bridge_supported != Some(false) {
                    let rpc_wait = olo_armada_proto::answered_within_line(trimmed);
                    match bridge_rpc_call(&sock_path, &ident_json, trimmed, &mut persistent, &mut bridge_supported, BRIDGE_HANDSHAKE_WAIT, rpc_wait) {
                        BridgeCall::Reply(ans) => {
                            if out.write_all(ans.as_bytes()).is_err() || out.flush().is_err() {
                                break;
                            }
                            continue;
                        }
                        BridgeCall::Unreachable(err) => {
                            let id = serde_json::from_str::<serde_json::Value>(trimmed).ok().and_then(|v| v["id"].as_u64()).unwrap_or(0);
                            let reply = RpcReply::err(id, "daemon_unreachable", err);
                            if let Ok(resp) = serde_json::to_string(&reply)
                                && (writeln!(out, "{resp}").is_err() || out.flush().is_err())
                            {
                                break;
                            }
                            continue;
                        }
                        BridgeCall::Fallback => {}
                    }
                }
                let reply = match RpcEnvelope::from_line(trimmed) {
                    Ok((mut env, wire)) => {
                        env.caller.user = Some(identity.clone());
                        unix_rpc_at(&sock_path, &env, wire).unwrap_or_else(|e| RpcReply::err(env.id, "daemon_unreachable", e))
                    }
                    Err(e) => RpcReply::err(0, "invalid_json", e.to_string()),
                };
                if let Ok(resp) = serde_json::to_string(&reply)
                    && (writeln!(out, "{resp}").is_err() || out.flush().is_err())
                {
                    break;
                }
            }
            Ok(())
        }
        "keys" => {
            let deadline = std::time::Instant::now() + BRIDGE_HANDSHAKE_WAIT;
            relay(open_keys_channel(&sock_path, writer.as_deref().unwrap_or_default(), deadline)?, false)
        }
        "files" => files_channel(&sock_path, identity),
        "present" => present_channel(&sock_path, identity),
        "login" => {
            use olo_armada_proto::account_login::{HEADER, MAX_HEADER, Open};
            let line = header_line(MAX_HEADER).map_err(|_| "No login header.")?;
            let header = Open::forwarded(&line, &identity).ok_or("Invalid login header.")?;
            stream_to_daemon(&sock_path, HEADER, &header)
        }
        "helm-preview" => {
            let _ = header_line(4096).map_err(|_| "No Helm preview header.")?;
            stream_to_daemon(&sock_path, olo_armada_proto::helm_preview::HELM_PREVIEW_HEADER, &identity)
        }
        "helm" => {
            let _ = header_line(4096).map_err(|_| "No Helm header.")?;
            stream_to_daemon(&sock_path, olo_armada_proto::helm::HEADER, &identity)
        }
        "port" => {
            use olo_armada_proto::ports::{HEADER, Open};
            let line = header_line(4096).map_err(|_| "No PORT header.")?;
            let mut header: Open = serde_json::from_slice(&line).map_err(|_| "Invalid PORT header.")?;
            header.user = identity;
            stream_to_daemon(&sock_path, HEADER, &header)
        }
        "folders" => folders_channel(&sock_path, identity),
        "joblog" => job_log_channel(&sock_path),
        other => Err(format!("unknown stdio-bridge mode `{other}` (expected `rpc`, `push`, `present`, `keys`, `files`, `folders`, `port`, `login`, `helm`, `helm-preview` or `joblog`)")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, BufReader};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::time::{Duration, Instant};

    #[test]
    fn classify_bridge_ack_requires_trailing_newline() {
        assert!(matches!(classify_bridge_ack(3, "OK\n"), BridgeOpen::Ready(())));
        assert!(matches!(classify_bridge_ack(2, "OK"), BridgeOpen::Transient(_)));
        assert!(matches!(classify_bridge_ack(20, "{\"error_code\":\"invalid_json\"}\n"), BridgeOpen::Unsupported));
        assert!(matches!(classify_bridge_ack(20, "{\"error_code\":\"invalid_json\"}"), BridgeOpen::Transient(_)));
        assert!(matches!(classify_bridge_ack(0, ""), BridgeOpen::Transient(_)));
    }

    #[test]
    fn read_line_by_deadline_stops_trickling_peer_at_absolute_deadline() {
        let (a, mut b) = UnixStream::pair().unwrap();
        let trickle = std::thread::spawn(move || {
            for _ in 0..20 {
                if b.write_all(b"x").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let mut reader = BufReader::new(a);
        let mut line = String::new();
        let err = read_line_by_deadline(&mut reader, &mut line, Instant::now() + Duration::from_millis(120)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        drop(reader);
        let _ = trickle.join();
    }

    #[test]
    fn bridge_rpc_call_enforces_handshake_timeout_rpc_timeout_and_truncated_eof() {
        use std::os::fd::AsRawFd as _;
        let dir = tempfile::Builder::new().prefix("s").rand_bytes(4).tempdir_in(std::env::temp_dir()).unwrap();
        let dir_fd = std::fs::File::open(dir.path()).unwrap();
        // Use /proc/self/fd/<fd>/d.sock so sun_path stays ~23 ASCII bytes regardless of TMPDIR.
        let sock = PathBuf::from(format!("/proc/self/fd/{}/d.sock", dir_fd.as_raw_fd()));
        let listener = UnixListener::bind(&sock).unwrap();

        let server = std::thread::spawn(move || {
            // 1. Handshake timeout: accept and stall without answering.
            let (conn1, _) = listener.accept().unwrap();
            let mut r1 = BufReader::new(conn1.try_clone().unwrap());
            let mut hs1 = String::new();
            let _ = r1.read_line(&mut hs1);
            // Hold open until client closes after timeout.
            let mut buf = [0u8; 1];
            let _ = std::io::Read::read(&mut r1, &mut buf);
            drop(r1);
            drop(conn1);

            // 2. Per-RPC timeout: acknowledge handshake, read RPC, trickle bytes past the
            //    120 ms deadline, then finish with a valid newline-terminated JSON reply so
            //    a missed timeout would yield BridgeCall::Reply instead of Unreachable.
            let (mut conn2, _) = listener.accept().unwrap();
            let mut r2 = BufReader::new(conn2.try_clone().unwrap());
            let mut hs2 = String::new();
            r2.read_line(&mut hs2).unwrap();
            writeln!(conn2, "OK").unwrap();
            let mut rpc2 = String::new();
            r2.read_line(&mut rpc2).unwrap();
            let valid_tail = r#""id":2,"ok":true,"data":{"kind":"ok"}}"#;
            let mut ok = conn2.write_all(b"{").is_ok();
            for _ in 0..15 {
                if !ok {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
                ok = conn2.write_all(b" ").is_ok();
            }
            if ok {
                let _ = writeln!(conn2, "{valid_tail}");
            }
            drop(r2);
            drop(conn2);

            // 3. Truncated reply on EOF without trailing \n.
            let (mut conn3, _) = listener.accept().unwrap();
            let mut r3 = BufReader::new(conn3.try_clone().unwrap());
            let mut hs3 = String::new();
            r3.read_line(&mut hs3).unwrap();
            writeln!(conn3, "OK").unwrap();
            let mut rpc3 = String::new();
            r3.read_line(&mut rpc3).unwrap();
            conn3.write_all(br#"{"id":3,"ok":true"#).unwrap();
            drop(r3);
            drop(conn3);
        });

        let ident = r#"{"handle":"sam","email":"sam@example.org","display_name":"Sam","auth_level":{"verified_key":{"fingerprint":"SHA256:sam"}}}"#;
        let mut persistent = None;
        let mut supported = None;

        // 1. Handshake stall times out cleanly and does not disable BRIDGE_RPC.
        let r1 = bridge_rpc_call(&sock, ident, r#"{"id":1}"#, &mut persistent, &mut supported, Duration::from_millis(120), Duration::from_millis(120));
        assert!(matches!(r1, BridgeCall::Unreachable(ref msg) if msg.contains("timed out")), "expected handshake timeout");
        assert_eq!(supported, None, "handshake timeout must not permanently disable BRIDGE_RPC");
        assert!(persistent.is_none());

        // 2. Per-RPC trickling stall times out cleanly and closes socket without replay.
        let r2 = bridge_rpc_call(&sock, ident, r#"{"id":2}"#, &mut persistent, &mut supported, Duration::from_secs(2), Duration::from_millis(120));
        assert!(matches!(r2, BridgeCall::Unreachable(ref msg) if msg.contains("timed out")), "expected RPC reply timeout");
        assert_eq!(supported, Some(true));
        assert!(persistent.is_none());

        // 3. Partial JSON EOF without \n returns Unreachable and closes socket.
        let r3 = bridge_rpc_call(&sock, ident, r#"{"id":3}"#, &mut persistent, &mut supported, Duration::from_secs(2), Duration::from_secs(2));
        assert!(matches!(r3, BridgeCall::Unreachable(ref msg) if msg.contains("mid-reply")), "expected mid-reply error");
        assert!(persistent.is_none());

        server.join().unwrap();
    }

    #[test]
    fn a_daemon_reading_in_parts_cannot_extend_a_bridge_request() {
        use std::io::Read as _;
        use std::os::fd::AsRawFd as _;

        let (sender, mut daemon) = UnixStream::pair().unwrap();
        let size: libc::c_int = 4096;
        // SAFETY: the test socket and its buffer size are valid for this call.
        let set = unsafe { libc::setsockopt(sender.as_raw_fd(), libc::SOL_SOCKET, libc::SO_SNDBUF, (&raw const size).cast(), std::mem::size_of_val(&size) as _) };
        assert_eq!(set, 0);
        daemon.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut persistent = Some((BufReader::new(sender.try_clone().unwrap()), sender));
        let request = olo_armada_proto::Request::JobShow { job_id: "x".repeat(512 * 1024) };
        let line = RpcEnvelope { id: 1, caller: Default::default(), request }.line_at(0).unwrap();
        let (done, result) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let wait = Duration::from_millis(250);
            let mut supported = Some(true);
            let reply = bridge_rpc_call(std::path::Path::new(""), "{}", &line, &mut persistent, &mut supported, wait, wait);
            let _ = done.send((reply, persistent.is_none()));
        });
        let mut part = [0; 4096];
        daemon.read_exact(&mut part).unwrap();
        let until = Instant::now() + Duration::from_secs(2);
        let reply = loop {
            if let Ok(reply) = result.recv_timeout(Duration::from_millis(50)) {
                break Some(reply);
            }
            if Instant::now() >= until {
                break None;
            }
            if !matches!(daemon.read(&mut part), Ok(1..)) {
                break result.recv_timeout(Duration::from_secs(1)).ok();
            }
        };
        drop(daemon);
        worker.join().unwrap();
        let (reply, closed) = reply.expect("the daemon kept a partial request alive by reading a little at a time");
        assert!(matches!(reply, BridgeCall::Unreachable(ref why) if why.contains("timed out")), "{reply:?}");
        assert!(closed, "a partial request cannot share the next request's channel");
    }

    #[test]
    fn a_screen_relay_limits_the_header_but_keeps_the_helpers_bytes() {
        use std::io::Read as _;

        let request = b"SCREEN run helper [\"stream\",\"test\"]\n";
        let (mut client, mut daemon) = UnixStream::pair().unwrap();
        daemon.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let slow = std::thread::spawn(move || {
            let mut line = [0; 128];
            daemon.read_exact(&mut line[..request.len()]).unwrap();
            assert_eq!(&line[..request.len()], request);
            // Each byte arrives in time for a fresh timeout, but the
            // acknowledgment cannot finish by the original deadline.
            for byte in b"OK\n" {
                std::thread::sleep(Duration::from_millis(120));
                if daemon.write_all(&[*byte]).is_err() {
                    break;
                }
            }
        });
        let result = screen_header(&mut client, request, Instant::now() + Duration::from_millis(250));
        drop(client);
        slow.join().unwrap();
        assert!(result.is_err(), "the relay accepted a late acknowledgment");

        let (mut client, mut daemon) = UnixStream::pair().unwrap();
        daemon.write_all(b"OK\n\x00\x01\xff").unwrap();
        screen_header(&mut client, request, Instant::now() + Duration::from_secs(2)).unwrap();
        assert_eq!(client.read_timeout().unwrap(), None);
        assert_eq!(client.write_timeout().unwrap(), None);
        daemon.shutdown(std::net::Shutdown::Write).unwrap();
        let mut bytes = Vec::new();
        client.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, [0, 1, 255]);
    }

    #[test]
    fn legacy_rpc_stops_writing_when_the_daemon_never_reads() {
        use std::os::fd::AsRawFd as _;
        let dir = tempfile::tempdir().unwrap();
        let folder = std::fs::File::open(dir.path()).unwrap();
        let sock = PathBuf::from(format!("/proc/self/fd/{}/legacy.sock", folder.as_raw_fd()));
        let listener = UnixListener::bind(&sock).unwrap();
        let (sent, received) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let request = olo_armada_proto::Request::JobShow { job_id: "x".repeat(2 << 20) };
            let env = RpcEnvelope { id: 1, caller: Default::default(), request };
            let _ = sent.send(crate::server::unix_rpc_tracked(&sock, &env, 0, Duration::from_millis(300)));
        });
        let result = received.recv_timeout(Duration::from_secs(3));
        drop(listener);
        worker.join().unwrap();
        assert!(matches!(result, Ok(Err(crate::server::RpcFailure::BeforeRequest(why))) if why.contains("timed out")), "the legacy write exceeded its deadline or counted as submitted");
    }

    #[test]
    fn bridge_rpc_connect_respects_handshake_deadline_on_full_backlog() {
        use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
        use std::os::unix::ffi::OsStrExt as _;

        let dir = tempfile::Builder::new().prefix("b").rand_bytes(4).tempdir_in(std::env::temp_dir()).unwrap();
        let dir_fd = std::fs::File::open(dir.path()).unwrap();
        let sock = PathBuf::from(format!("/proc/self/fd/{}/f.sock", dir_fd.as_raw_fd()));

        // Create a Unix listener with backlog=1 and zero acceptors so its queue fills cleanly.
        let raw_l = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        assert!(raw_l >= 0);
        let lfd = unsafe { OwnedFd::from_raw_fd(raw_l) };
        let bytes = sock.as_os_str().as_bytes();
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr().cast::<libc::c_char>(), addr.sun_path.as_mut_ptr(), bytes.len());
        }
        let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
        assert_eq!(unsafe { libc::bind(lfd.as_raw_fd(), (&raw const addr).cast::<libc::sockaddr>(), addr_len) }, 0);
        assert_eq!(unsafe { libc::listen(lfd.as_raw_fd(), 1) }, 0);

        // Fill the listener's pending queue with non-blocking clients held open.
        let mut held_clients: Vec<OwnedFd> = Vec::new();
        let mut filled = false;
        for _ in 0..128 {
            let c = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0) };
            assert!(c >= 0);
            let cfd = unsafe { OwnedFd::from_raw_fd(c) };
            let rc = unsafe { libc::connect(cfd.as_raw_fd(), (&raw const addr).cast::<libc::sockaddr>(), addr_len) };
            if rc == 0 {
                held_clients.push(cfd);
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock || err.raw_os_error() == Some(libc::EINPROGRESS) {
                    filled = true;
                    break;
                }
                panic!("unexpected error while filling backlog: {err}");
            }
        }
        assert!(filled, "Unix listener backlog never filled");

        let ident = r#"{"handle":"sam","email":"sam@example.org","display_name":"Sam","auth_level":{"verified_key":{"fingerprint":"SHA256:sam"}}}"#;
        let (tx, rx) = std::sync::mpsc::channel();
        let sock_for_worker = sock.clone();
        let worker = std::thread::spawn(move || {
            let mut persistent = None;
            let mut supported = None;
            let res = bridge_rpc_call(&sock_for_worker, ident, r#"{"id":99}"#, &mut persistent, &mut supported, Duration::from_millis(120), Duration::from_millis(120));
            let env = RpcEnvelope { id: 100, caller: Default::default(), request: olo_armada_proto::Request::TreeList };
            let legacy = crate::server::unix_rpc_tracked(&sock_for_worker, &env, 0, Duration::from_millis(120));
            let keys = open_keys_channel(&sock_for_worker, "sample", Instant::now() + Duration::from_millis(120));
            let _ = tx.send((res, supported, persistent.is_none(), legacy, keys));
        });
        let outcome = rx.recv_timeout(Duration::from_secs(3));
        drop(lfd);
        drop(held_clients);
        let _ = worker.join();
        let (res, supported, persistent_none, legacy, keys) = outcome.expect("a bridge blocked past its connect deadline on a full Unix backlog");
        assert!(matches!(keys, Err(why) if why.contains("timed out")), "the keys bridge missed its connect deadline");
        assert!(matches!(legacy, Err(crate::server::RpcFailure::BeforeRequest(why)) if why.contains("timed out")));
        assert!(matches!(res, BridgeCall::Unreachable(ref msg) if msg.contains("daemon connect timed out")), "full backlog connect must report daemon connect timed out, got {res:?}");
        assert_eq!(supported, None, "connect timeout must not permanently disable BRIDGE_RPC");
        assert!(persistent_none);
    }
}
