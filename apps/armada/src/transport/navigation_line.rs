//! The connection opens both pipes before any visit. Only workers wait on
//! replies. A batch goes out in full before its caller reads the first one.
use super::*;
use std::collections::VecDeque;
use std::sync::{Mutex, mpsc};

type Answer = Result<RpcReply, String>;

type Lost = Box<dyn Fn(&str) + Send>;

const MAX_PENDING: usize = 128;
const HARD_LIMIT: Duration = Duration::from_secs(300);

struct Waiting {
    id: u64,
    to: mpsc::Sender<Answer>,
    queued: Instant,
    deadline: Instant,
    bytes: usize,
}

impl Waiting {
    fn progress(&mut self, now: Instant, n: usize) {
        if self.bytes == 0 {
            tracing::debug!(id = self.id, first_byte_us = now.duration_since(self.queued).as_micros() as u64, "navigation");
        }
        self.bytes += n;
        self.deadline = (now + ANSWER_WAIT).min(self.queued + HARD_LIMIT);
    }
}

#[derive(Default)]
struct Pending {
    waiting: VecDeque<Waiting>,
    lost: Option<Lost>,
    epoch: u64,
    pipe: Option<RpcPipe>,
    opening: bool,
    cancelled: bool,
}

impl Pending {
    fn wake_at(&self, limit: Instant) -> Instant {
        self.waiting.front().map_or(limit, |head| head.deadline.min(limit))
    }

    fn check(&mut self, now: Instant) -> Result<(), String> {
        if self.cancelled {
            return Err(String::new());
        }
        if self.waiting.front().is_some_and(|w| now >= w.deadline) {
            return Err(self.fail("navigation reply timed out".into(), "timeout"));
        }
        Ok(())
    }

    fn fail(&mut self, why: String, reason: &'static str) -> String {
        self.epoch += 1;
        self.pipe.take();
        tracing::debug!(reason, waiting = self.waiting.len(), bytes = self.waiting.front().map_or(0, |w| w.bytes), "navigation pipe closed");
        for request in self.waiting.drain(..) {
            let _ = request.to.send(Err(why.clone()));
        }
        if !self.cancelled && let Some(lost) = &self.lost {
            lost(&why);
        }
        why
    }

    fn event(&mut self, event: PipeEvent, now: Instant) {
        match event {
            PipeEvent::Reply(reply) => {
                let Some(w) = self.waiting.pop_front() else {
                    self.fail("navigation replies out of order".into(), "unsolicited");
                    return;
                };
                // An old daemon can reject a request before reading its ID.
                if reply.id != w.id && (reply.ok || reply.id != 0) {
                    let why = self.fail("navigation replies out of order".into(), "order");
                    let _ = w.to.send(Err(why));
                    return;
                }
                tracing::debug!(id = w.id, bytes = w.bytes, elapsed_us = w.queued.elapsed().as_micros() as u64, "navigation reply");
                let _ = w.to.send(Ok(*reply));
                if let Some(next) = self.waiting.front_mut() {
                    next.deadline = (now + ANSWER_WAIT).min(next.queued + HARD_LIMIT);
                }
            }
            PipeEvent::Broken(why) => { self.fail(why, "reader"); }
        }
    }
}

pub(crate) struct NavigationLine {
    lists: Line,
    terminal: Line,
}

struct Line {
    conn: Arc<ArmadaConn>,
    pending: Arc<Mutex<Pending>>,
    opened: std::sync::Condvar,
    dial: SignIn,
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

    /// Keep the legacy snapshot off the command pipe. Closing this one
    /// interrupts only its own read, including during a rapid switch.
    pub(crate) fn read_terminal(self: &Arc<Self>, request: Request, stop: &crate::terminal_work::Stop) -> Answer {
        let session = if let Self::RemoteSshStdio { rt, ssh, user, key_fp, older, .. } = &**self {
            let start = rpc_start(user, key_fp.as_deref(), older.load(Ordering::Relaxed))?;
            let Some((session, _)) = terminal_session(rt, ssh, stop)? else {
                return self.read_existing_terminal(request, stop);
            };
            Some((session, start))
        } else {
            None
        };
        let line = Arc::new(Line::new(self));
        let weak = Arc::downgrade(&line);
        if !stop.arm(move || {
            if let Some(line) = weak.upgrade() { line.cancel() }
        }) {
            return Err(String::new());
        }
        let now = Instant::now();
        line.connect(now + ANSWER_WAIT, session)?;
        Ok(line.send([request], now + HARD_LIMIT, None, || stop.mark_dispatched(), None)?.pop().unwrap())
    }

    /// SSH refused a new session before dispatch. The existing stream
    /// retains its reply slot if the pane closes while waiting.
    pub(crate) fn read_existing_terminal(&self, request: Request, stop: &crate::terminal_work::Stop) -> Answer {
        let line = self.navigation_line().ok_or_else(|| olo_kit::en!("the bridge on the host ended").to_owned())?;
        Ok(line.terminal.send([request], Instant::now() + HARD_LIMIT, Some(stop), || stop.mark_dispatched(), None)?.pop().unwrap())
    }

    #[cfg(test)]
    pub(crate) fn open_navigation(self: &Arc<Self>) -> Result<Arc<NavigationLine>, String> {
        self.open_navigation_until(Instant::now() + ANSWER_WAIT, &SignIn::default())
    }

    pub(crate) fn open_navigation_until(self: &Arc<Self>, deadline: Instant, dial: &SignIn) -> Result<Arc<NavigationLine>, String> {
        let line = Arc::new(NavigationLine { terminal: Line::new(self), lists: Line::new(self) });
        dial.listing(&line)?;
        line.terminal.connect(deadline, None)?;
        line.lists.connect(deadline, None)?;
        self.calls().line.set(Arc::downgrade(&line)).map_err(|_| "navigation pipes already open")?;
        Ok(line)
    }
}

impl NavigationLine {
    /// A host refresh includes external probes. Give the batch its own stream
    /// so an unrelated project list can still use the open navigation line.
    pub(crate) fn refresh_until(&self, requests: impl IntoIterator<Item = Request>, deadline: Instant) -> Result<Vec<RpcReply>, String> {
        Line::new(&self.lists.conn).batch_until(requests, deadline)
    }

    pub(crate) fn lost(&self, lost: impl Fn(&str) + Clone + Send + 'static) {
        self.lists.lost(lost.clone());
        self.terminal.lost(lost);
    }

    pub(super) fn cancel(&self) {
        self.lists.cancel();
        self.terminal.cancel();
    }

    pub(super) fn call(&self, request: Request, wait: Duration) -> Answer {
        self.call_until(request, Instant::now() + wait)
    }

    pub(super) fn call_progress(&self, request: Request) -> Answer {
        self.call_until(request, Instant::now() + HARD_LIMIT)
    }

    /// Stay on the stream that returned Hello. Never open a replacement
    /// to acknowledge a disconnected stream's batch.
    pub(crate) fn received_notices(&self, ids: Vec<u64>, deadline: Instant) -> Result<(), String> {
        let reply = self.terminal.send([Request::DaemonStatus], deadline, None, || {}, Some(ids))?.pop().unwrap();
        if reply.ok { Ok(()) } else { Err(reply.error.unwrap_or_else(|| "the host refused the notification receipt".into())) }
    }

    pub(super) fn call_until(&self, request: Request, deadline: Instant) -> Answer {
        let line = match request {
            Request::Hello { .. } => return Ok(self.terminal.send([request], deadline, None, || {}, Some(Vec::new()))?.pop().unwrap()),
            Request::DaemonStatus | Request::PtyAttach { .. } | Request::PtyAttachPacked { .. } | Request::PtyDetach { .. } | Request::PtyColors { .. } | Request::PtyResize { .. } => &self.terminal,
            _ => &self.lists,
        };
        Ok(line.batch_until([request], deadline)?.pop().unwrap())
    }

    pub(crate) fn batch(&self, requests: impl IntoIterator<Item = Request>, wait: Duration) -> Result<Vec<RpcReply>, String> {
        self.lists.batch_until(requests, Instant::now() + wait)
    }

    pub(crate) fn batch_until(&self, requests: impl IntoIterator<Item = Request>, deadline: Instant) -> Result<Vec<RpcReply>, String> {
        remaining(deadline)?;
        self.lists.batch_until(requests, deadline)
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
    fn new(conn: &Arc<ArmadaConn>) -> Self {
        Self {
            conn: conn.clone(),
            pending: Arc::default(),
            dial: SignIn::default(),
            opened: Default::default(),
            #[cfg(test)]
            sent: Default::default(),
        }
    }

    #[cfg(test)]
    fn open(conn: &Arc<ArmadaConn>) -> Result<Self, String> {
        let line = Self::new(conn);
        line.connect(Instant::now() + ANSWER_WAIT, None)?;
        Ok(line)
    }

    // Only one caller dials. The next request may open a replacement,
    // but no caller resends a request after an uncertain write.
    fn connect(&self, deadline: Instant, session: Option<(Closing, RpcStart)>) -> Result<(), String> {
        let deadline = deadline.min(Instant::now() + ANSWER_WAIT);
        let (epoch, wait) = {
            let mut state = self.pending.lock().unwrap();
            loop {
                state.check(Instant::now())?;
                if state.pipe.is_some() { return Ok(()) }
                let wait = remaining(deadline)?;
                if !state.opening {
                    state.opening = true;
                    break (state.epoch, wait);
                }
                state = self.opened.wait_timeout(state, wait).unwrap().0;
            }
        };
        let replies = Arc::downgrade(&self.pending);
        let progress = replies.clone();
        let pipe = self.conn.observed_pipe(wait, Some(&self.dial), session, move |event| {
            if let Some(pending) = replies.upgrade() {
                let mut current = pending.lock().unwrap();
                if current.epoch == epoch { current.event(event, Instant::now()); }
            }
        }, move |n| {
            if let Some(pending) = progress.upgrade() {
                let mut current = pending.lock().unwrap();
                if current.epoch == epoch && let Some(head) = current.waiting.front_mut() {
                    head.progress(Instant::now(), n);
                }
            }
        });
        let mut state = self.pending.lock().unwrap();
        state.opening = false;
        self.opened.notify_all();
        if state.epoch != epoch || state.cancelled {
            return Err(String::new());
        }
        state.pipe = Some(pipe.map_err(|e| state.fail(e, "open"))?);
        Ok(())
    }

    fn lost(&self, lost: impl Fn(&str) + Send + 'static) {
        self.pending.lock().unwrap().lost = Some(Box::new(lost));
    }

    pub(super) fn cancel(&self) {
        self.dial.cancel();
        let mut state = self.pending.lock().unwrap();
        state.cancelled = true;
        self.opened.notify_all();
        state.fail(String::new(), "cancelled");
    }

    #[cfg(test)]
    fn batch(&self, requests: impl IntoIterator<Item = Request>, wait: Duration) -> Result<Vec<RpcReply>, String> {
        self.batch_until(requests, Instant::now() + wait)
    }

    fn batch_until(&self, requests: impl IntoIterator<Item = Request>, deadline: Instant) -> Result<Vec<RpcReply>, String> {
        self.connect(deadline, None)?;
        self.send(requests, deadline, None, || {}, None)
    }

    fn send(
        &self,
        requests: impl IntoIterator<Item = Request>,
        deadline: Instant,
        stop: Option<&crate::terminal_work::Stop>,
        dispatched: impl FnOnce(),
        mut receipt: Option<Vec<u64>>,
    ) -> Result<Vec<RpcReply>, String> {
        let (to, answers) = mpsc::channel();
        if let Some(stop) = stop {
            let wake = to.clone();
            if !stop.arm(move || { let _ = wake.send(Err(String::new())); }) {
                return Err(String::new());
            }
        }
        let mut count = 0;
        let epoch;
        {
            let mut pending = self.pending.lock().unwrap();
            let start = Instant::now();
            pending.check(start)?;
            if stop.is_some_and(crate::terminal_work::Stop::cancelled) || pending.pipe.is_none() {
                return Err(String::new());
            }
            epoch = pending.epoch;
            for request in requests {
                if pending.waiting.len() >= MAX_PENDING {
                    return Err(pending.fail("too many pending navigation requests".into(), "capacity"));
                }
                let id = pending.pipe.as_ref().unwrap().send_with_receipt(request, receipt.take()).map_err(|e| pending.fail(e, "writer"))?;
                pending.waiting.push_back(Waiting { id, to: to.clone(), queued: start, deadline: start + ANSWER_WAIT, bytes: 0 });
                count += 1;
            }
        }
        dispatched();
        #[cfg(test)]
        {
            *self.sent.0.lock().unwrap() += count;
            self.sent.1.notify_all();
        }
        let mut replies = Vec::with_capacity(count);
        while replies.len() < count {
            let until = {
                let mut state = self.pending.lock().unwrap();
                // A reply can win the race with its deadline.
                if let Ok(reply) = answers.try_recv() {
                    replies.push(reply?);
                    continue;
                }
                let now = Instant::now();
                if state.epoch == epoch {
                    state.check(now)?;
                }
                if state.epoch != epoch || now >= deadline {
                    // A shorter caller deadline leaves its slot in order.
                    return Err("navigation reply timed out".into());
                }
                state.wake_at(deadline)
            };
            if let Ok(reply) = answers.recv_timeout(until.saturating_duration_since(Instant::now())) {
                replies.push(reply?);
            }
        }
        Ok(replies)
    }
}

#[cfg(test)]
#[test]
fn a_dial_does_not_lock_pending_or_block_cancellation() {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::{UnixListener, UnixStream};
    let dir = crate::test_dir::TestDir::new("blocked-reopen");
    let mut conn = (*test_rpc::local_conn(&dir, test_rpc::MockRpcController::new())).clone();
    let ArmadaConn::LocalUnix { sock_path, .. } = &mut conn else { unreachable!() };
    *sock_path = dir.join("full.sock");
    let listener = UnixListener::bind(&*sock_path).unwrap();
    // SAFETY: the test owns this listener.
    assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
    let _filler = UnixStream::connect(&*sock_path).unwrap();
    let line = Arc::new(Line::new(&Arc::new(conn)));
    let opening = line.clone();
    let (began, dialing) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        BACKLOG.set(Some(began));
        opening.batch([Request::TreeList], ANSWER_WAIT)
    });
    dialing.recv_timeout(ANSWER_WAIT).unwrap();
    assert!(line.pending.try_lock().unwrap().opening);
    line.cancel();
    assert!(worker.join().unwrap().is_err());
}

#[cfg(test)]
#[test]
fn a_batch_waits_for_the_current_head_and_respects_the_dial_deadline() {
    let start = Instant::now();
    let dial = start + ANSWER_WAIT;
    let project = start + CONNECT_WAIT;
    let mut pending = Pending::default();
    for id in [1, 2] {
        pending.waiting.push_back(Waiting { id, to: mpsc::channel().0, queued: start, deadline: dial, bytes: 0 });
    }
    pending.waiting[0].progress(start + Duration::from_secs(20), 1024);
    assert_eq!(pending.wake_at(dial), dial);
    assert_eq!(pending.wake_at(start + HARD_LIMIT), dial + Duration::from_secs(20));
    let arrived = start + Duration::from_secs(21);
    pending.event(PipeEvent::Reply(Box::new(RpcReply::ok(1, ResponseData::Ok))), arrived);
    let second = arrived + ANSWER_WAIT;
    assert_eq!(pending.wake_at(project), second);
    assert!(pending.check(second).is_err());
    assert!(pending.waiting.is_empty());
}

#[cfg(test)]
#[test]
fn progress_extends_only_the_head_and_stops_at_the_hard_limit() {
    let start = Instant::now();
    let (to, back) = mpsc::channel();
    let mut pending = Pending::default();
    pending.waiting.push_back(Waiting { id: 1, to, queued: start, deadline: start + ANSWER_WAIT, bytes: 0 });
    for second in 1..300 {
        let now = start + Duration::from_secs(second);
        pending.check(now).unwrap();
        pending.waiting.front_mut().unwrap().progress(now, 1);
    }
    assert!(pending.check(start + HARD_LIMIT).is_err());
    assert!(back.try_recv().unwrap().is_err());
    assert!(pending.waiting.is_empty());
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
fn a_silent_list_stream_signals_a_probe_and_leaves_the_terminal_line_open() {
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
            lost.recv_timeout(ANSWER_WAIT).expect("the failed pipe must signal a probe");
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
        // A stalled terminal line signals a probe, independently of presence.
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

#[cfg(test)]
#[test]
fn the_next_read_reopens_only_the_broken_pipe() {
    use super::test_rpc::{MockRpcController, local_conn};
    use std::sync::atomic::Ordering::SeqCst;
    let dir = crate::test_dir::TestDir::new("new-line");
    let host = MockRpcController::new();
    host.set_break_after_answers(1);
    let conn = local_conn(&dir, host.clone());
    let lists = Line::open(&conn).unwrap();
    lists.batch([Request::TreeList], ANSWER_WAIT).unwrap();
    let line = NavigationLine { lists, terminal: Line::open(&conn).unwrap() };
    assert!(line.call(Request::DaemonStatus, ANSWER_WAIT).unwrap().ok);
    assert!(line.call(Request::TreeList, ANSWER_WAIT).is_err());
    assert!(line.call(Request::TreeList, ANSWER_WAIT).unwrap().ok);
    assert!(line.call(Request::DaemonStatus, ANSWER_WAIT).unwrap().ok);
    assert_eq!(host.streams_opened.load(SeqCst), 3);
    assert_eq!(host.envelopes.load(SeqCst), 5, "the failed call was replayed");
}
