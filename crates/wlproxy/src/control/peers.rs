use std::{
    io::{self, Read, Write},
    os::{
        fd::AsRawFd as _,
        unix::net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use super::{Binding, Client, Request};

pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_millis(500);
const REPLY_TIMEOUT: Duration = Duration::from_millis(500);
const CONNECT_RETRY: Duration = Duration::from_millis(10);
const MAX_PEERS: usize = 32;
const ACCEPTS_PER_TURN: usize = 8;
const LINE_LIMIT: usize = 1024;
const WRITE_PER_TURN: usize = 8192;
const CLOSED: i16 = libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;

pub struct Control {
    listener: UnixListener,
    path: PathBuf,
    peers: Vec<Peer>,
}

impl Control {
    pub(super) fn new(listener: UnixListener, path: PathBuf) -> Self {
        Self { listener, path, peers: Vec::new() }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Add the listener and two slots per peer, in the order used by `ready`.
    pub fn poll_fds(&self, fds: &mut Vec<libc::pollfd>) -> Option<Instant> {
        let listener = if self.peers.len() < MAX_PEERS { self.listener.as_raw_fd() } else { -1 };
        fds.push(poll(listener, libc::POLLIN));
        self.peers
            .iter()
            .map(|peer| {
                let mut probe = -1;
                let mut wake = peer.deadline;
                let events = match &peer.state {
                    State::Read(_) => libc::POLLIN,
                    State::Write { .. } => libc::POLLOUT,
                    State::Connect(destination) => {
                        match &destination.progress {
                            Connect::Later(at) => wake = wake.min(*at),
                            Connect::Pending(socket) => probe = socket.as_raw_fd(),
                        }
                        0
                    }
                };
                fds.push(poll(peer.socket.as_raw_fd(), events));
                fds.push(poll(probe, libc::POLLOUT));
                wake
            })
            .min()
    }

    pub fn ready(&mut self, fds: &[libc::pollfd], clients: &mut [Client], home: &Path) {
        let (ready, remainder) = fds[1..].as_chunks::<2>();
        debug_assert!(remainder.is_empty());
        let mut ready = ready.iter();
        self.peers.retain_mut(|peer| {
            let pair = ready.next().unwrap();
            peer.ready(pair[0].revents, pair[1].revents, clients, home)
        });
        if fds[0].revents & libc::POLLIN == 0 {
            return;
        }
        for _ in 0..ACCEPTS_PER_TURN.min(MAX_PEERS - self.peers.len()) {
            let Ok((socket, _)) = self.listener.accept() else { break };
            if socket.set_nonblocking(true).is_ok() {
                self.peers.push(Peer::new(socket, Instant::now() + REQUEST_TIMEOUT));
            }
        }
    }
}

fn poll(fd: i32, events: i16) -> libc::pollfd {
    libc::pollfd { fd, events, revents: 0 }
}

struct Peer {
    socket: UnixStream,
    deadline: Instant,
    state: State,
}

enum State {
    Read(Vec<u8>),
    Connect(Destination),
    Write { reply: String, sent: usize },
}

struct Destination {
    request: Request,
    binding: Binding,
    progress: Connect,
}

enum Connect {
    Later(Instant),
    Pending(UnixStream),
}

impl Peer {
    fn new(socket: UnixStream, deadline: Instant) -> Self {
        Self { socket, deadline, state: State::Read(Vec::new()) }
    }

    fn ready(&mut self, socket_events: i16, probe_events: i16, clients: &mut [Client], home: &Path) -> bool {
        if Instant::now() >= self.deadline {
            if let State::Connect(destination) = &self.state {
                let _ = self.socket.write(destination.request.connect_error(true).as_bytes());
            }
            return false;
        }
        let state = std::mem::replace(&mut self.state, State::Read(Vec::new()));
        let next = match state {
            State::Read(line) if socket_events & (libc::POLLIN | CLOSED) != 0 => self.read(line, clients, home),
            State::Connect(_) | State::Write { .. } if socket_events & CLOSED != 0 => None,
            State::Connect(destination) => self.connect(destination, probe_events, clients, home),
            State::Write { reply, sent } if socket_events & libc::POLLOUT != 0 => self.write(reply, sent),
            waiting => Some(waiting),
        };
        if let Some(next) = next {
            self.state = next;
            true
        } else {
            false
        }
    }

    fn read(&mut self, mut line: Vec<u8>, clients: &mut [Client], home: &Path) -> Option<State> {
        let mut bytes = [0; LINE_LIMIT];
        let n = match self.socket.read(&mut bytes[..LINE_LIMIT - line.len()]) {
            Ok(0) => return None,
            Ok(n) => n,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => return Some(State::Read(line)),
            Err(_) => return None,
        };
        let Some(newline) = bytes[..n].iter().position(|byte| *byte == b'\n') else {
            line.extend_from_slice(&bytes[..n]);
            return (line.len() < LINE_LIMIT).then_some(State::Read(line));
        };
        line.extend_from_slice(&bytes[..newline]);
        let line = std::str::from_utf8(&line).ok()?;
        let request = match Request::parse(line.trim(), home) {
            Ok(request) => request,
            Err(error) => return self.reply(error.into()),
        };
        if request.destination().is_some() {
            let binding = request.binding(clients);
            Some(State::Connect(Destination { request, binding, progress: Connect::Later(Instant::now()) }))
        } else {
            self.apply(request, clients, home)
        }
    }

    fn connect(&mut self, mut destination: Destination, events: i16, clients: &mut [Client], home: &Path) -> Option<State> {
        let result = match &destination.progress {
            Connect::Later(at) if Instant::now() >= *at => probe(destination.request.destination().unwrap()),
            Connect::Pending(socket) if events != 0 => socket.take_error().and_then(|error| error.map_or(Ok(None), Err)),
            _ => return Some(State::Connect(destination)),
        };
        destination.progress = match result {
            Ok(Some(socket)) => Connect::Pending(socket),
            Ok(None) => {
                if !destination.binding.accepts(&destination.request.binding(clients)) {
                    return self.reply("error: no such program or window\n".into());
                }
                return self.apply(destination.request, clients, home);
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => Connect::Later(Instant::now() + CONNECT_RETRY),
            Err(error) => return self.reply(destination.request.connect_error(error.kind() == io::ErrorKind::TimedOut)),
        };
        Some(State::Connect(destination))
    }

    fn apply(&mut self, request: Request, clients: &mut [Client], home: &Path) -> Option<State> {
        if Instant::now() >= self.deadline {
            return None;
        }
        self.reply(request.apply(clients, home))
    }

    fn reply(&mut self, reply: String) -> Option<State> {
        // Once applied, acknowledge it before returning to Wayland traffic.
        // An unwritten remainder has its own short deadline.
        self.deadline = Instant::now() + REPLY_TIMEOUT;
        self.write(reply, 0)
    }

    fn write(&mut self, reply: String, mut sent: usize) -> Option<State> {
        let end = (sent + WRITE_PER_TURN).min(reply.len());
        match self.socket.write(&reply.as_bytes()[sent..end]) {
            Ok(0) => return None,
            Ok(wrote) => sent += wrote,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
            Err(_) => return None,
        }
        (sent < reply.len()).then_some(State::Write { reply, sent })
    }
}

/// On Linux an AF_UNIX connect may return EAGAIN before entering the accept
/// queue. Retry only at a later poll turn. Keep EINPROGRESS sockets for poll.
fn probe(path: &Path) -> io::Result<Option<UnixStream>> {
    Ok(match crate::reconnect::connect(path)? {
        crate::reconnect::Connect::Open(_) => None,
        crate::reconnect::Connect::Pending(socket) => Some(socket),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::VERSION;
    use std::{net::Shutdown, os::linux::net::SocketAddrExt as _, os::unix::net::SocketAddr, thread};

    fn paired(deadline: Instant) -> (UnixStream, Peer) {
        let (client, server) = UnixStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        (client, Peer::new(server, deadline))
    }

    fn suspended(request: Request, clients: &[Client]) -> (UnixStream, Peer) {
        let (client, mut peer) = paired(Instant::now() + Duration::from_secs(10));
        let (connected, _other) = UnixStream::pair().unwrap();
        peer.state = State::Connect(Destination { binding: request.binding(clients), request, progress: Connect::Pending(connected) });
        (client, peer)
    }

    fn finish_probe(mut client: UnixStream, mut peer: Peer, clients: &mut [Client], home: &Path) -> String {
        if peer.ready(0, libc::POLLOUT, clients, home) {
            assert!(!peer.ready(libc::POLLOUT, 0, clients, home));
        }
        drop(peer);
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        reply
    }

    #[test]
    fn safety_multi_connection_move_refuses_before_changing_routes() {
        use crate::{client::Phase, wire::Conn};
        let home = Path::new("/fixture/home");
        let mut first = Client::new(Conn::none(), 42, 1000);
        first.sides.push(Client::new(Conn::none(), 42, 1000));
        let mut second = Client::new(Conn::none(), 42, 1000);
        second.phase = Phase::Globals;
        let mut clients = [first, second];
        let request = Request::parse("move-v4 42 p2f666978747572652f746f * -", home).ok().unwrap();
        let (client, control) = suspended(request, &clients);
        let reply = finish_probe(client, control, &mut clients, home);
        assert!(reply.starts_with("error:"));
        assert!(clients.iter().all(|c| c.away.is_none() && c.sides.iter().all(|s| s.away.is_none())), "a refused move changed an earlier connection");
        clients[1].phase = Phase::Down;
        clients[1].fixture_ending();
        let request = Request::parse("move-v4 42 p2f666978747572652f746f * -", home).unwrap();
        assert!(request.apply(&mut clients, home).starts_with("error:"));
        assert!(clients.iter().all(|c| c.away.is_none() && c.sides.iter().all(|s| s.away.is_none())));

        clients[1] = Client::new(Conn::none(), 42, 1000);
        clients[0].sides.push(Client::new(Conn::none(), 42, 1000));
        clients[0].sides[1].away = Some("/fixture/other".into());
        let request = Request::parse("move-v4 42 p2f666978747572652f746f * -", home).unwrap();
        assert_eq!(request.apply(&mut clients, home), "ok\n");
        assert!(clients.iter().all(|c| c.away.as_deref() == Some(Path::new("/fixture/to"))));
        assert_eq!(clients[0].sides[0].away.as_deref(), Some(Path::new("/fixture/to")));
        assert_eq!(clients[0].sides[1].away.as_deref(), Some(Path::new("/fixture/other")));
    }

    #[test]
    fn safety_legacy_where_preserves_internal_carriage_returns() {
        use crate::wire::Conn;
        let home = Path::new("/fixture/home");
        let mut clients = [Client::new(Conn::none(), 42, 1000)];
        clients[0].away = Some("/fixture/raw\rfield\nname".into());
        assert_eq!(Request::Where(42).apply(&mut clients, home), "ok /fixture/raw\rfield\\nname\n");
    }

    #[test]
    fn safety_v4_where_and_launch_exchange_byte_paths() {
        use crate::wire::Conn;
        use std::os::unix::ffi::OsStrExt as _;
        let home = Path::new("/fixture/home");
        let dest = PathBuf::from(std::ffi::OsStr::from_bytes(b"/fixture/path \r\n\xff"));
        let encoded = olo_protocol::wlproxy::encode_path(&dest);
        let mut clients = [Client::new(Conn::none(), 42, 1000)];
        clients[0].away = Some(dest.clone());
        let reply = Request::parse("where-v4 42", home).expect("missing byte-path Where").apply(&mut clients, home);
        assert_eq!(reply, format!("ok {encoded}\n"));
        let line = format!("launch-v4 42 fixture {encoded}");
        let request = Request::parse(&line, home).expect("missing byte-path Launch");
        assert_eq!(request.destination(), Some(dest.as_path()));
    }

    #[test]
    fn capture_fix1_a_completed_move_replies_before_the_next_poll() {
        use crate::wire::Conn;
        let home = Path::new("/fixture/home");
        let destination = Path::new("/fixture/to");
        let mut clients = [Client::new(Conn::none(), 42, 1000)];
        let request = Request::parse("move 42 /fixture/to", home).ok().unwrap();
        let (mut client, mut peer) = suspended(request, &clients);
        let more = peer.ready(0, libc::POLLOUT, &mut clients, home);
        assert_eq!(clients[0].away.as_deref(), Some(destination));
        peer.deadline = Instant::now();
        if more {
            assert!(!peer.ready(libc::POLLOUT, 0, &mut clients, home));
        }
        drop(peer);
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert_eq!(reply, "ok\n", "the client lost the reply for a completed move");
    }

    #[test]
    fn capture_fix1_source_filtered_moves_keep_the_original_side_connections() {
        use crate::wire::Conn;
        let home = Path::new("/fixture/home");
        let other = Path::new("/fixture/other");
        for originally_home in [false, true] {
            let mut program = Client::new(Conn::none(), 42, 1000);
            let mut side = Client::new(Conn::none(), 42, 1000);
            side.away = (!originally_home).then(|| other.into());
            program.sides.push(side);
            let mut clients = [program];
            let request = Request::parse("move-v4 42 p2f666978747572652f746f * -", home).ok().unwrap();
            let (client, peer) = suspended(request, &clients);
            clients[0].sides[0].away = originally_home.then(|| other.into());
            let before = clients[0].sides[0].away.clone();
            let reply = finish_probe(client, peer, &mut clients, home);
            assert!(reply.starts_with("error:"), "a stale side selection was accepted: {reply:?}");
            assert!(clients[0].away.is_none());
            assert_eq!(clients[0].sides[0].away, before);
        }
    }

    #[test]
    fn capture_fix1_source_filtered_moves_reject_empty_selections() {
        use crate::wire::Conn;
        let home = Path::new("/fixture/home");
        let mut clients = [Client::new(Conn::none(), 42, 1000)];
        clients[0].away = Some("/fixture/other".into());
        let request = Request::parse("move-v4 42 p2f666978747572652f746f * -", home).ok().unwrap();
        let (client, peer) = suspended(request, &clients);
        let reply = finish_probe(client, peer, &mut clients, home);
        assert!(reply.starts_with("error:"), "an empty selection was accepted: {reply:?}");
        let direct = Request::parse("move-v4 42 - * p2f666978747572652f746f", home).ok().unwrap();
        assert!(direct.apply(&mut clients, home).starts_with("error:"));
    }

    #[test]
    fn capture_fix1_reply_remainder_has_its_own_budget() {
        let (mut client, mut peer) = paired(Instant::now());
        let previous = peer.deadline;
        let bytes = "a".repeat(WRITE_PER_TURN + 1);
        peer.state = peer.reply(bytes.clone()).unwrap();
        assert!(peer.deadline > previous);
        assert!(matches!(peer.state, State::Write { sent: WRITE_PER_TURN, .. }));
        assert!(!peer.ready(libc::POLLOUT, 0, &mut [], Path::new("/unused")));
        drop(peer);
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert_eq!(reply, bytes);
    }

    #[test]
    fn capture_fix1_launch_keeps_the_original_browser_connection() {
        use crate::wire::Conn;
        let home = Path::new("/fixture/home");
        let mut clients = [Client::new(Conn::none(), 42, 1000), Client::new(Conn::none(), 42, 1000)];
        clients[0].fixture_toplevel(true);
        let request = Request::parse("launch 42 fixture /fixture/to", home).ok().unwrap();
        let (client, peer) = suspended(request, &clients);
        clients[0].fixture_toplevel(false);
        clients[1].fixture_toplevel(true);
        let reply = finish_probe(client, peer, &mut clients, home);
        assert!(reply.starts_with("error:"), "the launch retargeted a different browser connection: {reply:?}");
    }

    #[test]
    fn capture_fix1_list_keeps_records_after_a_byte_path_move() {
        use crate::wire::Conn;
        let home = Path::new("/fixture/home");
        let destination = Path::new("/fixture/line\n\nnext\r");
        let mut clients = [Client::new(Conn::none(), 42, 1000), Client::new(Conn::none(), 43, 1000)];
        let line = format!("move-v4 42 {} * -", olo_protocol::wlproxy::encode_path(destination));
        let request = Request::parse(&line, home).ok().unwrap();
        let (client, peer) = suspended(request, &clients);
        assert_eq!(finish_probe(client, peer, &mut clients, home), "ok\n");
        assert_eq!(clients[0].away.as_deref(), Some(destination));
        let listed = Request::List.apply(&mut clients, home);
        assert!(listed.lines().take_while(|line| !line.is_empty()).any(|line| line.starts_with("43 ")), "{listed:?}");
        let location = Request::Where(42).apply(&mut clients, home);
        assert_eq!(location.lines().count(), 1, "{location:?}");
    }

    fn exchange(request: &[u8]) -> String {
        let home = Path::new("/unused");
        let (mut client, mut peer) = paired(Instant::now() + REQUEST_TIMEOUT);
        client.write_all(request).unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let closed = (0..3).any(|_| !peer.ready(libc::POLLIN | libc::POLLOUT, 0, &mut [], home));
        assert!(closed, "the control request did not finish");
        drop(peer);
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        reply
    }

    #[test]
    fn control_requires_a_terminated_request_line() {
        assert_eq!(exchange(b"version\r\n"), format!("ok {VERSION}\n"));
        assert_eq!(exchange(b"version"), "");
        assert_eq!(exchange(&[b' '; LINE_LIMIT]), "");
    }

    #[test]
    fn a_control_request_has_one_deadline_for_its_whole_line() {
        let home = Path::new("/unused");
        let (mut client, mut peer) = paired(Instant::now() + REQUEST_TIMEOUT);
        client.write_all(b"ver").unwrap();
        assert!(peer.ready(libc::POLLIN, 0, &mut [], home));
        assert!(matches!(&peer.state, State::Read(line) if line == b"ver"));
        peer.deadline = Instant::now();
        client.write_all(b"sion\n").unwrap();
        assert!(!peer.ready(libc::POLLIN, 0, &mut [], home));
        assert!(matches!(peer.state, State::Read(_)));
    }

    #[test]
    fn deadlines_destination_checks_stop_when_the_request_budget_has_expired() {
        let home = Path::new("/unused");
        for line in ["move 0 /olo-wlproxy-fixture.sock", "launch 0 fixture /olo-wlproxy-fixture.sock"] {
            let (mut client, mut peer) = paired(Instant::now());
            let request = Request::parse(line, home).ok().unwrap();
            peer.state = State::Connect(Destination { binding: request.binding(&[]), request, progress: Connect::Later(Instant::now()) });
            assert!(!peer.ready(0, 0, &mut [], home));
            drop(peer);
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            assert!(response.contains("timed out"), "{response:?}");
        }
    }

    #[test]
    fn capture_cluster_recognizes_byte_paths_and_selectors() {
        use std::os::unix::ffi::OsStrExt as _;
        let home = Path::new(std::ffi::OsStr::from_bytes(b"/fixture/home \xff"));
        let move_window = Request::parse("move-v4 42 p2f666978747572652f686f6d6520ff 7 -", home).ok().unwrap();
        assert!(matches!(move_window, Request::Move { to: None, scope: super::super::Scope::Window { surface: 7, from: None }, .. }));
        assert_eq!(move_window.apply(&mut [], home), "error: no such program\n");
        let send_home = Request::parse("home-v4 p2f666978747572652f686f6d6520ff", home).ok().unwrap();
        assert!(matches!(&send_home, Request::Home(path) if path == home));
        assert_eq!(send_home.apply(&mut [], home), "ok 0\n");
        assert!(Request::parse("move-v4 42 -", home).is_err());
        assert!(Request::parse("move-v4 42 pzz 7 -", home).is_err());
        assert_eq!(exchange(b"move 42 -\n"), "error: no such program\n");
        assert_eq!(exchange(b"move 42 - 7 -\n"), "error: no such program\n");
        assert_eq!(exchange(b"move 42 - * -\n"), "error: no such program\n");
    }

    #[test]
    fn capture_cluster_an_idle_control_peer_yields_to_a_complete_request() {
        let name = format!("olo-proxy-test-idle-{}", std::process::id());
        let addr = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let listener = UnixListener::bind_addr(&addr).unwrap();
        listener.set_nonblocking(true).unwrap();
        let idle = UnixStream::connect_addr(&addr).unwrap();
        let mut ready = UnixStream::connect_addr(&addr).unwrap();
        ready.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        ready.write_all(b"version\n").unwrap();
        let server = thread::spawn(move || {
            let home = Path::new("/unused");
            let mut control = Control::new(listener, PathBuf::new());
            for _ in 0..2 {
                let mut fds = Vec::new();
                control.poll_fds(&mut fds);
                // SAFETY: the poll records belong to this control listener and its peers.
                assert!(unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, 1000) } > 0);
                control.ready(&fds, &mut [], home);
            }
            assert_eq!(control.peers.len(), 1);
            assert!(matches!(control.peers[0].state, State::Read(_)), "the idle peer should still be waiting");
        });
        let mut version = String::new();
        ready.read_to_string(&mut version).unwrap();
        server.join().unwrap();
        drop(idle);
        assert_eq!(version, format!("ok {VERSION}\n"));
    }

    #[test]
    fn capture_cluster_a_pending_destination_yields_to_other_commands() {
        let name = format!("olo-proxy-test-destination-{}", std::process::id());
        let addr = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let listener = UnixListener::bind_addr(&addr).unwrap();
        let mut control = Control::new(listener, PathBuf::new());
        let home = Path::new("/unused");
        let now = Instant::now();
        let (_waiting, mut probe) = paired(now + Duration::from_secs(10));
        let request = Request::parse("move 42 /unavailable", home).ok().unwrap();
        probe.state = State::Connect(Destination { binding: request.binding(&[]), request, progress: Connect::Later(now + Duration::from_secs(5)) });
        let (mut regular, peer) = paired(now + Duration::from_secs(10));
        regular.write_all(b"version\n").unwrap();
        control.peers.extend([probe, peer]);
        let mut fds = Vec::new();
        assert_eq!(control.poll_fds(&mut fds), Some(now + Duration::from_secs(5)));
        fds[3].revents = libc::POLLIN;
        control.ready(&fds, &mut [], home);
        let mut response = String::new();
        regular.read_to_string(&mut response).unwrap();
        assert_eq!(response, format!("ok {VERSION}\n"));
        assert_eq!(control.peers.len(), 1);
        assert!(matches!(control.peers[0].state, State::Connect(_)));
    }

    #[test]
    fn capture_cluster_a_suspended_move_does_not_retarget_a_new_connection() {
        use crate::wire::Conn;
        let home = Path::new("/unused");
        let request = Request::parse("move 42 /fixture/to", home).ok().unwrap();
        let original = Client::new(Conn::none(), 42, 1000);
        let binding = request.binding(&[original]);
        let mut replacement = [Client::new(Conn::none(), 42, 1000)];
        let (mut client, mut peer) = paired(Instant::now() + Duration::from_secs(5));
        let (connected, _destination) = UnixStream::pair().unwrap();
        peer.state = State::Connect(Destination { request, binding, progress: Connect::Pending(connected) });
        assert!(!peer.ready(0, libc::POLLOUT, &mut replacement, home));
        drop(peer);
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert_eq!(reply, "error: no such program or window\n");
        assert!(replacement[0].away.is_none());
    }
}
