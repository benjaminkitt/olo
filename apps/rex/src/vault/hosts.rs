//! Only a live Rex connection can name the account and server that will
//! receive a copy. Sidebar captions never identify a host or session.

use super::{Delivery, Host, HostName, Session};
use crate::hub::{HostConnState, HostHelper, HostRuntime, HubState};
use olo_rex_client::{ControlClient, RexEndpoint, ssh::Verified};
use olo_rex_link::vault::{MAX_REPLY_LEN, Receipt, Server, Upload};
use olo_secret_vault::{Scope, Snapshot, session_key};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::Read,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(super) type Hub = Arc<olo_sync::Mutex<HubState>>;

#[derive(Clone)]
pub(super) struct Pin {
    pub id: String,
    key: String,
    instance: String,
    pid: u32,
    socket: Option<String>,
    ctrl: ControlClient,
    ssh: Option<Verified>,
}

impl PartialEq for Pin {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.ctrl.same_connection(&other.ctrl) && self.instance == other.instance && self.pid == other.pid && self.socket == other.socket && self.ssh == other.ssh
    }
}

impl Eq for Pin {}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Destination {
    pub row: Host,
    pub pin: Option<Pin>,
}

impl Host {
    pub(crate) fn display_name(&self) -> std::borrow::Cow<'_, str> {
        match &self.name {
            HostName::Local => olo_kit::tr!("This computer").into(),
            HostName::Removed => olo_kit::tr!("Removed host {}", self.id.chars().take(8).collect::<String>()).into(),
            HostName::Named(name) => name.as_str().into(),
        }
    }

    fn append_alias(&mut self, label: &str) {
        if let HostName::Named(name) = &mut self.name {
            name.push_str(" · ");
            name.push_str(label);
        }
    }

    pub(crate) fn eligible(&self) -> bool {
        !self.paused && self.connected()
    }

    pub(super) fn connected(&self) -> bool {
        matches!(self.state, Delivery::Unshared | Delivery::Pending | Delivery::Sending | Delivery::Synced | Delivery::Failed)
    }
}

pub(super) fn applies(scope: &Scope, id: &str) -> bool {
    match scope {
        Scope::Everywhere => true,
        Scope::Session { host, .. } | Scope::Host { host } => host == id,
    }
}

pub(super) fn slot(key: &str) -> String {
    format!("{}.", blake3::hash(key.as_bytes()).to_hex())
}

/// Capture the desktop label before Rex supplies a fallback for a blank
/// name. The endpoint digest only matches this settings handoff to a live
/// route. Neither it nor the displayed server name goes into the vault.
pub(super) struct Saved {
    pub slots: HashSet<String>,
    labels: HashMap<String, (blake3::Hash, String)>,
}

impl Saved {
    pub fn read(settings: &olo_protocol::RexSettings) -> Self {
        let mut slots = HashSet::from([slot("local")]);
        let mut labels = HashMap::new();
        for host in settings.hosts.iter().filter(|h| h.moved_to.is_none()) {
            let key = slot(&host.id);
            if !slots.insert(key.clone()) {
                labels.remove(&key);
                continue;
            }
            let label = host.label.trim();
            let endpoint = host.endpoint.trim();
            if !host.id.is_empty() && !endpoint.is_empty() && (1..=128).contains(&label.len()) {
                labels.insert(key, (blake3::hash(endpoint.as_bytes()), label.to_owned()));
            }
        }
        Self { slots, labels }
    }

    pub fn label(&self, pin: &Pin, hub: &Hub) -> Option<String> {
        // An authenticated alias can retain the original pin ID. Use
        // the saved record for the actual connection carrying this copy.
        let (endpoint, label) = self.labels.get(&slot(&pin.key))?;
        let state = hub.lock().unwrap_or_else(|e| e.into_inner());
        let host = state.hosts.get(&pin.key)?;
        (host.control.as_ref()?.same_connection(&pin.ctrl) && blake3::hash(host.endpoint_raw.trim().as_bytes()) == *endpoint).then(|| label.clone())
    }
}

fn identity(key: &str, ssh: Option<&Verified>, socket: Option<&str>, server: Option<&str>) -> String {
    let mut hash = blake3::Hasher::new();
    let mut add = |s: &str| {
        hash.update(&(s.len() as u64).to_le_bytes());
        hash.update(s.as_bytes());
    };
    if let Some(peer) = ssh {
        // An address can change. An account or trusted host key cannot.
        add("ssh");
        add(&peer.user);
        add(&peer.key);
    } else {
        add("local");
    }
    add(socket.unwrap_or_default());
    add(server.unwrap_or_default());
    format!("{}{}", slot(key), hash.finalize().to_hex())
}

impl Pin {
    fn read(h: &HostRuntime, state: &HubState) -> Result<Self, Delivery> {
        if !matches!(h.conn_state, HostConnState::Connected) {
            return Err(Delivery::Offline);
        }
        let ctrl = h.control.as_ref().filter(|ctrl| !ctrl.is_closed()).ok_or(Delivery::Offline)?;
        let server = h.server_status.as_ref().filter(|s| s.pid != 0 && !s.instance_id.is_empty()).ok_or(Delivery::Untrusted)?;
        let (ssh, socket) = match h.stream_endpoint() {
            Some(RexEndpoint::Unix(path)) if h.is_local && h.key == "local" && path.is_absolute() => (None, Some(path.to_str().ok_or(Delivery::Unsupported)?.to_owned())),
            Some(RexEndpoint::Ssh { target, .. }) if !h.is_local => {
                let saved = state.settings.saved_hosts.iter().any(|saved| saved.id == h.key && saved.endpoint == h.endpoint_raw);
                let selected = crate::hub::routes::preferred(state, &h.key).is_some_and(|(url, id)| url == h.endpoint_raw && server.host_id.as_ref() == Some(&id));
                if h.key != "local" && !saved && !selected {
                    return Err(Delivery::Untrusted);
                }
                let peer = h.verified_ssh.as_ref().filter(|p| !p.key.is_empty() && !p.user.is_empty()).ok_or(Delivery::Untrusted)?;
                if !state.settings.host_helper || state.settings.helper_hosts.get(&h.key).is_some_and(|v| v == "off") {
                    return Err(Delivery::HelperOff);
                }
                if !matches!(h.helper, HostHelper::Used | HostHelper::Ready) || h.helper_current != Some(true) {
                    return Err(Delivery::Unsupported);
                }
                (Some(peer.clone()), target.socket_path)
            }
            Some(RexEndpoint::Http { .. } | RexEndpoint::Https { .. } | RexEndpoint::Via(_)) => return Err(Delivery::NeedsSsh),
            _ => return Err(Delivery::Unsupported),
        };
        Ok(Self {
            id: identity(&h.key, ssh.as_ref(), socket.as_deref(), server.host_id.as_deref()),
            key: h.key.clone(),
            instance: server.instance_id.clone(),
            pid: server.pid,
            socket,
            ctrl: ctrl.clone(),
            ssh,
        })
    }

    pub fn server(&self) -> Server<'_> {
        Server { socket: self.socket.as_deref(), instance_id: &self.instance, pid: self.pid }
    }

    fn endpoint(&self, hub: &Hub) -> Option<RexEndpoint> {
        let state = hub.lock().unwrap_or_else(|e| e.into_inner());
        let h = state.hosts.get(&self.key)?;
        let mut current = Self::read(h, &state).ok()?;
        if endpoint_id(&current.id)? != endpoint_id(&self.id)? {
            return None;
        }
        current.id.clone_from(&self.id);
        if &current != self {
            return None;
        }
        h.stream_endpoint()
    }
}

pub(super) fn primary_slot(id: &str) -> Option<&str> {
    let (prefix, _) = id.split_once('.')?;
    id.get(..=prefix.len())
}

fn endpoint_id(id: &str) -> Option<&str> {
    id.split_once('.').map(|(_, fingerprint)| fingerprint)
}

fn same_server(h: &HostRuntime, ssh: &HostRuntime) -> bool {
    let (Some(server), Some(peer)) = (&h.server_status, &ssh.server_status) else { return false };
    server.host_id.as_ref().is_some_and(|id| !id.is_empty()) && server.host_id == peer.host_id && server.instance_id == peer.instance_id && server.pid == peer.pid
}

/// A changed key on an existing host cannot inherit a grant, including an
/// Everywhere grant. A new, separately saved host has a different slot.
pub(super) fn catalog(hub: &Hub, snapshot: &Snapshot) -> Vec<Destination> {
    let state = hub.lock().unwrap_or_else(|e| e.into_inner());
    let mut result: Vec<Destination> = Vec::new();
    for key in &state.host_order {
        let Some(h) = state.hosts.get(key) else { continue };
        let prefix = slot(key);
        let prior = snapshot.hosts.iter().find(|h| h.host.starts_with(&prefix) || h.aliases.contains(&prefix)).map(|h| &h.host);
        let mut row = Host {
            id: prior.cloned().unwrap_or_else(|| prefix.clone()),
            name: if h.is_local && h.key == "local" { HostName::Local } else { HostName::Named(h.label.clone()) },
            state: Delivery::Unshared,
            sessions: Vec::new(),
            pending: false,
            expires: None,
            protected: None,
            paused: false,
            recovering: false,
            can_pause: false,
            can_resume: false,
            slots: vec![prefix.clone()],
            tracked: false,
        };
        let pin = match Pin::read(h, &state) {
            Ok(pin) if prior.is_some_and(|saved| endpoint_id(saved) != endpoint_id(&pin.id)) => {
                row.state = Delivery::Untrusted;
                None
            }
            Ok(mut pin) => {
                if let Some(ssh) = &pin.ssh {
                    let address = if ssh.port == 22 { format!("{}@{}", ssh.user, ssh.hostname) } else { format!("{}@{}:{}", ssh.user, ssh.hostname, ssh.port) };
                    row.name = HostName::Named(format!("{address} · {}", h.label));
                    if h.server_status.as_ref().and_then(|s| s.host_id.as_deref()).is_some_and(|id| !id.is_empty()) {
                        // Reuse the prior authority over a second saved address
                        // only for the same account, key, socket and server ID.
                        if let Some(saved) = snapshot.hosts.iter().find(|s| endpoint_id(&s.host) == endpoint_id(&pin.id)) {
                            pin.id.clone_from(&saved.host);
                        }
                        if let Some(other) = result
                            .iter_mut()
                            .find(|other| other.pin.as_ref().is_some_and(|p| endpoint_id(&p.id) == endpoint_id(&pin.id) && state.hosts.get(&p.key).is_some_and(|host| same_server(h, host))))
                        {
                            other.row.append_alias(&h.label);
                            other.row.slots.push(prefix);
                            continue;
                        }
                    }
                }
                row.id.clone_from(&pin.id);
                row.sessions = h
                    .session_summaries
                    .iter()
                    .filter_map(|s| Some(Session { id: session_key(&pin.instance, &s.session_id).ok()?, name: if s.label.is_empty() { s.session_id.clone() } else { s.label.clone() } }))
                    .collect();
                Some(pin)
            }
            Err(state) => {
                row.state = state;
                None
            }
        };
        result.push(Destination { row, pin });
    }
    // An HTTPS or relay connection alone has no private channel to
    // olo-rex-link. Only a matching, live SSH peer can deliver. Keep its
    // authenticated address first in every confirmation.
    for host in state.hosts.values() {
        let Some(endpoint @ (RexEndpoint::Https { .. } | RexEndpoint::Via(_))) = host.endpoint.as_ref() else { continue };
        let Some(account) = endpoint.account() else { continue };
        let Some(alias) = result.iter().position(|d| d.row.state == Delivery::NeedsSsh && d.row.id == slot(&host.key)) else { continue };
        let Some(destination) = result
            .iter_mut()
            .find(|d| d.pin.as_ref().is_some_and(|pin| pin.ssh.as_ref().is_some_and(|peer| peer.user == account) && state.hosts.get(&pin.key).is_some_and(|ssh| same_server(host, ssh))))
        else {
            continue;
        };
        destination.row.append_alias(&host.label);
        destination.row.slots.push(slot(&host.key));
        result.remove(alias);
    }
    drop(state);
    // Preserve a single target for every pin, favouring a connected
    // authenticated alias. Keep the other slots for removal checks.
    let mut merged: Vec<Destination> = Vec::new();
    for mut destination in result {
        if let Some(existing) = merged.iter_mut().find(|d| d.row.id == destination.row.id) {
            if existing.pin.is_none() && destination.pin.is_some() {
                std::mem::swap(existing, &mut destination);
            }
            existing.row.slots.extend(destination.row.slots);
        } else {
            merged.push(destination);
        }
    }
    let mut result = merged;
    for host in &snapshot.hosts {
        if !result.iter().any(|h| h.row.id == host.host) {
            result.push(Destination {
                row: Host {
                    id: host.host.clone(),
                    name: HostName::Removed,
                    state: Delivery::Offline,
                    sessions: Vec::new(),
                    pending: false,
                    expires: None,
                    protected: None,
                    paused: false,
                    recovering: false,
                    can_pause: false,
                    can_resume: false,
                    slots: Vec::new(),
                    tracked: false,
                },
                pin: None,
            });
        }
    }
    for d in &mut result {
        let pin = snapshot.hosts.iter().find(|p| p.host == d.row.id);
        d.row.paused = pin.is_some_and(|p| !p.permitted);
        d.row.recovering = pin.is_some_and(|p| p.recovering);
        d.row.can_pause = !d.row.paused && (pin.is_some() || d.pin.is_some());
        d.row.can_resume = d.row.paused && d.pin.is_some() && pin.is_some_and(|p| p.acknowledged.is_some_and(|r| r >= p.policy_revision));
    }
    result
}

/// The last saved address for this pin has gone. Do not infer this from
/// an idle connection or an empty session list. An address removed while
/// the desktop was locked cannot silently re-enable a previous grant.
pub(super) fn apply_saved_membership(
    vault: &olo_secret_vault::Vault,
    data: &Snapshot,
    saved: &std::collections::HashSet<String>,
    removed: &std::collections::HashSet<String>,
    at: u64,
    locked: &AtomicBool,
) -> olo_secret_vault::Result<Option<Snapshot>> {
    let ids: Vec<_> = data
        .hosts
        .iter()
        .filter(|host| host.permitted && !primary_slot(&host.host).into_iter().chain(host.aliases.iter().map(String::as_str)).any(|slot| saved.contains(slot) && !removed.contains(slot)))
        .map(|h| h.host.clone())
        .collect();
    if ids.is_empty() {
        return Ok(None);
    }
    vault.apply(data.revision, olo_secret_vault::Change::SetHosts { ids, permitted: false }, at, locked).map(Some)
}

/// Hold the open file through exec to keep a replacement in the cache
/// from receiving the key. Use only this build's carried Linux helper.
fn verified_helper() -> Option<File> {
    let build = crate::link::BUILDS.iter().find(|b| !b.bytes.is_empty() && b.machines.contains(&std::env::consts::ARCH))?;
    let mut file = File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(crate::activity_watch::local_helper_path()?).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() != build.bytes.len() as u64 {
        return None;
    }
    let mut buf = [0; 16384];
    for chunk in build.bytes.chunks(buf.len()) {
        file.read_exact(&mut buf[..chunk.len()]).ok()?;
        if &buf[..chunk.len()] != chunk {
            return None;
        }
    }
    Some(file)
}

async fn send(out: &mut (impl AsyncWrite + Unpin), upload: &Upload) -> Option<()> {
    out.write_all(upload.bytes()).await.ok()?;
    out.shutdown().await.ok()
}

async fn receipt(input: impl AsyncRead + Unpin, upload: &Upload) -> Option<Receipt> {
    let mut reply = Vec::with_capacity(MAX_REPLY_LEN + 1);
    input.take(MAX_REPLY_LEN as u64 + 1).read_to_end(&mut reply).await.ok()?;
    upload.receipt(&reply)
}

async fn deliver_to(hub: &Hub, pin: &Pin, upload: &Upload, locked: &AtomicBool) -> Option<Receipt> {
    let current = || !locked.load(Ordering::Acquire) && pin.endpoint(hub).is_some();
    let result = match pin.endpoint(hub)? {
        RexEndpoint::Unix(_) => {
            let helper = tokio::task::spawn_blocking(verified_helper).await.ok()??;
            if !current() {
                return None;
            }
            let mut child = tokio::process::Command::new(format!("/proc/self/fd/{}", helper.as_raw_fd()))
                .arg("vault-sync")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .ok()?;
            drop(helper);
            if !current() {
                return None;
            }
            send(&mut child.stdin.take()?, upload).await?;
            let result = receipt(child.stdout.take()?, upload).await?;
            if !child.wait().await.ok()?.success() {
                return None;
            }
            result
        }
        RexEndpoint::Ssh { target, pool, .. } => {
            let command = format!("{} vault-sync", olo_rex_client::helper::file(crate::link::ID));
            let mut io = pool.exec_io_connected(&target, pin.ssh.as_ref()?, &command).await.ok()?;
            if !current() {
                return None;
            }
            send(&mut io, upload).await?;
            receipt(io, upload).await?
        }
        _ => return None,
    };
    current().then_some(result)
}

pub(super) async fn deliver(hub: &Hub, pin: &Pin, upload: Upload, locked: &AtomicBool) -> Option<Receipt> {
    tokio::time::timeout(Duration::from_secs(40), deliver_to(hub, pin, &upload, locked)).await.ok().flatten()
}
