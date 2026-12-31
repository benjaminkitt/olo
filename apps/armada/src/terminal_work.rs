//! Blocking terminal work has its own workers. Each window can have one
//! attach and one history read in progress. Neither uses the UI work pool.
use crate::{AttachAnswer, Msg, term_sync::Decode, transport::ArmadaConn};
use olo_armada_proto::{Request, ResponseData, helm_preview as wire};
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Task = Box<dyn FnOnce() + Send>;
type Queue = VecDeque<(Option<u64>, Task)>;

/// No idle thread. Serialise requests to the same destination. Only
/// adjacent pending updates marked replaceable can supersede one another.
#[derive(Default, Clone)]
pub(super) struct Lane {
    queue: Arc<Mutex<Option<Queue>>>,
}

impl Lane {
    pub fn idle(&self) -> bool {
        self.queue.lock().unwrap().is_none()
    }

    pub fn submit(&self, replace: Option<u64>, task: impl FnOnce() + Send + 'static) {
        let mut queue = self.queue.lock().unwrap();
        if let Some(next) = queue.as_mut() {
            if replace.is_some() && next.back().is_some_and(|(key, _)| *key == replace) {
                next.pop_back();
            }
            next.push_back((replace, Box::new(task)));
            return;
        }
        *queue = Some(VecDeque::new());
        drop(queue);
        let work = self.clone();
        std::thread::spawn(move || {
            task();
            loop {
                let next = {
                    let mut pending = work.queue.lock().unwrap();
                    let Some((_, next)) = pending.as_mut().unwrap().pop_front() else {
                        *pending = None;
                        return;
                    };
                    next
                };
                next();
            }
        });
    }
}

#[derive(Default, Clone)]
pub(super) struct Stop(Arc<Mutex<StopState>>);

#[derive(Default)]
struct StopState {
    cancelled: bool,
    dispatched: bool,
    close: Option<Task>,
}

impl Stop {
    pub fn arm(&self, close: impl FnOnce() + Send + 'static) -> bool {
        let mut state = self.0.lock().unwrap();
        if state.cancelled {
            return false;
        }
        state.close = Some(Box::new(close));
        true
    }

    pub fn cancelled(&self) -> bool {
        self.0.lock().unwrap().cancelled
    }

    // A fresh Stop belongs to one attach. Once the request can reach
    // the host, losing the reply leaves its view number uncertain.
    pub fn mark_dispatched(&self) {
        self.0.lock().unwrap().dispatched = true;
    }

    pub fn dispatched(&self) -> bool {
        self.0.lock().unwrap().dispatched
    }

    fn cancel(&self) {
        let close = {
            let mut state = self.0.lock().unwrap();
            state.cancelled = true;
            state.close.take()
        };
        if let Some(close) = close {
            close();
        }
    }
}

#[derive(Default)]
pub(super) struct Reads {
    attach: Lane,
    history: Lane,
    pending: Option<Stop>,
    shown: Option<(u64, Stop)>,
    streaming: Option<(u64, String)>,
}

impl Drop for Reads {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Reads {
    pub fn streaming(&self, pty: &str) -> bool {
        self.streaming.as_ref().is_some_and(|(_, run)| run == pty)
    }

    pub fn cancel(&mut self) {
        self.streaming = None;
        if let Some(stop) = self.pending.take() { stop.cancel() }
        if let Some((_, stop)) = self.shown.take() { stop.cancel() }
    }

    pub fn accepted(&mut self, n: u64, loaded: bool, history_follows: bool) {
        let Some(stop) = self.pending.take() else { return };
        // SSH may have returned a full snapshot on the existing pipe.
        // Only a split snapshot will report history completion later.
        if !loaded || !history_follows {
            self.finished(n);
        }
        if loaded {
            if let Some((_, old)) = self.shown.replace((n, stop)) { old.cancel() }
        } else {
            stop.cancel();
        }
    }

    pub fn finished(&mut self, n: u64) -> bool {
        if self.streaming.as_ref().is_some_and(|(ask, _)| *ask == n) {
            self.streaming = None;
        }
        self.shown.as_ref().is_some_and(|(shown, _)| n == *shown)
    }

    pub fn start(&mut self, streaming: Option<(u64, String)>, task: impl FnOnce(Stop, Lane) + Send + 'static) {
        self.start_on(self.attach.clone(), Some(0), streaming, task);
    }

    pub fn start_on(&mut self, lane: Lane, replace: Option<u64>, streaming: Option<(u64, String)>, task: impl FnOnce(Stop, Lane) + Send + 'static) {
        self.streaming = streaming;
        let stop = Stop::default();
        if let Some(old) = self.pending.replace(stop.clone()) { old.cancel() }
        let history = self.history.clone();
        let queued = Instant::now();
        lane.submit(replace, move || {
            tracing::debug!(stage = "attach", queue_us = queued.elapsed().as_micros() as u64);
            if !stop.cancelled() { task(stop, history) }
        });
    }
}

// A socket timeout alone never expires a peer trickling bytes forever.
struct Input {
    socket: UnixStream,
    start: Instant,
    bytes: usize,
}

impl Read for Input {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = Duration::from_secs(600).saturating_sub(self.start.elapsed());
        if left.is_zero() { return Err(io::ErrorKind::TimedOut.into()) }
        if self.bytes == 0 || left < crate::transport::ANSWER_WAIT {
            self.socket.set_read_timeout(Some(left.min(crate::transport::ANSWER_WAIT)))?;
        }
        let n = self.socket.read(buf)?;
        if self.bytes == 0 {
            tracing::debug!(stage = "attach", first_byte_us = self.start.elapsed().as_micros() as u64);
        }
        self.bytes += n;
        Ok(n)
    }
}

pub(super) struct History {
    reader: BufReader<Input>,
    decoder: olo_rex_vt::snapshot::LiveSnapshot,
    left: usize,
}

impl History {
    fn read(&mut self, stop: &Stop) -> io::Result<()> {
        let mut complete = false;
        while self.left > 0 && !stop.cancelled() {
            self.reader.get_mut().socket.write_all(b"\"Received\"\n")?;
            let n = self.left.min(wire::BLOCK);
            let bytes = wire::read_block(&mut self.reader, n)?;
            if stop.cancelled() { break }
            self.left -= n;
            complete = self.decoder.append(&bytes).map_err(|_| io::ErrorKind::InvalidData)?;
            if complete != (self.left == 0) { return Err(io::ErrorKind::InvalidData.into()) }
            tracing::trace!(stage = "history", received = self.reader.get_ref().bytes, remaining = self.left);
        }
        if complete { Ok(()) } else { Err(io::ErrorKind::UnexpectedEof.into()) }
    }

    pub fn resume(mut self, lane: Lane, stop: Stop, n: u64, to: olo_kit::Messenger<Msg>) {
        lane.submit(Some(0), move || {
            let result = self.read(&stop);
            stop.0.lock().unwrap().close.take();
            if !stop.cancelled() {
                let complete = result.is_ok();
                tracing::debug!(stage = "history", bytes = self.reader.get_ref().bytes, error = ?result.err().map(|e| e.kind()));
                to.send(Msg::History(n, complete));
            }
        });
    }
}

type Answer = Result<(AttachAnswer, Option<String>, Option<History>), (String, String)>;

fn live((socket, cancel): (UnixStream, crate::transport::StreamCancel), ask: wire::Attach, stop: &Stop, decode: Decode) -> io::Result<Answer> {
    let guard = crate::transport::CancelOnDrop::arm(cancel);
    let close = socket.try_clone()?;
    if !stop.arm(move || {
        drop(guard);
        let _ = close.shutdown(Shutdown::Both);
    }) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    socket.set_write_timeout(Some(crate::transport::ANSWER_WAIT))?;
    let target = ask.target.pty_id.clone();
    let mut input = Input { socket, start: Instant::now(), bytes: 0 };
    let mut command = serde_json::to_vec(&wire::Request::Attach(ask))?;
    command.push(b'\n');
    stop.mark_dispatched();
    input.socket.write_all(&command)?;
    let mut reader = BufReader::with_capacity(64 << 10, input);
    let mut header = Vec::new();
    Read::by_ref(&mut reader).take(64 << 10).read_until(b'\n', &mut header)?;
    if !header.ends_with(b"\n") { return Err(io::ErrorKind::InvalidData.into()) }
    let base = match serde_json::from_slice::<wire::Start>(&header)? {
        Ok(base) => base,
        Err(e) => return Ok(Err(e)),
    };
    if base.pty_id != target || target.is_empty() || base.ready >= base.total || base.total > olo_rex_vt::MAX_SNAPSHOT_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    while bytes.len() < base.ready {
        let n = (base.ready - bytes.len()).min(wire::BLOCK);
        bytes.extend(wire::read_block(&mut reader, n)?);
    }
    let at = Instant::now();
    let (terminal, decoder) = olo_rex_vt::snapshot::LiveSnapshot::begin(bytes).map_err(|_| io::ErrorKind::InvalidData)?;
    if terminal.size() != (base.cols, base.rows) { return Err(io::ErrorKind::InvalidData.into()) }
    tracing::debug!(stage = "attach_base", bytes = reader.get_ref().bytes, decode_us = at.elapsed().as_micros() as u64);
    let over = base.ended.then(|| base.pty_id.clone());
    let answer = decode.publish(base.pty_id, Some(base.seq), terminal);
    Ok(Ok((answer, over, Some(History { reader, decoder, left: base.total - base.ready }))))
}

pub(super) fn read(conn: &Arc<ArmadaConn>, stop: &Stop, stream: Option<wire::Attach>, request: Request, decode: Decode, grid: (u16, u16)) -> Result<Answer, String> {
    let packed = matches!(request, Request::PtyAttachPacked { .. });
    let reply = if let Some(ask) = stream {
        if let Some(socket) = conn.open_terminal(stop)? {
            return live(socket, ask, stop, decode).map_err(|e| e.kind().to_string());
        }
        conn.read_existing_terminal(request, stop)?
    } else {
        conn.read_terminal(request, stop)?
    };
    if !reply.ok {
        return Ok(Err((reply.error_code.unwrap_or_default(), reply.error.unwrap_or_else(|| olo_kit::words::tr("daemon error").into()))));
    }
    let started = Instant::now();
    // An ANSI replay depends on the host's grid for cursor moves and
    // wrapping. Keep the previous size only if the reply gives none.
    let size = |cols, rows| if cols == 0 || rows == 0 { grid } else { (cols, rows) };
    let (answer, over) = match reply.data {
        Some(ResponseData::PtyPacked { snapshot, pty_id, seq, ended, cols, rows }) if packed => {
            let over = ended.then(|| pty_id.clone());
            match wire::unpack(&snapshot, olo_rex_vt::MAX_SNAPSHOT_BYTES) {
                Some(bytes) => (decode.answer(pty_id, Some(seq), bytes, size(cols, rows)), over),
                None => (AttachAnswer::Failed, over),
            }
        }
        Some(ResponseData::PtyAttached { snapshot, pty_id, seq, ended, cols, rows }) => {
            let over = ended.then(|| pty_id.clone());
            (decode.answer(pty_id, seq, snapshot, size(cols, rows)), over)
        }
        _ => (AttachAnswer::Failed, None),
    };
    tracing::debug!(stage = "legacy_attach", decode_us = started.elapsed().as_micros() as u64);
    Ok(Ok((answer, over, None)))
}

#[cfg(test)]
mod tests;
