//! OTalk's login account applies to control, data and reconnects. Only a
//! locally selected address can change how we reach a saved host.

use super::{ConnectionAttempt, HostConnState, HubNotice, HubState, RexEndpoint, RexHub, RexHubInner};
use olo_rex_client::{RexError, ServerStatus, ssh::AgentIssue, transport::RelayRoute};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct HostRoutes {
    pub original: String,
    pub host_id: String,
    pub endpoints: Vec<String>,
}

fn invalid(why: &str) -> RexError {
    RexError::InvalidEndpoint(why.to_owned())
}

pub(crate) fn agent(native: Option<PathBuf>) -> Option<PathBuf> {
    selected_agent(native).0
}

// Keep the provider's label with the path used by this attempt, even
// if the user changes Preferences while signing in.
pub(crate) fn selected_agent(native: Option<PathBuf>) -> (Option<PathBuf>, Option<&'static str>) {
    if crate::alternate::profile().is_none() {
        return (native, None);
    }
    configured_agent(&crate::settings::otalk::current())
}

fn configured_agent(model: &crate::settings::otalk::SettingsModel) -> (Option<PathBuf>, Option<&'static str>) {
    match model.ssh_agent() {
        ("system", _) => (None, None),
        (token, path) => {
            let socket = path.expect("a validated SSH agent always has a socket");
            (Some(socket.to_owned()), crate::settings::otalk::agents::label(token))
        }
    }
}

pub(crate) fn validate(address: &str) -> Result<(), RexError> {
    account(address).map(|_| ())
}

fn relay(address: &str) -> Result<Option<(RelayRoute, Option<String>)>, RexError> {
    RexEndpoint::saved_relay(address)
}

pub(super) fn canonical(address: &str) -> Result<String, RexError> {
    if let Some((route, _)) = relay(address)? {
        let raw = address.trim();
        return Ok(if matches!(route, RelayRoute::Plugin { .. }) && !raw.starts_with("net+") { format!("net+{raw}") } else { raw.to_owned() });
    }
    let ep = RexEndpoint::parse_login(address, Default::default(), None)?;
    if matches!(ep, RexEndpoint::Local { .. } | RexEndpoint::Unix(_)) {
        return Err(invalid("Choose a network address for a saved host."));
    }
    Ok(ep.display())
}

fn account(address: &str) -> Result<Option<String>, RexError> {
    RexEndpoint::saved_account(address)
}

fn alternatives(state: &HubState, key: &str) -> Vec<String> {
    let Some(saved) = state.settings.saved_hosts.iter().find(|h| h.id == key) else { return vec![] };
    let Ok(owner) = account(&saved.endpoint) else { return vec![] };
    let mut ordered = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut consider = |url: &str| {
        if let Ok(address) = canonical(url)
            && account(url).is_ok_and(|a| a == owner)
            && seen.insert(address)
        {
            ordered.push(url.to_owned());
        }
    };
    if let Some(choice) = state.settings.route_choices.get(key).filter(|choice| choice.original == saved.endpoint) {
        for url in &choice.endpoints {
            consider(url);
        }
    }
    consider(&saved.endpoint);
    if let Some(local) = state.hosts.get("local").filter(|host| host.is_local && host.control.is_some())
        && let Some(record) = local.synced_hosts.iter().find(|record| record.id.as_deref() == Some(key))
    {
        for url in &record.endpoints {
            consider(url);
        }
    }
    ordered
}

/// The saved address can differ from the one serving the current session.
/// Keep both the verified identity and the previous choice until confirmation.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct SavedRoute {
    original: String,
    host_id: Option<String>,
    previous: Option<(String, String)>,
    generation: u64,
}

impl SavedRoute {
    pub(super) fn capture(state: &HubState, key: &str) -> Option<Self> {
        let host = state.hosts.get(key).filter(|h| !h.is_local)?;
        let mut matches = state.settings.saved_hosts.iter().filter(|h| h.id == key);
        let saved = matches.next()?;
        if matches.next().is_some() || saved.label != host.label {
            return None;
        }
        let previous = preferred(state, key);
        let host_id = if host.control.is_some() { host.server_status.as_ref().and_then(|status| status.host_id.clone()) } else { previous.as_ref().map(|(_, id)| id.clone()) };
        Some(Self { original: saved.endpoint.clone(), host_id, previous, generation: host.control_generation() })
    }
}

impl super::HostRuntime {
    /// A manual retry is queued before its first Connecting notice.
    pub(crate) fn awaiting_connection(&self) -> bool {
        self.retry.is_some()
    }
}

impl RexHub {
    /// Check the same endpoint, agent and relay policy as a new connection
    /// without opening a transport or asking for credentials.
    pub(crate) fn validate_connection(&self, address: &str) -> Result<(), String> {
        self.inner.route(address).map(|_| ()).map_err(|e| e.to_string())
    }

    /// The login URL stays in the local server’s volatile plugin status.
    /// A failed remote dial cannot supply a browser destination.
    pub(crate) fn plugin_sign_in(&self, key: &str) -> Option<(String, String)> {
        crate::alternate::profile()?;
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let host = state.hosts.get(key)?;
        let (RelayRoute::Plugin { address }, _) = relay(&host.endpoint_raw).ok()?? else { return None };
        let (scheme, _) = address.split_once("://")?;
        let local = state.hosts.get("local").filter(|h| h.is_local && h.control.is_some() && h.server_socket.is_some())?;
        let plugin = local.server_status.as_ref()?.network_plugins.iter().find(|p| p.network == scheme)?;
        let message = plugin.auth_url.as_ref().or(plugin.error.as_ref())?;
        if !message.contains("https://") || message.len() > 16 * 1024 {
            return None;
        }
        Some((host.label.clone(), message.clone()))
    }

    /// Preferred route first. A hosts.list result may propose an address
    /// for the same record, but cannot select it or inherit its grants.
    pub(crate) fn host_routes(&self, key: &str) -> Vec<String> {
        if crate::alternate::profile().is_none() {
            return vec![];
        }
        alternatives(&self.state.lock().unwrap_or_else(|e| e.into_inner()), key)
    }

    /// Called after the user confirms the displayed address. An open
    /// connection keeps its own route until the user reconnects it.
    pub(crate) fn prefer_route(&self, pin: &super::listeners::Pin, locator: &str) -> Result<(), String> {
        let key = pin.key.as_str();
        if crate::alternate::profile().is_none() || key == "local" {
            return Err("Choose a saved OTalk host.".into());
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let saved = pin.route.as_ref().ok_or("This host is no longer saved.")?;
        if !state.hosts.get(key).is_some_and(|host| pin.same_host(host)) || SavedRoute::capture(&state, key).as_ref() != Some(saved) {
            return Err("The host or its connection changed. Choose the host again.".into());
        }
        if account(locator).map_err(|e| e.to_string())? != account(&saved.original).map_err(|e| e.to_string())? {
            return Err("Save a different account as a separate host.".into());
        }
        let host_id = saved.host_id.clone().filter(|id| !id.is_empty()).ok_or("Connect to this host first to verify its identity.")?;
        let mut endpoints = alternatives(&state, key);
        let normalized = canonical(locator).map_err(|e| e.to_string())?;
        endpoints.retain(|url| !canonical(url).is_ok_and(|u| u == normalized));
        endpoints.insert(0, locator.to_owned());
        let choice = HostRoutes { original: saved.original.clone(), host_id, endpoints };
        state.settings.route_choices.insert(key.to_owned(), choice);
        state.settings.save();
        drop(state);
        (self.notify)(HubNotice::StateChanged);
        Ok(())
    }
}

pub(crate) fn preferred(state: &HubState, key: &str) -> Option<(String, String)> {
    crate::alternate::profile()?;
    let saved = state.settings.saved_hosts.iter().find(|host| host.id == key)?;
    let choice = state.settings.route_choices.get(key)?;
    let endpoint = choice.endpoints.first()?;
    if choice.original != saved.endpoint || choice.host_id.is_empty() || account(endpoint).ok()? != account(&saved.endpoint).ok()? {
        return None;
    }
    Some((endpoint.clone(), choice.host_id.clone()))
}

/// Two addresses can belong to the same running server. Keep the
/// records and their permissions separate even when both IDs agree.
pub(crate) fn duplicate<'a>(state: &'a HubState, key: &str) -> Option<&'a super::HostRuntime> {
    let host = state.hosts.get(key)?;
    let status = host.server_status.as_ref()?;
    if status.instance_id.is_empty() || status.host_id.as_deref().is_none_or(str::is_empty) {
        return None;
    }
    state
        .host_order
        .iter()
        .filter(|candidate| candidate.as_str() != key)
        .filter_map(|k| state.hosts.get(k))
        .find(|candidate| candidate.control.is_some() && candidate.server_status.as_ref().is_some_and(|other| other.host_id == status.host_id && other.instance_id == status.instance_id))
}

fn authorized(route: &RelayRoute, status: &ServerStatus, outbound: bool) -> Result<(), RexError> {
    if let Some(policy) = &status.device_policy {
        let rule = match route {
            RelayRoute::Tailnet { .. } => &policy.tailscale,
            RelayRoute::Pairing { .. } => &policy.pairing,
            RelayRoute::Plugin { .. } => &policy.network_plugins,
        };
        if let Some(rule) = [policy.remote_access.as_ref(), rule.as_ref()].into_iter().flatten().find(|rule| !rule.allowed) {
            return Err(invalid(rule.reason.as_deref().unwrap_or("Device policy prohibits this route.")));
        }
    }
    match route {
        RelayRoute::Tailnet { .. } if !outbound => Err(invalid("Enable outbound Tailscale connections on the local server first.")),
        RelayRoute::Plugin { address }
            if !status
                .network_plugins
                .iter()
                .any(|p| address.split_once("://").is_some_and(|(scheme, _)| scheme == p.network) && !matches!(p.state.as_str(), "off" | "disabled" | "failed" | "unavailable")) =>
        {
            Err(invalid("This network plugin isn’t registered on the local server."))
        }
        // The pairing service admits paired server IDs. Its list of clients
        // allowed into this device is a separate, inbound list.
        _ => Ok(()),
    }
}

impl RexHubInner {
    pub(super) fn route(&self, raw: &str) -> Result<RexEndpoint, RexError> {
        self.route_with_agent(raw, agent(None))
    }

    pub(super) fn route_with_agent(&self, raw: &str, socket: Option<PathBuf>) -> Result<RexEndpoint, RexError> {
        if crate::alternate::profile().is_none() {
            return RexEndpoint::parse(raw, self.ssh_pool.clone(), self.askpass());
        }
        if let Some((route, account)) = relay(raw)? {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let local = state.hosts.get("local").filter(|h| h.is_local).ok_or_else(|| invalid("Connect to the local Rex server first."))?;
            let waiting = || RexError::ServerUnavailable("Waiting for the local Rex server.".to_owned());
            let control = local.control.as_ref().ok_or_else(waiting)?;
            let socket = local.server_socket.clone().ok_or_else(|| invalid("The local route requires a Unix socket."))?;
            let status = local.server_status.as_ref().ok_or_else(|| invalid("The local server didn’t report its network settings."))?;
            authorized(&route, status, local.tailscale.as_ref().and_then(|t| t.outbound) == Some(true))?;
            return RexEndpoint::via(socket, control.api_revision(), route, account);
        }
        let mut endpoint = RexEndpoint::parse_login(raw, self.ssh_pool.clone(), self.askpass())?;
        if let RexEndpoint::Ssh { target, .. } = &mut endpoint {
            target.agent_socket = socket;
        }
        Ok(endpoint)
    }

    pub(super) fn wake_relays(&self) {
        if crate::alternate::profile().is_none() {
            return;
        }
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for host in state.hosts.values() {
            if matches!(host.conn_state, HostConnState::Reconnecting { .. })
                && let Some(retry) = &host.retry
                && relay(&host.endpoint_raw).is_ok_and(|r| r.is_some())
            {
                retry.notify_one();
            }
        }
    }
}

impl ConnectionAttempt {
    pub(super) async fn until_retired<T>(&self, hub: &RexHubInner, key: &str, work: impl Future<Output = Result<T, RexError>>) -> Result<T, RexError> {
        if self.screen.is_none() {
            return work.await;
        }
        tokio::pin!(work);
        loop {
            // Disconnect and replacing a saved address both wake this
            // attempt. Drop its private windows without disturbing another
            // connection that may already be using the same host name.
            if !self.current(&hub.state.lock().unwrap_or_else(|e| e.into_inner()), key) {
                return Err(RexError::Closed("The host connection changed.".into()));
            }
            tokio::select! {
                biased;
                _ = self.retry.notified() => continue,
                result = &mut work => return result,
            }
        }
    }
}

pub(super) async fn reach(endpoint: &RexEndpoint, agent_issue: &mut Option<AgentIssue>) -> Result<(), RexError> {
    if let RexEndpoint::Ssh { target, pool, askpass } = endpoint
        && target.agent_socket.is_some()
        && crate::alternate::profile().is_some()
    {
        return pool.reach_with_agent_issue(target, askpass.clone()).await.map_err(|(error, issue)| {
            *agent_issue = issue;
            error
        });
    }
    endpoint.reach().await
}

// Check the path used by this attempt only after SSH has tried its
// other sign-in methods. Never reconnect to the agent for a diagnostic.
pub(super) async fn login_error(endpoint: &RexEndpoint, error: &RexError, agent: Option<AgentIssue>, provider: Option<&'static str>) -> String {
    use std::os::unix::fs::FileTypeExt;

    let message = error.to_string();
    let (RexEndpoint::Ssh { target, .. }, RexError::SshRefused(_)) = (endpoint, error) else { return message };
    let Some(path) = &target.agent_socket else { return message };
    if let Some(name) = provider {
        let note = match agent {
            Some(AgentIssue::Empty) => olo_kit::tr!("{} has no keys. Add a key or unlock the agent.", name),
            Some(AgentIssue::Unavailable) => olo_kit::tr!("{} didn’t respond. Start the agent or check its socket in Preferences.", name),
            None => return message,
        };
        return format!("{message}. {note}");
    }
    let note = match agent {
        Some(AgentIssue::Empty) => olo_kit::words::tr("The custom SSH agent has no keys. Add a key or unlock the agent."),
        None => return message,
        Some(AgentIssue::Unavailable) => match tokio::time::timeout(std::time::Duration::from_secs(1), tokio::fs::metadata(path)).await {
            Ok(Ok(meta)) if meta.file_type().is_socket() => olo_kit::words::tr("The custom SSH agent didn’t respond. Start it or choose another socket in Preferences."),
            Ok(Ok(_)) => olo_kit::words::tr("The custom SSH agent path doesn’t point to a socket."),
            _ => olo_kit::words::tr("The custom SSH agent socket is unavailable. Check the path in Preferences."),
        },
    };
    format!("{message}. {note}")
}

pub(super) fn needs_attention(error: &RexError) -> bool {
    match error {
        RexError::InvalidEndpoint(_)
        | RexError::SshRefused(_)
        | RexError::SshHostUnknown(_)
        | RexError::SshAgentIdentityChanged(_)
        | RexError::SshHostChanged { .. }
        | RexError::SshHostRevoked { .. }
        | RexError::Tls(_) => true,
        RexError::Ssh(why) => why == "SSH authentication canceled",
        RexError::Api(api) => matches!(api.status, 401 | 403),
        _ => false,
    }
}

#[cfg(test)]
mod tests;
