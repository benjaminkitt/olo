//! The connection opens both pipes before any visit. Only workers wait on
//! replies. A batch goes out in full before its caller reads the first one.
use super::*;
use std::collections::VecDeque;
use std::sync::{Mutex, mpsc};

type Answer = Result<RpcReply, String>;

/// What a line tells when it fails, and why, for the log.
type Lost = Box<dyn FnOnce(&str) + Send>;

const MAX_PENDING: usize = 128;

struct Waiting {
    id: u64,
    to: mpsc::Sender<Answer>,
    deadline: Instant,
}

#[derive(Default)]
struct Pending {
    waiting: VecDeque<Waiting>,
    lost: Option<Lost>,
    broken: Option<String>,
}

impl Pending {
    fn check(&mut self) -> Result<(), String> {
        if self.waiting.front().is_some_and(|w| Instant::now() >= w.deadline) {
            self.fail("navigation reply timed out".into());
        }
        self.broken.clone().map_or(Ok(()), Err)
    }

    fn fail(&mut self, why: String) {
        for request in self.waiting.drain(..) {
            let _ = request.to.send(Err(why.clone()));
        }
        if let Some(lost) = self.lost.take() {
            lost(&why);
        }
        self.broken = Some(why);
    }
}

pub(crate) struct NavigationLine {
    lists: Line,
    terminal: Line,
}

struct Line {
    pipe: Mutex<RpcPipe>,
    pending: Arc<Mutex<Pending>>,
    /// How many requests went out on it, and what tells a test that another did.
    #[cfg(test)]
    sent: (Mutex<usize>, std::sync::Condvar),
}

impl ArmadaConn {
    /// The counter of the calls made over the connection. Each connection has its own,
    /// shared by every handle on it, so it tells one connection to a host from the next.
    pub(crate) fn calls(&self) -> &Arc<Calls> {
        match self {
            #[cfg(unix)]
            Self::LocalUnix { next_id, .. } => next_id,
            Self::RemoteQuic { next_id, .. } | Self::RemoteSshStdio { next_id, .. } => next_id,
        }
    }

    pub(crate) fn navigation_line(&self) -> Option<Arc<NavigationLine>> {
        self.calls().line.get()?.upgrade()
    }

    pub(crate) fn open_navigation(self: &Arc<Self>) -> Result<Arc<NavigationLine>, String> {
        let line = Arc::new(NavigationLine { terminal: Line::open(self)?, lists: Line::open(self)? });
        self.calls().line.set(Arc::downgrade(&line)).map_err(|_| "navigation pipes already open")?;
        Ok(line)
    }
}

impl NavigationLine {
    pub(crate) fn lost(&self, lost: impl FnOnce(&str) + Clone + Send + 'static) {
        self.lists.lost(lost.clone());
        self.terminal.lost(lost);
    }

    pub(super) fn cancel(&self) {
        self.lists.cancel();
        self.terminal.cancel();
    }

    pub(super) fn call(&self, request: Request, wait: Duration) -> Answer {
        let line = match request {
            Request::Hello { .. } | Request::DaemonStatus | Request::PtyAttach { .. } | Request::PtyAttachPacked { .. }
            | Request::PtyDetach { .. } | Request::PtyColors { .. } | Request::PtyResize { .. } => &self.terminal,
            _ => &self.lists,
        };
        Ok(line.batch([request], wait)?.pop().unwrap())
    }

    pub(crate) fn batch(&self, requests: impl IntoIterator<Item = Request>, wait: Duration) -> Result<Vec<RpcReply>, String> {
        self.lists.batch(requests, wait)
    }

    /// How many requests for lists and marks went out so far, once that is `least` or more.
    #[cfg(test)]
    pub(crate) fn sent(&self, least: usize) -> usize {
        let (sent, more) = &self.lists.sent;
        let (sent, out) = more.wait_timeout_while(sent.lock().unwrap(), ANSWER_WAIT, |n| *n < least).unwrap();
        assert!(!out.timed_out(), "hit the hang guard waiting for request {least} to go out: {sent} did");
        *sent
    }
}

impl Line {
    fn open(conn: &Arc<ArmadaConn>) -> Result<Self, String> {
        let pending = Arc::new(Mutex::new(Pending::default()));
        let replies = pending.clone();
        let pipe = conn.open_rpc_pipe(ANSWER_WAIT, move |event| {
            let mut state = replies.lock().unwrap();
            match event {
                PipeEvent::Reply(reply) => {
                    if let Some(Waiting { id, to, .. }) = state.waiting.pop_front() {
                        // An old daemon can reject a new request before reading its ID.
                        if reply.id == id || (!reply.ok && reply.id == 0) {
                            let _ = to.send(Ok(*reply));
                        } else {
                            let why = "navigation replies out of order".to_owned();
                            let _ = to.send(Err(why.clone()));
                            state.fail(why);
                        }
                    }
                }
                PipeEvent::Broken(why) => state.fail(why),
            }
        })?;
        Ok(Self {
            pipe: Mutex::new(pipe),
            pending,
            #[cfg(test)]
            sent: Default::default(),
        })
    }

    fn lost(&self, lost: impl FnOnce(&str) + Send + 'static) {
        let mut state = self.pending.lock().unwrap();
        if let Some(why) = &state.broken {
            lost(why);
        } else {
            state.lost = Some(Box::new(lost));
        }
    }

    pub(super) fn cancel(&self) {
        self.pending.lock().unwrap().fail(String::new());
    }

    fn batch(&self, requests: impl IntoIterator<Item = Request>, wait: Duration) -> Result<Vec<RpcReply>, String> {
        let start = Instant::now();
        let deadline = start + wait;
        let full = start + wait.max(ANSWER_WAIT);
        let (to, answers) = mpsc::channel();
        let mut count = 0;
        {
            let pipe = self.pipe.lock().unwrap();
            let mut pending = self.pending.lock().unwrap();
            pending.check()?;
            // send only enqueues the line. Register the waiter before
            // the reader can take the reply, even on a local socket.
            for request in requests {
                if pending.waiting.len() >= MAX_PENDING {
                    let why = "too many pending navigation requests".to_owned();
                    pending.fail(why.clone());
                    return Err(why);
                }
                let id = pipe.send(request).inspect_err(|why| pending.fail(why.clone()))?;
                pending.waiting.push_back(Waiting { id, to: to.clone(), deadline: full });
                count += 1;
            }
        }
        #[cfg(test)]
        {
            *self.sent.0.lock().unwrap() += count;
            self.sent.1.notify_all();
        }
        let mut replies = Vec::with_capacity(count);
        for _ in 0..count {
            match answers.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(reply) => replies.push(reply?),
                Err(_) => {
                    self.pending.lock().unwrap().check()?;
                    // Leave the sender in order. The reader will discard the
                    // late reply without failing another caller on this pipe.
                    return Err("navigation reply timed out".to_owned());
                }
            }
        }
        Ok(replies)
    }
}

#[cfg(test)]
#[test]
fn switching_terminals_uses_a_separate_line_from_the_project_lists() {
    use super::test_rpc::{MockRpcController, local_conn, quic_conn, ssh_conn};
    use std::sync::atomic::Ordering::SeqCst;
    let dir = crate::test_dir::TestDir::new("navigation");
    for road in ["local", "quic", "ssh"] {
        let host = MockRpcController::new();
        let conn = match road {
            "local" => local_conn(&dir, host.clone()),
            "quic" => quic_conn(host.clone()),
            _ => ssh_conn(host.clone()),
        };
        let _held = conn.open_navigation().unwrap();
        host.set_hold_replies(true);
        let reading = conn.clone();
        let loading = std::thread::spawn(move || crate::fetch_project(&reading, "project".into(), None).unwrap());
        host.wait_until("all six lists before the first reply", ANSWER_WAIT, |h| h.envelopes.load(SeqCst) == 6);
        assert!(conn.ordered().call_reply(Request::DaemonStatus, Duration::ZERO).is_err());
        host.set_hold_replies(false);
        loading.join().unwrap();
        conn.call_reply(Request::PtyDetach { tree_id: "project".into(), handle: "a".into(), present: 1, view_seq: Some(2) }).unwrap();
        conn.call_reply(Request::PtyAttach { tree_id: "project".into(), handle: "b".into(), cols: 80, rows: 24, present: Some(1), view_seq: Some(3) }).unwrap();
        assert_eq!(host.envelopes.load(SeqCst), 9, "{road} lost a terminal request");
        let streams = host.routes.lock().unwrap();
        assert!(streams[..6].iter().all(|s| *s == streams[0]));
        assert!(streams[6..].iter().all(|s| *s != streams[0]), "{road} queued a probe or switch behind a listing");
        assert_eq!(host.streams_opened.load(SeqCst), 2, "{road} opened another socket, stream or SSH command");
    }
}

#[cfg(test)]
#[test]
fn a_silent_list_stream_loses_the_host_even_when_the_probe_answers() {
    use super::test_rpc::{MockRpcController, local_conn, quic_conn, ssh_conn};
    use std::sync::atomic::Ordering::SeqCst;
    for road in ["local", "quic", "ssh"] {
        for expire in [true, false] {
            let dir = crate::test_dir::TestDir::new("silent-list");
            let host = MockRpcController::new();
            let conn = match road {
                "local" => local_conn(&dir, host.clone()),
                "quic" => quic_conn(host.clone()),
                _ => ssh_conn(host.clone()),
            };
            // The server stops answering the first stream after its first reply.
            host.set_blackhole_after_answers(1);
            let lists = Line::open(&conn).unwrap();
            lists.batch([Request::TreeList], ANSWER_WAIT).unwrap();
            let line = NavigationLine { lists, terminal: Line::open(&conn).unwrap() };
            let (tx, lost) = mpsc::channel();
            line.lost(move |_| {
                let _ = tx.send(());
            });
            let limit = if expire { 1 } else { MAX_PENDING };
            let reads = std::iter::repeat_with(|| Request::TreeList).take(limit);
            assert!(line.batch(reads, Duration::ZERO).is_err());
            host.wait_until("all pending reads", ANSWER_WAIT, |h| h.envelopes.load(SeqCst) == limit + 1);
            assert!(line.call(Request::DaemonStatus, ANSWER_WAIT).unwrap().ok);
            assert!(lost.try_recv().is_err());
            if expire {
                line.lists.pending.lock().unwrap().waiting.front_mut().unwrap().deadline = Instant::now();
            }
            assert!(line.batch([Request::TreeList], Duration::ZERO).is_err());
            lost.recv_timeout(ANSWER_WAIT).expect("the host must reconnect");
            assert_eq!(host.envelopes.load(SeqCst), limit + 2);
        }
    }
}

/// A network change asks each host whether it still answers. The question went on the
/// terminal's line, behind an attach still loading, waited its five seconds out there, and
/// a connection that worked was dropped and made again.
#[cfg(test)]
#[test]
fn a_probe_is_answered_while_the_terminal_line_is_still_loading() {
    use super::test_rpc::{MockRpcController, quic_conn, ssh_conn};
    use std::sync::atomic::Ordering::SeqCst;
    for road in ["quic", "ssh"] {
        let host = MockRpcController::new();
        let conn = if road == "quic" { quic_conn(host.clone()) } else { ssh_conn(host.clone()) };
        // The terminal's line is the host's first stream. After one reply it says no more,
        // as while an attach's answer is on its way.
        host.set_blackhole_after_answers(1);
        let terminal = Line::open(&conn).unwrap();
        terminal.batch([Request::DaemonStatus], ANSWER_WAIT).unwrap();
        let line = Arc::new(NavigationLine { terminal, lists: Line::open(&conn).unwrap() });
        conn.calls().line.set(Arc::downgrade(&line)).unwrap();
        let attach = Request::PtyAttach { tree_id: "project".into(), handle: "a".into(), cols: 80, rows: 24, present: Some(1), view_seq: Some(1) };
        assert!(line.call(attach, Duration::ZERO).is_err());
        host.wait_until("the attach", ANSWER_WAIT, |h| h.envelopes.load(SeqCst) == 2);
        assert_eq!(conn.probe(), Ok(()), "{road}: a probe behind a loading terminal lost the host");
        assert_ne!(host.routes.lock().unwrap().last().copied(), Some(1), "{road}: the probe went on the terminal's line");
        // A terminal line that stays silent still loses the host, by the line's own rule.
        let (tx, lost) = mpsc::channel();
        line.lost(move |why| {
            let _ = tx.send(why.to_owned());
        });
        line.terminal.pending.lock().unwrap().waiting.front_mut().unwrap().deadline = Instant::now();
        assert!(line.call(Request::DaemonStatus, Duration::ZERO).is_err());
        assert_eq!(lost.recv_timeout(ANSWER_WAIT).as_deref(), Ok("navigation reply timed out"), "{road}");
    }
}

/// A host at its limit of sessions (sshd's `MaxSessions`) refuses the channel a probe asks
/// on. The refusal counted as the host lost, so each network change dropped a connection
/// whose lines worked.
#[cfg(test)]
#[test]
fn a_probe_refused_a_channel_leaves_the_host_and_its_lines_alone() {
    use super::test_rpc::{MockRpcController, ssh_conn};
    use russh::ChannelOpenFailure::{AdministrativelyProhibited, ResourceShortage};
    use russh::client::PingProbe::{Alive, TimedOut};
    use std::sync::atomic::Ordering::SeqCst;
    let host = MockRpcController::new();
    let conn = ssh_conn(host.clone());
    let line = Arc::new(NavigationLine { terminal: Line::open(&conn).unwrap(), lists: Line::open(&conn).unwrap() });
    conn.calls().line.set(Arc::downgrade(&line)).unwrap();
    line.call(Request::DaemonStatus, ANSWER_WAIT).unwrap();
    line.call(Request::TreeList, ANSWER_WAIT).unwrap();
    let asked = host.envelopes.load(SeqCst);
    // (OpenSSH's own reason, and the one the SSH protocol has for a full host.)
    for reason in [AdministrativelyProhibited, ResourceShortage] {
        host.set_refuse_sessions(Some(reason.clone()));
        assert_eq!(conn.probed(Alive), Ok(()), "{reason:?}");
        assert_eq!(conn.probed(TimedOut), Ok(()), "{reason:?}");
    }
    assert_eq!(host.envelopes.load(SeqCst), asked, "the probe asked on one of the host's lines");
    line.call(Request::DaemonStatus, ANSWER_WAIT).unwrap();
    line.call(Request::TreeList, ANSWER_WAIT).unwrap();
}
