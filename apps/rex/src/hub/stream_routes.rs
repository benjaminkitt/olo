//! The workspace's control connection owns the session. Only the data
//! stream can go directly to a different, verified block host.
use super::{BlockKey, ControlClient, HostRuntime, HubState, RexEndpoint, RexHubInner};
use olo_rex_client::{BlockInfo, ClientIdentity, HostRecord};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Weak},
    time::Duration,
};

const DIRECT: u32 = 56;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Session,
    Relay,
    Connected,
    Listed,
}

impl Kind {
    fn name(self) -> &'static str {
        olo_kit::words::tr(match self {
            Self::Session => "Session server",
            Self::Relay => "Session relay",
            Self::Connected => "Connected host",
            Self::Listed => "Listed host",
        })
    }
}

type Checking = tokio::sync::OnceCell<Option<RexEndpoint>>;

#[derive(Default)]
pub(super) struct Routes {
    live: BTreeMap<(String, String), (u64, Kind)>,
    pending: HashMap<(String, Vec<String>), Weak<Checking>>,
}

impl Routes {
    // A newly visible tab can start several panes on the same host.
    // Share only a check still in progress, never another account's.
    fn checking(&mut self, id: &str, addresses: &[String]) -> Arc<Checking> {
        self.pending.retain(|_, weak| weak.strong_count() > 0);
        let slot = self.pending.entry((id.to_owned(), addresses.to_vec())).or_default();
        if let Some(active) = slot.upgrade() {
            return active;
        }
        let active = Arc::new(Checking::new());
        *slot = Arc::downgrade(&active);
        active
    }
}

pub(super) struct Selection {
    pub endpoint: RexEndpoint,
    pub direct_host: Option<String>,
    kind: Kind,
}

impl Selection {
    fn session(endpoint: &RexEndpoint, remote: bool) -> Self {
        Self { endpoint: endpoint.clone(), direct_host: None, kind: if remote { Kind::Relay } else { Kind::Session } }
    }
}

impl HostRuntime {
    /// Never put a server-supplied ID, address or pane title on the clipboard.
    pub(crate) fn describe_streams(&self, text: &mut String, detail: bool) {
        let routes = &self.stream_routes.live;
        let shown = routes.len().min(if detail { 64 } else { 6 });
        for (n, (_, kind)) in routes.values().take(shown).enumerate() {
            text.push('\n');
            text.push_str(&olo_kit::tr!("Pane {} · {}", n + 1, kind.name()));
        }
        if routes.len() > shown {
            text.push('\n');
            text.push_str(&olo_kit::tr!("{} more streams", routes.len() - shown));
        }
    }
}

enum Candidate {
    Session,
    Relay,
    Connected(String, RexEndpoint),
    Listed(String, Vec<String>),
}

fn eligible(record: &HostRecord, block: &BlockInfo) -> bool {
    !block.host_id.is_empty() && block.host.as_ref().is_some_and(|id| !id.is_empty() && record.id.as_ref() == Some(id)) && record.host_id.as_ref().is_none_or(|id| id == &block.host_id)
}

fn choose(state: &HubState, key: &BlockKey, control: &ControlClient) -> Candidate {
    let Some(source) = state.hosts.get(&key.host_key) else { return Candidate::Session };
    if !source.control.as_ref().is_some_and(|live| live.same_connection(control)) {
        return Candidate::Session;
    }
    let Some((_, _, block)) = source.sessions.get(&key.session_id).and_then(|s| s.find_block(&key.block_id)) else { return Candidate::Session };
    if block.host_id.is_empty() {
        return Candidate::Session;
    }
    if block.host.is_none() {
        // Older views can describe file locality without a host record.
        return if source.server_status.as_ref().and_then(|s| s.host_id.as_ref()).is_some_and(|id| id != &block.host_id) { Candidate::Relay } else { Candidate::Session };
    }
    if control.api_revision() < DIRECT {
        return Candidate::Relay;
    }
    for other in state.hosts.values() {
        if other.key != key.host_key
            && other.api_revision() >= DIRECT
            && other.server_status.as_ref().and_then(|s| s.host_id.as_ref()) == Some(&block.host_id)
            && let Some(endpoint) = other.endpoint.clone()
        {
            let endpoint = if other.is_local {
                let Some(socket) = other.server_socket.clone() else { continue };
                RexEndpoint::Unix(socket)
            } else {
                endpoint
            };
            return Candidate::Connected(block.host_id.clone(), endpoint);
        }
    }
    let Some(record) = source.synced_hosts.iter().find(|r| eligible(r, block)) else { return Candidate::Relay };
    // A remote session may suggest a host. It must not send this client to
    // an arbitrary address. Use our own saved directory to authorize it.
    let local = source.is_local && source.server_socket.is_some();
    let mut addresses = Vec::new();
    for address in &record.endpoints {
        let Ok(normal) = super::routes::canonical(address) else { continue };
        let saved = !local
            && state.settings.saved_hosts.iter().any(|h| {
                let selected = state.settings.route_choices.get(&h.id).filter(|p| p.original == h.endpoint).and_then(|p| p.endpoints.first()).unwrap_or(&h.endpoint);
                super::routes::canonical(selected).is_ok_and(|own| own == normal)
            });
        if (local || saved) && !addresses.contains(&normal) {
            addresses.push(normal);
        }
    }
    if addresses.is_empty() { Candidate::Relay } else { Candidate::Listed(block.host_id.clone(), addresses) }
}

struct Probe(ControlClient);
impl Drop for Probe {
    fn drop(&mut self) {
        self.0.close();
    }
}

async fn verify(endpoint: &RexEndpoint, expected: &str) -> Result<bool, olo_rex_client::RexError> {
    let (stream, header) = endpoint.connect_control_stream().await?;
    let (ctrl, _events) = ControlClient::connect_as(stream, &header, ClientIdentity::olo_rex(None), None, endpoint.account()).await?;
    let probe = Probe(ctrl);
    Ok(probe.0.api_revision() >= DIRECT && probe.0.server_status().await?.payload.host_id.as_deref() == Some(expected))
}

impl RexHubInner {
    pub(super) async fn pane_route(&self, key: &BlockKey, ctrl: &ControlClient, source: &RexEndpoint) -> Selection {
        if crate::alternate::profile().is_none() {
            return Selection::session(source, false);
        }
        let picked = choose(&self.state.lock().unwrap_or_else(|e| e.into_inner()), key, ctrl);
        match picked {
            Candidate::Session => return Selection::session(source, false),
            Candidate::Relay => {}
            Candidate::Connected(id, endpoint) => {
                return Selection { endpoint, direct_host: Some(id), kind: Kind::Connected };
            }
            Candidate::Listed(id, addresses) => {
                let checking = {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(host) = state.hosts.get_mut(&key.host_key).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))) else {
                        return Selection::session(source, true);
                    };
                    host.stream_routes.checking(&id, &addresses)
                };
                // Don't start an interactive login from a background pane.
                // Wait for each attempt to finish before trying another address.
                let direct = checking
                    .get_or_init(|| async {
                        for raw in &addresses {
                            let Ok(mut endpoint) = self.route(raw) else { continue };
                            if let RexEndpoint::Ssh { askpass, .. } = &mut endpoint {
                                if !crate::ui::sign_in::available() {
                                    break;
                                }
                                *askpass = None;
                            }
                            match tokio::time::timeout(Duration::from_secs(5), verify(&endpoint, &id)).await {
                                Ok(Ok(true)) => return Some(endpoint),
                                Ok(Ok(false)) => break,
                                Ok(Err(err)) if super::routes::needs_attention(&err) => break,
                                _ => {}
                            }
                        }
                        None
                    })
                    .await;
                if let Some(endpoint) = direct {
                    let current = choose(&self.state.lock().unwrap_or_else(|e| e.into_inner()), key, ctrl);
                    if matches!(current, Candidate::Listed(ref peer, ref urls) if peer == &id && urls == &addresses) {
                        return Selection { endpoint: endpoint.clone(), direct_host: Some(id), kind: Kind::Listed };
                    }
                }
            }
        }
        Selection::session(source, true)
    }

    pub(super) fn note_route(&self, key: &BlockKey, ctrl: &ControlClient, task: u64, route: Option<&Selection>) {
        if crate::alternate::profile().is_none() {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = state.hosts.get_mut(&key.host_key).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl))) else { return };
        let routes = &mut host.stream_routes.live;
        let id = (key.session_id.clone(), key.block_id.clone());
        if routes.get(&id).is_some_and(|(later, _)| *later > task) {
            return;
        }
        if let Some(route) = route {
            routes.insert(id, (task, route.kind));
        } else {
            routes.remove(&id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_streams_require_the_listed_id_and_the_running_host() {
        let mut record = HostRecord { id: Some("host:one".into()), label: "server".into(), ..Default::default() };
        let mut block = BlockInfo { host: Some("host:one".into()), host_id: "machine".into(), ..Default::default() };
        assert!(eligible(&record, &block));
        record.host_id = Some("different".into());
        assert!(!eligible(&record, &block));
        record.host_id = Some("machine".into());
        block.host = Some("host:other".into());
        assert!(!eligible(&record, &block));
        block.host_id.clear();
        assert!(!eligible(&record, &block));
    }

    #[test]
    fn panes_on_one_host_share_only_the_current_account_check() {
        let mut routes = Routes::default();
        let alice = [String::from("ssh://alice@one"), String::from("ssh://alice@two")];
        let first = routes.checking("id", &alice);
        let second = routes.checking("id", &alice);
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &routes.checking("id", &[String::from("ssh://bo@one")])));
        let old = Arc::downgrade(&first);
        drop((first, second));
        assert!(old.upgrade().is_none());
        assert!(!Weak::ptr_eq(&old, &Arc::downgrade(&routes.checking("id", &alice))));
    }

    #[test]
    fn hosted_pane_chooses_the_verified_connection_then_the_saved_address() {
        use super::super::RexHub;
        use olo_rex_client::{LayerView, ServerStatus, SessionView, WindowView};
        let hub = RexHub::test_offline(|_| {});
        let (source, _requests) = hub.rt.block_on(hub.test_requests_at(Some(56)));
        let (before, _old_requests) = hub.rt.block_on(hub.test_requests_at(Some(55)));
        let (peer, _peer_requests) = hub.rt.block_on(hub.test_requests_at(Some(56)));
        let key = BlockKey { host_key: "source".into(), session_id: "session".into(), block_id: "pane".into() };
        let block = BlockInfo { block_id: key.block_id.clone(), host_id: "running".into(), host: Some("host:record".into()), ..Default::default() };
        let layer = LayerView { blocks: vec![block], ..Default::default() };
        let window = WindowView { layers: vec![layer], ..Default::default() };
        let view = SessionView { session_id: key.session_id.clone(), windows: vec![window], ..Default::default() };
        let mut parent = HostRuntime::test_connected("source", [(key.session_id.clone(), view)].into());
        parent.control = Some(before.clone());
        let endpoint = "https://alice@host.example";
        parent.synced_hosts = vec![HostRecord { id: Some("host:record".into()), endpoints: vec!["ssh://unknown".into(), endpoint.into(), format!("{endpoint}:443/")], ..Default::default() }];
        let mut target = HostRuntime::test_connected("peer", Default::default());
        target.control = Some(peer);
        target.endpoint = Some(RexEndpoint::parse_login(endpoint, Default::default(), None).unwrap());
        target.server_status = Some(ServerStatus { host_id: Some("running".into()), ..Default::default() });
        let mut state = hub.state.lock().unwrap();
        state.hosts.insert("source".into(), parent);
        state.hosts.insert("peer".into(), target);
        assert!(matches!(choose(&state, &key, &before), Candidate::Relay));
        state.hosts.get_mut("source").unwrap().control = Some(source.clone());
        assert!(matches!(choose(&state, &key, &source), Candidate::Connected(_, _)));
        state.hosts.remove("peer");
        // A remote host list alone must not direct us to a private address.
        assert!(matches!(choose(&state, &key, &source), Candidate::Relay));
        state.settings.saved_hosts.push(crate::settings::SavedHost {
            id: "local-record".into(),
            label: "Desk".into(),
            endpoint: endpoint.into(),
            icon: None,
            auto_connect: false,
            ssh_agent_socket: None,
        });
        let Candidate::Listed(id, urls) = choose(&state, &key, &source) else { panic!("missing saved route") };
        assert_eq!(id, "running");
        assert_eq!(urls, vec![endpoint.to_owned()]);
    }

    #[test]
    fn route_diagnostics_do_not_copy_any_network_or_pane_identifiers() {
        let mut host = HostRuntime::test_connected("secret.example", Default::default());
        for i in 0..12 {
            host.stream_routes.live.insert(("private".into(), format!("private{i}")), (1, Kind::Listed));
        }
        let mut text = String::new();
        host.describe_streams(&mut text, false);
        assert!(!text.contains("private") && !text.contains("secret"));
        assert_eq!(text.lines().count(), 8);
        assert!(text.contains(Kind::Listed.name()));
    }
}
