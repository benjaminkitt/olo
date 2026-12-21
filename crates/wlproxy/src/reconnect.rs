use std::{
    io,
    os::{fd::AsRawFd as _, unix::net::UnixStream},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::{
    AWAY_GONE,
    client::{Client, Phase},
    wire::Conn,
};

pub(crate) const PATIENCE: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_millis(100);
const ATTEMPTS_PER_TURN: usize = 16;

pub(crate) enum Connect {
    Open(UnixStream),
    Pending(UnixStream),
}

pub(crate) fn connect(path: &Path) -> io::Result<Connect> {
    use rustix::{
        io::Errno,
        net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType},
    };
    let addr = SocketAddrUnix::new(path)?;
    let fd = net::socket_with(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::CLOEXEC | SocketFlags::NONBLOCK, None)?;
    match net::connect(&fd, &addr) {
        Ok(()) => Ok(Connect::Open(UnixStream::from(fd))),
        Err(Errno::INPROGRESS) => Ok(Connect::Pending(UnixStream::from(fd))),
        // Linux reports EAGAIN when an AF_UNIX listener has no room.
        // The caller can retry later with a new socket.
        Err(error) => Err(error.into()),
    }
}

pub(crate) struct Pending {
    socket: UnixStream,
    path: PathBuf,
    deadline: Instant,
}

pub(crate) struct PendingPoll {
    id: u64,
    index: usize,
}

pub(crate) fn poll_fds(clients: &[Client], fds: &mut Vec<libc::pollfd>) -> (Vec<PendingPoll>, Option<Instant>) {
    let mut pending = Vec::new();
    let now = Instant::now();
    let mut wake = None;
    for client in clients.iter().flat_map(|c| std::iter::once(c).chain(&c.sides)).filter(|c| c.phase == Phase::Down) {
        let next = if let Some(attempt) = &client.reconnect {
            pending.push(PendingPoll { id: client.control_id, index: fds.len() });
            fds.push(libc::pollfd { fd: attempt.socket.as_raw_fd(), events: libc::POLLOUT, revents: 0 });
            attempt.deadline
        } else {
            client.last_try.map_or(now, |at| at + RETRY)
        };
        let patience = client.down_since.map_or(now + PATIENCE, |at| at + PATIENCE);
        wake = Some(wake.map_or(next.min(patience), |earliest: Instant| earliest.min(next).min(patience)));
    }
    (pending, wake)
}

pub(crate) fn advance(clients: &mut [Client], upstream: &Path, pending: &[PendingPoll], fds: &[libc::pollfd], cursor: &mut u64) {
    advance_with(clients, upstream, pending, fds, cursor, connect);
}

fn advance_with(clients: &mut [Client], upstream: &Path, pending: &[PendingPoll], fds: &[libc::pollfd], cursor: &mut u64, mut open: impl FnMut(&Path) -> io::Result<Connect>) {
    let readiness: std::collections::HashMap<_, _> = pending.iter().map(|poll| (poll.id, &fds[poll.index])).collect();
    let mut due = Vec::new();
    for (index, client) in clients.iter_mut().enumerate() {
        let ready = readiness.get(&client.control_id).copied();
        if can_retry(client, upstream, ready) {
            due.push((index, None, client.control_id));
        }
        for (side, client) in client.sides.iter_mut().enumerate() {
            let ready = readiness.get(&client.control_id).copied();
            if can_retry(client, upstream, ready) {
                due.push((index, Some(side), client.control_id));
            }
        }
    }
    let after = cursor.wrapping_add(1);
    due.sort_unstable_by_key(|&(_, _, id)| id.wrapping_sub(after));
    for (index, side, id) in due.into_iter().take(ATTEMPTS_PER_TURN) {
        *cursor = id;
        let program = &mut clients[index];
        let client = if let Some(side) = side { &mut program.sides[side] } else { program };
        start_attempt(client, upstream, &mut open);
    }
}

fn can_retry(client: &mut Client, upstream: &Path, ready: Option<&libc::pollfd>) -> bool {
    if client.phase != Phase::Down {
        return false;
    }
    if let Some(attempt) = client.reconnect.take() {
        let target = client.away.as_deref().unwrap_or(upstream);
        if target != attempt.path {
            client.last_try = None;
        } else if ready.is_some_and(|fd| fd.fd == attempt.socket.as_raw_fd() && fd.revents != 0) {
            let outcome = attempt.socket.take_error().and_then(|error| error.map_or(Ok(attempt.socket), Err));
            finish_attempt(client, outcome);
        } else if Instant::now() >= attempt.deadline {
            finish_attempt(client, Err(io::ErrorKind::TimedOut.into()));
        } else {
            client.reconnect = Some(attempt);
        }
    }
    client.phase == Phase::Down && client.reconnect.is_none() && client.last_try.is_none_or(|at| at.elapsed() >= RETRY)
}

fn start_attempt(client: &mut Client, upstream: &Path, open: impl FnOnce(&Path) -> io::Result<Connect>) {
    let now = Instant::now();
    client.last_try = Some(now);
    let path = client.away.as_deref().unwrap_or(upstream);
    match open(path) {
        Ok(Connect::Open(socket)) => finish_attempt(client, Ok(socket)),
        Ok(Connect::Pending(socket)) => client.reconnect = Some(Pending { socket, path: path.to_owned(), deadline: now + RETRY }),
        Err(error) => finish_attempt(client, Err(error)),
    }
}

fn finish_attempt(client: &mut Client, outcome: io::Result<UnixStream>) {
    match outcome {
        Ok(socket) => {
            client.away_gone = None;
            if let Ok(conn) = Conn::new(socket) {
                client.connected(conn);
            }
        }
        Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => client.away_gone = None,
        Err(_) if client.away.is_some() => {
            if client.away_gone.get_or_insert_with(Instant::now).elapsed() > AWAY_GONE {
                crate::log(format!("pid {}: the app_server it was moved to has gone; back to ours", client.pid));
                client.away = None;
                client.away_gone = None;
                client.last_try = None;
                client.down_since = Some(Instant::now());
            }
        }
        Err(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safety_pending_reconnects_leave_room_for_healthy_clients() {
        let home = Path::new("/fixture/home");
        let mut clients: Vec<_> = (0..ATTEMPTS_PER_TURN + 2).map(|pid| Client::new(Conn::none(), pid as i32, 1000)).collect();
        let mut cursor = 0;
        let mut peers = Vec::new();
        advance_with(&mut clients, home, &[], &[], &mut cursor, |_| {
            let (socket, peer) = UnixStream::pair()?;
            peers.push(peer);
            Ok(Connect::Pending(socket))
        });
        assert_eq!(peers.len(), ATTEMPTS_PER_TURN);
        for client in &mut clients[..ATTEMPTS_PER_TURN] {
            client.reconnect.as_mut().unwrap().deadline = Instant::now() + Duration::from_secs(30);
        }
        let mut fds = Vec::new();
        let (pending, _) = poll_fds(&clients, &mut fds);
        // Another client can connect on this turn while the first batch is pending.
        let mut ready_peers = Vec::new();
        advance_with(&mut clients, home, &pending, &fds, &mut cursor, |_| {
            let (socket, peer) = UnixStream::pair()?;
            ready_peers.push(peer);
            Ok(Connect::Open(socket))
        });
        assert_eq!(ready_peers.len(), 2);
        assert!(clients[..ATTEMPTS_PER_TURN].iter().all(|client| client.up.is_none()));
        assert!(clients[ATTEMPTS_PER_TURN..].iter().all(|client| client.phase == Phase::Hello));
    }

    #[test]
    fn safety_pending_reconnect_is_dropped_when_the_route_changes() {
        let home = Path::new("/fixture/home");
        let mut clients = [Client::new(Conn::none(), 42, 1000)];
        clients[0].away = Some("/fixture/away".into());
        let (socket, _peer) = UnixStream::pair().unwrap();
        start_attempt(&mut clients[0], home, |_| Ok(Connect::Pending(socket)));
        let mut fds = Vec::new();
        let (pending, _) = poll_fds(&clients, &mut fds);
        assert_eq!(fds.len(), 1);
        fds[0].revents = libc::POLLOUT;
        clients[0].move_to(None).unwrap();
        advance(&mut clients, home, &pending, &fds, &mut 0);
        assert_eq!(clients[0].phase, Phase::Down);
        assert!(clients[0].up.is_none());
    }

    #[test]
    fn deadlines_reconnect_keeps_a_temporarily_unavailable_destination() {
        let mut proxy = Client::new(Conn::none(), 42, 1000);
        let away = PathBuf::from("/fixture/away");
        proxy.away = Some(away.clone());
        proxy.away_gone = Some(Instant::now() - AWAY_GONE - Duration::from_millis(10));
        for kind in [io::ErrorKind::WouldBlock, io::ErrorKind::TimedOut] {
            start_attempt(&mut proxy, Path::new("/fixture/home"), |_| Err(kind.into()));
            assert_eq!(proxy.away.as_ref(), Some(&away));
        }
    }
}
