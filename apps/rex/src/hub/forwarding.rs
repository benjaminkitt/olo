//! Which hosts get the SSH agent from Passwords through this client.
//! The host permission is enough for the standalone client and for the
//! Rex app that Olo ships. Passwords then asks the person about the host.
//! Any other OTalk app also needs consent for this exact account and the
//! SSH key the connection verified.

use super::{ControlClient, HostConnState, HostRuntime, HubNotice, HubState, RexEndpoint, RexHub, RexHubInner};
use crate::app_ssh::{self, Permit};
use olo_keychain::carrier::{OpHost, OpOrigin};
use olo_rex_client::ssh::Verified;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    /// The host permission gives this host the agent.
    Allowed,
    /// The person stopped it until this connection ends.
    Stopped,
    Off,
    Requesting,
    Once,
    Remembered,
    Stopping,
}

pub(crate) enum Status {
    Unavailable,
    NoHost,
    NotConnected,
    NotSsh,
    NeedsPermission { account: String },
    WaitingForIdentity,
    Ready { account: String, offered: bool, state: State, selection: Selection },
}

/// Captured by the native question. Never serialized or sent to a script.
#[derive(Clone)]
pub(crate) struct Selection {
    host: String,
    instance: u64,
    control: ControlClient,
    peer: Verified,
    epoch: u64,
    token: Option<[u8; 16]>,
    state: State,
}

impl PartialEq for Selection {
    fn eq(&self, other: &Self) -> bool {
        self.host == other.host
            && self.instance == other.instance
            && self.control.same_connection(&other.control)
            && self.peer == other.peer
            && self.epoch == other.epoch
            && self.token == other.token
            && self.state == other.state
    }
}

pub(super) struct Grant {
    selection: Selection,
    permit: Option<Permit>,
}

impl Drop for Grant {
    fn drop(&mut self) {
        if let Some(id) = self.selection.token {
            app_ssh::cancel(id);
        }
    }
}

fn changed() -> String {
    olo_kit::tr!("The host or its connection changed. Choose the host again.").to_string()
}

fn available() -> bool {
    crate::alternate::profile().is_some() && app_ssh::access().is_some_and(|a| a.enabled()) && !crate::server::demo_mode() && olo_xdg::screen().is_none()
}

/// Whether the host permission alone decides in this client.
pub(super) fn follows_host() -> bool {
    crate::alternate::profile().is_none() || app_ssh::shipped()
}

impl HostRuntime {
    pub(super) fn stop_for_host_permission(&mut self) {
        if !self.forwarding.as_ref().is_some_and(|g| g.selection.state == State::Stopping) {
            self.forwarding = None;
        }
    }

    pub(super) fn forward_token(&self) -> Option<[u8; 16]> {
        self.forwarding.as_ref()?.selection.token
    }

    fn matches_owner(&self, selection: &Selection) -> bool {
        self.key == selection.host
            && !self.is_local
            && self.host_instance_id == selection.instance
            && self.conn_state == HostConnState::Connected
            && matches!(self.endpoint, Some(RexEndpoint::Ssh { .. }))
            && self.control.as_ref().is_some_and(|ctrl| !ctrl.is_closed() && ctrl.same_connection(&selection.control))
            && self.verified_ssh.as_ref() == Some(&selection.peer)
    }

    pub(super) fn app_permit(&self) -> Option<&Permit> {
        let grant = self.forwarding.as_ref()?;
        grant.permit.as_ref().filter(|p| self.matches_owner(&grant.selection) && p.current())
    }

    /// This host, where the client knows which computer it reached. A
    /// socket or an HTTP address can lead to another one.
    fn op_host(&self) -> Option<OpHost> {
        if self.is_local {
            return self.endpoint_raw.eq_ignore_ascii_case("local").then_some(OpHost::Local);
        }
        let peer = self.verified_ssh.as_ref().filter(|peer| !peer.key.trim().is_empty())?;
        let key = *blake3::hash(peer.key.as_bytes()).as_bytes();
        Some(OpHost::Ssh { id: self.key.clone(), user: peer.user.clone(), hostname: peer.hostname.clone(), port: peer.port, key })
    }
}

impl HubState {
    /// Where an `op` request came from, for Passwords' question. This is
    /// the client's own record of the connection `sender`. A host that it
    /// can't tell from another is known by that connection alone. If a
    /// newer connection has taken its place, the host is left out.
    pub(super) fn op_origin(&self, key: &str, sender: Option<&ControlClient>) -> OpOrigin {
        let host = sender.and_then(|sender| {
            let host = self.hosts.get(key).filter(|h| h.control.as_ref().is_some_and(|now| now.same_connection(sender)))?;
            Some(host.op_host().unwrap_or_else(|| OpHost::Connection { id: sender.connection_id() }))
        });
        OpOrigin { host, app: app_ssh::app() }
    }

    pub(super) fn has_offer(&self, key: &str) -> bool {
        if follows_host() {
            return true;
        }
        let Some(h) = self.hosts.get(key) else { return false };
        let Some(permit) = h.app_permit() else { return false };
        matches!(&h.endpoint, Some(RexEndpoint::Ssh { target, pool, .. }) if pool.has_app_agent(target, permit.offer()))
    }

    pub(super) fn may_forward(&self, key: &str) -> bool {
        if !self.settings.policy_for_host(key, false).allow_ssh_agent {
            return false;
        }
        let host = self.hosts.get(key);
        if follows_host() {
            return !host.is_some_and(|h| h.forwarding.as_ref().is_some_and(|g| g.selection.state == State::Stopped && h.matches_owner(&g.selection)));
        }
        host.is_some_and(|h| h.app_permit().is_some())
    }

    fn forwarding_status(&self, key: &str) -> Status {
        if !available() {
            return Status::Unavailable;
        }
        let Some(h) = self.hosts.get(key) else { return Status::NoHost };
        if h.is_local || (h.control.is_none() && !crate::screens_sock::is_ssh_endpoint(&h.endpoint_raw)) {
            return Status::NotSsh;
        }
        let Some(ctrl) = h.control.as_ref().filter(|c| !c.is_closed() && h.conn_state == HostConnState::Connected) else { return Status::NotConnected };
        if !matches!(h.endpoint, Some(RexEndpoint::Ssh { .. })) {
            return Status::NotSsh;
        }
        let Some(peer) = &h.verified_ssh else { return Status::WaitingForIdentity };
        if !self.settings.saved_hosts.iter().any(|s| s.id == key) || h.key != key {
            return Status::NoHost;
        }
        let Some(account) = app_ssh::account(key, peer) else { return Status::Unavailable };
        if !self.settings.policy_for_host(key, false).allow_ssh_agent {
            return Status::NeedsPermission { account };
        }
        let Some(epoch) = app_ssh::epoch(key, peer) else { return Status::Unavailable };
        let selection = match &h.forwarding {
            // (Revoking an older choice for the account leaves a stop alone.)
            Some(g) if h.matches_owner(&g.selection) && (g.selection.epoch == epoch || g.selection.state == State::Stopped) => g.selection.clone(),
            Some(_) => return Status::Unavailable,
            None => {
                let state = if follows_host() { State::Allowed } else { State::Off };
                Selection { host: key.into(), instance: h.host_instance_id, control: ctrl.clone(), peer: peer.clone(), epoch, token: None, state }
            }
        };
        Status::Ready { account, offered: false, state: selection.state, selection }
    }

    fn current(&self, selection: &Selection) -> bool {
        matches!(self.forwarding_status(&selection.host), Status::Ready { selection: now, .. } if now == *selection)
    }

    /// Recover only a remembered choice. Preserve an in-flight question,
    /// including its own access notification, and never reopen a grant
    /// while the worker is removing its receipt. The shipped app keeps
    /// nothing here but a stop, and looks up a choice per request.
    pub(super) fn reconcile_forwarding(&mut self, key: &str) -> bool {
        let follows = follows_host();
        let Some(h) = self.hosts.get_mut(key) else { return false };
        if let Some(grant) = &h.forwarding {
            let stands = match grant.selection.state {
                State::Stopping => true,
                State::Stopped => h.matches_owner(&grant.selection),
                _ => !follows && h.matches_owner(&grant.selection) && app_ssh::epoch(key, &grant.selection.peer) == Some(grant.selection.epoch) && grant.permit.as_ref().is_none_or(Permit::current),
            };
            if stands {
                return false;
            }
        }
        let retired = h.forwarding.take().is_some();
        if follows {
            return retired;
        }
        let Status::Ready { mut selection, .. } = self.forwarding_status(key) else { return retired };
        let Some(id) = app_ssh::connection() else { return retired };
        let Some(permit) = app_ssh::restore(key, &selection.peer, id) else { return retired };
        selection.state = State::Remembered;
        selection.token = Some(id);
        self.hosts.get_mut(key).unwrap().forwarding = Some(Grant { selection, permit: Some(permit) });
        true
    }
}

impl RexHub {
    pub(crate) fn forwarding(&self, host: &str) -> Status {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut status = st.forwarding_status(host);
        if let Status::Ready { offered, selection, .. } = &mut status {
            *offered = st.has_offer(host) && self.inner.agent_socks.lock().unwrap_or_else(|e| e.into_inner()).get(host).is_some_and(|(id, _)| *id == selection.instance);
        }
        status
    }

    /// The native tool is the only caller. Claim this action before queuing
    /// the worker so a second click cannot open a second question.
    pub(crate) fn change_forwarding(&self, mut selection: Selection, done: impl FnOnce(Result<(), String>) + Send + 'static) {
        let mut action = || {
            if olo_kit::agent::invoking() {
                return None;
            }
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.current(&selection) {
                return None;
            }
            let slot = &mut st.hosts.get_mut(&selection.host)?.forwarding;
            match selection.state {
                State::Allowed => {
                    selection.state = State::Stopped;
                    *slot = Some(Grant { selection: selection.clone(), permit: None });
                    Some(None)
                }
                State::Stopped => {
                    selection.state = State::Allowed;
                    *slot = None;
                    Some(None)
                }
                State::Off => {
                    selection.token = Some(app_ssh::connection()?);
                    selection.state = State::Requesting;
                    *slot = Some(Grant { selection: selection.clone(), permit: None });
                    Some(None)
                }
                State::Once | State::Remembered => {
                    let grant = slot.as_mut()?;
                    let permit = grant.permit.take()?;
                    selection.state = State::Stopping;
                    grant.selection.state = State::Stopping;
                    Some(Some(permit))
                }
                _ => None,
            }
        };
        let Some(stop) = action() else { return done(Err(changed())) };
        (self.notify)(HubNotice::StateChanged);
        let inner = self.inner.clone();
        self.inner.rt_handle.spawn_blocking(move || {
            let result = inner.change_forwarding(&selection, stop);
            (inner.notify)(HubNotice::StateChanged);
            done(result);
        });
    }
}

impl super::AgentLoginWait {
    /// Subscribe before checking. A lock, unlock, restart or agent setting
    /// change can arrive while Passwords is answering.
    pub(super) fn observe_passwords() -> Self {
        let changed = Arc::new(tokio::sync::Notify::new());
        let wake = changed.clone();
        let paths = [olo_keychain::unlock_path(), olo_keychain::rex::lock_path(), olo_keychain::app_ssh::policy_path(), olo_keychain::socket_path(), olo_xdg::ssh_agent_socket()];
        Self { changed, _watch: olo_kit::watch::watch(paths, move |_| wake.notify_one()) }
    }
}

impl RexHubInner {
    pub(super) fn stop_forwarding(&self) {
        if crate::alternate::profile().is_none() {
            return;
        }
        let _reconcile = self.agent_reconcile.lock().unwrap_or_else(|e| e.into_inner());
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for host in st.hosts.values_mut() {
            host.forwarding = None;
        }
        // A watcher ends its own app's offer as it goes.
        for (_, watcher) in self.agent_watchers.lock().unwrap_or_else(|e| e.into_inner()).drain() {
            watcher.pool.set_agent(&watcher.target, None);
        }
        self.agent_socks.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub(super) fn observe_forwarding(self: &Arc<Self>) {
        let Some(access) = app_ssh::access() else { return };
        let weak = Arc::downgrade(self);
        let changed = move || {
            let Some(hub) = weak.upgrade() else { return };
            let rt = hub.rt_handle.clone();
            rt.spawn(async move { hub.access_changed() });
        };
        access.add_observer(changed.clone());
        app_ssh::claim(changed);
    }

    /// Keep what Passwords answered when this host asked for the keys:
    /// their items' names, or why it was offered none.
    pub(super) fn keys_answered(&self, key: &str, instance: u64, asked_by: Option<&ControlClient>, answer: Result<Vec<String>, String>) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(host) = st.hosts.get_mut(key) else { return };
            if host.host_instance_id != instance || !host.control.as_ref().is_some_and(|now| asked_by.is_some_and(|asked| asked.same_connection(now))) {
                return;
            }
            if host.agent_keys.as_ref() == Some(&answer) {
                return;
            }
            match &answer {
                Ok(names) => tracing::info!("Rex: {key} was offered {} SSH keys", names.len()),
                Err(why) => tracing::warn!("Rex: {key} was offered no SSH keys: {why}"),
            }
            host.agent_keys = Some(answer);
        }
        (self.notify)(HubNotice::StateChanged);
    }

    fn access_changed(self: &Arc<Self>) {
        let stale = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let ids: Vec<_> = st.hosts.keys().cloned().collect();
            ids.into_iter()
                .filter_map(|key| {
                    let changed = st.reconcile_forwarding(&key);
                    let h = &st.hosts[&key];
                    // Becoming the shipped app, or no longer being it,
                    // changes hosts that have no grant of their own.
                    let given = self.agent_watchers.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&key);
                    let wanted = !h.is_local && h.control.is_some() && st.may_forward(&key);
                    (changed || given != wanted).then(|| (key, h.host_instance_id, h.control.clone(), h.endpoint.clone()))
                })
                .collect::<Vec<_>>()
        };
        for (key, instance, ctrl, ep) in stale {
            if let Some(ctrl) = ctrl {
                self.give_the_agent_for(&key, ep.as_ref(), Some((instance, &ctrl)));
            } else {
                self.cancel_agent_watcher(&key, Some(instance), ep.as_ref());
            }
        }
        (self.notify)(HubNotice::StateChanged);
    }

    fn change_forwarding(self: &Arc<Self>, selection: &Selection, stop: Option<Permit>) -> Result<(), String> {
        let key = &selection.host;
        let owner = Some((selection.instance, &selection.control));
        if matches!(selection.state, State::Allowed | State::Stopped) {
            self.give_the_agent_for(key, None, owner);
            return Ok(());
        }
        let id = selection.token.ok_or_else(changed)?;
        if let Some(permit) = stop {
            app_ssh::cancel(id);
            self.give_the_agent_for(key, None, owner);
            let result = if permit.remembered() { permit.revoke() } else { Ok(()) };
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(h) = st.hosts.get_mut(key).filter(|h| h.forwarding.as_ref().is_some_and(|grant| grant.selection == *selection)) {
                h.forwarding = None;
            }
            return result;
        }
        let answer = app_ssh::authorize(key, &selection.peer, id, || self.state.lock().unwrap_or_else(|e| e.into_inner()).current(selection));
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.current(selection) {
                // The control can disappear between the worker's last
                // ownership check and delivery of a newly saved receipt.
                drop(st);
                if let Ok(permit) = answer {
                    let _ = permit.revoke();
                }
                return Err(changed());
            }
            let slot = &mut st.hosts.get_mut(key).ok_or_else(changed)?.forwarding;
            match answer {
                Ok(permit) if permit.current() => {
                    let grant = slot.as_mut().ok_or_else(changed)?;
                    grant.selection.state = if permit.remembered() { State::Remembered } else { State::Once };
                    grant.permit = Some(permit);
                }
                failed => {
                    *slot = None;
                    return Err(failed.err().unwrap_or_else(changed));
                }
            }
        }
        self.give_the_agent_for(key, None, owner);
        Ok(())
    }

    /// The pool verifies its pinned peer and relay generation on both sides
    /// of a blocking request. Also check that the same Rex host still owns it.
    pub(super) fn scoped_relay(self: &Arc<Self>, key: &str, generation: u64, instance: u64, control: ControlClient, permit: Permit) -> olo_rex_client::ssh::AgentRelay {
        let origin = olo_keychain::SshOrigin { host: key.to_owned(), address: permit.account(), terminal: None, key: None };
        let weak = Arc::downgrade(self);
        Arc::new(move |message| {
            let inner = weak.upgrade()?;
            let current = || inner.agent_still_wanted(&origin.host, generation, instance, Some(&control)) && permit.current();
            olo_keychain::agent::answer(message, Some(&origin), &|request| {
                if !current() {
                    return None;
                }
                let reply = permit.relay(&request)?;
                if !current() {
                    return None;
                }
                if let olo_keychain::Response::SshKeys { keys } = &reply {
                    inner.keys_answered(&origin.host, instance, Some(&control), Ok(keys.iter().map(|k| k.comment.clone()).collect()));
                }
                Some(reply)
            })
        })
    }
}

#[cfg(test)]
mod tests;
