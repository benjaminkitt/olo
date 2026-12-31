//! The default broker keeps one encrypted copy and a locked key for a
//! running Rex server. The optional administrator-installed service can
//! restore a host's encrypted copy after a restart. Both verify the
//! calling process against Rex before opening the copy.
//!
//! The Unix socket accepts a signed replacement or an item request. An
//! item request names neither a host nor a session. Rex resolves its block
//! and the kernel tells us whether this peer descends from that terminal.
//! Processes with permission to change Rex or the installed helper must be
//! trusted, as must programs to which a granted session passes a value.

mod protected;

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener as LocalListener};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use olo_rex_link::agents::wire::server_socket;
use olo_rex_link::vault::{MAX_PACKET, MAX_REPLY_LEN, Packet, REPLY_LEN, reply_len};
use olo_secret_vault::{HostState, HostStorage, Key, MAX_SEALED_BYTES, MAX_SECRET_BYTES, Replica, session_key};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::time::timeout;
use zeroize::Zeroizing;

use crate::agentd::rex::{Event, Rex};

const REQUEST: u8 = 1;
const REPLACE: u8 = 2;
const LIMIT: Duration = Duration::from_secs(5);
const USAGE: &str = "usage: olo vault list [--json]\n       olo vault read ID | PROGRAM";
const UNAVAILABLE: i32 = 69;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    block: String,
    id: Option<String>,
}

fn uid() -> u32 {
    // SAFETY: geteuid has no arguments.
    unsafe { libc::geteuid() }
}

/// No path another process can unlink or redirect. The address is public.
/// Both ends check the peer. A replacement also requires the broker's key.
fn address(pid: u32) -> Option<SocketAddr> {
    SocketAddr::from_abstract_name(format!("olo.rex.vault.1.{}.{pid}", uid())).ok()
}

fn local_server() -> Option<PathBuf> {
    server_socket(&crate::procs::home(), uid()).filter(|path| path.is_absolute())
}

fn protect() -> bool {
    // SAFETY: no pointers. Disable core dumps and same-user ptrace access
    // before the process receives any key or decrypted value.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) == 0 }
}

pub fn run(args: &[String]) -> i32 {
    if !protect() {
        return UNAVAILABLE;
    }
    match args {
        [op, account] if op == "vault-service" => {
            if account.parse().ok().and_then(protected::start).is_some() {
                0
            } else {
                75
            }
        }
        [op] if op == "vault-sync" => {
            if sync().is_some() {
                return 0;
            }
            eprintln!("olo-rex-link: the Secrets Vault could not verify this sync");
            75
        }
        [op] if op == "vault-serve" => {
            if receive().is_some() {
                0
            } else {
                75
            }
        }
        [op, rest @ ..] if op == "vault" => {
            let id = match rest {
                [list] if list == "list" => None,
                [list, flag] if list == "list" && flag == "--json" => None,
                [read, id] if read == "read" && valid_id(id) => {
                    if !std::fs::read_link("/proc/self/fd/1").is_ok_and(|path| path.as_os_str().as_encoded_bytes().starts_with(b"pipe:[")) {
                        eprintln!("olo vault: pipe the value directly to the program that needs it");
                        return 2;
                    }
                    Some(id.clone())
                }
                [help] if help == "--help" => {
                    println!("{USAGE}");
                    return 0;
                }
                _ => {
                    eprintln!("{USAGE}");
                    return 2;
                }
            };
            let ok = tokio::runtime::Builder::new_current_thread().enable_all().build().ok().and_then(|rt| rt.block_on(timeout_call(id)));
            if ok.is_some() {
                return 0;
            }
            eprintln!("olo vault: unavailable in this Rex session");
            UNAVAILABLE
        }
        _ => 2,
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && !id.chars().any(|c| c.is_whitespace() || c.is_control())
}

async fn timeout_call(id: Option<String>) -> Option<()> {
    let bytes = timeout(LIMIT, ask(id)).await.ok()??;
    // Bypass stdout's line buffer. A value has no added newline.
    let mut out = File::from(std::io::stdout().as_fd().try_clone_to_owned().ok()?);
    out.write_all(&bytes).ok()
}

async fn ask(id: Option<String>) -> Option<Zeroizing<Vec<u8>>> {
    let block = std::env::var("REX_BLOCK").ok().filter(|s| valid_id(s))?;
    // The local socket locates a broker. Only that broker's own pinned
    // connection can establish membership of a session.
    let mut stream = if let Some(service) = protected::configured(uid())? {
        service.connect().await?
    } else {
        let server = UnixStream::connect(local_server()?).await.ok()?;
        connect(peer(&server)?).await?
    };
    let most = if id.is_some() { MAX_SECRET_BYTES } else { MAX_SEALED_BYTES };
    let request = serde_json::to_vec(&Request { block, id }).ok()?;
    send(&mut stream, REQUEST, &request).await?;
    let len = stream.read_u32().await.ok()? as usize;
    if len > most {
        return None;
    }
    let mut bytes = Zeroizing::new(vec![0; len]);
    stream.read_exact(&mut bytes).await.ok()?;
    Some(bytes)
}

fn peer(stream: &UnixStream) -> Option<u32> {
    let credentials = stream.peer_cred().ok()?;
    let pid = credentials.pid()?;
    (credentials.uid() == uid() && pid > 1).then_some(pid as u32)
}

async fn connect(pid: u32) -> Option<UnixStream> {
    let stream = UnixStream::connect_addr(&address(pid)?.into()).await.ok()?;
    peer(&stream)?;
    Some(stream)
}

async fn send(stream: &mut UnixStream, kind: u8, bytes: &[u8]) -> Option<()> {
    stream.write_u8(kind).await.ok()?;
    stream.write_u32(bytes.len().try_into().ok()?).await.ok()?;
    stream.write_all(bytes).await.ok()?;
    stream.shutdown().await.ok()
}

/// Run the exact binary handling the desktop's input. The broker detaches
/// before it answers so closing SSH cannot take the offline copy with it.
fn sync() -> Option<()> {
    // SAFETY: this command has no threads. Limit startup, including the
    // wait for a child that never reaches the Rex handshake.
    unsafe { libc::alarm(35) };
    let mut command = Command::new("/proc/self/exe");
    command.arg("vault-serve").current_dir("/").env_clear().stdin(Stdio::inherit()).stdout(Stdio::piped()).stderr(Stdio::null());
    for var in ["HOME", "XDG_RUNTIME_DIR", "REX_SERVER_SOCKET"] {
        if let Some(value) = std::env::var_os(var) {
            command.env(var, value);
        }
    }
    let mut child = command.spawn().ok()?;
    let mut reply = [0; MAX_REPLY_LEN];
    let mut pipe = child.stdout.take()?;
    let received = (|| {
        pipe.read_exact(&mut reply[..1]).ok()?;
        let length = reply_len(reply[0])?;
        pipe.read_exact(&mut reply[1..length]).ok()?;
        Some(length)
    })();
    let Some(length) = received else {
        let _ = child.wait();
        return None;
    };
    // A first upload leaves the detached broker running. A later upload
    // only forwards a replacement to the running broker.
    let _ = child.try_wait();
    write_reply(&reply[..length])
}

async fn relay_reply(stream: &mut UnixStream) -> Option<()> {
    let mut reply = [0; MAX_REPLY_LEN];
    stream.read_exact(&mut reply[..1]).await.ok()?;
    let length = reply_len(reply[0])?;
    stream.read_exact(&mut reply[1..length]).await.ok()?;
    write_reply(&reply[..length])
}

fn write_reply(bytes: &[u8]) -> Option<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(bytes).ok()?;
    out.flush().ok()
}

fn receive() -> Option<()> {
    // SAFETY: setsid detaches this child from the SSH session. Bound the
    // initial upload before starting the event loop.
    unsafe {
        if libc::setsid() < 0 {
            return None;
        }
        libc::alarm(30);
    }
    let mut input = File::from(std::io::stdin().as_fd().try_clone_to_owned().ok()?);
    let key = locked_key(&mut input)?;
    let mut len = [0; 4];
    input.read_exact(&mut len).ok()?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_PACKET {
        return None;
    }
    let mut framed = vec![0; len];
    input.read_exact(&mut framed).ok()?;
    if input.read(&mut [0]).ok()? != 0 {
        return None;
    }
    drop(input);
    let null = File::open("/dev/null").ok()?;
    // SAFETY: replace inherited stdin so the long-running process keeps
    // no SSH channel or desktop pipe open.
    if unsafe { libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) } < 0 {
        return None;
    }
    let packet = Packet::verify(&framed, &key).ok()?;
    let pid = packet.server().pid;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
    if let Some(service) = protected::configured(uid())? {
        return runtime.block_on(service.sync(&framed, &key));
    }
    match LocalListener::bind_addr(&address(pid)?) {
        Ok(listener) => {
            drop(framed);
            listener.set_nonblocking(true).ok()?;
            runtime.block_on(serve(listener, key, packet))
        }
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => runtime.block_on(async {
            // An existing broker never receives a key from a local socket.
            let mut stream = connect(pid).await?;
            send(&mut stream, REPLACE, &framed).await?;
            // The desktop checks the signed receipt, including the nonce
            // of the replacement it sent.
            relay_reply(&mut stream).await
        }),
        Err(_) => None,
    }
}

/// Read directly into a zeroizing allocation after locking its pages.
fn locked_key(reader: &mut impl Read) -> Option<Box<Key>> {
    let mut key = Box::new(Key::new(Zeroizing::new([0; 32])));
    // SAFETY: the boxed key keeps this address until its owner drops it.
    if unsafe { libc::mlock(key.bytes().as_ptr().cast(), key.bytes().len()) } != 0 {
        return None;
    }
    key.load(reader).ok()?;
    Some(key)
}

struct Live {
    rex: Arc<Rex>,
    events: tokio::sync::mpsc::UnboundedReceiver<Event>,
    pid: u32,
    pin: OwnedFd,
    instance: String,
    host: String,
}

impl Live {
    async fn connect(path: &std::path::Path, durable: bool) -> Option<Self> {
        let socket = UnixStream::connect(path).await.ok()?;
        let pin = pin_peer(&socket)?;
        let pid = peer(&socket)?;
        if durable && !protected::installed_rex(pid) {
            return None;
        }
        let (rex, events) = Rex::connect_on(path, socket, "OTalk Secrets Vault", false).await.ok()?;
        let status = rex.call("server.status", Value::Null).await.ok()?;
        let instance = status["instance_id"].as_str().filter(|s| valid_id(s))?.to_owned();
        let host = status["host_id"].as_str().unwrap_or_default().to_owned();
        if status["pid"].as_u64()? != u64::from(pid) || !alive(&pin) || (durable && !valid_id(&host)) {
            return None;
        }
        Some(Self { rex, events, pid, pin, instance, host })
    }

    fn matches(&self, packet: &Packet) -> bool {
        self.pid == packet.server().pid && self.instance == packet.server().instance_id && alive(&self.pin)
    }
}

struct Broker {
    state: HostState,
    clock: Clock,
    reads: VecDeque<(String, String, u64)>,
    storage_failed: bool,
}

async fn serve(listener: LocalListener, key: Box<Key>, copy: Packet) -> Option<()> {
    let listener = UnixListener::from_std(listener).ok()?;
    let path = copy.server().socket.map(PathBuf::from).or_else(local_server)?;
    let mut live = Live::connect(&path, false).await?;
    let receipt = copy.receipt(&key, false);
    let mut broker = Broker::first(key, copy, &live)?;
    // SAFETY: startup is complete. The broker sleeps on the listener and
    // control connection, with a separate deadline for each request.
    unsafe { libc::alarm(0) };
    write_reply(&receipt)?;
    loop {
        tokio::select! {
            event = live.events.recv() => if matches!(event, None | Some(Event::Closed(_))) { return Some(()); },
            accepted = listener.accept() => {
                let (stream, _) = accepted.ok()?;
                // A newly installed protected service supersedes this
                // broker. Never serve a stale in-memory copy beside it.
                if !matches!(protected::configured(uid()), Some(None)) {
                    // Release the address before acknowledging retirement
                    // to the service by closing this connection.
                    drop(listener);
                    return Some(());
                }
                // Once a replacement is acknowledged, no pending read
                // can use the old copy.
                let _ = timeout(LIMIT, broker.handle(stream, &live, None)).await;
            }
        }
    }
}

async fn frame(stream: &mut UnixStream) -> Option<(u8, Vec<u8>)> {
    let kind = stream.read_u8().await.ok()?;
    let len = stream.read_u32().await.ok()? as usize;
    let limit = match kind {
        REQUEST => 4096,
        REPLACE => MAX_PACKET,
        _ => return None,
    };
    if len > limit {
        return None;
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).await.ok()?;
    Some((kind, bytes))
}

impl Broker {
    fn first(key: Box<Key>, packet: Packet, live: &Live) -> Option<Self> {
        if !live.matches(&packet) {
            return None;
        }
        let revision = packet.open(&key).ok()?.revision();
        let state = HostState { key, owner: packet.owner().to_owned(), host: packet.host().to_owned(), revision, time: packet.sent_at(), server: live.host.clone(), sealed: packet.into_sealed() };
        Self::restored(state)
    }

    fn restored(state: HostState) -> Option<Self> {
        let clock = Clock::new(state.time)?;
        Some(Self { state, clock, reads: VecDeque::new(), storage_failed: false })
    }

    fn open(&self) -> Option<Replica> {
        Replica::open(&self.state.sealed, &self.state.owner, &self.state.host, &self.state.key).ok()
    }

    fn replace(&mut self, bytes: &[u8], live: &Live, durable: bool) -> Option<Result<[u8; REPLY_LEN], [u8; MAX_REPLY_LEN]>> {
        let packet = Packet::verify(bytes, &self.state.key).ok()?;
        if !live.matches(&packet) || packet.owner() != self.state.owner || packet.host() != self.state.host {
            return None;
        }
        let mut replica = packet.open(&self.state.key).ok()?;
        let revision = replica.revision();
        let prior = self.open()?;
        let changed = match replica.replaces(&prior) {
            Ok(changed) => changed,
            // Old senders expect no response to a refused replacement.
            Err(olo_secret_vault::Error::Conflict) if replica.transaction() != [0; 16] => return Some(Err(packet.conflict(&self.state.key, &prior))),
            Err(_) => return None,
        };
        let receipt = packet.receipt(&self.state.key, durable);
        self.state.time = self.clock.advance(packet.sent_at())?;
        if changed {
            self.state.sealed = if replica.needs_previous() {
                replica.retain_authorized(&prior).ok()?;
                replica.seal(&self.state.key).ok()?
            } else {
                packet.into_sealed()
            };
            self.state.revision = revision;
        }
        Some(Ok(receipt))
    }

    async fn handle(&mut self, mut stream: UnixStream, live: &Live, storage: Option<&HostStorage>) -> Option<()> {
        let pid = peer(&stream)?;
        let (kind, bytes) = frame(&mut stream).await?;
        if kind == REPLACE && storage.is_some() {
            // The service already has its key.
            stream.write_u8(0).await.ok()?;
        }
        if stream.read(&mut [0]).await.ok()? != 0 || live.host != self.state.server || !alive(&live.pin) {
            return None;
        }
        if kind == REPLACE {
            let receipt = match self.replace(&bytes, live, storage.is_some())? {
                Ok(receipt) => receipt,
                Err(conflict) => return stream.write_all(&conflict).await.ok(),
            };
            if let Some(storage) = storage {
                self.storage_failed = true;
                storage.save(&self.state).ok()?;
                self.storage_failed = false;
            }
            return stream.write_all(&receipt).await.ok();
        }
        let pin = pin_peer(&stream)?;
        let request: Request = serde_json::from_slice(&bytes).ok()?;
        let session = resolve(&live.rex, pid, &request.block).await?;
        let session = session_key(&live.instance, &session).ok()?;
        let replica = self.open()?;
        if let Some(storage) = storage {
            self.storage_failed = true;
            storage.advance(self.clock.advance(0)?).ok()?;
            self.storage_failed = false;
        }
        // Persisting the time can take us past a grant deadline.
        let now = self.clock.advance(0)?;
        if !alive(&pin) || !alive(&live.pin) {
            return None;
        }
        match request.id {
            Some(id) => {
                let secret = replica.read(&session, &id, now).ok()?;
                // Record the access before releasing any bytes. Keep the
                // last 1024 reads, without titles, links or values.
                if self.reads.len() == 1024 {
                    self.reads.pop_front();
                }
                self.reads.push_back((session, id, now));
                let value = secret.expose().as_bytes();
                stream.write_u32(value.len().try_into().ok()?).await.ok()?;
                stream.write_all(value).await.ok()
            }
            None => {
                let items = replica.items(&session, now).ok()?;
                let recent: HashMap<_, _> = self.reads.iter().filter(|(s, _, _)| s == &session).map(|(_, id, at)| (id, at)).collect();
                let list = items
                    .iter()
                    .map(|item| {
                        json!({
                            "id": item.id, "name": item.name, "last_read_at": recent.get(&item.id)
                        })
                    })
                    .collect::<Vec<_>>();
                let mut bytes = serde_json::to_vec(&list).ok()?;
                bytes.push(b'\n');
                stream.write_u32(bytes.len().try_into().ok()?).await.ok()?;
                stream.write_all(&bytes).await.ok()
            }
        }
    }
}

/// The block is only a lookup hint. A session name, an inherited shell
/// variable or a foreground process group cannot establish this relation.
async fn resolve(rex: &Rex, mut pid: u32, block: &str) -> Option<String> {
    if !valid_id(block) {
        return None;
    }
    let found = rex.call("target.resolve", json!({ "kinds": ["block"], "queries": [block] })).await.ok()?;
    let [row] = found["results"].as_array()?.as_slice() else { return None };
    let target = &row["target"];
    if row["status"] != "resolved" || target["kind"] != "block" || target["block_id"] != block {
        return None;
    }
    let session = target["session_id"].as_str().filter(|s| valid_id(s))?;
    // Rex requires an attachment for a terminal method. Release it even
    // if the terminal closed between resolving the block and asking.
    let target = json!({ "session_id": session });
    rex.call("session.attach", target.clone()).await.ok()?;
    let process = rex.terminal(session, block, "process", json!({})).await;
    rex.call("session.detach", target).await.ok()?;
    let process = process.ok()?;
    let root = u32::try_from(process["child"]["pid"].as_u64()?).ok().filter(|&p| p > 1)?;
    for _ in 0..128 {
        let step = crate::procs::proc_stat_of(pid.try_into().ok()?)?;
        if matches!(step.state, 'Z' | 'X' | 'x') {
            return None;
        }
        if pid == root {
            return Some(session.to_owned());
        }
        if step.ppid < 2 {
            return None;
        }
        pid = step.ppid as u32;
    }
    None
}

/// Pin the socket's original process, even if it has handed the socket
/// to someone else. Kernels without SO_PEERPIDFD cannot serve reads.
fn pin_peer(stream: &UnixStream) -> Option<OwnedFd> {
    let mut fd: libc::c_int = -1;
    let mut len = std::mem::size_of_val(&fd) as libc::socklen_t;
    // SAFETY: the kernel writes a fresh descriptor and its length.
    let rc = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERPIDFD, (&raw mut fd).cast(), &mut len) };
    // SAFETY: this process owns the newly returned descriptor.
    (rc == 0 && fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

fn alive(pin: &OwnedFd) -> bool {
    let mut entry = libc::pollfd { fd: pin.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: no wait, one pollfd. A readable pidfd means the peer ended.
    unsafe { libc::poll(&mut entry, 1, 0) == 0 }
}

/// Keep the highest authenticated or observed time and add elapsed time,
/// including suspend. Resetting the wall clock cannot renew a grant.
struct Clock {
    floor: Duration,
    tick: Duration,
}

impl Clock {
    fn new(sent_at: u64) -> Option<Self> {
        let mut clock = Self { floor: Duration::from_secs(sent_at), tick: boot()? };
        clock.advance(0)?;
        Some(clock)
    }

    fn advance(&mut self, sent_at: u64) -> Option<u64> {
        let tick = boot()?;
        let elapsed = tick.checked_sub(self.tick)?;
        let wall = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        self.floor = self.floor.checked_add(elapsed)?.max(wall).max(Duration::from_secs(sent_at));
        self.tick = tick;
        Some(self.floor.as_secs())
    }
}

fn boot() -> Option<Duration> {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: valid timespec for the elapsed clock, including suspend.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut now) } != 0 {
        return None;
    }
    Some(Duration::new(now.tv_sec.try_into().ok()?, now.tv_nsec.try_into().ok()?))
}
