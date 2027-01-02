//! A forward is authorized on one connection and session. A server event
//! can supply a data ref for that forward, never a destination.

use super::{BlockKey, ControlClient, ForwardState, HubNotice, RexEndpoint, RexHub, RexHubInner};
use olo_rex_client::{
    RexError,
    tunnel::approved::{self, Handle, Lifetime, Request},
};
use std::{collections::HashMap, sync::Arc};

#[cfg(test)]
mod stop_tests;

pub(super) struct Owned {
    handle: Handle,
    instance: u64,
    host_id: Option<String>,
    error: Option<String>,
}

pub(super) type Registry = HashMap<BlockKey, Owned>;

static EXPIRED: std::sync::LazyLock<tokio::sync::watch::Sender<()>> = std::sync::LazyLock::new(|| tokio::sync::watch::channel(()).0);

pub(crate) fn expirations() -> tokio::sync::watch::Receiver<()> {
    EXPIRED.subscribe()
}

pub(crate) fn closing(limit: Option<Lifetime>) -> String {
    use olo_kit::words::count;
    match limit {
        None => olo_kit::words::tr("This forward ends when you stop it or its session closes.").into(),
        Some(Lifetime::After(seconds)) if seconds % 60 == 0 => {
            count(u64::from(seconds / 60), "This forward closes after 1 minute, even with active connections.", "This forward closes after {n} minutes, even with active connections.")
        }
        Some(Lifetime::Idle(seconds)) if seconds % 60 == 0 => {
            count(u64::from(seconds / 60), "This forward closes after 1 minute without connections.", "This forward closes after {n} minutes without connections.")
        }
        Some(Lifetime::After(seconds)) => {
            count(u64::from(seconds), "This forward closes after 1 second, even with active connections.", "This forward closes after {n} seconds, even with active connections.")
        }
        Some(Lifetime::Idle(seconds)) => count(u64::from(seconds), "This forward closes after 1 second without connections.", "This forward closes after {n} seconds without connections."),
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Saved {
    key: String,
    host_id: String,
    listener: approved::Saved,
}

static PENDING: std::sync::Mutex<Vec<Saved>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn restore(saved: Vec<Saved>) {
    if crate::alternate::profile().is_some() {
        *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = saved;
    }
}

pub(super) fn forget(key: &str) {
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).retain(|r| r.key != key);
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum ForwardId {
    Port(String),
    Listener(BlockKey),
}

pub(crate) struct Row {
    pub id: ForwardId,
    pub name: String,
    pub detail: String,
}

#[derive(Clone)]
pub(crate) struct Pin {
    pub key: String,
    pub label: String,
    pub endpoint: String,
    pub runtime: Option<String>,
    pub sessions: Vec<(String, String)>,
    instance: u64,
    control: Option<ControlClient>,
    pub(super) route: Option<super::routes::SavedRoute>,
}

impl Pin {
    pub(super) fn same_host(&self, host: &super::HostRuntime) -> bool {
        if self.key != host.key || self.label != host.label {
            return false;
        }
        match (&self.control, &host.control) {
            (None, None) => self.instance == host.host_instance_id,
            _ => self.matches(host),
        }
    }

    fn matches(&self, host: &super::HostRuntime) -> bool {
        host.host_instance_id == self.instance && self.control.as_ref().zip(host.control.as_ref()).is_some_and(|(a, b)| !a.is_closed() && a.same_connection(b))
    }
}

impl RexHub {
    pub(crate) fn saved_listeners(&self) -> Vec<Saved> {
        if crate::alternate::profile().is_none() {
            return Vec::new();
        }
        let mut saved = PENDING.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let held = self.inner.listeners.lock().unwrap_or_else(|e| e.into_inner());
        for (id, owned) in held.iter().filter(|(_, item)| item.error.is_none()) {
            if let Some(host_id) = owned.host_id.as_ref().filter(|v| !v.is_empty())
                && let Some(listener) = owned.handle.save()
            {
                saved.retain(|r| r.key != id.host_key || r.listener.block() != id.block_id);
                saved.push(Saved { key: id.host_key.clone(), host_id: host_id.clone(), listener });
            }
        }
        saved
    }

    pub(crate) fn listener_host(&self, key: &str) -> Option<Pin> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let host = state.hosts.get(key)?;
        let endpoint = host.endpoint.as_ref().map(RexEndpoint::display).unwrap_or_else(|| host.endpoint_raw.clone());
        Some(Pin {
            key: key.to_owned(),
            label: host.label.clone(),
            endpoint,
            runtime: host.server_version.as_ref().map(|v| olo_kit::tr!("Running {} · API {} of {}", v.version, host.api_revision(), v.api_revision).to_string()),
            sessions: host.session_summaries.iter().map(|s| (s.session_id.clone(), s.label.clone())).collect(),
            instance: host.host_instance_id,
            control: host.control.clone(),
            route: super::routes::SavedRoute::capture(&state, key),
        })
    }

    pub(crate) fn listener_rows(&self, key: &str) -> Vec<Row> {
        let (mut rows, control) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let rows: Vec<_> = state
                .forwards
                .iter()
                .filter(|f| f.host_key == key)
                .map(|f| Row {
                    id: ForwardId::Port(f.id.clone()),
                    name: format!("{} → {}:{}", f.local_addr, f.remote_host, f.remote_port),
                    detail: match &f.state {
                        ForwardState::Active => olo_kit::tr!("{} · {} connections", f.made.short(), f.handle.active_connections.load(std::sync::atomic::Ordering::Relaxed)).into(),
                        ForwardState::Waiting => olo_kit::words::tr("Waiting for the host.").to_string(),
                        ForwardState::Failed(why) => why.clone(),
                    },
                })
                .collect();
            (rows, state.hosts.get(key).and_then(|h| h.control.clone()))
        };
        let held = self.inner.listeners.lock().unwrap_or_else(|e| e.into_inner());
        for (id, owned) in held.iter().filter(|(id, _)| id.host_key == key) {
            let req = owned.handle.request();
            let mut detail = owned.error.clone().unwrap_or_else(|| {
                if control.as_ref().is_some_and(|c| owned.handle.connected(c)) {
                    olo_kit::tr!("{} · {} connections", olo_kit::words::tr("You"), owned.handle.active()).into()
                } else {
                    olo_kit::words::tr("Waiting for the host.").to_string()
                }
            });
            if req.lifetime().is_some() {
                detail.push(' ');
                detail.push_str(&closing(req.lifetime()));
            }
            rows.push(Row {
                id: ForwardId::Listener(id.clone()),
                name: if req.reverse() {
                    olo_kit::tr!("Remote {} → {}", req.bind().label(), req.target().label()).into()
                } else {
                    olo_kit::tr!("Local {} → {}", req.bind().label(), req.target().label()).into()
                },
                detail,
            });
        }
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        rows
    }

    pub(crate) async fn start_listener(&self, pin: Pin, session: String, request: Request, begin: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        crate::alternate::profile().ok_or("Open the host in OTalk first.")?;
        let (control, endpoint, host_id) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let host = state
                .hosts
                .get(&pin.key)
                .filter(|h| pin.matches(h) && h.session_summaries.iter().any(|s| s.session_id == session))
                .ok_or("This connection or session changed. Check the host and try again.")?;
            (host.control.clone().unwrap(), host.stream_endpoint().ok_or("The host disconnected.")?, host.server_status.as_ref().and_then(|s| s.host_id.clone()))
        };
        if let Some((port, target)) = request.ordinary() {
            begin()?;
            return self.inner.create_forward(&pin.key, &control, endpoint, &session, "127.0.0.1".to_owned(), target, port, crate::forwards::Made::Person, false).await.map(|_| ());
        }
        // Creator discovery can outlast the connection that was confirmed.
        let admitted = || {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.hosts.get(&pin.key).is_some_and(|host| pin.matches(host) && host.session_summaries.iter().any(|s| s.session_id == session)) {
                return Err("This connection or session changed. Check the host and try again.".into());
            }
            begin()
        };
        let handle = approved::open_if(request, control, endpoint, session.clone(), super::routes::agent(None), admitted).await.map_err(|e| e.to_string())?;
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.hosts.get(&pin.key).is_some_and(|h| pin.matches(h)) {
                return Err("The host disconnected while opening the forward.".into());
            }
            let key = BlockKey { host_key: pin.key, session_id: session, block_id: handle.block().into() };
            self.inner.track_listener(key, Owned { handle, instance: pin.instance, host_id, error: None });
        }
        (self.notify)(HubNotice::StateChanged);
        Ok(())
    }

    pub(crate) async fn stop_listener(&self, id: &ForwardId, begin: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        let wait = std::time::Duration::from_secs(10);
        let pending = "Rex hasn’t confirmed that the forward stopped.";
        match id {
            ForwardId::Port(id) => {
                let done = {
                    let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    let forward = state.forwards.iter().find(|f| &f.id == id).ok_or("That forward is no longer open.")?;
                    forward.handle.stopped()
                };
                begin()?;
                self.remove_forward(id);
                tokio::time::timeout(wait, done).await.map_err(|_| pending)?;
            }
            ForwardId::Listener(key) => {
                let done = {
                    let mut listeners = self.inner.listeners.lock().unwrap_or_else(|e| e.into_inner());
                    let std::collections::hash_map::Entry::Occupied(entry) = listeners.entry(key.clone()) else {
                        return Err("That forward is no longer open.".into());
                    };
                    begin()?;
                    let owned = entry.remove();
                    owned.handle.stop_confirmed()
                };
                (self.notify)(HubNotice::StateChanged);
                if !tokio::time::timeout(wait, done).await.map_err(|_| pending)? {
                    return Err(pending.into());
                }
            }
        }
        Ok(())
    }
}

impl RexHubInner {
    fn track_listener(self: &Arc<Self>, key: BlockKey, owned: Owned) {
        // Waiting must not hold a Handle. Its last owner closes the listener.
        let done = owned.handle.request().lifetime().map(|_| owned.handle.stopped());
        self.listeners.lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone(), owned);
        let Some(done) = done else { return };
        let weak = Arc::downgrade(self);
        self.rt_handle.spawn(async move {
            done.await;
            let Some(inner) = weak.upgrade() else { return };
            let confirmed = {
                let mut held = inner.listeners.lock().unwrap_or_else(|e| e.into_inner());
                let Some(confirmed) = held.get(&key).and_then(|owned| owned.handle.expiry_confirmed()) else {
                    // A manual stop or server event may already have removed it.
                    let _ = EXPIRED.send(());
                    return;
                };
                held.remove(&key);
                confirmed
            };
            let _ = EXPIRED.send(());
            if !confirmed {
                (inner.notify)(HubNotice::Attention {
                    owner: None,
                    activity: None,
                    target: crate::attention::Target::Host(key.host_key),
                    title: olo_kit::words::tr("Forward expired").into(),
                    body: olo_kit::words::tr("Local traffic stopped. Check the host because Rex couldn’t confirm that the listener closed.").into(),
                    kind: olo_kit::notify::NoteKind::Important,
                });
            }
            (inner.notify)(HubNotice::StateChanged);
        });
    }

    pub(super) fn lost_listener(&self, host: &str, control: &ControlClient, seq: u64, event: &olo_rex_client::ControlEvent) {
        use olo_rex_client::ControlEvent;
        let (session, block) = match event {
            ControlEvent::SessionDestroyed { session_id } => (session_id, None),
            ControlEvent::BlockClosed { session_id, block_id, .. } => (session_id, Some(block_id)),
            ControlEvent::BlockOwnerChanged { session_id, block_id, owner } if owner.as_deref() != control.client_id() => (session_id, Some(block_id)),
            _ => return,
        };
        // A page's temporary tunnel also owns a local socket. Drop it before
        // another approved link can reuse a port with no block behind it.
        if !matches!(event, ControlEvent::BlockOwnerChanged { .. }) {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.hosts.get(host).and_then(|h| h.control.as_ref()).is_some_and(|c| c.same_connection(control)) {
                for link in state.forwards.extract_if(.., |f| {
                    f.made == crate::forwards::Made::Link && !f.kept && f.host_key == host && &f.handle.session_id == session && block.is_none_or(|b| b == &f.handle.block_id)
                }) {
                    link.handle.leave();
                }
            }
        }
        self.listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|key, held| key.host_key != host || &key.session_id != session || block.is_some_and(|b| b != &key.block_id) || !held.handle.release(control, seq));
    }

    pub(super) fn incoming_forward(&self, key: BlockKey, control: &ControlClient, payload: &serde_json::Value) {
        if let Some(owned) = self.listeners.lock().unwrap_or_else(|e| e.into_inner()).get(&key)
            && let (Some(client), Some(reference)) = (payload["client"].as_str(), payload["ref"].as_str())
        {
            owned.handle.incoming(control, client, reference);
        }
    }

    pub(super) fn restore_listeners(self: &Arc<Self>, key: &str, control: &ControlClient, endpoint: &RexEndpoint) {
        if crate::alternate::profile().is_none() {
            return;
        }
        let saved: Vec<_> = PENDING.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|r| r.key == key).cloned().collect();
        for previous in saved {
            let (inner, ctrl, ep) = (self.clone(), control.clone(), endpoint.clone());
            self.rt_handle.spawn(async move {
                let id = BlockKey { host_key: previous.key.clone(), session_id: previous.listener.session().into(), block_id: previous.listener.block().into() };
                let same_peer = |state: &super::HubState| {
                    let host = state.hosts.get(&id.host_key)?;
                    if !host.control.as_ref().is_some_and(|c| c.same_connection(&ctrl)) {
                        return None;
                    }
                    let verified = !previous.host_id.is_empty() && host.server_status.as_ref().and_then(|s| s.host_id.as_ref()) == Some(&previous.host_id);
                    Some((host.host_instance_id, verified))
                };
                let Some((instance, verified)) = same_peer(&inner.state.lock().unwrap_or_else(|e| e.into_inner())) else { return };
                let outcome = if verified {
                    tokio::select! {
                        biased;
                        _ = ctrl.disconnected() => return,
                        answer = previous.listener.restore(ctrl.clone(), ep, super::routes::agent(None)) => answer,
                    }
                } else {
                    Err(RexError::InvalidEndpoint("The saved forward belongs to another host or account.".into()))
                };
                // Removal also holds the state lock while clearing this host's listeners.
                let state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                if same_peer(&state) != Some((instance, verified)) {
                    if let Ok(handle) = outcome {
                        handle.release(&ctrl, 0);
                    }
                    return;
                }
                let failure = match outcome {
                    Ok(handle) => {
                        inner.track_listener(id.clone(), Owned { handle, instance, host_id: Some(previous.host_id), error: None });
                        None
                    }
                    Err(why) => Some(why),
                };
                PENDING.lock().unwrap_or_else(|e| e.into_inner()).retain(|r| r.key != id.host_key || r.listener.block() != id.block_id);
                drop(state);
                if let Some(why) = failure {
                    (inner.notify)(HubNotice::Attention {
                        owner: None,
                        activity: None,
                        target: crate::attention::Target::Host(previous.key),
                        title: olo_kit::words::tr("Couldn’t restore the forward").to_string(),
                        body: why.to_string(),
                        kind: olo_kit::notify::NoteKind::Important,
                    });
                }
                (inner.notify)(HubNotice::StateChanged);
            });
        }
    }

    pub(super) fn resume_listeners(self: &Arc<Self>, key: &str, control: &ControlClient, endpoint: &RexEndpoint) {
        let (instance, host_id) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(host) = state.hosts.get(key) else { return };
            (host.host_instance_id, host.server_status.as_ref().and_then(|s| s.host_id.clone()))
        };
        let mut listeners = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
        for (id, owned) in listeners.iter_mut().filter(|(id, _)| id.host_key == key) {
            if instance != owned.instance || host_id.is_none() || owned.host_id != host_id {
                owned.error = Some("The server identity changed. Open a new forward.".into());
                continue;
            }
            let (handle, inner, id, ep, control) = (owned.handle.clone(), self.clone(), id.clone(), endpoint.clone(), control.clone());
            self.rt_handle.spawn(async move {
                let result = tokio::select! {
                    biased;
                    _ = control.disconnected() => return,
                    result = handle.resume(control.clone(), ep) => result,
                };
                {
                    let mut listeners = inner.listeners.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(owned) = listeners.get_mut(&id) {
                        if owned.handle.is_released() {
                            listeners.remove(&id);
                        } else if !handle.is_released() {
                            owned.error = result.err().map(|e| e.to_string());
                        }
                    }
                }
                (inner.notify)(HubNotice::StateChanged);
            });
        }
    }
}

pub(super) async fn verify_dial(control: &ControlClient, host: &str, session: &str, block: &str, remote: &str, port: u16, local: u16) -> Result<(), RexError> {
    if crate::alternate::profile().is_none() {
        return Ok(());
    }
    let former = crate::forwards::made_blocks().into_iter().find(|m| m.host_key == host && m.session_id == session && m.block_id == block);
    let previous = former.as_ref().and_then(|m| m.owner.as_deref());
    let target = if remote.contains(':') && !remote.starts_with('[') { format!("[{remote}]:{port}") } else { format!("{remote}:{port}") };
    approved::verify_dial(control, session, block, previous, &target, &format!("127.0.0.1:{local}")).await
}
