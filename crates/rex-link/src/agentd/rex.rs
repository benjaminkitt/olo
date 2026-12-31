//! The Rex server of this host, as the agents service speaks to it: its
//! control connection over the server's own Unix socket
//! (`rex.control.v1`: requests, their answers, events), and a
//! terminal's stream (`rex.data.terminal.v1`), read only for *that*
//! something was written and for the word that its program ended. What
//! a terminal shows is asked of the server itself
//! ([`Rex::screen`]): the server's own reading of it, the one the Olo
//! desktop draws, never a second emulator's.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::http;

/// Rex added idempotent window creation in revision 26. Older servers
/// can still select any earlier revision.
const API_REVISION: u32 = 26;
const CONTROL: &str = "rex.control.v1";
const TERMINAL: &str = "rex.data.terminal.v1";
const ANSWER_WITHIN: Duration = Duration::from_secs(30);
/// The most of a terminal's text asked for at once: a screen is a few
/// kilobytes (the agents draw on the alternate screen, which has no
/// history), and what is longer is a main screen's history, of which
/// only the end is wanted ([`Rex::screen`]).
const SCREEN_MOST: usize = 256 * 1024;

#[derive(Debug, Clone)]
pub enum RexErr {
    /// The server's own refusal: its code and what it said.
    Api {
        code: String,
        message: String,
    },
    Closed(String),
    Timeout,
    /// This request exceeded the advertised limit before it entered the send queue.
    RequestTooLarge(String),
    /// Only the repeat expired in the local queue. The first request
    /// still has its own outcome on the same connection.
    RepeatExpired,
    Protocol(String),
}

impl std::fmt::Display for RexErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Api { code, message } => write!(f, "{message} ({code})"),
            Self::Closed(why) => write!(f, "the Rex server's connection ended: {why}"),
            Self::Timeout => f.write_str("the Rex server didn't answer in time"),
            Self::RequestTooLarge(what) => f.write_str(what),
            Self::RepeatExpired => f.write_str("the retry expired before it could be sent"),
            Self::Protocol(what) => write!(f, "the Rex server said something unexpected: {what}"),
        }
    }
}

impl RexErr {
    /// The size limit is checked before sending. For window creation,
    /// `request` maps the server's ambiguous timeout to `Timeout`.
    pub(super) fn rules_out_creation(&self) -> bool {
        matches!(self, Self::RequestTooLarge(_) | Self::Api { .. })
    }

    /// Whether the server said the thing asked about is gone (a closed
    /// tab, an ended session).
    pub fn gone(&self) -> bool {
        matches!(self, Self::Api { code, .. } if matches!(code.as_str(), "not_found" | "session_not_found" | "block_not_found" | "window_not_found"))
    }
}

/// What the server says unasked.
#[derive(Debug, Clone)]
pub enum Event {
    /// Of a session: `window_closed`, `block_event`, … with its payload.
    Session { session: String, kind: String, payload: Value },
    /// Of the server: `session_created`, `session_destroyed`, …
    Server { kind: String, payload: Value },
    /// A program of this host connected to a session as client `client`
    /// (a `rex` command): who it is, read as it did (`maker`). Sent
    /// before the `client_connected` it was read at.
    Made { session: String, client: String, maker: super::maker::Maker },
    /// A program of this host connected to a session and had gone
    /// before it could be read: a tab it made has nobody to stand under.
    /// Told so the log says it (a tab at the top level is accounted for
    /// by its time), not acted on.
    Unread { session: String, pid: i32 },
    /// The connection ended.
    Closed(String),
}

enum Out {
    Call { id: String, body: String, reply: oneshot::Sender<Result<Value, RexErr>>, send_by: Option<tokio::time::Instant> },
    Forget(String),
}

/// A keyed create can have two replies in flight. Retire the other
/// request when one succeeds, or when the caller goes away.
struct Pending<'a> {
    tx: &'a mpsc::UnboundedSender<Out>,
    id: Option<String>,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let _ = self.tx.send(Out::Forget(id));
        }
    }
}

/// The control connection.
pub struct Rex {
    tx: mpsc::UnboundedSender<Out>,
    next: AtomicU64,
    socket: PathBuf,
    max_message: usize,
    control_pid: Option<i32>,
    keyed_creation: bool,
    /// The public owner ID in creation events on this connection.
    pub(super) creation_owner: Option<String>,
    pub(super) answer_within: Duration,
}

async fn opened(socket: &Path) -> Result<UnixStream, RexErr> {
    tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(socket)).await.map_err(|_| RexErr::Timeout)?.map_err(|e| RexErr::Closed(format!("{}: {e}", socket.display())))
}

async fn upgraded(stream: UnixStream, path: &str, protocol: &str) -> Result<WebSocketStream<UnixStream>, RexErr> {
    let req = http::Request::builder()
        .uri(format!("ws://localhost{path}"))
        .header("Host", "localhost")
        .header("Upgrade", "websocket")
        .header("Connection", "Upgrade")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", generate_key())
        .header("Sec-WebSocket-Protocol", protocol)
        .body(())
        .map_err(|e| RexErr::Protocol(e.to_string()))?;
    let (ws, _) = tokio::time::timeout(Duration::from_secs(5), tokio_tungstenite::client_async(req, stream)).await.map_err(|_| RexErr::Timeout)?.map_err(|e| RexErr::Closed(e.to_string()))?;
    Ok(ws)
}

impl Rex {
    /// Connects, says who this is (never taken for the Olo desktop:
    /// `olo` picks that among the server's clients by its kind and
    /// name) and begins: the answers to what is asked come back through
    /// the handle, everything else through the events.
    pub async fn connect(socket: &Path) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<Event>), RexErr> {
        Self::connect_on(socket, opened(socket).await?, "Olo agents", true).await
    }

    /// Keep the connection whose peer the vault verified before the handshake.
    pub async fn connect_on(socket: &Path, stream: UnixStream, name: &str, observe: bool) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<Event>), RexErr> {
        let mut ws = upgraded(stream, "/api/control", CONTROL).await?;
        let hello = json!({
            "type": "hello",
            "api_revision": API_REVISION,
            "api_min_revision": 1,
            "client": { "kind": "service", "platform": "linux", "name": name, "version": env!("CARGO_PKG_VERSION") },
        });
        ws.send(Message::Text(hello.to_string().into())).await.map_err(|e| RexErr::Closed(e.to_string()))?;
        let welcome = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(msg) = ws.next().await {
                match msg.map_err(|e| RexErr::Closed(e.to_string()))? {
                    Message::Text(text) => {
                        let v: Value = serde_json::from_str(&text).map_err(|e| RexErr::Protocol(e.to_string()))?;
                        if v["type"] != "welcome" {
                            return Err(RexErr::Protocol(format!("{} where its welcome was due", v["type"])));
                        }
                        return Ok(v);
                    }
                    Message::Ping(p) => ws.send(Message::Pong(p)).await.map_err(|e| RexErr::Closed(e.to_string()))?,
                    Message::Close(_) => return Err(RexErr::Closed("closed before its welcome".into())),
                    _ => {}
                }
            }
            Err(RexErr::Closed("ended before its welcome".into()))
        })
        .await
        .map_err(|_| RexErr::Timeout)??;
        if welcome["protocol"] != CONTROL {
            return Err(RexErr::Protocol(format!("protocol {}", welcome["protocol"])));
        }
        let max_message = welcome["limits"]["max_message_bytes"].as_u64().unwrap_or(1 << 20) as usize;
        let keyed_creation =
            welcome["api_revision"].as_u64() == Some(26) && welcome["api_min_revision"].as_u64().is_none_or(|n| n <= 26) && welcome["api_server_revision"].as_u64().is_none_or(|n| n >= 26);
        let creation_owner = welcome["client"]["id"].as_str().filter(|id| keyed_creation && !id.trim().is_empty()).map(str::to_owned);
        let control_pid = ws.get_ref().peer_cred().ok().and_then(|peer| peer.pid()).filter(|pid| *pid > 0);
        let (tx, rx) = mpsc::unbounded_channel();
        let (events_tx, events) = mpsc::unbounded_channel();
        tokio::spawn(run(ws, rx, events_tx, observe));
        Ok((Arc::new(Self { tx, next: AtomicU64::new(1), socket: socket.to_owned(), max_message, control_pid, keyed_creation, creation_owner, answer_within: ANSWER_WITHIN }), events))
    }

    /// A PID reported by Rex is a local procfs index only if the
    /// control peer and the service share a PID namespace and procfs
    /// uses its numbering. A sandbox may mount its parent's procfs.
    pub(super) fn shares_proc_pids(&self, root: &Path) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        let Some(pid) = self.control_pid else { return false };
        let Ok(status) = std::fs::read_to_string(root.join("self/status")) else { return false };
        let Some(ids) = status.lines().find_map(|line| line.strip_prefix("NStgid:")) else { return false };
        // One ID per namespace from the procfs mount to this process.
        if ids.trim().parse::<u32>().ok() != Some(std::process::id()) {
            return false;
        }
        let Ok(ours) = std::fs::metadata(root.join("self/ns/pid")) else { return false };
        let Ok(peer) = std::fs::metadata(root.join(format!("{pid}/ns/pid"))) else { return false };
        (peer.dev(), peer.ino()) == (ours.dev(), ours.ino())
    }

    /// Let one queued retry miss its sending deadline without delaying
    /// the rest of the private connection or sleeping through the timeout.
    #[cfg(test)]
    pub(super) fn expire_next_repeat(&mut self, queued: Arc<tokio::sync::Notify>) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let control = std::mem::replace(&mut self.tx, tx);
        tokio::spawn(async move {
            let mut queued = Some(queued);
            while let Some(mut message) = rx.recv().await {
                if let Out::Call { send_by: Some(deadline), .. } = &mut message
                    && let Some(ready) = queued.take()
                {
                    *deadline = tokio::time::Instant::now();
                    ready.notify_one();
                }
                if control.send(message).is_err() {
                    break;
                }
            }
        });
    }

    /// One request and its answer's payload.
    pub async fn call(&self, method: &str, payload: Value) -> Result<Value, RexErr> {
        self.call_within(method, payload, self.answer_within).await
    }

    pub async fn call_within(&self, method: &str, payload: Value, within: Duration) -> Result<Value, RexErr> {
        self.request(method, &payload, within, None).await
    }

    /// Rex remembers a successful creation by method, principal and
    /// key for a short time. Keep both requests on this control socket
    /// with exactly the same payload. The original reply stays eligible
    /// until the original deadline, including if the repeat is refused.
    pub(super) async fn new_window(&self, mut payload: Value) -> Result<Value, RexErr> {
        const METHOD: &str = "session.new_window";
        if !self.keyed_creation {
            return self.call(METHOD, payload).await;
        }
        // A fresh 16-byte nonce for this start only. No key received
        // from a caller can select another start's answer.
        payload["idempotency_key"] = json!(generate_key());
        let start = tokio::time::Instant::now();
        let repeat_by = start + Duration::from_secs(2);
        let first = self.request(METHOD, &payload, self.answer_within, None);
        tokio::pin!(first);
        let delay = Duration::from_secs(1).min(self.answer_within / 3);
        tokio::select! {
            biased;
            result = &mut first => return result,
            _ = tokio::time::sleep(delay) => {}
        }
        let remaining = self.answer_within.saturating_sub(start.elapsed());
        if remaining.is_zero() || tokio::time::Instant::now() >= repeat_by {
            return first.await;
        }
        let second = self.request(METHOD, &payload, remaining, Some(repeat_by));
        tokio::pin!(second);
        // Once both requests are out, a refusal only answers one of
        // them. A success on either identifies the tab. Silence on the
        // other leaves the start unconfirmed even after a refusal.
        let (answer, pending) = tokio::select! {
            biased;
            result = &mut second => (result, first),
            result = &mut first => (result, second),
        };
        match answer {
            Ok(created) => Ok(created),
            Err(RexErr::RepeatExpired) => pending.await,
            Err(error) => match pending.await {
                Err(RexErr::RepeatExpired) => Err(error),
                Err(other) if other.rules_out_creation() => Err(error),
                other => other,
            },
        }
    }

    async fn request(&self, method: &str, payload: &Value, within: Duration, send_by: Option<tokio::time::Instant>) -> Result<Value, RexErr> {
        let id = self.next.fetch_add(1, Ordering::Relaxed).to_string();
        let body = if payload.is_null() { json!({ "type": "request", "id": id, "method": method }) } else { json!({ "type": "request", "id": id, "method": method, "payload": payload }) }.to_string();
        if body.len() > self.max_message {
            return Err(RexErr::RequestTooLarge(format!("{method} needs {} bytes. Rex accepts at most {}.", body.len(), self.max_message)));
        }
        let (reply, answer) = oneshot::channel();
        self.tx.send(Out::Call { id: id.clone(), body, reply, send_by }).map_err(|_| RexErr::Closed("the connection's loop ended".into()))?;
        let mut pending = Pending { tx: &self.tx, id: Some(id) };
        match tokio::time::timeout(within, answer).await {
            Ok(received) => {
                pending.id = None;
                match received.map_err(|_| RexErr::Closed("the connection's loop ended".into()))? {
                    // Rex can time out while the creation is still in flight.
                    // Treat either timed-out reply as an unresolved launch.
                    Err(RexErr::Api { code, .. }) if method == "session.new_window" && code == "timeout" => Err(RexErr::Timeout),
                    other => other,
                }
            }
            Err(_) => Err(RexErr::Timeout),
        }
    }

    /// A method of a terminal (`com.superlogical.terminal.METHOD`).
    pub async fn terminal(&self, session: &str, block: &str, method: &str, args: Value) -> Result<Value, RexErr> {
        self.terminal_within(session, block, method, args, ANSWER_WITHIN).await
    }

    /// A method of a terminal bounded by `within`.
    pub async fn terminal_within(&self, session: &str, block: &str, method: &str, args: Value, within: Duration) -> Result<Value, RexErr> {
        self.call_within(&format!("com.superlogical.terminal.{method}"), json!({ "session_id": session, "block_id": block, "args": args }), within).await
    }

    /// Types into a terminal.
    pub async fn write(&self, session: &str, block: &str, data: &str) -> Result<(), RexErr> {
        self.write_within(session, block, data, ANSWER_WITHIN).await
    }

    /// Types into a terminal bounded by `within`.
    pub async fn write_within(&self, session: &str, block: &str, data: &str, within: Duration) -> Result<(), RexErr> {
        self.terminal_within(session, block, "write", json!({ "data": data }), within).await.map(|_| ())
    }

    /// What a terminal shows now, as text: the server's own reading of
    /// its screen (its last `rows` lines; all of it where `rows` is 0).
    /// One request where that is the alternate screen, as an agent's is.
    /// Of a main screen with a long history only the end is fetched:
    /// asked whole, the server would keep each answer for minutes.
    pub async fn screen(&self, session: &str, block: &str, rows: usize) -> Result<String, RexErr> {
        self.screen_within(session, block, rows, ANSWER_WITHIN).await
    }

    /// [`Self::screen`] bounded by a total wall-clock budget `within`.
    pub async fn screen_within(&self, session: &str, block: &str, rows: usize, within: Duration) -> Result<String, RexErr> {
        let text = self.capture(session, block, "text", Some(tokio::time::Instant::now() + within)).await?;
        Ok(last_lines(&text, rows))
    }

    /// All a terminal has, history too (`read --scrollback`, `stop
    /// --save`).
    pub async fn scrollback(&self, session: &str, block: &str, format: &str) -> Result<String, RexErr> {
        self.capture(session, block, format, None).await
    }

    /// A screen read must reach the last row before any key can be
    /// sent. A scrollback export needs the entire capture.
    async fn capture(&self, session: &str, block: &str, format: &str, screen_deadline: Option<tokio::time::Instant>) -> Result<String, RexErr> {
        #[derive(serde::Deserialize)]
        struct Capture {
            content: String,
            id: Option<u64>,
            total: Option<usize>,
            eof: Option<bool>,
        }
        let invalid = || RexErr::Protocol("incomplete terminal capture".into());
        let remaining = || {
            let left = screen_deadline.map_or(ANSWER_WITHIN, |by| by.saturating_duration_since(tokio::time::Instant::now()));
            if left.is_zero() { Err(RexErr::Timeout) } else { Ok(left) }
        };
        let screen = screen_deadline.is_some();
        let most = if screen { SCREEN_MOST } else { self.max_message.saturating_sub(1024).clamp(1, 960 * 1024) };
        let first = self.terminal_within(session, block, "format", json!({ "format": format, "trim": true, "max_bytes": most }), remaining()?).await?;
        let Capture { mut content, id, total, eof } = serde_json::from_value(first).map_err(|_| invalid())?;
        let Some(total) = total else {
            return if id.is_none() && eof != Some(false) { Ok(content) } else { Err(invalid()) };
        };
        if content.len() > total || eof.is_some_and(|end| end != (content.len() == total)) {
            return Err(invalid());
        }
        if content.len() == total {
            return Ok(content);
        }
        let id = id.ok_or_else(invalid)?;
        let mut offset = content.len();
        let skip_history = screen && total - offset > SCREEN_MOST / 4;
        if skip_history {
            offset = total - SCREEN_MOST / 4;
            content.clear();
        }
        let mut chunks = 0;
        while offset < total {
            if screen && chunks == 8 {
                return Err(invalid());
            }
            let piece = self.terminal_within(session, block, "blob_read", json!({ "id": id, "offset": offset }), remaining()?).await?;
            let data = piece["data"].as_str().ok_or_else(invalid)?;
            if piece["id"] != id || piece["total"] != total || data.is_empty() || data.len() > total - offset {
                return Err(invalid());
            }
            offset += data.len();
            if piece["eof"] != (offset == total) {
                return Err(invalid());
            }
            content.push_str(data);
            chunks += 1;
        }
        if skip_history && let Some((_, tail)) = content.split_once('\n') {
            return Ok(tail.to_owned());
        }
        Ok(content)
    }

    /// A terminal's stream, for a session this connection has attached
    /// to (`session.attach`).
    pub async fn stream(&self, session: &str, block: &str) -> Result<TermStream, RexErr> {
        let ticket = self.call("data.connect", json!({ "session_id": session, "block_id": block, "data_ref_id": "terminal", "subprotocol": TERMINAL })).await?;
        let ticket = ticket["ticket"].as_str().ok_or_else(|| RexErr::Protocol("data.connect gave no ticket".into()))?;
        let raw = unbase64url(ticket).filter(|t| t.len() == 16).ok_or_else(|| RexErr::Protocol("a ticket that isn't 16 bytes".into()))?;
        let mut ws = upgraded(opened(&self.socket).await?, "/api/data", TERMINAL).await?;
        let mut hello = vec![0x01u8];
        hello.extend_from_slice(&raw);
        ws.send(Message::Binary(hello.into())).await.map_err(|e| RexErr::Closed(e.to_string()))?;
        let welcome = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(msg) = ws.next().await {
                match msg.map_err(|e| RexErr::Closed(e.to_string()))? {
                    Message::Binary(b) => return Ok(b),
                    Message::Ping(p) => ws.send(Message::Pong(p)).await.map_err(|e| RexErr::Closed(e.to_string()))?,
                    Message::Close(_) => return Err(RexErr::Closed("the stream was refused".into())),
                    _ => {}
                }
            }
            Err(RexErr::Closed("the stream ended before its welcome".into()))
        })
        .await
        .map_err(|_| RexErr::Timeout)??;
        if welcome.len() != 32 || welcome[0] != 0x81 {
            return Err(RexErr::Closed(format!("the stream was refused ({:02x?})", &welcome[..welcome.len().min(2)])));
        }
        let nonce = u64::from_le_bytes(welcome[24..32].try_into().expect("eight bytes"));
        Ok(TermStream { ws, skip: SnapshotSkip::default(), words: Words::new(nonce) })
    }
}

/// The last `rows` lines of `text` (all of it where `rows` is 0), its
/// trailing empty lines left out.
pub fn last_lines(text: &str, rows: usize) -> String {
    let text = text.trim_end_matches(['\n', ' ']);
    if rows == 0 {
        return text.to_owned();
    }
    match text.rmatch_indices('\n').nth(rows - 1) {
        Some((at, _)) => text[at + 1..].to_owned(),
        None => text.to_owned(),
    }
}

fn unbase64url(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u8);
    for c in text.trim_end_matches('=').bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

async fn run(mut ws: WebSocketStream<UnixStream>, mut rx: mpsc::UnboundedReceiver<Out>, events: mpsc::UnboundedSender<Event>, observe: bool) {
    let mut pending: HashMap<String, oneshot::Sender<Result<Value, RexErr>>> = HashMap::new();
    let why = loop {
        tokio::select! {
            out = rx.recv() => match out {
                Some(Out::Call { id, body, reply, send_by }) => {
                    if reply.is_closed() {
                        continue;
                    }
                    if send_by.is_some_and(|by| tokio::time::Instant::now() >= by) {
                        let _ = reply.send(Err(RexErr::RepeatExpired));
                        continue;
                    }
                    pending.insert(id, reply);
                    if let Err(e) = ws.send(Message::Text(body.into())).await {
                        break format!("a request couldn't be sent: {e}");
                    }
                }
                Some(Out::Forget(id)) => {
                    pending.remove(&id);
                }
                None => {
                    let _ = ws.close(None).await;
                    break "closed here".to_owned();
                }
            },
            frame = ws.next() => match frame {
                Some(Ok(Message::Text(text))) => {
                    let Ok(mut v) = serde_json::from_str::<Value>(&text) else { break "a frame that isn't JSON".to_owned() };
                    match v["type"].as_str() {
                        Some("response") => {
                            let Some(reply) = v["id"].as_str().and_then(|id| pending.remove(id)) else { continue };
                            let _ = reply.send(answer(&mut v));
                        }
                        // A vault lookup only needs responses and the
                        // connection ending. Never collect agent activity.
                        Some("event") if observe => {
                            let mut inner = v["payload"].take();
                            let kind = inner["type"].as_str().unwrap_or_default().to_owned();
                            let mut payload = inner["payload"].take();
                            let event = if kind == "session_event" {
                                let session = payload["session_id"].as_str().unwrap_or_default().to_owned();
                                let mut of = payload["event"].take();
                                let (kind, payload) = (of["type"].as_str().unwrap_or_default().to_owned(), of["payload"].take());
                                // (Who connects, read here and now: a `rex`
                                // command that makes a tab is gone a few
                                // milliseconds on, and whose the tab is with
                                // it. `maker`.)
                                if kind == "client_connected"
                                    && let Some((client, pid)) = super::maker::connected(&payload)
                                {
                                    let read = match super::maker::Maker::read(pid) {
                                        Some(maker) => Event::Made { session: session.clone(), client: client.to_owned(), maker },
                                        None => Event::Unread { session: session.clone(), pid },
                                    };
                                    if events.send(read).is_err() {
                                        break "nobody listens here".to_owned();
                                    }
                                }
                                Event::Session { session, kind, payload }
                            } else {
                                Event::Server { kind, payload }
                            };
                            if events.send(event).is_err() {
                                break "nobody listens here".to_owned();
                            }
                        }
                        _ => {}
                    }
                }
                Some(Ok(Message::Ping(p))) => {
                    if ws.send(Message::Pong(p)).await.is_err() {
                        break "a ping couldn't be answered".to_owned();
                    }
                }
                Some(Ok(Message::Close(c))) => break c.map(|c| format!("{} {}", c.code, c.reason)).unwrap_or_else(|| "closed".to_owned()),
                Some(Ok(_)) => {}
                Some(Err(e)) => break e.to_string(),
                None => break "the server went away".to_owned(),
            },
        }
    };
    for (_, reply) in pending.drain() {
        let _ = reply.send(Err(RexErr::Closed(why.clone())));
    }
    let _ = events.send(Event::Closed(why));
}

/// What a response frame answers: the server's refusal, or the payload
/// it carries. A frame with neither is malformed and is no answer: a
/// payload is said even when it is `{}` or `null`, so its absence is not
/// taken for success (Astra, BUG-1 4).
fn answer(frame: &mut Value) -> Result<Value, RexErr> {
    if let Some(error) = frame.get("error").filter(|e| !e.is_null()) {
        return Err(RexErr::Api { code: error["code"].as_str().unwrap_or("error").to_owned(), message: error["message"].as_str().unwrap_or_default().to_owned() });
    }
    match frame.get_mut("payload") {
        Some(payload) => Ok(payload.take()),
        None => Err(RexErr::Protocol("a response without a payload".to_owned())),
    }
}

/// What a terminal's stream says, as far as the service reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Said {
    /// Its program wrote something (this many bytes).
    Output(usize),
    /// Its program ended, with this status.
    Exited(i32),
    /// Its size changed.
    Resized { rows: u16 },
    /// The stream is over: the terminal closed, or the server went.
    Closed,
}

/// A terminal's stream: the picture of the terminal as it stood (passed
/// over: what it shows is asked of the server), then what its program
/// writes, with the server's own words among it.
pub struct TermStream {
    ws: WebSocketStream<UnixStream>,
    skip: SnapshotSkip,
    words: Words,
}

impl TermStream {
    /// The next thing said; a frame of nothing but the first picture
    /// says nothing and is passed over.
    pub async fn next(&mut self) -> Said {
        loop {
            // (A word found in the last frame, after its output was said.)
            if let Some(word) = self.words.found.pop_front() {
                return word;
            }
            match self.ws.next().await {
                Some(Ok(Message::Binary(bytes))) => {
                    let live = &bytes[self.skip.feed(&bytes)..];
                    if live.is_empty() {
                        continue;
                    }
                    let output = self.words.feed(live);
                    if output > 0 {
                        return Said::Output(output);
                    }
                }
                Some(Ok(Message::Ping(p))) => {
                    if self.ws.send(Message::Pong(p)).await.is_err() {
                        return Said::Closed;
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return Said::Closed,
                Some(Ok(_)) => {}
            }
        }
    }
}

/// Finds where the first picture of a terminal ends (`GHOSTSNP`: an
/// envelope of ten bytes, then records, each a header of ten bytes that
/// says its kind and its payload's length, the last of kind 6), without
/// reading it: [`SnapshotSkip::feed`] says where in each frame what the
/// program writes begins.
#[derive(Default)]
pub struct SnapshotSkip {
    /// Bytes of the envelope or of a record's header had so far.
    head: Vec<u8>,
    /// Bytes of a record's payload still to pass.
    payload: usize,
    last: bool,
    enveloped: bool,
    done: bool,
}

impl SnapshotSkip {
    const ENVELOPE: &'static [u8] = b"GHOSTSNP\x01\x00";

    /// The offset in `bytes` where live output begins (`bytes.len()`
    /// where all of it is still the picture).
    pub fn feed(&mut self, bytes: &[u8]) -> usize {
        let mut at = 0;
        while !self.done && at < bytes.len() {
            if self.payload > 0 {
                let pass = self.payload.min(bytes.len() - at);
                self.payload -= pass;
                at += pass;
                if self.payload == 0 && self.last {
                    self.done = true;
                }
                continue;
            }
            self.head.push(bytes[at]);
            at += 1;
            if !self.enveloped {
                // (Not a picture at all: everything is the program's.)
                if self.head[..] != Self::ENVELOPE[..self.head.len()] {
                    self.done = true;
                    return at.saturating_sub(self.head.len());
                }
                if self.head.len() == Self::ENVELOPE.len() {
                    self.enveloped = true;
                    self.head.clear();
                }
            } else if self.head.len() == 10 {
                let tag = u16::from_le_bytes([self.head[0], self.head[1]]);
                self.payload = u32::from_le_bytes([self.head[2], self.head[3], self.head[4], self.head[5]]) as usize;
                self.last = tag == 6;
                self.head.clear();
                if self.payload == 0 && self.last {
                    self.done = true;
                }
            }
        }
        at
    }
}

/// The server's own words in a terminal's output (`ESC _ rex1;NONCE;JSON
/// ESC \`, the nonce this stream's alone, so nothing a program prints is
/// taken for one), found as the output passes, cut anywhere.
struct Words {
    prefix: Vec<u8>,
    state: WordState,
    body: Vec<u8>,
    found: std::collections::VecDeque<Said>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WordState {
    Plain,
    Esc,
    /// Matching the prefix: this many bytes of it had.
    Prefix(usize),
    Body,
    BodyEsc,
}

impl Words {
    fn new(nonce: u64) -> Self {
        Self { prefix: format!("rex1;{nonce};").into_bytes(), state: WordState::Plain, body: Vec::new(), found: Default::default() }
    }

    /// Takes `bytes` of live output, keeps the words found in it, and
    /// says how many of the bytes were the program's own.
    fn feed(&mut self, bytes: &[u8]) -> usize {
        let mut output = 0;
        for &b in bytes {
            self.state = match self.state {
                WordState::Plain if b == 0x1b => WordState::Esc,
                WordState::Plain => {
                    output += 1;
                    WordState::Plain
                }
                WordState::Esc if b == b'_' => WordState::Prefix(0),
                WordState::Esc => {
                    output += 2;
                    if b == 0x1b { WordState::Esc } else { WordState::Plain }
                }
                WordState::Prefix(n) if self.prefix.get(n) == Some(&b) => {
                    if n + 1 == self.prefix.len() {
                        self.body.clear();
                        WordState::Body
                    } else {
                        WordState::Prefix(n + 1)
                    }
                }
                // (Another's: the program's own bytes after all.)
                WordState::Prefix(n) => {
                    output += n + 3;
                    if b == 0x1b { WordState::Esc } else { WordState::Plain }
                }
                WordState::Body if b == 0x1b => WordState::BodyEsc,
                WordState::Body => {
                    if self.body.len() < 64 * 1024 {
                        self.body.push(b);
                    }
                    WordState::Body
                }
                WordState::BodyEsc if b == b'\\' => {
                    if let Ok(v) = serde_json::from_slice::<Value>(&self.body) {
                        match v["type"].as_str() {
                            Some("child_exited") => self.found.push_back(Said::Exited(v["exit_code"].as_i64().unwrap_or(-1) as i32)),
                            Some("resize") => self.found.push_back(Said::Resized { rows: v["rows"].as_u64().unwrap_or(24) as u16 }),
                            _ => {}
                        }
                    }
                    self.body.clear();
                    WordState::Plain
                }
                WordState::BodyEsc => {
                    self.body.push(0x1b);
                    self.body.push(b);
                    WordState::Body
                }
            };
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(records: &[(u16, usize)]) -> Vec<u8> {
        let mut out = SnapshotSkip::ENVELOPE.to_vec();
        for &(tag, len) in records {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&(len as u32).to_le_bytes());
            out.extend_from_slice(&[0; 4]);
            out.extend(std::iter::repeat_n(0xAB, len));
        }
        out
    }

    #[test]
    fn the_first_picture_is_passed_over_cut_anywhere() {
        let mut whole = picture(&[(1, 4), (2, 12), (3, 300), (6, 0)]);
        let picture_len = whole.len();
        whole.extend_from_slice(b"hello");
        for cut in 1..whole.len() {
            let mut skip = SnapshotSkip::default();
            let (a, b) = whole.split_at(cut);
            let mut live = a[skip.feed(a)..].to_vec();
            live.extend_from_slice(&b[skip.feed(b)..]);
            assert_eq!(live, b"hello", "cut at {cut} of {picture_len}");
        }
        // (A byte at a time, too.)
        let mut skip = SnapshotSkip::default();
        let live: Vec<u8> = whole.iter().filter(|b| skip.feed(std::slice::from_ref(b)) == 0).copied().collect();
        assert_eq!(live, b"hello");
        // (What begins otherwise isn't a picture: all of it is output.)
        let mut skip = SnapshotSkip::default();
        assert_eq!(skip.feed(b"GHOSTLY bytes"), 0);
        assert_eq!(skip.feed(b"more"), 0);
    }

    #[test]
    fn the_servers_words_are_found_and_a_programs_own_are_not() {
        let mut said = b"abc\x1b_rex1;42;{\"type\":\"child_exited\",\"exit_code\":7}\x1b\\def".to_vec();
        said.extend_from_slice(b"\x1b_rex1;41;{\"type\":\"child_exited\",\"exit_code\":1}\x1b\\");
        said.extend_from_slice(b"\x1b[31mred\x1b_rex1;42;{\"type\":\"resize\",\"cols\":90,\"rows\":33}\x1b\\");
        for cut in 0..said.len() {
            let mut words = Words::new(42);
            let _ = words.feed(&said[..cut]);
            let _ = words.feed(&said[cut..]);
            assert_eq!(words.found, [Said::Exited(7), Said::Resized { rows: 33 }], "cut at {cut}");
        }
        let mut words = Words::new(42);
        // (Its own bytes counted: 6 letters, another's word whole, the colour and its word.)
        let other = "\x1b_rex1;41;{\"type\":\"child_exited\",\"exit_code\":1}\x1b\\".len();
        assert_eq!(words.feed(&said), 6 + other + "\x1b[31mred".len());
    }

    #[test]
    fn a_screen_is_the_last_lines() {
        assert_eq!(last_lines("a\nb\nc\n\n", 2), "b\nc");
        assert_eq!(last_lines("a\nb\nc", 5), "a\nb\nc");
        assert_eq!(last_lines("a\nb\nc", 0), "a\nb\nc");
        assert_eq!(last_lines("a\nb\nc", 1), "c");
        assert_eq!(last_lines("", 3), "");
    }

    #[test]
    fn a_ticket_is_sixteen_bytes() {
        assert_eq!(unbase64url("AAECAwQFBgcICQoLDA0ODw").unwrap(), (0..16).collect::<Vec<u8>>());
        assert!(unbase64url("not a ticket!").is_none());
    }
}
