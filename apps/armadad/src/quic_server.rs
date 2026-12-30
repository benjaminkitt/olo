//! CNSA 2.0 QUIC bridge (`olo-armadad bridge quic`) launched over SSH by
//! remote `olo-armada` clients (Linux Wayland, macOS ARM64, or Olo Desktop).
//!
//! Flow:
//! 1. Client connects via SSH (authenticated by `op://` SSH key or per-user key).
//! 2. Client starts `olo-armadad bridge quic` and says who its person is in the bridge's
//!    first line of input (`olo_armada_proto::bridge`), never on its command line; an
//!    older client, `olo-armadad quic-bridge --user HANDLE --email EMAIL [--key-fp FP]`.
//! 3. `quic-bridge` binds an ephemeral UDP port with an ephemeral FIPS 204 ML-DSA-87
//!    certificate & CNSA 2.0 `olo_pqc::tls::strict_server_config`, prints a single
//!    JSON handshake line `{ "port", "cert_sha384", "token", "auth_level" }` to stdout.
//! 4. Client dials UDP QUIC directly, sends the ephemeral token, and multiplexes
//!    RPC streams + a live `ServerPush` stream directly into the persistent
//!    local `olo-armadad` daemon (auto-starting it in-process if needed).

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use olo_armada_core::endpoints::LineEnd;
use olo_armada_proto::presence::{PTY_LINE, PTY_OUT, PTY_READY, PTY_RECEIPTS, PTY_WINDOW, PresenceSays, RECEIPT_BYTES, SAYS_LINE_MOST};
use olo_armada_proto::{AuthLevel, QUIC_ALPN, RpcEnvelope, RpcReply, UserIdentity, new_id};
use tokio::io::{AsyncBufReadExt, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

use crate::server::unix_rpc_at;

/// Run the CNSA 2.0 QUIC bridge over stdout handshake -> UDP QUIC -> local `olo-armadad`.
///
/// Defaults to loopback (`127.0.0.1:0`) so hosts that forbid public-interface listeners
/// stay compliant out of the box; pass `--bind 0.0.0.0:0` or `OLO_ARMADA_QUIC_BIND`
/// when direct WAN UDP dialing is explicitly desired.
pub fn run_quic_bridge(sock_path: PathBuf, user_handle: String, user_email: String, display_name: String, key_fingerprint: Option<String>, bind_addr_opt: Option<String>) -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(4).build().map_err(|e| e.to_string())?;

    let served = rt.block_on(async move {
        let cert = olo_pqc::tls::generate_mldsa87_self_signed("olo-armadad").map_err(|e| format!("ML-DSA-87 cert error: {e}"))?;
        let sha384_hex = cert.sha384_hex.clone();
        let server_cfg = build_quic_server_config(&cert)?;

        let bind_str = bind_addr_opt.or_else(|| std::env::var("OLO_ARMADA_QUIC_BIND").ok().filter(|s| !s.trim().is_empty())).unwrap_or_else(|| format!("{}:0", Ipv4Addr::LOCALHOST));
        let bind_addr: SocketAddr = bind_str.parse().map_err(|e| format!("invalid QUIC bind address `{bind_str}`: {e}"))?;
        // (A port the host fixed may still be held a moment by the bridge of a connection
        // just ended, which ends as its SSH channel closes: a reconnecting app found it
        // "already in use" and fell back to SSH.)
        let held_until = std::time::Instant::now() + Duration::from_secs(3);
        let endpoint = loop {
            match quinn::Endpoint::server(server_cfg.clone(), bind_addr) {
                Ok(endpoint) => break endpoint,
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && bind_addr.port() != 0 && std::time::Instant::now() < held_until => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(e) => return Err(format!("bind QUIC UDP socket on {bind_addr}: {e}")),
            }
        };
        let local_addr = endpoint.local_addr().map_err(|e| e.to_string())?;
        let port = local_addr.port();
        let token = format!("{}{}", new_id().replace('-', ""), new_id().replace('-', ""));

        // Determine verified vs claimed attribution based on SSH key fingerprint (set by sshd authorized_keys env).
        let env_fp = std::env::var("OLO_ARMADA_KEY_FP").ok().filter(|s| !s.is_empty());
        let auth_level = match key_fingerprint.or(env_fp) {
            Some(fp) => AuthLevel::VerifiedKey { fingerprint: fp },
            None => AuthLevel::ClaimedHandle { handle: user_handle.clone(), email: user_email.clone() },
        };
        let identity = UserIdentity { handle: user_handle, email: user_email, display_name, auth_level: auth_level.clone() };

        // Print 1-line JSON bootstrap to SSH stdout so the desktop client can connect over QUIC.
        let ready = serde_json::json!({
            "ready": true,
            "bind": local_addr.ip().to_string(),
            "port": port,
            "cert_sha384": sha384_hex,
            "token": token,
            "auth_level": auth_level,
        });
        println!("{ready}");

        // (Its SSH channel is the app's: closed, the app gone or given up on this way in,
        // the bridge ends with it at once and its port is free. It served on till QUIC
        // gave up, a minute, holding the port: a host whose QUIC port is fixed took no
        // other connection by QUIC meanwhile.)
        let channel_closed = async {
            let mut input = tokio::io::stdin();
            let mut buf = [0u8; 256];
            while tokio::io::AsyncReadExt::read(&mut input, &mut buf).await.is_ok_and(|n| n > 0) {}
        };
        tokio::select! {
            served = serve(endpoint, token, identity, sock_path) => served,
            () = channel_closed => Ok(()),
        }
    });
    // (Nothing left waited on: what a request it was answering does is the daemon's.)
    rt.shutdown_timeout(Duration::from_millis(500));
    served
}

/// The QUIC connection the app makes to `endpoint`, its requests passed to the daemon at
/// `sock_path` as `identity`'s, each stream opened with `token`.
async fn serve(endpoint: quinn::Endpoint, token: String, identity: UserIdentity, sock_path: PathBuf) -> Result<(), String> {
    let bridge_port = endpoint.local_addr().map_err(|e| e.to_string())?.port();
    {
        // Wait up to 30 seconds for the first client connection, then serve until disconnected.
        let incoming = tokio::time::timeout(Duration::from_secs(30), endpoint.accept())
            .await
            .map_err(|_| "timed out waiting for QUIC client connection".to_owned())?
            .ok_or_else(|| "QUIC endpoint closed".to_owned())?;
        let conn = incoming.await.map_err(|e| format!("QUIC handshake failed: {e}"))?;
        // Stream indices are unique only within this authenticated connection.
        let outputs = Outputs::default();

        loop {
            let (mut send, recv) = match conn.accept_bi().await {
                Ok(stream) => stream,
                Err(e) => {
                    if !app_closed(&e) {
                        note(&identity, "QUIC connection", &e);
                    }
                    break;
                }
            };
            let expected_tok = token.clone();
            let outputs = outputs.clone();
            let sock = sock_path.clone();
            let ident = identity.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::with_capacity(64 * 1024, recv);
                let mut header = String::new();
                // (Who is asking, said at once and in a line of a header's length: before the
                // token was checked, a line that never ended grew the bridge with what came.)
                if !matches!(tokio::time::timeout(AUTH_WAIT, bounded_line(&mut reader, MAX_HEADER, &mut header)).await, Ok(Ok(()))) {
                    let _ = send.finish();
                    return;
                }
                let h = header.trim();
                if let Some(rest) = h.strip_prefix("AUTH ") {
                    let mut parts = rest.split_whitespace();
                    let tok = parts.next().unwrap_or("");
                    let mode = parts.next().unwrap_or("RPC");
                    if tok != expected_tok {
                        let _ = send.write_all(b"{\"ok\":false,\"error\":\"unauthorized\"}\n").await;
                        let _ = send.finish();
                        return;
                    }
                    let _ = send.set_priority(priority(mode));
                    if mode == PTY_OUT {
                        if let Some(index) = parts.next().and_then(|s| s.parse::<u64>().ok())
                            && index < send.id().index()
                            && parts.next().is_none()
                            && let Some(waiting) = outputs.lock().unwrap().remove(&index)
                        {
                            let _ = waiting.send(send);
                        } else {
                            let _ = send.finish();
                        }
                        return;
                    }
                    // (The app run's keys channel: the daemon's lines out, its answers in.)
                    if mode == "KEYS" {
                        let writer = parts.next().unwrap_or("").to_owned();
                        if !olo_armada_proto::keys::writer_ok(&writer) {
                            let _ = send.finish();
                            return;
                        }
                        let Ok(mut daemon) = tokio::net::UnixStream::connect(&sock).await else {
                            let _ = send.finish();
                            return;
                        };
                        if daemon.write_all(format!("{} {writer}\n", olo_armada_proto::keys::KEYS_HEADER).as_bytes()).await.is_err() {
                            return;
                        }
                        relay(reader, send, daemon, Halves::Apart).await;
                        return;
                    }
                    // (A file's bytes, or a person's file manager over the host's home: its
                    // header on the next line, the person in it this bridge's, whatever the
                    // app said; then the bytes both ways.)
                    use olo_armada_proto::{account_login, files, folders, helm, ports};
                    let helm_stream = mode == helm::HEADER || mode == olo_armada_proto::helm_preview::HELM_PREVIEW_HEADER;
                    if mode == files::FILES_HEADER || mode == folders::FOLDERS_HEADER || mode == ports::HEADER || mode == account_login::HEADER || helm_stream {
                        let most = if mode == account_login::HEADER {
                            account_login::MAX_HEADER
                        } else if mode == files::FILES_HEADER {
                            files::MAX_FILES_HEADER
                        } else {
                            folders::MAX_HEADER
                        };
                        let mut said = String::new();
                        if !matches!(tokio::time::timeout(AUTH_WAIT, bounded_line(&mut reader, most as u64, &mut said)).await, Ok(Ok(()))) {
                            let _ = send.finish();
                            return;
                        }
                        let json = if helm_stream {
                            serde_json::to_string(&ident).ok()
                        } else if mode == files::FILES_HEADER {
                            serde_json::from_str::<files::FileHeader>(said.trim()).ok().and_then(|mut h| {
                                h.user = Some(ident.clone());
                                serde_json::to_string(&h).ok()
                            })
                        } else if mode == account_login::HEADER {
                            account_login::Open::forwarded(said.as_bytes(), &ident).and_then(|h| serde_json::to_string(&h).ok())
                        } else if mode == ports::HEADER {
                            serde_json::from_str::<ports::Open>(said.trim()).ok().and_then(|mut h| {
                                h.user = ident.clone();
                                serde_json::to_string(&h).ok()
                            })
                        } else {
                            serde_json::from_str::<folders::FolderHeader>(said.trim()).ok().and_then(|mut h| {
                                h.user = Some(ident.clone());
                                serde_json::to_string(&h).ok()
                            })
                        };
                        let (Ok(mut daemon), Some(json)) = (tokio::net::UnixStream::connect(&sock).await, json) else {
                            let _ = send.finish();
                            return;
                        };
                        if daemon.write_all(format!("{mode} {json}\n").as_bytes()).await.is_err() {
                            let _ = send.finish();
                            return;
                        }
                        relay(reader, send, daemon, Halves::Apart).await;
                        return;
                    }
                    // (A job's log, as `oa job log` has it on the host: its ask on the next
                    // line, then the log's first line and its bytes out.)
                    if mode == olo_armada_proto::job_log::JOB_LOG_HEADER {
                        use olo_armada_proto::job_log::{JOB_LOG_HEADER, JobLogAsk, MAX_ASK};
                        let mut said = String::new();
                        if !matches!(tokio::time::timeout(AUTH_WAIT, bounded_line(&mut reader, MAX_ASK as u64, &mut said)).await, Ok(Ok(()))) {
                            let _ = send.finish();
                            return;
                        }
                        let ask = serde_json::from_str::<JobLogAsk>(said.trim()).ok().and_then(|ask| serde_json::to_string(&ask).ok());
                        let (Ok(mut daemon), Some(json)) = (tokio::net::UnixStream::connect(&sock).await, ask) else {
                            let _ = send.finish();
                            return;
                        };
                        if daemon.write_all(format!("{JOB_LOG_HEADER} {json}\n").as_bytes()).await.is_err() {
                            let _ = send.finish();
                            return;
                        }
                        relay(reader, send, daemon, Halves::Apart).await;
                        return;
                    }
                    // (A person's app's presence channel: its header on the next line, of
                    // which only the channel it replaces is the app's; who is present is this
                    // bridge's person, come by QUIC. Then pushes out, where it is in.)
                    if mode == olo_armada_proto::presence::PRESENT_HEADER {
                        use olo_armada_proto::presence::{PRESENT_HEADER, PresenceVia, Presenting};
                        let mut said = String::new();
                        if !matches!(tokio::time::timeout(AUTH_WAIT, bounded_line(&mut reader, MAX_HEADER, &mut said)).await, Ok(Ok(()))) {
                            let _ = send.finish();
                            return;
                        }
                        let mut app: Presenting = serde_json::from_str(said.trim()).unwrap_or_default();
                        let separate = app.scoped_pty && parts.next() == Some(PTY_OUT) && olo_armada_proto::presence::presents(&ident.handle);
                        app.draws.retain(|d| d != PTY_RECEIPTS);
                        if separate {
                            app.draws.push(PTY_RECEIPTS.to_owned());
                        }
                        let header = Presenting {
                            ports: crate::stdio_bridge::support(app.ports.version, Some(bridge_port)),
                            quick: olo_armada_proto::quick::supported(app.quick),
                            wire: app.wire,
                            user: Some(ident.clone()),
                            via: Some(PresenceVia::Quic),
                            replaces: app.replaces,
                            draws: app.draws,
                            scoped_pty: app.scoped_pty,
                        };
                        let (Ok(mut daemon), Ok(json)) = (tokio::net::UnixStream::connect(&sock).await, serde_json::to_string(&header)) else {
                            let _ = send.finish();
                            return;
                        };
                        if daemon.write_all(format!("{PRESENT_HEADER} {json}\n").as_bytes()).await.is_err() {
                            let _ = send.finish();
                            return;
                        }
                        if separate {
                            // An older daemon starts with the first JSON push. Give
                            // the app that byte back and keep the original stream.
                            let Ok(Ok(first)) = tokio::time::timeout(AUTH_WAIT, daemon.read_u8()).await else { return };
                            if first == PTY_READY {
                                let Ok(Ok(channel)) = tokio::time::timeout(AUTH_WAIT, daemon.read_u64()).await else { return };
                                let Some(output) = pair_output(&mut send, &outputs).await else { return };
                                if let Err(e) = relay_presence(reader, send, output, daemon, channel).await
                                    && !app_let_go(&e)
                                {
                                    note(&ident, "presence stream", &e);
                                }
                                return;
                            }
                            if send.write_all(&[first]).await.is_err() {
                                return;
                            }
                        }
                        if let Some(e) = relay(reader, send, daemon, Halves::Together).await {
                            note(&ident, "presence stream", &e);
                        }
                        return;
                    }
                    if mode == "PUSH" {
                        // Raw JSON-line forwarding from daemon SUBSCRIBE_PUSH without parsing
                        // and re-serializing every ServerPush; bounded queue drops slow clients.
                        let Ok(mut daemon) = tokio::net::UnixStream::connect(&sock).await else {
                            let _ = send.finish();
                            return;
                        };
                        if daemon.write_all(b"SUBSCRIBE_PUSH\n").await.is_err() {
                            let _ = send.finish();
                            return;
                        }
                        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(128);
                        tokio::spawn(async move {
                            let mut daemon_r = BufReader::with_capacity(64 * 1024, daemon);
                            let mut buf = Vec::new();
                            loop {
                                buf.clear();
                                match daemon_r.read_until(b'\n', &mut buf).await {
                                    Ok(0) | Err(_) => break,
                                    Ok(_) => {
                                        if tx.try_send(std::mem::take(&mut buf)).is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                        });
                        while let Some(raw) = rx.recv().await {
                            if send.write_all(&raw).await.is_err() {
                                break;
                            }
                        }
                        let _ = send.finish();
                        return;
                    }
                } else {
                    let _ = send.finish();
                    return;
                }

                // Persistent BRIDGE_RPC connection per QUIC RPC stream: one UnixStream connect,
                // zero per-RPC thread spawns or double JSON parse/serialize. Probe idle sockets
                // before writing so hot-upgrades reconnect cleanly without ever replaying an RPC
                // already written to a live socket; fall back only when an older daemon replies
                // invalid_json to the BRIDGE_RPC handshake.
                let ident_json = match serde_json::to_string(&ident) {
                    Ok(j) => j,
                    Err(_) => {
                        let _ = send.finish();
                        return;
                    }
                };
                let mut persistent: Option<(BufReader<tokio::net::unix::OwnedReadHalf>, tokio::net::unix::OwnedWriteHalf)> = None;
                let mut bridge_supported: Option<bool> = None;
                let mut line = String::new();
                let ended = loop {
                    match bounded_line(&mut reader, olo_armada_core::endpoints::MAX_REQUEST_LINE as u64, &mut line).await {
                        Ok(()) => {}
                        Err(LineEnd::Closed) => break None,
                        Err(LineEnd::TooLong) => break Some(std::io::Error::other("a request longer than the most there is")),
                        Err(LineEnd::Failed(e)) => break Some(e),
                    }
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        if !trimmed.starts_with('{') {
                            let reply = RpcReply::err(0, "invalid_json", "malformed RPC envelope: expected JSON object");
                            if let Ok(mut out) = serde_json::to_string(&reply) {
                                out.push('\n');
                                if let Err(e) = send.write_all(out.as_bytes()).await {
                                    break Some(e.into());
                                }
                            }
                            line.clear();
                            continue;
                        }
                        let mut handled = false;
                        if bridge_supported != Some(false) {
                            let rpc_wait = olo_armada_proto::answered_within_line(trimmed);
                            match quic_bridge_rpc_call(&sock, &ident_json, trimmed, &mut persistent, &mut bridge_supported, AUTH_WAIT, rpc_wait).await {
                                QuicBridgeCall::Reply(ans) => {
                                    if let Err(e) = send.write_all(&ans).await {
                                        break Some(e.into());
                                    }
                                    handled = true;
                                }
                                QuicBridgeCall::Unreachable(err) => {
                                    let id = serde_json::from_str::<serde_json::Value>(trimmed).ok().and_then(|v| v["id"].as_u64()).unwrap_or(0);
                                    let reply = RpcReply::err(id, "daemon_unreachable", err);
                                    if let Ok(mut out) = serde_json::to_string(&reply) {
                                        out.push('\n');
                                        if let Err(e) = send.write_all(out.as_bytes()).await {
                                            break Some(e.into());
                                        }
                                    }
                                    handled = true;
                                }
                                QuicBridgeCall::Fallback => {}
                            }
                        }
                        if !handled {
                            let reply = match RpcEnvelope::from_line(trimmed) {
                                Ok((mut env, wire)) => {
                                    // Stamp daemon-verified user identity onto every RPC!
                                    env.caller.user = Some(ident.clone());
                                    let s = sock.clone();
                                    tokio::task::spawn_blocking(move || unix_rpc_at(&s, &env, wire))
                                        .await
                                        .unwrap_or_else(|e| Err(e.to_string()))
                                        .unwrap_or_else(|e| RpcReply::err(0, "daemon_unreachable", e))
                                }
                                Err(e) => RpcReply::err(0, "invalid_json", e.to_string()),
                            };
                            if let Ok(mut out) = serde_json::to_string(&reply) {
                                out.push('\n');
                                if let Err(e) = send.write_all(out.as_bytes()).await {
                                    break Some(e.into());
                                }
                            }
                        }
                    }
                    line.clear();
                };
                if let Some(e) = ended.filter(|e| !app_let_go(e)) {
                    note(&ident, "request stream", &e);
                }
                let _ = send.finish();
            });
        }
        Ok(())
    }
}

/// How soon a stream's bytes go where the link can't carry all of them: those of a higher
/// number first, and in turn at the same one. What is short and waited for goes first: an
/// answer (a terminal's screen is one), the app's keys, a sign-in. All the rest take turns.
/// What the host says is among them, as it holds the terminals' output, which can fill a link
/// for minutes: whatever went behind it was given up meanwhile (a job's last lines after 15
/// seconds, a Helm preview after 30, a file after 60).
fn priority(mode: &str) -> i32 {
    use olo_armada_proto::{account_login, keys};
    if matches!(mode, "RPC" | keys::KEYS_HEADER | account_login::HEADER) { 10 } else { 0 }
}

type Outputs = Arc<std::sync::Mutex<std::collections::HashMap<u64, tokio::sync::oneshot::Sender<quinn::SendStream>>>>;

/// Offer exactly one companion after the daemon agrees. A second PRESENT
/// would register another viewer and could replace the first one's place.
async fn pair_output(control: &mut quinn::SendStream, outputs: &Outputs) -> Option<quinn::SendStream> {
    let index = control.id().index();
    let (tx, rx) = tokio::sync::oneshot::channel();
    outputs.lock().unwrap().insert(index, tx);
    let closed = control.stopped();
    let answer = tokio::time::timeout(AUTH_WAIT, async {
        control.write_all(&[PTY_READY]).await.ok()?;
        tokio::select! {
            _ = closed => None,
            stream = rx => stream.ok(),
        }
    })
    .await;
    outputs.lock().unwrap().remove(&index);
    answer.ok().flatten()
}

/// Copy through a newline without buffering a whole project listing.
async fn push_line(from: &mut (impl tokio::io::AsyncBufRead + Unpin), to: &mut (impl tokio::io::AsyncWrite + Unpin)) -> std::io::Result<()> {
    loop {
        let chunk = from.fill_buf().await?;
        if chunk.is_empty() {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        let end = chunk.iter().position(|b| *b == b'\n');
        let n = end.map_or(chunk.len(), |i| i + 1);
        to.write_all(&chunk[..n]).await?;
        from.consume(n);
        if end.is_some() {
            return Ok(());
        }
    }
}

/// The local daemon can send at most a window and one numbered change
/// before it waits. Keep that much room here so a full output stream
/// never stops us reading the daemon's next control push.
async fn relay_presence(
    mut from_app: BufReader<quinn::RecvStream>,
    mut control: quinn::SendStream,
    mut output: quinn::SendStream,
    daemon: tokio::net::UnixStream,
    channel: u64,
) -> std::io::Result<()> {
    let (from_host, to_host) = daemon.into_split();
    let to_host = tokio::sync::Mutex::new(to_host);
    let mut from_host = BufReader::with_capacity(64 << 10, from_host);
    // A PTY read is at most 64 KiB before base64 and the JSON header.
    let (mut queue, mut queued) = tokio::io::duplex(PTY_WINDOW as usize + (128 << 10));
    let stopped = control.stopped();
    let abandoned = output.stopped();
    let pushes = async {
        while let Some(first) = from_host.fill_buf().await?.first().copied() {
            if first == PTY_LINE {
                from_host.consume(1);
                push_line(&mut from_host, &mut queue).await?;
            } else {
                push_line(&mut from_host, &mut control).await?;
            }
        }
        Ok(())
    };
    let terminal = async {
        let (mut bytes, mut reported) = (0u64, 0u64);
        let mut part = vec![0u8; 64 << 10];
        loop {
            let n = queued.read(&mut part).await?;
            if n == 0 {
                return Ok(());
            }
            output.write_all(&part[..n]).await?;
            bytes = bytes.saturating_add(n as u64);
            if bytes - reported >= RECEIPT_BYTES {
                let mut line = serde_json::to_vec(&PresenceSays::Received { conn: channel, bytes }).map_err(std::io::Error::other)?;
                line.push(b'\n');
                to_host.lock().await.write_all(&line).await?;
                reported = bytes;
            }
        }
    };
    let places = async {
        let mut line = String::new();
        loop {
            match bounded_line(&mut from_app, SAYS_LINE_MOST as u64, &mut line).await {
                Ok(()) if line.ends_with('\n') => {}
                Err(LineEnd::Closed) => return Ok(()),
                Err(LineEnd::Failed(e)) => return Err(e),
                _ => return Err(std::io::ErrorKind::InvalidData.into()),
            }
            // Only this bridge can report bytes accepted by the output stream.
            if !matches!(serde_json::from_str(&line), Ok(PresenceSays::Received { .. })) {
                to_host.lock().await.write_all(line.as_bytes()).await?;
            }
        }
    };
    tokio::select! {
        done = pushes => done,
        done = terminal => done,
        done = places => done,
        _ = stopped => Ok(()),
        _ = abandoned => Ok(()),
    }
}

/// What the failure of one way of a [`relay`] is to the other.
#[derive(PartialEq)]
enum Halves {
    /// Nothing: a forwarded port's program can go on sending with nobody reading its peer.
    Apart,
    /// Its end too. An app that no longer takes what the host says, its own way open and
    /// quiet, kept a channel of the daemon's that nothing could be said on.
    Together,
}

/// Bytes both ways between an app's stream and the daemon till each way has ended, its end
/// passed on; and what failed, unless the app let the stream go.
async fn relay(mut from_app: BufReader<quinn::RecvStream>, mut to_app: quinn::SendStream, daemon: tokio::net::UnixStream, halves: Halves) -> Option<std::io::Error> {
    use quinn::{StoppedError, WriteError};
    let (from_daemon, mut to_daemon) = daemon.into_split();
    let mut from_daemon = BufReader::with_capacity(64 * 1024, from_daemon);
    let stopped = to_app.stopped();
    let inward = async {
        let copied = tokio::io::copy_buf(&mut from_app, &mut to_daemon).await;
        let _ = to_daemon.shutdown().await;
        copied
    };
    let outward = async {
        let copied = tokio::io::copy_buf(&mut from_daemon, &mut to_app).await;
        let _ = to_app.finish();
        copied
    };
    if halves == Halves::Together {
        // (While the host is quiet nothing is written that would fail: that the app takes no
        // more is heard by itself.)
        let refused = async {
            match stopped.await {
                Ok(Some(code)) => WriteError::Stopped(code),
                Err(StoppedError::ConnectionLost(e)) => WriteError::ConnectionLost(e),
                // (The app has all there was to say: its own way can still be open.)
                Ok(None) | Err(StoppedError::ZeroRttRejected) => std::future::pending().await,
            }
        };
        let failed = tokio::select! {
            both = async { tokio::try_join!(inward, outward) } => both.err(),
            e = refused => Some(e.into()),
        };
        return failed.filter(|e| !app_let_go(e));
    }
    let (inward, outward) = tokio::join!(inward, outward);
    [inward, outward].into_iter().filter_map(Result::err).find(|e| !app_let_go(e))
}

/// Why something of an app's ended, in the bridge's log. That is its standard error, which its
/// SSH channel carries to the app. An app of 2026.12.23 or before reads nothing there once
/// it is connected, and its SSH library stops the whole session at a hundred messages
/// unread: a bridge says less than that in all.
fn note(user: &UserIdentity, what: &str, why: &dyn std::fmt::Display) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    const MOST: usize = 32;
    static SAID: AtomicUsize = AtomicUsize::new(0);
    if SAID.fetch_add(1, Ordering::Relaxed) < MOST {
        tracing::warn!(user = %user.handle, "an app's {what} ended: {why}");
    }
}

/// Whether the app closed the connection itself, as it does when it quits or leaves a host.
fn app_closed(e: &quinn::ConnectionError) -> bool {
    matches!(e, quinn::ConnectionError::ApplicationClosed(close) if close.error_code == 0u32.into())
}

/// Whether a stream failed only as the app let it go: it ends one with the code 0.
fn app_let_go(e: &std::io::Error) -> bool {
    use quinn::{ReadError, WriteError};
    let Some(why) = e.get_ref() else { return false };
    match (why.downcast_ref(), why.downcast_ref()) {
        (Some(ReadError::Reset(code)), _) | (_, Some(WriteError::Stopped(code))) => *code == 0u32.into(),
        (Some(ReadError::ConnectionLost(e)), _) | (_, Some(WriteError::ConnectionLost(e))) => app_closed(e),
        _ => false,
    }
}

/// The longest header a stream may begin with, and how long it has to say it.
const MAX_HEADER: u64 = 4096;
const AUTH_WAIT: Duration = Duration::from_secs(10);

type QuicPersistent = (BufReader<tokio::net::unix::OwnedReadHalf>, tokio::net::unix::OwnedWriteHalf);

enum QuicBridgeCall {
    Reply(Vec<u8>),
    Fallback,
    Unreachable(String),
}

async fn quic_bridge_rpc_call(
    sock: &std::path::Path,
    ident_json: &str,
    trimmed: &str,
    persistent: &mut Option<QuicPersistent>,
    bridge_supported: &mut Option<bool>,
    handshake_wait: Duration,
    rpc_wait: Duration,
) -> QuicBridgeCall {
    use std::os::unix::io::AsRawFd as _;
    if let Some((br, _)) = persistent.as_ref()
        && !crate::stdio_bridge::unix_stream_alive(br.get_ref().as_ref().as_raw_fd(), br.buffer().len())
    {
        *persistent = None;
    }
    if persistent.is_none() {
        let hs_res = tokio::time::timeout(handshake_wait, async {
            let mut stream = tokio::net::UnixStream::connect(sock).await.map_err(|e| format!("{}: {e}", sock.display()))?;
            let hs = format!("{} {ident_json}\n", olo_armada_proto::bridge::BRIDGE_RPC_HEADER);
            stream.write_all(hs.as_bytes()).await.map_err(|_| "bridge handshake write failed".to_owned())?;
            let (r, w) = stream.into_split();
            let mut br = BufReader::with_capacity(64 * 1024, r);
            let mut ack = String::new();
            let n = br.read_line(&mut ack).await.map_err(|e| e.to_string())?;
            Ok::<_, String>((n, ack, br, w))
        })
        .await;
        match hs_res {
            Ok(Ok((n, ack, br, w))) => match crate::stdio_bridge::classify_bridge_ack(n, &ack) {
                crate::stdio_bridge::BridgeOpen::Ready(()) => {
                    *bridge_supported = Some(true);
                    *persistent = Some((br, w));
                }
                crate::stdio_bridge::BridgeOpen::Unsupported => {
                    *bridge_supported = Some(false);
                    return QuicBridgeCall::Fallback;
                }
                crate::stdio_bridge::BridgeOpen::Transient(msg) => {
                    return QuicBridgeCall::Unreachable(msg);
                }
            },
            Ok(Err(msg)) => return QuicBridgeCall::Unreachable(msg),
            Err(_) => return QuicBridgeCall::Unreachable("bridge handshake timed out".into()),
        }
    }
    let Some((br, w)) = persistent.as_mut() else {
        return QuicBridgeCall::Unreachable("daemon unreachable".into());
    };
    let io_res = tokio::time::timeout(rpc_wait, async {
        w.write_all(trimmed.as_bytes()).await?;
        w.write_all(b"\n").await?;
        let mut ans = Vec::new();
        let n = br.read_until(b'\n', &mut ans).await?;
        Ok::<_, std::io::Error>((n, ans))
    })
    .await;
    match io_res {
        Ok(Ok((n, ans))) if n > 0 && ans.ends_with(b"\n") => QuicBridgeCall::Reply(ans),
        Ok(Ok((n, _))) if n > 0 => {
            *persistent = None;
            QuicBridgeCall::Unreachable("daemon closed connection mid-reply".into())
        }
        Ok(Ok(_)) => {
            *persistent = None;
            QuicBridgeCall::Unreachable("daemon closed connection".into())
        }
        Ok(Err(e)) => {
            *persistent = None;
            QuicBridgeCall::Unreachable(e.to_string())
        }
        Err(_) => {
            *persistent = None;
            QuicBridgeCall::Unreachable("daemon reply timed out".into())
        }
    }
}

/// The next line of `reader` into `out`, of at most `max` bytes with its end, or why there
/// is none.
async fn bounded_line<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R, max: u64, out: &mut String) -> Result<(), LineEnd> {
    out.clear();
    match (&mut *reader).take(max).read_line(out).await {
        Ok(0) => Err(LineEnd::Closed),
        Ok(n) if out.ends_with('\n') || (n as u64) < max => Ok(()),
        Ok(_) => Err(LineEnd::TooLong),
        Err(e) => Err(LineEnd::Failed(e)),
    }
}

fn build_quic_server_config(cert: &olo_pqc::tls::MlDsa87Cert) -> Result<quinn::ServerConfig, String> {
    let mut tls_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(olo_pqc::tls::strict_quic_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("TLS13 config error: {e}"))?
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert.clone()], rustls::pki_types::PrivateKeyDer::Pkcs8(cert.key.clone_key()))
        .map_err(|e| format!("ML-DSA-87 cert config error: {e}"))?;
    tls_cfg.alpn_protocols = vec![QUIC_ALPN.to_vec()];
    let quic_crypto = olo_pqc::quic::server(tls_cfg).map_err(|e| format!("QUIC crypto error: {e}"))?;
    let mut server_cfg = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(Duration::from_secs(60).try_into().unwrap()));
    transport.keep_alive_interval(Some(Duration::from_secs(15)));
    // Larger stream and connection receive windows sustain throughput over high-BDP WAN links.
    transport.stream_receive_window(quinn::VarInt::from_u32(8 * 1024 * 1024));
    transport.receive_window(quinn::VarInt::from_u32(32 * 1024 * 1024));
    // (Every stream's bytes the app hasn't acknowledged count against this one bound, those
    // not sent yet too. Two bulk streams that waited their turn could fill the default of
    // 10 MB, and what goes first then had no room to be written at all.)
    transport.send_window(32 * 1024 * 1024);
    server_cfg.transport_config(Arc::new(transport));
    Ok(server_cfg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, Write as _};
    use std::os::unix::net::UnixListener;

    #[test]
    fn quic_bridge_rpc_call_enforces_handshake_timeout_rpc_timeout_and_truncated_eof() {
        use std::os::fd::AsRawFd as _;
        let dir = tempfile::Builder::new().prefix("q").rand_bytes(4).tempdir_in(std::env::temp_dir()).unwrap();
        let dir_fd = std::fs::File::open(dir.path()).unwrap();
        // Use /proc/self/fd/<fd>/d.sock so sun_path stays ~23 ASCII bytes regardless of TMPDIR.
        let sock = PathBuf::from(format!("/proc/self/fd/{}/d.sock", dir_fd.as_raw_fd()));
        let listener = UnixListener::bind(&sock).unwrap();

        let server = std::thread::spawn(move || {
            // 1. Handshake stall.
            let (conn1, _) = listener.accept().unwrap();
            let mut r1 = std::io::BufReader::new(conn1.try_clone().unwrap());
            let mut hs1 = String::new();
            let _ = r1.read_line(&mut hs1);
            let mut buf = [0u8; 1];
            let _ = std::io::Read::read(&mut r1, &mut buf);
            drop(r1);
            drop(conn1);

            // 2. Per-RPC trickling stall past the 120 ms deadline, finishing with a valid
            //    newline-terminated reply so a missed timeout would yield Reply instead of
            //    Unreachable.
            let (mut conn2, _) = listener.accept().unwrap();
            let mut r2 = std::io::BufReader::new(conn2.try_clone().unwrap());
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

            // 3. Truncated reply on EOF without trailing newline.
            let (mut conn3, _) = listener.accept().unwrap();
            let mut r3 = std::io::BufReader::new(conn3.try_clone().unwrap());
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
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let mut persistent = None;
            let mut supported = None;

            let r1 = quic_bridge_rpc_call(&sock, ident, r#"{"id":1}"#, &mut persistent, &mut supported, Duration::from_millis(120), Duration::from_millis(120)).await;
            assert!(matches!(r1, QuicBridgeCall::Unreachable(ref msg) if msg.contains("timed out")), "expected handshake timeout");
            assert_eq!(supported, None, "handshake timeout must not permanently disable BRIDGE_RPC");
            assert!(persistent.is_none());

            let r2 = quic_bridge_rpc_call(&sock, ident, r#"{"id":2}"#, &mut persistent, &mut supported, Duration::from_secs(2), Duration::from_millis(120)).await;
            assert!(matches!(r2, QuicBridgeCall::Unreachable(ref msg) if msg.contains("timed out")), "expected RPC reply timeout");
            assert_eq!(supported, Some(true));
            assert!(persistent.is_none());

            let r3 = quic_bridge_rpc_call(&sock, ident, r#"{"id":3}"#, &mut persistent, &mut supported, Duration::from_secs(2), Duration::from_secs(2)).await;
            assert!(matches!(r3, QuicBridgeCall::Unreachable(ref msg) if msg.contains("mid-reply")));
            assert!(persistent.is_none());
        });

        server.join().unwrap();
    }
}
