//! Rex binary data plane (`GET /api/data`):
//! - `rex.data.terminal.v1`: server-to-client Ghostty snapshot + live VT bytes +
//!   inline nonce-authenticated `ESC _ rex1;<nonce>;<json> ESC \` APCs, with
//!   exact byte counting for lossless 60 s stream resume.
//! - `rex.data.bytes.v1`: bidirectional raw bytes with 0-byte binary frame
//!   half-close EOF for uploads, downloads, and `-L`/`-R` port-forwarding tunnels.
//! - Audio uses the same half-close as byte streams, with a format per direction.

use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

use crate::{
    error::{DataRejectReason, RexError},
    model::{DATA_BYTES_SUBPROTOCOL, DATA_TERMINAL_SUBPROTOCOL, InlineApc},
};

pub const MICROPHONE: &str = "rex.data.audio.microphone.pcm16k.v1";
pub const SPEAKER_40: &str = "rex.data.audio.speaker.pcm24k.v1";
pub const SPEAKER: &str = "rex.data.audio.speaker.pcm48k.stereo.v1";

const MAX_DATA_BYTES: usize = 64 * 1024;
const MSG_HELLO: u8 = 0x01;
const MSG_RESUME: u8 = 0x02;
const MSG_WELCOME: u8 = 0x81;
const MSG_REJECT: u8 = 0x82;

/// Decoded 32-byte `WELCOME` frame from `/api/data`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataWelcome {
    pub reconnect_token: [u8; 16],
    pub resume_ttl_ms: u32,
    pub channel_nonce: u64,
}

impl DataWelcome {
    /// A reader can keep its snapshot, APC and VT decoders only for the same channel.
    pub fn validate_resume(&self, previous: &Self) -> Result<(), RexError> {
        if self.channel_nonce != previous.channel_nonce || self.reconnect_token == previous.reconnect_token {
            return Err(RexError::Protocol("invalid data channel resume".into()));
        }
        Ok(())
    }
}

/// Encode a 17-byte `HELLO` binary handshake frame from a base64url ticket.
pub fn encode_hello(ticket_b64url: &str) -> Result<[u8; 17], RexError> {
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(ticket_b64url.trim_end_matches('=')).map_err(|e| RexError::Protocol(format!("invalid base64url ticket: {e}")))?;
    if raw.len() != 16 {
        return Err(RexError::Protocol(format!("expected 16-byte ticket, got {}", raw.len())));
    }
    let mut frame = [0u8; 17];
    frame[0] = MSG_HELLO;
    frame[1..17].copy_from_slice(&raw);
    Ok(frame)
}

/// Encode a 25-byte `RESUME` binary handshake frame.
pub fn encode_resume(reconnect_token: &[u8; 16], bytes_consumed: u64) -> [u8; 25] {
    let mut frame = [0u8; 25];
    frame[0] = MSG_RESUME;
    frame[1..17].copy_from_slice(reconnect_token);
    frame[17..25].copy_from_slice(&bytes_consumed.to_le_bytes());
    frame
}

/// Parse a `WELCOME` (32 B) or `REJECT` (2 B) handshake answer.
pub fn decode_welcome_or_reject(frame: &[u8]) -> Result<DataWelcome, RexError> {
    if frame.is_empty() {
        return Err(RexError::Protocol("empty data handshake response".to_owned()));
    }
    match frame[0] {
        MSG_WELCOME => {
            if frame.len() != 32 {
                return Err(RexError::Protocol(format!("expected 32-byte WELCOME, got {}", frame.len())));
            }
            if frame[17..20] != [0; 3] {
                return Err(RexError::Protocol("nonzero reserved WELCOME bytes".into()));
            }
            let mut reconnect_token = [0u8; 16];
            reconnect_token.copy_from_slice(&frame[1..17]);
            let resume_ttl_ms = u32::from_le_bytes(frame[20..24].try_into().unwrap());
            let channel_nonce = u64::from_le_bytes(frame[24..32].try_into().unwrap());
            if channel_nonce == 0 {
                return Err(RexError::Protocol("WELCOME channel_nonce must be non-zero".to_owned()));
            }
            Ok(DataWelcome { reconnect_token, resume_ttl_ms, channel_nonce })
        }
        MSG_REJECT if frame.len() == 2 => Err(RexError::DataRejected(DataRejectReason::from_byte(frame[1]))),
        MSG_REJECT => Err(RexError::Protocol("invalid data REJECT length".into())),
        other => Err(RexError::Protocol(format!("unexpected data handshake opcode 0x{other:02x}"))),
    }
}

/// Perform the WebSocket upgrade to `/api/data` with `subprotocol` (never compressed).
pub async fn upgrade_data_ws<S>(stream: S, host_header: &str, subprotocol: &str) -> Result<WebSocketStream<S>, RexError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    upgrade_data_ws_as(stream, host_header, subprotocol, None).await
}

pub async fn upgrade_data_ws_as<S>(stream: S, host_header: &str, subprotocol: &str, account: Option<&str>) -> Result<WebSocketStream<S>, RexError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let req = http::Request::builder()
        .uri(format!("ws://{host_header}/api/data"))
        .header("Host", host_header)
        .header("Upgrade", "websocket")
        .header("Connection", "Upgrade")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", tungstenite::handshake::client::generate_key())
        .header("Sec-WebSocket-Protocol", crate::transport::offer(subprotocol, account)?)
        .body(())
        .map_err(|e| RexError::Protocol(format!("request build failed: {e}")))?;

    let config = matches!(subprotocol, DATA_TERMINAL_SUBPROTOCOL | DATA_BYTES_SUBPROTOCOL | MICROPHONE | SPEAKER_40 | SPEAKER)
        .then(|| tungstenite::protocol::WebSocketConfig::default().max_frame_size(Some(MAX_DATA_BYTES)).max_message_size(Some(MAX_DATA_BYTES)));
    let (ws, resp) = tokio::time::timeout(std::time::Duration::from_secs(5), tokio_tungstenite::client_async_with_config(req, stream, config)).await.map_err(|_| RexError::Timeout)??;
    if !resp.headers().get("Sec-WebSocket-Protocol").is_some_and(|v| v == subprotocol) {
        return Err(RexError::Protocol("The server did not select the requested data protocol.".into()));
    }
    Ok(ws)
}

async fn perform_data_handshake<S>(ws: &mut WebSocketStream<S>, handshake_bytes: &[u8]) -> Result<DataWelcome, RexError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    tokio::time::timeout(std::time::Duration::from_secs(5), exchange_data_hello(ws, handshake_bytes)).await.map_err(|_| RexError::Timeout)?
}

async fn exchange_data_hello<S: AsyncRead + AsyncWrite + Unpin>(ws: &mut WebSocketStream<S>, handshake_bytes: &[u8]) -> Result<DataWelcome, RexError> {
    ws.send(Message::Binary(handshake_bytes.to_vec().into())).await?;
    while let Some(msg) = ws.next().await {
        match msg? {
            Message::Binary(b) => return decode_welcome_or_reject(&b),
            Message::Text(_) => return Err(RexError::Protocol("text frame in data handshake".into())),
            Message::Ping(p) => {
                ws.send(Message::Pong(p)).await?;
            }
            Message::Pong(_) => {}
            Message::Close(cf) => {
                let reason = cf.map(|c| format!("{} {}", c.code, c.reason)).unwrap_or_else(|| "closed".to_owned());
                return Err(RexError::Closed(reason));
            }
            _ => {}
        }
    }
    Err(RexError::Closed("eof during data handshake".to_owned()))
}

/// Server-to-client terminal data stream (`rex.data.terminal.v1`) with exact byte
/// counting for lossless resume.
pub struct TerminalDataStream<S> {
    ws: WebSocketStream<S>,
    pub welcome: DataWelcome,
    pub bytes_received: u64,
    probe: Option<TerminalProbe>,
}

struct TerminalProbe {
    by: tokio::time::Instant,
    sent: bool,
}

/// Event yielded from reading a [`TerminalDataStream`].
#[derive(Debug, Clone)]
pub enum TerminalStreamFrame {
    Bytes(Vec<u8>),
    Closed { code: u16, reason: String },
}

/// A terminal's stream opened as far as its upgrade
/// ([`TerminalDataStream::upgrade`]): the ticket that says which
/// terminal's it is goes in the hello that follows
/// ([`Self::hello`]), so the stream can be opened before the ticket is
/// had, while it is being asked for: a round trip of the link saved
/// (three over SSH, where a stream is a channel opened first), which
/// on a slow link is most of what a terminal waits to show.
pub struct TerminalUpgrade<S> {
    ws: WebSocketStream<S>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> TerminalUpgrade<S> {
    /// The stream becomes the terminal's whose single-use ticket this is.
    pub async fn hello(mut self, ticket: &str) -> Result<TerminalDataStream<S>, RexError> {
        let hello = encode_hello(ticket)?;
        let welcome = perform_data_handshake(&mut self.ws, &hello).await?;
        Ok(TerminalDataStream { ws: self.ws, welcome, bytes_received: 0, probe: None })
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> TerminalDataStream<S> {
    /// Open a fresh terminal stream using a single-use base64url ticket.
    pub async fn connect_hello(stream: S, host_header: &str, ticket: &str) -> Result<Self, RexError> {
        Self::upgrade(stream, host_header).await?.hello(ticket).await
    }

    /// A terminal stream opened as far as its upgrade, for a ticket
    /// still to come ([`TerminalUpgrade`]).
    pub async fn upgrade(stream: S, host_header: &str) -> Result<TerminalUpgrade<S>, RexError> {
        Self::upgrade_as(stream, host_header, None).await
    }

    pub async fn upgrade_as(stream: S, host_header: &str, account: Option<&str>) -> Result<TerminalUpgrade<S>, RexError> {
        Ok(TerminalUpgrade { ws: upgrade_data_ws_as(stream, host_header, DATA_TERMINAL_SUBPROTOCOL, account).await? })
    }

    /// Resume an interrupted terminal stream from `bytes_received` using the
    /// latest reconnect token.
    pub async fn connect_resume(stream: S, host_header: &str, reconnect_token: &[u8; 16], bytes_received: u64) -> Result<Self, RexError> {
        Self::connect_resume_as(stream, host_header, reconnect_token, bytes_received, None).await
    }

    pub async fn connect_resume_as(stream: S, host_header: &str, reconnect_token: &[u8; 16], bytes_received: u64, account: Option<&str>) -> Result<Self, RexError> {
        let mut ws = upgrade_data_ws_as(stream, host_header, DATA_TERMINAL_SUBPROTOCOL, account).await?;
        let resume = encode_resume(reconnect_token, bytes_received);
        let welcome = perform_data_handshake(&mut ws, &resume).await?;
        Ok(Self { ws, welcome, bytes_received, probe: None })
    }

    /// Ask this terminal's own connection to answer on the next read.
    /// As on the control connection, any incoming frame proves it is alive.
    /// Repeated requests leave an outstanding probe's deadline alone.
    pub fn probe(&mut self) {
        self.probe.get_or_insert_with(|| TerminalProbe { by: tokio::time::Instant::now() + std::time::Duration::from_secs(5), sent: false });
    }

    /// Read the next stream chunk (auto-answering pings) and advance `bytes_received`.
    pub async fn next_frame(&mut self) -> Result<TerminalStreamFrame, RexError> {
        loop {
            let next = if let Some(probe) = &mut self.probe {
                // The caller can suspend this read to handle another event.
                // Keep the deadline and the sent ping with this stream.
                let by = probe.by;
                let answer = async {
                    if !probe.sent {
                        self.ws.send(Message::Ping(Vec::new().into())).await?;
                        probe.sent = true;
                    }
                    Ok::<_, RexError>(self.ws.next().await)
                };
                let answer = tokio::time::timeout_at(by, answer).await.map_err(|_| RexError::Timeout)??;
                self.probe = None;
                answer
            } else {
                self.ws.next().await
            };
            let Some(msg) = next else { break };
            match msg? {
                Message::Binary(b) => {
                    if !(1..=MAX_DATA_BYTES).contains(&b.len()) {
                        return Err(RexError::Protocol("invalid terminal data length".into()));
                    }
                    self.bytes_received = self.bytes_received.checked_add(b.len() as u64).ok_or_else(|| RexError::Protocol("terminal byte counter overflow".into()))?;
                    return Ok(TerminalStreamFrame::Bytes(b.to_vec()));
                }
                Message::Ping(p) => {
                    self.ws.send(Message::Pong(p)).await?;
                }
                Message::Pong(_) => {}
                Message::Text(_) => return Err(RexError::Protocol("text frame in terminal data".into())),
                Message::Close(cf) => {
                    let (code, reason) = cf.map(|c| (u16::from(c.code), c.reason.to_string())).unwrap_or((1000, String::new()));
                    return Ok(TerminalStreamFrame::Closed { code, reason });
                }
                _ => {}
            }
        }
        Ok(TerminalStreamFrame::Closed { code: 1006, reason: "eof".to_owned() })
    }

    /// The stream is told to end (status 1000), and stays to be dropped:
    /// for one that is to be replaced by another of the same terminal,
    /// which the server takes only once this one is over.
    pub async fn close(&mut self) {
        let _ = self.ws.close(Some(tungstenite::protocol::CloseFrame { code: tungstenite::protocol::frame::coding::CloseCode::Normal, reason: "".into() })).await;
    }

    /// Close cleanly with status 1000 (tells the server to end the stream immediately).
    pub async fn close_clean(mut self) {
        let _ = self.ws.close(Some(tungstenite::protocol::CloseFrame { code: tungstenite::protocol::frame::coding::CloseCode::Normal, reason: "".into() })).await;
    }
}

/// Output segment produced by [`InlineApcDemuxer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DemuxItem {
    /// Raw VT bytes to feed directly to `GhosttyTerminal::vt_write`.
    Vt(Vec<u8>),
    /// Authenticated inline Rex APC (`resize`, `theme`, `child_exited`).
    Apc(InlineApc),
}

/// Streaming demultiplexer for post-snapshot `rex.data.terminal.v1` bytes that
/// extracts nonce-authenticated `ESC _ rex1;<decimal_nonce>;<json> ESC \`
/// sequences while passing all other bytes (including spoofed/unmatched APCs)
/// cleanly through to the VT parser.
pub struct InlineApcDemuxer {
    expected_prefix: Vec<u8>,
    state: DemuxState,
    buf: Vec<u8>,
}

enum DemuxState {
    Normal,
    SawEsc,
    InApcMatchingPrefix,
    InApcBody,
    InApcBodySawEsc,
    Discard,
    DiscardSawEsc,
}

impl InlineApcDemuxer {
    pub fn new(channel_nonce: u64) -> Self {
        let expected_prefix = format!("rex1;{channel_nonce};").into_bytes();
        Self { expected_prefix, state: DemuxState::Normal, buf: Vec::with_capacity(256) }
    }

    /// Compatibility path for passive viewers. Skip a malformed control through its terminator.
    pub fn push(&mut self, input: &[u8]) -> Vec<DemuxItem> {
        self.decode(input, false).unwrap_or_default()
    }

    /// The Rex client discards the decoder after an invalid authenticated control.
    pub fn try_push(&mut self, input: &[u8]) -> Result<Vec<DemuxItem>, RexError> {
        self.decode(input, true)
    }

    /// Call on permanent EOF only. A transport interruption can split any byte of the prefix.
    pub fn finish(&mut self) -> Result<Vec<DemuxItem>, RexError> {
        let tail = match self.state {
            DemuxState::Normal => return Ok(Vec::new()),
            DemuxState::SawEsc => vec![0x1b],
            DemuxState::InApcMatchingPrefix if self.buf.len() < b"rex1;".len() => {
                let mut bytes = vec![0x1b, b'_'];
                bytes.extend_from_slice(&self.buf);
                bytes
            }
            _ => return Err(RexError::Protocol("incomplete terminal control".into())),
        };
        self.state = DemuxState::Normal;
        self.buf.clear();
        Ok(vec![DemuxItem::Vt(tail)])
    }

    fn decode(&mut self, input: &[u8], strict: bool) -> Result<Vec<DemuxItem>, RexError> {
        let mut out = Vec::new();
        let mut vt = Vec::new();

        let flush_vt = |vt: &mut Vec<u8>, out: &mut Vec<DemuxItem>| {
            if !vt.is_empty() {
                out.push(DemuxItem::Vt(std::mem::take(vt)));
            }
        };

        for &b in input {
            match self.state {
                DemuxState::Normal => {
                    if b == 0x1b {
                        self.state = DemuxState::SawEsc;
                    } else {
                        vt.push(b);
                    }
                }
                DemuxState::SawEsc => {
                    if b == b'_' {
                        self.buf.clear();
                        self.state = DemuxState::InApcMatchingPrefix;
                    } else if b == 0x1b {
                        vt.push(0x1b);
                        // remain in SawEsc
                    } else {
                        vt.push(0x1b);
                        vt.push(b);
                        self.state = DemuxState::Normal;
                    }
                }
                DemuxState::InApcMatchingPrefix => {
                    let idx = self.buf.len();
                    if idx < self.expected_prefix.len() && b == self.expected_prefix[idx] {
                        self.buf.push(b);
                        if self.buf.len() == self.expected_prefix.len() {
                            self.buf.clear();
                            self.state = DemuxState::InApcBody;
                        }
                    } else {
                        // Not a matching Rex APC: replay `ESC _` + buffered prefix bytes + current byte.
                        vt.push(0x1b);
                        vt.push(b'_');
                        vt.extend_from_slice(&self.buf);
                        self.buf.clear();
                        if b == 0x1b {
                            self.state = DemuxState::SawEsc;
                        } else {
                            vt.push(b);
                            self.state = DemuxState::Normal;
                        }
                    }
                }
                DemuxState::InApcBody => {
                    if b == 0x1b {
                        self.state = DemuxState::InApcBodySawEsc;
                    } else if self.buf.len() < MAX_DATA_BYTES {
                        self.buf.push(b);
                    } else {
                        self.buf.clear();
                        self.state = DemuxState::Discard;
                        if strict {
                            return Err(RexError::Protocol("terminal control exceeds 64 KiB".into()));
                        }
                    }
                }
                DemuxState::InApcBodySawEsc => {
                    if b == b'\\' {
                        self.state = DemuxState::Normal;
                        let control = parse_inline_apc(&self.buf, strict);
                        self.buf.clear();
                        match control {
                            Ok(Some(apc)) => {
                                flush_vt(&mut vt, &mut out);
                                out.push(DemuxItem::Apc(apc));
                            }
                            Ok(None) => {}
                            Err(e) if strict => return Err(e),
                            Err(_) => {}
                        }
                    } else {
                        // JSON strings have to escape control characters, including ESC.
                        self.state = if b == 0x1b { DemuxState::DiscardSawEsc } else { DemuxState::Discard };
                        self.buf.clear();
                        if strict {
                            return Err(RexError::Protocol("invalid terminal control terminator".into()));
                        }
                    }
                }
                DemuxState::Discard | DemuxState::DiscardSawEsc => {
                    self.state = match b {
                        0x1b => DemuxState::DiscardSawEsc,
                        b'\\' if matches!(self.state, DemuxState::DiscardSawEsc) => DemuxState::Normal,
                        _ => DemuxState::Discard,
                    };
                }
            }
        }

        flush_vt(&mut vt, &mut out);
        Ok(out)
    }
}

fn parse_inline_apc(json: &[u8], strict: bool) -> Result<Option<InlineApc>, RexError> {
    #[derive(serde::Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum Control {
        Resize {
            cols: u16,
            rows: u16,
            #[serde(default)]
            cell_width_px: u32,
            #[serde(default)]
            cell_height_px: u32,
            owner: Option<String>,
        },
        Theme {
            foreground: Option<String>,
            background: Option<String>,
            cursor: Option<String>,
            palette: Option<Vec<String>>,
            scheme: Option<String>,
        },
        ChildExited {
            exit_code: i32,
        },
        #[serde(other)]
        Unknown,
    }
    let control = serde_json::from_slice(json).map_err(|_| RexError::Protocol("invalid terminal control".into()))?;
    Ok(Some(match control {
        Control::Resize { cols, rows, cell_width_px, cell_height_px, owner } => {
            if cols == 0 || rows == 0 || (cell_width_px == 0) != (cell_height_px == 0) || cell_width_px.checked_mul(u32::from(cols)).is_none() || cell_height_px.checked_mul(u32::from(rows)).is_none()
            {
                return Err(RexError::Protocol("invalid terminal dimensions".into()));
            }
            InlineApc::Resize { cols, rows, cell_width_px, cell_height_px, owner }
        }
        Control::Theme { foreground, background, cursor, palette, scheme } => InlineApc::Theme { foreground, background, cursor, palette: palette.unwrap_or_default(), scheme },
        Control::ChildExited { exit_code } => InlineApc::ChildExited { exit_code },
        Control::Unknown if strict => return Ok(None),
        Control::Unknown => InlineApc::Unknown(serde_json::from_slice(json)?),
    }))
}

/// Bidirectional raw byte stream (`rex.data.bytes.v1`) with 0-byte binary frame
/// half-close EOF semantics, used for uploads, downloads, and tunnels.
pub struct BytesDataStream<S> {
    read_finished: bool,
    write_finished: bool,
    closed: bool,
    ws: WebSocketStream<S>,
    pub welcome: DataWelcome,
}

impl<S: AsyncRead + AsyncWrite + Unpin> BytesDataStream<S> {
    fn new(ws: WebSocketStream<S>, welcome: DataWelcome) -> Self {
        Self { ws, welcome, read_finished: false, write_finished: false, closed: false }
    }

    pub async fn connect_hello(stream: S, host_header: &str, ticket: &str) -> Result<Self, RexError> {
        Self::connect_hello_as(stream, host_header, ticket, None).await
    }

    pub async fn connect_hello_as(stream: S, host_header: &str, ticket: &str, account: Option<&str>) -> Result<Self, RexError> {
        Self::open(stream, host_header, DATA_BYTES_SUBPROTOCOL, ticket, account).await
    }

    /// Open a fresh audio channel with the format selected by the control connection.
    pub async fn connect_audio(stream: S, host_header: &str, subprotocol: &str, ticket: &str, account: Option<&str>) -> Result<Self, RexError> {
        if !matches!(subprotocol, MICROPHONE | SPEAKER_40 | SPEAKER) {
            return Err(RexError::Protocol("unrecognized Rex audio format".into()));
        }
        Self::open(stream, host_header, subprotocol, ticket, account).await
    }

    async fn open(stream: S, host_header: &str, subprotocol: &str, ticket: &str, account: Option<&str>) -> Result<Self, RexError> {
        let mut ws = upgrade_data_ws_as(stream, host_header, subprotocol, account).await?;
        let hello = encode_hello(ticket)?;
        let welcome = perform_data_handshake(&mut ws, &hello).await?;
        Ok(Self::new(ws, welcome))
    }

    async fn send_chunk(&mut self, data: Vec<u8>) -> Result<(), RexError> {
        tokio::time::timeout(std::time::Duration::from_secs(30), self.ws.send(Message::Binary(data.into()))).await.map_err(|_| RexError::Timeout)??;
        Ok(())
    }

    /// Write raw bytes in chunks up to 64 KiB.
    pub async fn write_all(&mut self, data: &[u8]) -> Result<(), RexError> {
        if self.write_finished || self.closed {
            return Err(RexError::Protocol("write after byte stream EOF".into()));
        }
        for chunk in data.chunks(MAX_DATA_BYTES) {
            if !chunk.is_empty() {
                self.send_chunk(chunk.to_vec()).await?;
            }
        }
        Ok(())
    }

    /// Signal half-close EOF on the write direction (0-byte binary frame).
    pub async fn finish_write(&mut self) -> Result<(), RexError> {
        if self.write_finished {
            return Ok(());
        }
        if self.closed {
            return Err(RexError::Closed("byte stream closed before local EOF".into()));
        }
        self.write_finished = true;
        self.send_chunk(Vec::new()).await
    }

    /// Read next raw byte chunk. Returns `Ok(None)` on 0-byte EOF or clean close.
    pub async fn read_chunk(&mut self) -> Result<Option<Vec<u8>>, RexError> {
        if self.read_finished || self.closed {
            return Ok(None);
        }
        tokio::time::timeout(std::time::Duration::from_secs(30), self.read_one_chunk()).await.map_err(|_| RexError::Timeout)?
    }

    /// A quiet speaker or a write-only microphone can go indefinitely without input.
    /// The caller also waits on cancellation and the control connection.
    pub async fn read_audio(&mut self) -> Result<Option<Vec<u8>>, RexError> {
        if self.read_finished || self.closed {
            return Ok(None);
        }
        self.read_one_chunk().await
    }

    /// Downloads end with an empty binary message even when the remote file has no bytes.
    pub async fn read_chunk_until_eof(&mut self) -> Result<Option<Vec<u8>>, RexError> {
        let chunk = self.read_chunk().await?;
        if chunk.is_none() && !self.read_finished {
            return Err(RexError::Closed("download ended before binary EOF".into()));
        }
        Ok(chunk)
    }

    /// Confirm that the provider accepted the transfer. Uploads may receive a peer EOF too.
    pub async fn finish_transfer(&mut self) -> Result<(), RexError> {
        if !self.write_finished && !self.read_finished {
            return Err(RexError::Protocol("transfer has no EOF".into()));
        }
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !self.closed {
                if self.read_one_chunk().await?.is_some() {
                    return Err(RexError::Protocol("unexpected data after transfer".into()));
                }
            }
            Ok(())
        })
        .await
        .map_err(|_| RexError::Timeout)?
    }

    async fn read_one_chunk(&mut self) -> Result<Option<Vec<u8>>, RexError> {
        while let Some(msg) = self.ws.next().await {
            match msg? {
                Message::Binary(b) => {
                    if self.read_finished || b.len() > MAX_DATA_BYTES {
                        return Err(RexError::Protocol("unexpected byte stream frame".into()));
                    }
                    if b.is_empty() {
                        self.read_finished = true;
                        return Ok(None);
                    }
                    return Ok(Some(b.to_vec()));
                }
                Message::Ping(p) => {
                    self.ws.send(Message::Pong(p)).await?;
                }
                Message::Pong(_) => {}
                Message::Text(_) => return Err(RexError::Protocol("text frame in byte stream".into())),
                Message::Close(Some(frame)) if frame.code == tungstenite::protocol::frame::coding::CloseCode::Normal => {
                    self.closed = true;
                    return Ok(None);
                }
                Message::Close(frame) => {
                    return Err(RexError::Closed(frame.map(|f| format!("{} {}", f.code, f.reason)).unwrap_or_else(|| "byte stream closed without a status".into())));
                }
                _ => {}
            }
        }
        Err(RexError::Closed("eof before the end of the byte stream".into()))
    }

    /// Split into independent sink/stream halves for full-duplex tunnel relaying.
    pub fn into_inner(self) -> WebSocketStream<S> {
        self.ws
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tungstenite::protocol::{CloseFrame, Role, frame::coding::CloseCode};

    fn welcome() -> DataWelcome {
        DataWelcome { reconnect_token: [1; 16], resume_ttl_ms: 60_000, channel_nonce: u64::MAX }
    }

    #[test]
    fn a_resumed_channel_rotates_only_its_token() {
        let old = welcome();
        let next = DataWelcome { reconnect_token: [2; 16], ..old };
        next.validate_resume(&old).unwrap();
        assert!(old.validate_resume(&old).is_err());
        assert!(DataWelcome { channel_nonce: 1, ..next }.validate_resume(&old).is_err());
        assert!(decode_welcome_or_reject(&[MSG_REJECT]).is_err_and(|err| matches!(err, RexError::Protocol(_))));
        let mut frame = [0u8; 32];
        frame[0] = MSG_WELCOME;
        frame[24..].copy_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(decode_welcome_or_reject(&frame).unwrap().channel_nonce, u64::MAX);
        frame[18] = 1;
        assert!(decode_welcome_or_reject(&frame).is_err());
    }

    #[tokio::test]
    async fn resume_counts_buffered_bytes_but_not_the_handshake_or_ping() {
        let (bytes, mut peer) = byte_pair().await;
        let mut stream = TerminalDataStream { ws: bytes.into_inner(), welcome: welcome(), bytes_received: 0, probe: None };
        let prefix = format!("É\x1b_rex1;{};{{\"type\":\"child_", u64::MAX);
        peer.send(Message::Ping(b"ping".to_vec().into())).await.unwrap();
        peer.send(Message::Binary(prefix.as_bytes().to_vec().into())).await.unwrap();
        let TerminalStreamFrame::Bytes(first) = stream.next_frame().await.unwrap() else { panic!("missing terminal bytes") };
        let mut apc = InlineApcDemuxer::new(stream.welcome.channel_nonce);
        assert_eq!(apc.try_push(&first).unwrap(), [DemuxItem::Vt("É".as_bytes().to_vec())]);
        assert_eq!(stream.bytes_received, prefix.len() as u64);
        let count = stream.bytes_received;
        let old = stream.welcome;
        drop(stream);

        let (bytes, mut peer) = byte_pair().await;
        let mut ws = bytes.into_inner();
        let mut reply = [0; 32];
        reply[0] = MSG_WELCOME;
        reply[1..17].fill(2);
        reply[24..].copy_from_slice(&u64::MAX.to_le_bytes());
        peer.send(Message::Binary(reply.to_vec().into())).await.unwrap();
        let answer = perform_data_handshake(&mut ws, &encode_resume(&old.reconnect_token, count)).await.unwrap();
        answer.validate_resume(&old).unwrap();
        let Message::Binary(frame) = peer.next().await.unwrap().unwrap() else { panic!("missing resume") };
        assert_eq!(frame.len(), 25);
        assert_eq!(frame[0], MSG_RESUME);
        assert_eq!(&frame[1..17], &old.reconnect_token);
        assert_eq!(&frame[17..], &count.to_le_bytes());
        let mut stream = TerminalDataStream { ws, welcome: answer, bytes_received: count, probe: None };
        let suffix = b"exited\",\"exit_code\":17}\x1b\\";
        peer.send(Message::Binary(suffix.to_vec().into())).await.unwrap();
        let TerminalStreamFrame::Bytes(last) = stream.next_frame().await.unwrap() else { panic!("missing suffix") };
        assert_eq!(apc.try_push(&last).unwrap(), [DemuxItem::Apc(InlineApc::ChildExited { exit_code: 17 })]);
        assert_eq!(stream.bytes_received, count + suffix.len() as u64);
    }

    #[test]
    fn a_control_at_the_limit_is_valid_and_legacy_viewers_skip_bad_records() {
        let mut apc = InlineApcDemuxer::new(17);
        let mut body = br#"{"type":"child_exited","exit_code":0}"#.to_vec();
        body.resize(MAX_DATA_BYTES, b' ');
        apc.try_push(b"\x1b_rex1;17;").unwrap();
        assert!(apc.try_push(&body).unwrap().is_empty());
        assert_eq!(apc.try_push(b"\x1b\\").unwrap(), [DemuxItem::Apc(InlineApc::ChildExited { exit_code: 0 })]);
        apc.push(b"\x1b_rex1;17;");
        body.push(b' ');
        assert!(apc.push(&body).is_empty());
        assert_eq!(apc.push(b"\x1b\\ok"), [DemuxItem::Vt(b"ok".to_vec())]);
    }

    #[test]
    fn resume_after_any_byte_keeps_the_exact_vt_and_controls() {
        let before = "λ\x1b_Ga=q;AAAA\x1b\\\x1b_rex1;1;{}\x1b\\";
        let resize = format!("\x1b_rex1;{};{{\"type\":\"resize\",\"cols\":77,\"rows\":22,\"owner\":\"client:島\"}}\x1b\\", u64::MAX);
        let after = "🕊\x1b[33mnext";
        let bytes = format!("{before}{resize}\x1b_rex1;{};{{\"type\":\"future\"}}\x1b\\{after}", u64::MAX);
        for split in 0..=bytes.len() {
            let mut apc = InlineApcDemuxer::new(u64::MAX);
            let mut text = Vec::new();
            let mut controls = 0;
            let (left, right) = bytes.as_bytes().split_at(split);
            for item in apc.try_push(left).unwrap().into_iter().chain(apc.try_push(right).unwrap()).chain(apc.finish().unwrap()) {
                match item {
                    DemuxItem::Vt(b) => text.extend(b),
                    DemuxItem::Apc(item) => {
                        assert_eq!(text, before.as_bytes());
                        assert_eq!(item, InlineApc::Resize { cols: 77, rows: 22, cell_width_px: 0, cell_height_px: 0, owner: Some("client:島".into()) });
                        controls += 1;
                    }
                }
            }
            assert_eq!(controls, 1);
            assert_eq!(text, format!("{before}{after}").as_bytes());
        }
    }

    #[test]
    fn matching_controls_never_become_vt_or_default_values() {
        for body in [
            "{",
            r#"{"type":"resize","cols":10}"#,
            r#"{"type":"resize","cols":0,"rows":20}"#,
            r#"{"type":"resize","cols":65537,"rows":20}"#,
            r#"{"type":"resize","cols":10,"rows":20,"cell_width_px":1}"#,
            r#"{"type":"resize","cols":10,"rows":20,"cell_width_px":1,"cell_height_px":4294967295}"#,
            r#"{"type":"child_exited","exit_code":4294967296}"#,
            r#"{"type":"theme","palette":[1]}"#,
        ] {
            let mut apc = InlineApcDemuxer::new(7);
            assert!(apc.try_push(format!("\x1b_rex1;7;{body}\x1b\\").as_bytes()).is_err(), "{body}");
        }
        let mut apc = InlineApcDemuxer::new(7);
        assert!(apc.try_push(b"\x1b_rex1;7;{").unwrap().is_empty());
        assert!(apc.finish().is_err());
        let mut apc = InlineApcDemuxer::new(7);
        assert!(apc.try_push(b"\x1b_rex1;7;").unwrap().is_empty());
        assert!(apc.try_push(&vec![b' '; MAX_DATA_BYTES]).unwrap().is_empty());
        assert!(apc.try_push(b" ").is_err());
        assert!(apc.buf.len() <= MAX_DATA_BYTES);
        let mut apc = InlineApcDemuxer::new(7);
        apc.try_push(b"\x1b_rex1;7;\x1b").unwrap();
        assert!(apc.try_push(b"\x1b").is_err());
    }

    async fn byte_pair() -> (BytesDataStream<tokio::io::DuplexStream>, WebSocketStream<tokio::io::DuplexStream>) {
        let (client, peer) = tokio::io::duplex(1024);
        let ws = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        (BytesDataStream::new(ws, welcome()), WebSocketStream::from_raw_socket(peer, Role::Server, None).await)
    }

    #[tokio::test]
    async fn audio_accepts_only_a_negotiated_format_and_half_closes() {
        let (socket, _peer) = tokio::io::duplex(64);
        assert!(matches!(BytesDataStream::connect_audio(socket, "test", DATA_BYTES_SUBPROTOCOL, "ticket", None).await, Err(RexError::Protocol(_))));
        let (socket, server) = tokio::io::duplex(4096);
        let ticket = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([11; 16]);
        let open = BytesDataStream::connect_audio(socket, "test", SPEAKER, &ticket, Some("desk"));
        let serve = async {
            use tungstenite::handshake::server::{Request, Response};
            let mut ws = tokio_tungstenite::accept_hdr_async(server, |request: &Request, mut response: Response| {
                assert_eq!(request.uri().path(), "/api/data");
                assert_eq!(request.headers()["Sec-WebSocket-Protocol"].to_str().unwrap(), format!("{SPEAKER},rex.as.desk"));
                response.headers_mut().insert("Sec-WebSocket-Protocol", SPEAKER.parse().unwrap());
                Ok(response)
            })
            .await
            .unwrap();
            let hello = ws.next().await.unwrap().unwrap();
            assert_eq!(hello.into_data().as_ref(), &encode_hello(&ticket).unwrap());
            let data = welcome();
            let mut frame = vec![0; 32];
            frame[0] = MSG_WELCOME;
            frame[1..17].copy_from_slice(&data.reconnect_token);
            frame[20..24].copy_from_slice(&data.resume_ttl_ms.to_le_bytes());
            frame[24..32].copy_from_slice(&data.channel_nonce.to_le_bytes());
            ws.send(Message::Binary(frame.into())).await.unwrap();
            ws
        };
        let (stream, mut peer) = tokio::join!(open, serve);
        let mut stream = stream.unwrap();
        assert_eq!(stream.welcome.channel_nonce, welcome().channel_nonce);
        assert_eq!(stream.welcome.reconnect_token, welcome().reconnect_token);
        assert_eq!(stream.welcome.resume_ttl_ms, welcome().resume_ttl_ms);
        peer.send(Message::Binary(vec![0, 1, 2, 3].into())).await.unwrap();
        assert_eq!(stream.read_audio().await.unwrap(), Some(vec![0, 1, 2, 3]));
        stream.finish_write().await.unwrap();
        assert!(matches!(peer.next().await, Some(Ok(Message::Binary(data))) if data.is_empty()));
        peer.send(Message::Binary(Vec::new().into())).await.unwrap();
        assert_eq!(stream.read_audio().await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_download_needs_binary_eof_then_normal_close() {
        for (eof, close, extra, ok) in [(false, CloseCode::Normal, false, false), (true, CloseCode::Away, false, false), (true, CloseCode::Normal, true, false), (true, CloseCode::Normal, false, true)]
        {
            let (mut stream, mut server) = byte_pair().await;
            if eof {
                server.send(Message::Binary(Vec::new().into())).await.unwrap();
            }
            if extra {
                server.send(Message::Binary(b"late".to_vec().into())).await.unwrap();
            }
            server.close(Some(CloseFrame { code: close, reason: "".into() })).await.unwrap();
            let result = stream.read_chunk_until_eof().await;
            assert_eq!(result.is_ok(), eof);
            if eof {
                assert!(result.unwrap().is_none());
                assert_eq!(stream.finish_transfer().await.is_ok(), ok);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_upload_closes_once_and_waits_for_confirmation() {
        for remote_eof in [false, true] {
            let (mut stream, mut server) = byte_pair().await;
            stream.finish_write().await.unwrap();
            stream.finish_write().await.unwrap();
            assert!(stream.write_all(b"late").await.is_err());
            assert!(matches!(server.next().await, Some(Ok(Message::Binary(b))) if b.is_empty()));
            if remote_eof {
                server.send(Message::Binary(Vec::new().into())).await.unwrap();
            }
            server.close(Some(CloseFrame { code: CloseCode::Normal, reason: "".into() })).await.unwrap();
            stream.finish_transfer().await.unwrap();
        }
        let (mut stream, _server) = byte_pair().await;
        stream.finish_write().await.unwrap();
        assert!(matches!(stream.finish_transfer().await, Err(RexError::Timeout)));
    }

    #[tokio::test]
    async fn full_tunnel_close_after_half_close_releases_idle_writer() {
        let (client, peer) = tokio::io::duplex(1024);
        let ws = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let bytes = BytesDataStream::new(ws, welcome());
        let (socket, mut local) = tokio::io::duplex(256);
        let relay = tokio::spawn(crate::relay_stream_with_bytes_ws(socket, bytes));
        let mut server = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
        server.send(Message::Binary(Vec::new().into())).await.unwrap();
        let mut byte = [0];
        assert_eq!(tokio::io::AsyncReadExt::read(&mut local, &mut byte).await.unwrap(), 0);
        server.close(Some(CloseFrame { code: CloseCode::Away, reason: "stopping".into() })).await.unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), relay).await.unwrap().unwrap();
        assert!(matches!(result, Err(RexError::Closed(_))));
    }

    /// (A clock of the test's own: the 30 s a stalled transfer waits are
    /// driven to their end at once, never sat through — DEVLOOP-1.)
    #[tokio::test(start_paused = true)]
    async fn stalled_transfer_times_out_in_both_directions() {
        async fn stream() -> (BytesDataStream<tokio::io::DuplexStream>, tokio::io::DuplexStream) {
            let (client, peer) = tokio::io::duplex(256);
            let ws = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
            (BytesDataStream::new(ws, welcome()), peer)
        }
        let (mut reader, _read_peer) = stream().await;
        let (mut writer, _write_peer) = stream().await;
        let data = vec![0; 65536];
        let (read, write) = tokio::time::timeout(std::time::Duration::from_secs(35), async { tokio::join!(reader.read_chunk(), writer.write_all(&data)) }).await.unwrap();
        assert!(matches!(read, Err(RexError::Timeout)));
        assert!(matches!(write, Err(RexError::Timeout)));
    }

    #[tokio::test]
    async fn interrupted_byte_stream_is_an_error_after_partial_data() {
        let (local, peer) = tokio::io::duplex(1024);
        let ws = WebSocketStream::from_raw_socket(local, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
        let mut bytes = BytesDataStream::new(ws, welcome());
        server.send(Message::Binary(b"first".to_vec().into())).await.unwrap();
        server.close(Some(CloseFrame { code: CloseCode::Away, reason: "data provider canceled".into() })).await.unwrap();
        assert_eq!(bytes.read_chunk().await.unwrap().unwrap(), b"first");
        assert!(matches!(bytes.read_chunk().await, Err(RexError::Closed(s)) if s.contains("data provider canceled")));
    }
}
