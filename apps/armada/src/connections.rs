//! A host keeps its subscription while another host is in front.
//! Only the selected host owns a view, terminal input and keyboard focus.
use super::*;
use host_dialog::HostState;
use std::time::{Duration, Instant};

const MAX_DIALS: usize = 4;

#[derive(Default)]
pub(super) struct Connections {
    hosts: HashMap<String, Host>,
    next: u64,
    dialing: usize,
    /// How many probes were started.
    #[cfg(test)]
    pub(super) probes: usize,
}

#[derive(Default)]
struct Notices {
    pending: std::sync::Mutex<Vec<olo_armada_proto::QueuedNotification>>,
    // Only the worker touches this lock. Keep the last unconfirmed IDs
    // across a lost receipt, without retaining another copy of the text.
    receiving: std::sync::Mutex<Vec<(u64, i64)>>,
}

impl Notices {
    fn receive(&self) -> Option<std::sync::MutexGuard<'_, Vec<(u64, i64)>>> {
        let worker = self.receiving.try_lock().ok()?;
        self.pending.lock().unwrap().is_empty().then_some(worker)
    }
}

struct Host {
    entry: HostEntry,
    /// Hello drains the host's queue before the first listing can fail.
    /// Keep its batch across retries for this host and user only.
    notices: Arc<Notices>,
    book: helm::Book,
    user: LocalUserConfig,
    generation: u64,
    sign_in: Arc<transport::SignIn>,
    project: Option<String>,
    replaces: Option<u64>,
    carried_account: screens_tab::CarriedAccount,
    attempts: u32,
    /// A saved host needs its pieces inspected when its next connection is accepted.
    retry_host_sync: bool,
    moved: bool,
    state: State,
}

enum State {
    Queued,
    Dialing,
    Live(Box<Live>),
    Waiting(Option<olo_kit::TimerId>, String),
    Failed(String),
    Disconnected,
}

struct Live {
    since: Instant,
    payload: ConnectedPayload,
    /// A probe of this connection is out, and whether the network changed again since it
    /// was sent: then one more follows it, however many changes came meanwhile.
    probing: bool,
    probe_again: bool,
    /// The network went away while the probe was out. Its failure says nothing of the host.
    probe_stale: bool,
    helm: Option<helm::Watch>,
    out: Option<transport::PresenceOut>,
    present: Option<u64>,
    ready: Option<olo_armada_proto::quick::Notice>,
    ports: Option<Box<ServerPush>>,
    dirty_trees: bool,
    /// The window left during a project read or before a failed read was retried.
    incomplete_project: bool,
    dirty_jobs: bool,
    dirty_slots: bool,
    unread: bool,
    projects: HashMap<String, FullSnapshot>,
    /// Once the row is gone it can no longer reject old updates. Keep its
    /// ID in this project until the project or this connection goes away.
    removed: HashMap<String, HashMap<String, Removal>>,
    loading: HashMap<String, HashMap<Part, Box<ServerPush>>>,
    terminals: HashMap<String, ProjectTerminals>,
    #[cfg(test)]
    watch_counts: (usize, usize),
    #[cfg(test)]
    completed_screen_rechecks: usize,
    pictures: Option<helm::stream::Lease>,
    recent: Vec<olo_armada_proto::helm_preview::Tile>,
    screens: screens_tab::Feed,
    screen_recheck: Option<ScreenRecheck>,
    pool: PoolPane,
    /// The accent colours asked of the host on this connection that it hasn't answered yet,
    /// by project. They stay while the window shows another host and go with the connection.
    recolouring: HashMap<String, Recolouring>,
}

/// A screen push overlapped the dial inventory. Keep checking until a newer list arrives.
struct ScreenRecheck {
    since: u64,
    asked: Option<u64>,
    timer: Option<olo_kit::TimerId>,
    failures: usize,
}

#[derive(Hash, PartialEq, Eq)]
enum Part {
    Agent(String),
    Board,
    Pins,
    Vault,
}

use olo_armada_proto::helm_preview::Tile;

struct Member {
    handle: String,
    parent: Option<String>,
    pty: Option<String>,
    live: bool,
}

struct ProjectTerminals {
    members: HashMap<String, Member>,
    keys: Vec<Tile>,
}

impl ProjectTerminals {
    fn matches(&self, a: &AgentView) -> bool {
        self.members.get(&a.agent_id).is_some_and(|m| m.handle == a.handle && m.parent == a.parent_handle && m.pty == a.pty_id && m.live == a.state.is_live())
    }

    fn new(agents: &[AgentView]) -> Self {
        // Pushes can arrive in a different order from a fresh listing.
        let tree = crate::sidebar_filter::TreeLinks::new(agents, |a| (&a.handle, a.parent_handle.as_ref()), |a, b| olo_kit_base::files::natural_cmp(&a.handle, &b.handle));
        let keys = tree.ordered().filter_map(|(i, _)| terminal(&agents[i])).collect();
        let mut members = HashMap::with_capacity(agents.len());
        for a in agents {
            members.insert(a.agent_id.clone(), Member { handle: a.handle.clone(), parent: a.parent_handle.clone(), pty: a.pty_id.clone(), live: a.state.is_live() });
        }
        Self { members, keys }
    }
}

impl Connections {
    /// A local installation can finish while the daemon is reconnecting.
    /// Its next accepted connection will ask for a fresh inventory.
    pub(super) fn refresh_after_local_setup(&mut self, id: &str) {
        if let Some(host) = self.hosts.get_mut(id)
            && host.entry.is_local()
            && matches!(host.state, State::Waiting(..) | State::Queued | State::Dialing | State::Failed(_))
        {
            host.retry_host_sync = true;
        }
    }

    #[cfg(test)]
    pub(super) fn watch_counts(&self, id: &str) -> (usize, usize) {
        let State::Live(live) = &self.hosts[id].state else { panic!("host disconnected") };
        live.watch_counts
    }

    #[cfg(test)]
    pub(super) fn completed_screen_rechecks(&self, id: &str) -> usize {
        let Some(Host { state: State::Live(live), .. }) = self.hosts.get(id) else { return 0 };
        live.completed_screen_rechecks
    }

    #[cfg(test)]
    pub(super) fn screen_recheck_pending(&self, id: &str) -> bool {
        matches!(self.hosts.get(id), Some(Host { state: State::Live(live), .. }) if live.screen_recheck.is_some())
    }

    #[cfg(test)]
    pub(super) fn parked_screen_revision(&self, id: &str) -> Option<u64> {
        let State::Live(live) = &self.hosts.get(id)?.state else { return None };
        live.payload.snapshot.screens_inventory_revision
    }

    #[cfg(test)]
    pub(super) fn hear_parked_account_for_test(&mut self, id: &str, event: olo_rex_link::screen_wire::FollowEvent, cx: &mut Cx<ArmadaApp>) {
        let State::Live(live) = &mut self.hosts.get_mut(id).unwrap().state else { panic!("host disconnected") };
        live.screens.heard(event, false, cx);
    }

    pub(super) fn screen_inventory_arrived(&mut self, id: &str, revision: u64, cx: &mut Cx<ArmadaApp>) {
        if let Some(Host { state: State::Live(live), .. }) = self.hosts.get_mut(id) {
            live.screen_inventory_arrived(revision, cx);
        }
    }

    pub(super) fn listing_changed(&mut self, id: &str, tree: &str, agents: &[AgentView]) -> bool {
        let Some(Host { state: State::Live(live), .. }) = self.hosts.get_mut(id) else { return false };
        if live.terminals.get(tree).is_some_and(|t| t.members.len() == agents.len() && agents.iter().all(|a| t.matches(a))) {
            return false;
        }
        live.terminals.remove(tree);
        true
    }

    pub(super) fn feeds(&mut self) -> impl Iterator<Item = &mut screens_tab::Feed> {
        self.hosts.values_mut().filter_map(|slot| match &mut slot.state {
            State::Live(live) => Some(&mut live.screens),
            _ => None,
        })
    }

    pub(super) fn parked_pool(&mut self, id: &str) -> Option<&mut PoolPane> {
        let State::Live(live) = &mut self.hosts.get_mut(id)?.state else { return None };
        Some(&mut live.pool)
    }

    pub(super) fn remember_project(&mut self, host: &str, conn: &ArmadaConn, tree: &str, left: &ProjectLeft) {
        let Some(slot) = self.hosts.get_mut(host) else { return };
        let State::Live(live) = &mut slot.state else { return };
        if !Arc::ptr_eq(conn.calls(), live.payload.conn.calls()) {
            return;
        }
        live.loading.remove(tree);
        live.projects.insert(tree.to_owned(), FullSnapshot {
            agents: left.agents.clone(), board: left.board.clone(), pins: left.pins.clone(), pin_bands: left.pin_bands.clone(),
            pins_failed: left.pins_by.is_none(), jobs: left.jobs.clone(), vault: left.vault.clone(), ..Default::default()
        });
    }

    pub(super) fn listing(&self, id: &str) -> Option<&FullSnapshot> {
        let State::Live(live) = &self.hosts.get(id)?.state else { return None };
        Some(&live.payload.snapshot)
    }

    pub(super) fn route(&self, id: &str) -> Option<Arc<ArmadaConn>> {
        let State::Live(live) = &self.hosts.get(id)?.state else { return None };
        Some(live.payload.conn.clone())
    }

    /// The accent colours asked of host `id` that it hasn't answered yet, by project, while
    /// the host is live on the connection whose calls `link` counts. None once that
    /// connection has gone, so a host connected again has none of the last connection's.
    pub(super) fn recolouring(&mut self, id: &str, link: &Arc<transport::Calls>) -> Option<&mut HashMap<String, Recolouring>> {
        let State::Live(live) = &mut self.hosts.get_mut(id)?.state else { return None };
        Arc::ptr_eq(live.payload.conn.calls(), link).then_some(&mut live.recolouring)
    }

    /// How many dials have begun.
    #[cfg(test)]
    pub(super) fn dials(&self) -> u64 {
        self.next
    }

    #[cfg(test)]
    pub(super) fn generation(&self, id: &str) -> Option<u64> {
        self.hosts.get(id).map(|h| h.generation)
    }

    /// Whether a probe of host `id`'s live connection is out.
    #[cfg(test)]
    pub(super) fn probing(&self, id: &str) -> bool {
        matches!(self.hosts.get(id), Some(Host { state: State::Live(live), .. }) if live.probing)
    }

    pub(super) fn unreachable(&self, id: &str) -> bool {
        self.hosts.get(id).is_some_and(|h| matches!(h.state, State::Disconnected | State::Waiting(..) | State::Failed(_)))
    }

    pub(super) fn paused(&self, id: &str) -> bool {
        self.hosts.get(id).is_some_and(|h| matches!(h.state, State::Disconnected))
    }

    pub(super) fn helm(&self, id: &str) -> Option<(&helm::Book, bool)> {
        let host = self.hosts.get(id)?;
        Some((&host.book, matches!(&host.state, State::Live(live) if live.helm.is_none())))
    }

    pub(super) fn preview(&self, id: &str) -> Option<(&HostEntry, &Arc<ArmadaConn>, &str, u64, u8)> {
        let host = self.hosts.get(id)?;
        let State::Live(live) = &host.state else { return None };
        let version = live.payload.status.helm_preview;
        (host.book.live && version > 0).then_some((&host.entry, &live.payload.conn, &host.book.epoch, host.generation, version))
    }

    // Only a new subscription or a change of host epoch affects pictures.
    pub(super) fn take_helm(&mut self, id: &str, generation: u64) -> Option<bool> {
        let host = self.hosts.get_mut(id).filter(|h| h.generation == generation)?;
        let State::Live(live) = &host.state else { return None };
        let watch = live.helm.as_ref()?;
        let was_live = host.book.live;
        let epoch = host.book.epoch.clone();
        watch.take(&mut host.book);
        Some(was_live != host.book.live || epoch != host.book.epoch)
    }

    pub(super) fn states(&self) -> HashMap<String, HostState> {
        self.hosts
            .iter()
            .map(|(id, host)| {
                let state = match &host.state {
                    State::Live(_) => HostState::Connected,
                    State::Queued | State::Dialing => HostState::Connecting,
                    State::Waiting(_, error) | State::Failed(error) => HostState::Unreachable(error.clone()),
                    State::Disconnected => HostState::Disconnected,
                };
                (id.clone(), state)
            })
            .collect()
    }
}

impl Host {
    fn matches(&self, h: &HostEntry, user: &LocalUserConfig) -> bool {
        self.entry.address == h.address && self.entry.socket_path == h.socket_path && self.entry.effective_ssh_auth() == h.effective_ssh_auth() && self.user == *user
    }

    fn stop(&mut self, cx: &mut Cx<ArmadaApp>) {
        self.book.clear_private();
        match std::mem::replace(&mut self.state, State::Disconnected) {
            State::Waiting(Some(timer), _) => cx.cancel(timer),
            State::Dialing => self.sign_in.cancel(),
            State::Live(mut live) => {
                live.payload.conn.calls().retire();
                self.replaces = live.present;
                live.cancel_screen_recheck(cx);
            }
            _ => {}
        }
    }
}

enum Removal {
    Pruned,
    Terminal { updated_at: i64, view_order: u64 },
}

impl Live {
    /// Check pushes in wire order, including those that arrived during the first listing.
    /// A handle can already belong to another agent by the time an update arrives.
    fn accepts(&mut self, push: &ServerPush) -> bool {
        match push {
            ServerPush::AgentRemoved { tree_id, agent_id, .. } => {
                self.removed.entry(tree_id.clone()).or_default().insert(agent_id.clone(), Removal::Pruned);
            }
            ServerPush::AgentUpdated(a) => {
                match self.removed.get(&a.tree_id).and_then(|ids| ids.get(&a.agent_id)) {
                    Some(Removal::Pruned) => return false,
                    Some(Removal::Terminal { updated_at, view_order }) => {
                        // Closing a shell removes its record. Only an ordered
                        // host can show a later save of that same terminal.
                        if !self.payload.status.ordered_views || a.updated_at < *updated_at || (a.updated_at == *updated_at && a.view_order <= *view_order) {
                            return false;
                        }
                    }
                    None => {}
                }
                if closed_terminal(a) {
                    let ended = Removal::Terminal { updated_at: a.updated_at, view_order: a.view_order };
                    self.removed.entry(a.tree_id.clone()).or_default().insert(a.agent_id.clone(), ended);
                }
            }
            ServerPush::TreesUpdated(trees) => self.removed.retain(|id, _| trees.iter().any(|tree| &tree.tree_id == id)),
            _ => {}
        }
        true
    }

    fn update_project(&mut self, push: &ServerPush) {
        let (tree, part) = match push {
            ServerPush::TreesUpdated(trees) => {
                let keep = |id: &String| trees.iter().any(|t| &t.tree_id == id);
                self.projects.retain(|id, _| keep(id));
                self.loading.retain(|id, _| keep(id));
                self.terminals.retain(|id, _| keep(id));
                return;
            }
            ServerPush::AgentUpdated(a) => (&a.tree_id, Part::Agent(a.agent_id.clone())),
            ServerPush::AgentRemoved { tree_id, agent_id, .. } => (tree_id, Part::Agent(agent_id.clone())),
            ServerPush::BoardUpdated { tree_id, .. } => (tree_id, Part::Board),
            ServerPush::PinsUpdated { tree_id, .. } => (tree_id, Part::Pins),
            ServerPush::VaultUpdated(v) => (&v.tree_id, Part::Vault),
            _ => return,
        };
        let ordered = self.payload.status.ordered_views;
        if let Some(snap) = self.projects.get_mut(tree) {
            Self::apply(snap, push, ordered);
        } else if let Some(pending) = self.loading.get_mut(tree) {
            if ordered && let ServerPush::AgentUpdated(a) = push
                && let Some(ServerPush::AgentUpdated(old)) = pending.get(&part).map(Box::as_ref)
                && a.older_than(old)
            {
                return;
            }
            pending.insert(part, Box::new(push.clone()));
        }
    }

    fn apply(snap: &mut FullSnapshot, push: &ServerPush, ordered: bool) {
        match push {
            ServerPush::AgentUpdated(a) if closed_terminal(a) => {
                snap.agents.retain(|old| old.agent_id != a.agent_id || (ordered && a.older_than(old)));
            }
            ServerPush::AgentUpdated(a) => {
                if let Some(old) = snap.agents.iter_mut().find(|old| old.agent_id == a.agent_id) {
                    if !ordered || !a.older_than(old) {
                        old.clone_from(a);
                    }
                } else {
                    snap.agents.push(a.clone());
                }
            }
            ServerPush::AgentRemoved { agent_id, .. } => snap.agents.retain(|a| &a.agent_id != agent_id),
            ServerPush::BoardUpdated { entries, .. } => snap.board.clone_from(entries),
            ServerPush::PinsUpdated { pins, bands, .. } => {
                snap.pins.clone_from(pins);
                snap.pin_bands.clone_from(bands);
                snap.pins_failed = false;
                snap.busy.pin_bands = false;
            }
            ServerPush::VaultUpdated(v) => snap.vault.clone_from(v),
            _ => {}
        }
    }

    fn remember(&mut self, push: &ServerPush) {
        match push {
            ServerPush::Ports { .. } => self.ports = Some(Box::new(push.clone())),
            ServerPush::Present { conn } => self.present = Some(*conn),
            ServerPush::Quick(notice @ olo_armada_proto::quick::Notice::Ready { .. }) => self.ready = Some(notice.clone()),
            _ => {}
        }
    }

    // Keep the latest listing, never a backlog of terminal bytes or events.
    // Activity reads its own unread counts when the project comes forward.
    fn background(&mut self, push: ServerPush, cx: &mut Cx<ArmadaApp>) {
        let snap = &mut self.payload.snapshot;
        let ours = |tree: &str| snap.active_tree.as_deref() == Some(tree);
        match push {
            ServerPush::AgentUpdated(ref view) if ours(&view.tree_id) && closed_terminal(view) => Self::apply(snap, &push, self.payload.status.ordered_views),
            ServerPush::AgentUpdated(view) if ours(&view.tree_id) => {
                if let Some(old) = snap.agents.iter_mut().find(|a| a.agent_id == view.agent_id) {
                    if !self.payload.status.ordered_views || !view.older_than(old) {
                        *old = view;
                    }
                } else {
                    snap.agents.push(view);
                }
            }
            ServerPush::AgentRemoved { tree_id, agent_id, .. } if ours(&tree_id) => snap.agents.retain(|a| a.agent_id != agent_id),
            ServerPush::TreesUpdated(trees) => {
                snap.trees = trees;
                self.dirty_trees = true;
            }
            ServerPush::BoardUpdated { tree_id, entries } if ours(&tree_id) => snap.board = entries,
            ServerPush::PinsUpdated { tree_id, pins, bands } if ours(&tree_id) => (snap.pins, snap.pin_bands, snap.pins_failed, snap.busy.pin_bands) = (pins, bands, false, false),
            ServerPush::VaultUpdated(vault) if ours(&vault.tree_id) => snap.vault = vault,
            ServerPush::PoolUpdated(pool) => snap.pool = pool,
            ServerPush::ProvidersUpdated(providers) => snap.providers = providers,
            ServerPush::ScreensUpdated(screens) => {
                let revision = screens_tab::next_account_revision();
                let completeness = ScreenCompleteness::complete_list(snap.screen_completeness.inventory_supported);
                self.apply_screen_inventory(ScreenListing { screens, completeness }, revision, cx);
            }
            ServerPush::ScreenInventoryUpdated(inventory) => {
                if snap.screen_completeness.already_seen(&inventory) {
                    return;
                }
                let revision = screens_tab::next_account_revision();
                let completeness = ScreenCompleteness::from(&inventory);
                self.apply_screen_inventory(ScreenListing { screens: inventory.screens, completeness }, revision, cx);
            }
            ServerPush::PresenceUpdated(people) => snap.presence = people,
            ServerPush::HostPiecesUpdated(hp) => {
                let current = snap.status.as_ref().unwrap_or(&self.payload.status);
                self.pool.daemon_told(current.host_pieces.as_ref(), &hp);
                let merged = crate::pushed::merge_host_pieces(current.host_pieces.as_ref(), hp, false);
                self.payload.status.host_pieces = Some(merged.clone());
                if let Some(status) = &mut snap.status {
                    status.host_pieces = Some(merged);
                }
            }
            ServerPush::ScrollbackChanged { lines } => {
                self.payload.status.scrollback_lines = Some(lines);
                if let Some(status) = &mut snap.status {
                    status.scrollback_lines = Some(lines);
                }
            }
            ServerPush::SlotsChanged => self.dirty_slots = true,
            ServerPush::RemindersChanged { .. } => {}
            ServerPush::ActivityRead { read, of } if read >= of => self.unread = true,
            ServerPush::Event(ev) => {
                use olo_armada_proto::EventKind;
                match ev.kind {
                    EventKind::SlotAcquired | EventKind::SlotReleased | EventKind::SlotSet => {
                        self.dirty_slots = true;
                    }
                    EventKind::JobStarted | EventKind::JobFinished => {
                        self.dirty_slots = true;
                        if ours(&ev.tree_id) {
                            self.dirty_jobs = true;
                        }
                    }
                    EventKind::JobAsking | EventKind::JobArchived if ours(&ev.tree_id) => {
                        self.dirty_jobs = true;
                    }
                    _ => {}
                }
                self.unread = true;
            }
            ServerPush::Notification(_) | ServerPush::PinNews { .. } | ServerPush::DeliveriesUpdated { .. } => {
                self.unread = true;
            }
            _ => {}
        }
    }

    fn apply_screen_inventory(&mut self, listed: ScreenListing, revision: u64, cx: &mut Cx<ArmadaApp>) {
        let snap = &mut self.payload.snapshot;
        if !listed.completeness.has_listing() || snap.screens_inventory_revision.is_some_and(|newer| revision < newer) {
            return;
        }
        self.screens.account_inventory(&listed.screens, &listed.completeness, revision);
        if listed.completeness.verified_account() {
            snap.screens_helper_revision = Some(revision);
        }
        snap.screens_inventory_revision = Some(revision);
        snap.screen_completeness = listed.completeness;
        snap.screens = listed.screens;
        self.screen_inventory_arrived(revision, cx);
    }

    fn screen_inventory_arrived(&mut self, revision: u64, cx: &mut Cx<ArmadaApp>) {
        if self.screen_recheck.as_ref().is_some_and(|pending| revision > pending.since) {
            self.cancel_screen_recheck(cx);
        }
    }

    fn cancel_screen_recheck(&mut self, cx: &mut Cx<ArmadaApp>) {
        if let Some(timer) = self.screen_recheck.take().and_then(|pending| pending.timer) {
            cx.cancel(timer);
        }
    }
}

fn dial(
    host: HostEntry,
    user: LocalUserConfig,
    sign_in: &transport::SignIn,
    active_tree: Option<String>,
    replaces: Option<u64>,
    helm_only: bool,
    notices: &Notices,
) -> Result<Box<ConnectedPayload>, String> {
    let deadline = Instant::now() + transport::CONNECT_WAIT;
    let conn = Arc::new(ArmadaConn::connect_until(&host, &user, sign_in, deadline)?);
    // A one-shot SSH probe negotiates the flags an older bridge needs
    // before opening the two persistent pipes. Never drain on that probe.
    let probe = conn.opens_remote_bridge().then(|| conn.status_until(sign_in, deadline)).transpose()?;
    if let Some(status) = &probe {
        conn.set_daemon_wire(status.wire);
    }
    let line = conn.open_navigation_until(deadline, sign_in)?;
    // Only a foreground dial with no outstanding batch should drain
    // notices. A retry can read the profile that Hello already created.
    let (status, profile) = if !helm_only
        && !sign_in.background.load(std::sync::atomic::Ordering::Acquire)
        && let Some(mut previous) = notices.receive()
    {
        let ResponseData::Hello { status, profile, mut queued_notifications, .. } = conn.hello(sign_in, deadline)? else { return Err("unexpected Hello response from olo-armadad".into()) };
        queued_notifications.truncate(200);
        if !queued_notifications.is_empty() {
            let ids: Vec<_> = queued_notifications.iter().map(|n| (n.id, n.ts)).collect();
            // Save the app's copy before acknowledging it. A failed
            // listing must still leave these notices for this person.
            queued_notifications.retain(|n| !previous.contains(&(n.id, n.ts)));
            *notices.pending.lock().unwrap() = queued_notifications;
            *previous = ids;
            line.received_notices(previous.iter().map(|&(id, _)| id).collect(), deadline)?;
            previous.clear();
        }
        (status, Some(profile))
    } else {
        (
            match probe {
                Some(status) => status,
                None => conn.status_until(sign_in, deadline)?,
            },
            None,
        )
    };
    conn.set_daemon_wire(status.wire);
    // Listen first so changes during the listing arrive on top of it.
    let hearing = conn.hear_until(status.presence_channel, replaces, transport::remaining(deadline)?, sign_in)?;
    // Read authoritative post-subscribe `DaemonStatus` inside the same pipelined batch
    // (zero extra RTT) so host piece/update or elevation changes between `Hello` and
    // subscription are never missed.
    let mut requests = Vec::from(host_requests());
    if status.vault_pending {
        requests.push(Request::VaultPending);
    }
    if profile.is_none() {
        requests.push(Request::ProfileGet { handle: conn.user().handle.clone() });
    }
    // Account events heard after this request can supersede its screen list.
    let revision = screens_tab::next_account_revision();
    let mut replies = line.batch_until(requests, deadline)?;
    let mut last = || {
        let reply = replies.pop().unwrap();
        if reply.ok { Ok(reply.data.unwrap_or(ResponseData::Ok)) } else { Err(reply.error.unwrap_or_else(|| olo_kit::en!("daemon error").into())) }
    };
    let profile = match profile {
        Some(profile) => profile,
        None => {
            let ResponseData::Profile(profile) = last()? else { return Err("expected user profile".into()) };
            profile
        }
    };
    let pending = if status.vault_pending {
        match last()? {
            ResponseData::VaultPending { now_ms, questions } if questions.len() <= 32 => Some(vault_signing::Initial {
                offset: olo_armada_proto::now_ms().saturating_sub(now_ms),
                questions,
            }),
            _ => return Err("expected pending signing requests".into()),
        }
    } else {
        None
    };
    let requested = active_tree.or(profile.active_tree.clone());
    let mut snapshot = snapshot_from_host(&conn, requested, None, deadline, Some(sign_in), replies)?;
    snapshot.screens_inventory_revision = Some(revision);
    snapshot.screens_helper_revision = snapshot.screen_completeness.verified_account().then_some(revision);
    let status = snapshot.status.clone().unwrap_or(status);
    let daemon_behind = crate::host_setup::daemon_is_behind(&status);
    Ok(Box::new(ConnectedPayload { host_id: host.id.clone(), host, conn, status, daemon_behind, profile, snapshot, pending, hearing, navigation_line: Some(line) }))
}

fn terminal(agent: &AgentView) -> Option<olo_armada_proto::helm_preview::Tile> {
    if !agent.state.is_live() {
        return None;
    }
    Some(olo_armada_proto::helm_preview::Terminal {
        tree_id: agent.tree_id.clone(), agent_id: agent.agent_id.clone(), pty_id: agent.pty_id.clone()?,
    }.whole())
}

impl ArmadaApp {
    pub(super) fn hide_preview(&self) {
        if let Some(host) = self.connected_host_id.as_ref().and_then(|id| self.connections.hosts.get(id))
            && let State::Live(live) = &host.state
            && let Some(pictures) = &live.pictures
        {
            pictures.hide();
        }
    }

    pub(super) fn picture(&self, agent: &AgentView) -> Option<Arc<olo_armada_proto::helm_preview::Frame>> {
        let host = self.connections.hosts.get(self.connected_host_id.as_ref()?)?;
        let State::Live(live) = &host.state else { return None };
        live.pictures.as_ref()?.screen(&terminal(agent)?).ok()?
    }

    pub(super) fn show_picture(&mut self, id: u64, watch: u64, cx: &mut Cx<Self>) {
        if !self.term_sync.waiting() || self.term_sync.denied() || self.term_sync.screen_pty().is_some()
            || !self.window_visible || self.agent_in_front().is_none()
        {
            return;
        }
        let Some(tile) = self.current_agent_ref().and_then(terminal) else { return };
        let Some(host) = self.connected_host_id.as_ref().and_then(|id| self.connections.hosts.get(id)) else { return };
        let State::Live(live) = &host.state else { return };
        let Some(lease) = &live.pictures else { return };
        if lease.matches(&host.book.epoch, host.generation)
            && self.conn.as_ref().is_some_and(|conn| Arc::ptr_eq(conn.calls(), live.payload.conn.calls()))
            && let Some(picture) = lease.arrived(id, watch, &tile)
        {
            self.terminal.update(cx, |t, cx| t.show_picture(&tile.pty_id, &picture, cx));
        }
    }

    /// Project remembers a dropped host's ID while Helm can already have a new connection to it.
    pub(super) fn foreground_host(&self, id: &str) -> bool {
        self.connected_host_id.as_deref() == Some(id) && self.conn.is_some()
    }

    pub(super) fn sync_previews(&mut self, id: &str, cx: &mut Cx<Self>) {
        use olo_armada_proto::helm_preview::{MAX_TILES, VERSION};
        let Some((_, _, _, _, version)) = self.connections.preview(id) else {
            if let Some(Host { state: State::Live(live), .. }) = self.connections.hosts.get_mut(id) {
                live.pictures = None;
            }
            return;
        };
        if version < VERSION {
            return;
        }
        let front = self.foreground_host(id);
        let shown = if front && self.window_visible { self.agent_in_front().and_then(|_| terminal(self.current_agent_ref()?)) } else { None };
        let host = self.connections.hosts.get_mut(id).unwrap();
        let State::Live(live) = &mut host.state else { return };
        let (agents, trees, active) = if front {
            (&self.agents, &self.trees, &self.active_tree)
        } else {
            let snap = &live.payload.snapshot;
            (&snap.agents, &snap.trees, &snap.active_tree)
        };
        let mut order = Vec::new();
        let mut add = |tree: &str, agents: &[AgentView]| {
            if !live.terminals.contains_key(tree) {
                live.terminals.insert(tree.to_owned(), ProjectTerminals::new(agents));
                #[cfg(test)]
                { live.watch_counts.0 += 1; }
            }
            order.push(tree.to_owned());
        };
        if let Some(tree) = active {
            add(tree, agents);
        }
        for tree in trees {
            if active.as_ref() != Some(&tree.tree_id) && let Some(snap) = live.projects.get(&tree.tree_id) {
                add(&tree.tree_id, &snap.agents);
            }
        }
        let available = || order.iter().flat_map(|tree| live.terminals[tree].keys.iter());
        live.recent.retain(|t| {
            Some(t) != shown.as_ref()
                && live.terminals.get(&t.tree_id).and_then(|p| p.members.get(&t.lead_id))
                    .is_some_and(|a| a.live && a.pty.as_ref() == Some(&t.pty_id))
        });
        if let Some(key) = &shown {
            live.recent.insert(0, key.clone());
            live.recent.truncate(MAX_TILES);
        }
        let mut keys = live.recent.clone();
        for key in available() {
            if keys.len() == MAX_TILES {
                break;
            }
            if !keys.contains(key) {
                keys.push(key.clone());
            }
        }
        if keys.is_empty() {
            live.pictures = None;
            return;
        }
        if live.pictures.as_ref().is_none_or(|p| !p.matches(&host.book.epoch, host.generation)) {
            live.pictures = Some(helm::stream::Lease::background(&host.entry, live.payload.conn.clone(), &host.book.epoch, host.generation, cx.messenger()));
        }
        #[cfg(test)]
        { live.watch_counts.1 += 1; }
        live.pictures.as_ref().unwrap().watch(keys, shown, live.present);
    }

    pub(super) fn reconcile_hosts(&mut self, cx: &mut Cx<Self>) {
        self.helm.check_host(&self.config.hosts);
        let changed: Vec<_> =
            self.connections.hosts.iter().filter(|(id, slot)| !self.config.hosts.iter().any(|h| h.id == **id && slot.matches(h, &self.config.user))).map(|(id, _)| id.clone()).collect();
        for id in changed {
            self.disconnect_host(&id, cx);
            self.connections.hosts.remove(&id);
        }
        for entry in &self.config.hosts {
            let slot = self.connections.hosts.entry(entry.id.clone()).or_insert_with(|| Host {
                entry: entry.clone(),
                notices: Arc::default(),
                book: Default::default(),
                user: self.config.user.clone(),
                project: None,
                replaces: None,
                carried_account: Default::default(),
                generation: 0,
                attempts: 0,
                retry_host_sync: false,
                moved: false,
                sign_in: Arc::default(),
                state: State::Queued,
            });
            slot.entry = entry.clone();
        }
        self.pump(cx);
    }

    fn pump(&mut self, cx: &mut Cx<Self>) {
        while self.connections.dialing < MAX_DIALS {
            let chosen = self.config.active_host_id.as_deref();
            let next = self
                .config
                .hosts
                .iter()
                .filter(|host| (host.is_local() || (self.network_known && self.online)) && self.connections.hosts.get(&host.id).is_some_and(|s| matches!(s.state, State::Queued)))
                .min_by_key(|host| (Some(host.id.as_str()) != chosen, !host.is_local()));
            let Some(host) = next.cloned() else { break };
            #[cfg(test)]
            transport::test_roads::may_connect(&host, "a window's connection");
            let id = host.id.clone();
            let slot = self.connections.hosts.get_mut(&id).unwrap();
            self.connections.next += 1;
            let generation = self.connections.next;
            slot.generation = generation;
            slot.state = State::Dialing;
            slot.moved = false;
            slot.sign_in = Arc::new(slot.sign_in.next(&host));
            let helm_only = self.helm.active;
            slot.sign_in.background.store(helm_only || chosen != Some(id.as_str()), std::sync::atomic::Ordering::Release);
            let sign_in = slot.sign_in.clone();
            let user = slot.user.clone();
            let notices = slot.notices.clone();
            let replaces = slot.replaces;
            let project = if self.connected_host_id.as_ref().or(self.restored_host.as_ref()) == Some(&id) { self.active_tree.clone() } else { slot.project.clone() };
            self.connections.dialing += 1;
            cx.work(move || dial(host, user, &sign_in, project, replaces, helm_only, &notices), move |done| Msg::Connected(id, generation, done));
        }
    }

    pub(super) fn dialed(&mut self, id: String, generation: u64, result: Result<Box<ConnectedPayload>, String>, cx: &mut Cx<Self>) {
        self.connections.dialing -= 1;
        self.pump(cx);
        let Some(slot) = self.connections.hosts.get_mut(&id).filter(|s| s.generation == generation && matches!(s.state, State::Dialing)) else { return };
        let active = !self.helm.active && self.config.active_host_id.as_ref() == Some(&id);
        match result {
            Ok(mut payload) => {
                self.signing.start(&id, &payload.conn, payload.pending.take(), cx);
                let to = cx.messenger();
                let end = cx.messenger();
                let source = id.clone();
                let lost = id.clone();
                let mut heard = payload.hearing.take(
                    move |push| {
                        to.send(Msg::HostPush(source.clone(), generation, Box::new(push)));
                    },
                    move || {
                        end.send(Msg::HostLost(lost, generation, "the host's stream of news ended".into()));
                    },
                );
                // Numbered updates can pass through the usual check against the dial
                // inventory. Only an unnumbered overlap requires another read.
                let before = heard.len();
                heard.retain(|push| match push {
                    ServerPush::ScreensUpdated(_) => false,
                    ServerPush::ScreenInventoryUpdated(view) => view.revision.is_some() && payload.snapshot.screen_completeness.daemon_revision.is_some(),
                    _ => true,
                });
                let screen_recheck = (heard.len() != before).then(|| ScreenRecheck { since: payload.snapshot.screens_inventory_revision.unwrap_or(0), asked: None, timer: None, failures: 0 });
                if let Some(line) = &payload.navigation_line {
                    let end = cx.messenger();
                    let lost = id.clone();
                    line.lost(move |_| {
                        end.send(Msg::PipeFailed(lost.clone(), generation));
                    });
                }
                let out = payload.hearing.take_out();
                let helm = helm::Watch::start(id.clone(), generation, payload.conn.clone(), payload.status.helm, cx.messenger());
                // Defer Agent Screens `Feed::start` and Token Manager `probe_host`
                // until a host actually enters the foreground so background hosts
                // and Helm-only sessions do not open extra SSH channels at startup.
                let mut screens = screens_tab::Feed::default();
                let mut carried = std::mem::take(&mut slot.carried_account);
                if let Some(previous) = self.screens_pane.carried_account(&id) {
                    carried.merge(previous);
                }
                screens.restore_account(carried);
                screens.account_inventory(&payload.snapshot.screens, &payload.snapshot.screen_completeness, payload.snapshot.screens_inventory_revision.unwrap_or(0));
                let pool = PoolPane::default();
                let mut live = Box::new(Live {
                    since: Instant::now(),
                    loading: HashMap::new(),
                    terminals: HashMap::new(),
                    #[cfg(test)]
                    watch_counts: (0, 0),
                    #[cfg(test)]
                    completed_screen_rechecks: 0,
                    pictures: None,
                    recent: Vec::new(),
                    helm,
                    screens,
                    screen_recheck,
                    pool,
                    payload: *payload,
                    probing: false,
                    probe_again: false,
                    probe_stale: false,
                    out,
                    present: None,
                    ready: None,
                    ports: None,
                    dirty_trees: false,
                    incomplete_project: false,
                    dirty_jobs: false,
                    dirty_slots: false,
                    unread: false,
                    projects: HashMap::new(),
                    removed: HashMap::new(),
                    recolouring: HashMap::new(),
                });
                let listing = &live.payload.snapshot;
                let others: Vec<_> = projects::shown(&listing.trees, live.payload.status.projects)
                    .filter(|tree| Some(&tree.tree_id) != listing.active_tree.as_ref())
                    .map(|tree| tree.tree_id.clone())
                    .collect();
                if !others.is_empty() {
                    live.loading.extend(others.iter().map(|id| (id.clone(), HashMap::new())));
                    let conn = Arc::downgrade(&live.payload.conn);
                    let host = id.clone();
                    let to = cx.messenger();
                    // Let the foreground request its terminal before the
                    // other projects start competing for the link.
                    cx.after_do(Duration::from_millis(750), move |app, _| {
                        if !app.connections.hosts.get(&host).is_some_and(|s| s.generation == generation && matches!(s.state, State::Live(_))) {
                            return;
                        }
                        olo_kit::app_kit::pool::run(move || {
                            for tree in others {
                                let Some(conn) = conn.upgrade() else { break };
                                if conn.calls().retired() { break }
                                let snap = fetch_project(&conn, tree.clone(), None).ok().map(Box::new);
                                to.send(Msg::Preloaded(host.clone(), generation, tree, snap));
                            }
                        }).detach();
                    });
                }
                crate::file_manager::connected(&id, live.payload.conn.clone(), &live.payload.status.home);
                let home = live.payload.status.home.clone();
                let probe = slot.moved;
                slot.replaces = None;
                if std::mem::take(&mut slot.retry_host_sync) {
                    let conn = live.payload.conn.clone();
                    cx.work(
                        move || {
                            let _ = conn.call(Request::HostSyncRetry);
                        },
                        |()| Msg::HostSyncRetried,
                    );
                }
                if active {
                    heard.retain(|push| live.accepts(push));
                    for push in &heard {
                        self.signing.observe(&id, &live.payload.conn, push, cx);
                        live.remember(push);
                        live.update_project(push);
                    }
                    slot.state = State::Live(live);
                    self.foreground(&id, Some(heard), cx);
                } else {
                    slot.state = State::Live(live);
                    for push in heard {
                        self.host_push(&id, generation, Box::new(push), cx);
                    }
                }
                self.start_screen_recheck(&id, generation, cx);
                if self.helm.active { cx.invalidate(); }
                self.import_windows_told();
                self.file_managers_reached(&id, &home, cx);
                self.visit_connected(&id, cx);
                if probe {
                    self.probe_host(&id, cx);
                }
            }
            Err(why) => self.host_failed(&id, why, cx),
        }
    }

    fn start_screen_recheck(&mut self, id: &str, generation: u64, cx: &mut Cx<Self>) {
        let Some(slot) = self.connections.hosts.get_mut(id).filter(|slot| slot.generation == generation) else { return };
        let State::Live(live) = &mut slot.state else { return };
        let Some(pending) = &mut live.screen_recheck else { return };
        if pending.asked.is_some() || pending.timer.is_some() {
            return;
        }
        let asked = screens_tab::next_account_revision();
        pending.asked = Some(asked);
        let conn = live.payload.conn.clone();
        let host = id.to_owned();
        cx.work(move || recheck_screen_inventory(&conn), move |result| Msg::ScreenInventoryRechecked(host, generation, asked, result));
    }

    fn retry_screen_recheck(&mut self, id: &str, generation: u64, cx: &mut Cx<Self>) {
        let Some(slot) = self.connections.hosts.get_mut(id).filter(|slot| slot.generation == generation) else { return };
        let State::Live(live) = &mut slot.state else { return };
        let Some(pending) = &mut live.screen_recheck else { return };
        if pending.timer.take().is_some() {
            self.start_screen_recheck(id, generation, cx);
        }
    }

    pub(super) fn screen_inventory_rechecked(&mut self, id: &str, generation: u64, asked: u64, result: Result<Box<ScreenListing>, String>, cx: &mut Cx<Self>) {
        let front = self.foreground_host(id);
        let Some(slot) = self.connections.hosts.get_mut(id).filter(|slot| slot.generation == generation) else { return };
        let State::Live(live) = &mut slot.state else { return };
        #[cfg(test)]
        {
            live.completed_screen_rechecks += 1;
        }
        let Some(pending) = &mut live.screen_recheck else { return };
        if pending.asked != Some(asked) {
            return;
        }
        pending.asked = None;
        if front {
            if asked >= self.screens_inventory_revision {
                match result {
                    Ok(listed) => {
                        self.call_trouble = None;
                        self.apply_screen_inventory(listed.screens, listed.completeness, Some(asked), cx);
                        cx.invalidate();
                    }
                    Err(why) => {
                        self.call_trouble = Some(why);
                        cx.invalidate();
                    }
                }
            }
        } else if let Ok(listed) = result {
            live.apply_screen_inventory(*listed, asked, cx);
        }
        // An accepted newer inventory took away the requirement. Otherwise retry on
        // this connection, even if it is parked or the person changes hosts.
        let Some(slot) = self.connections.hosts.get_mut(id).filter(|slot| slot.generation == generation) else { return };
        let State::Live(live) = &mut slot.state else { return };
        if let Some(pending) = &mut live.screen_recheck {
            let delays = [100, 500, 2000, 5000];
            let delay = delays[pending.failures];
            pending.failures = (pending.failures + 1).min(delays.len() - 1);
            let host = id.to_owned();
            pending.timer = Some(cx.after_do(Duration::from_millis(delay), move |app, cx| app.retry_screen_recheck(&host, generation, cx)));
        }
    }

    pub(super) fn preloaded(&mut self, id: &str, generation: u64, tree: String, snap: Option<Box<FullSnapshot>>, cx: &mut Cx<Self>) {
        let front = self.foreground_host(id);
        let Some(slot) = self.connections.hosts.get_mut(id).filter(|s| s.generation == generation) else { return };
        let State::Live(live) = &mut slot.state else { return };
        let Some(pending) = live.loading.remove(&tree) else { return };
        let Some(mut snap) = snap else { return };
        for push in pending.into_values() {
            Live::apply(&mut snap, &push, live.payload.status.ordered_views);
        }
        let (trees, active) = if front { (&self.trees, &self.active_tree) } else { (&live.payload.snapshot.trees, &live.payload.snapshot.active_tree) };
        if Some(&tree) != active.as_ref() && trees.iter().any(|t| t.tree_id == tree) {
            live.projects.entry(tree).or_insert(*snap);
            self.import_windows_told();
            self.sync_previews(id, cx);
        }
    }

    pub(super) fn held_project(&self, id: &str, tree: &str) -> Option<FullSnapshot> {
        let slot = self.connections.hosts.get(id)?;
        let State::Live(live) = &slot.state else { return None };
        let front = self.foreground_host(id);
        let listing = &live.payload.snapshot;
        let (trees, active) = if front { (&self.trees, &self.active_tree) } else { (&listing.trees, &listing.active_tree) };
        let info = trees.iter().find(|t| t.tree_id == tree)?;
        let mut snap = if active.as_deref() == Some(tree) {
            if front {
                FullSnapshot {
                    agents: self.agents.clone(), board: self.board.clone(), pins: self.pins.clone(), pin_bands: self.pin_bands.clone(),
                    pins_failed: self.pins_pane.unsure, jobs: self.jobs.clone(), vault: self.vault.clone(), ..Default::default()
                }
            } else {
                listing.clone()
            }
        } else {
            live.projects.get(tree)?.clone()
        };
        snap.active_tree = Some(tree.to_owned());
        snap.asked_for = snap.active_tree.clone();
        snap.trees = vec![info.clone()];
        snap.project_only = true;
        Some(snap)
    }

    /// The Vault of `host`'s project `tree` as last heard, in front or not, and the host's
    /// connection now (`host` as [`ArmadaApp::host_key`] says it). None while it is away.
    pub(super) fn held_vault(&self, host: &str, tree: &str) -> Option<(Arc<ArmadaConn>, &VaultSnapshot)> {
        let front = self.conn.is_some() && self.host_key() == host;
        let live = self.connections.hosts.iter().find(|(id, slot)| format!("{id}\n{}", slot.entry.address) == host).and_then(|(_, slot)| match &slot.state {
            State::Live(live) => Some(live),
            _ => None,
        });
        let conn = live.map(|live| live.payload.conn.clone()).or_else(|| self.conn.clone().filter(|_| front))?;
        let vault = if front && self.active_tree.as_deref() == Some(tree) {
            &self.vault
        } else {
            let live = live?;
            let listing = &live.payload.snapshot;
            if !front && listing.active_tree.as_deref() == Some(tree) { &listing.vault } else { &live.projects.get(tree)?.vault }
        };
        (vault.tree_id == tree).then_some((conn, vault))
    }

    pub(super) fn host_push(&mut self, id: &str, generation: u64, push: Box<ServerPush>, cx: &mut Cx<Self>) {
        let front = self.foreground_host(id);
        let Some(slot) = self.connections.hosts.get_mut(id).filter(|s| s.generation == generation) else { return };
        let State::Live(live) = &mut slot.state else { return };
        if !live.accepts(&push) {
            return;
        }
        self.signing.observe(id, &live.payload.conn, &push, cx);
        live.remember(&push);
        live.update_project(&push);
        if let ServerPush::PinsUpdated { tree_id, pins, bands } = &*push {
            self.navigation.pins_told(id, tree_id, pins, bands);
            // (The host shown's come to the window, as its other news does, below.)
            if !front && let Some(left) = self.left_projects.get_mut(&(format!("{id}\n{}", slot.entry.address), tree_id.clone())) {
                left.told_pins(&live.payload.conn, pins.clone(), bands.clone());
            }
        }
        let vault = matches!(*push, ServerPush::VaultUpdated(_));
        let watch = match &*push {
            ServerPush::AgentUpdated(a) if live.terminals.get(&a.tree_id).is_some_and(|t| !t.matches(a)) => {
                live.terminals.remove(&a.tree_id);
                true
            }
            ServerPush::AgentRemoved { tree_id, agent_id, .. } if live.terminals.get(tree_id).is_some_and(|t| t.members.contains_key(agent_id)) => {
                live.terminals.remove(tree_id);
                true
            }
            ServerPush::TreesUpdated(_) | ServerPush::Present { .. } => true,
            _ => false,
        };
        if front && let Some(conn) = &self.conn {
            self.message(Msg::Heard(Arc::downgrade(conn), push), cx);
        } else if let ServerPush::PinDraw { ask, pin } = *push {
            let owner = live.payload.snapshot.agents.iter().find(|a| a.tree_id == pin.tree_id && a.handle == pin.owner).map(|a| (a.cli, a.state.is_live()));
            let conn = live.payload.conn.clone();
            self.pin_draw_on(conn, ask, pin, owner, cx);
        } else {
            live.background(*push, cx);
        }
        if vault {
            self.import_windows_told();
        }
        if watch {
            self.sync_previews(id, cx);
        }
    }

    fn foreground(&mut self, id: &str, first: Option<Vec<ServerPush>>, cx: &mut Cx<Self>) {
        let slot = self.connections.hosts.get_mut(id).unwrap();
        self.reconnect_try = slot.attempts;
        self.connecting = matches!(slot.state, State::Queued | State::Dialing) || (matches!(slot.state, State::Waiting(..)) && self.connected_host_id.is_some());
        self.connection_error = match &slot.state {
            State::Failed(why) | State::Waiting(_, why) => Some(why.clone()),
            _ => None,
        };
        let State::Live(live) = &mut slot.state else {
            cx.invalidate();
            return;
        };
        let returned = first.is_none();
        let mut heard =
            first.unwrap_or_else(|| live.present.map(|conn| ServerPush::Present { conn }).into_iter().chain(live.ready.clone().map(ServerPush::Quick)).chain(live.ports.as_deref().cloned()).collect());
        // Deliver the saved batch once, ahead of any live pushes. Both
        // use the same visibility and grouping rules.
        let queued = std::mem::take(&mut *slot.notices.pending.lock().unwrap());
        if !queued.is_empty() {
            heard = queued.into_iter().map(ServerPush::Notification).chain(heard).collect();
        }
        let dirty_trees = std::mem::take(&mut live.dirty_trees);
        let incomplete_project = std::mem::take(&mut live.incomplete_project);
        let dirty_jobs = std::mem::take(&mut live.dirty_jobs);
        let dirty_slots = std::mem::take(&mut live.dirty_slots);
        let dirty_unread = std::mem::take(&mut live.unread);
        self.presence_out = live.out.clone();
        let snapshot = std::mem::take(&mut live.payload.snapshot);
        let mut payload = live.payload.clone();
        payload.snapshot = snapshot;
        payload.host = slot.entry.clone();
        // A distinct weak identity for each visit rejects delayed A/B/A replies.
        // All visits share the underlying transport, runtime and RPC sequence.
        payload.conn = Arc::new((*payload.conn).clone());
        self.screens_pane.resume(id.to_owned(), std::mem::take(&mut live.screens), cx);
        self.pool_pane = std::mem::take(&mut live.pool);
        #[cfg(test)]
        let host_for_start = payload.host.clone();
        self.show_connected(payload, heard, cx);
        if self.screens_pane.feed_is_not_asked() {
            #[cfg(test)]
            let enabled = !host_for_start.is_local() || transport::test_roads::answers_shell(&host_for_start);
            #[cfg(not(test))]
            let enabled = true;
            if enabled {
                self.screens_begin(cx);
            }
        }
        self.tell_daemon_of_helper(cx);
        if self.pool_pane.stands.is_none() && self.pool_pane.probe.is_none() {
            // (After an install that ended behind another host, what was listed is from before it.)
            let installed = self.pool_pane.left.is_some() || self.pool_pane.failed.is_some();
            self.probe_pool(if installed { crate::providers::Asked::Alone } else { crate::providers::Asked::WithListing }, cx);
        }
        self.sync_screens_visibility(cx);
        // A push can supply the pins while the agents are still missing.
        if returned && incomplete_project {
            self.message(Msg::ReadProjectAgain, cx);
        } else if returned && self.pins_pane.unsure {
            self.refresh_project(cx);
        }
        if dirty_trees {
            self.ask_status(cx);
        }
        if dirty_jobs {
            self.board_pane.fleet.jobs_dirty = true;
        }
        if dirty_slots {
            self.board_pane.fleet.slots_dirty = true;
        }
        self.flush_jobs_dirty(cx);
        if dirty_unread
            && let Some(tree) = self.active_tree.clone()
        {
            self.activity_poke(&tree, cx);
        }
    }

    pub(super) fn leave_host(&mut self, cx: &mut Cx<Self>) {
        self.cancel_activity_save_check(cx);
        self.close_lower_alert(cx);
        self.screens_pane.close_update_dialog(cx);
        if let Some(slot) = self.config.active_host_id.as_ref().and_then(|id| self.connections.hosts.get(id)) {
            slot.sign_in.background.store(true, std::sync::atomic::Ordering::Release);
        }
        self.stopped_typing(cx);
        self.jobs_pane.let_go();
        self.hide_agent_terminal(cx);
        if self.connected_host_id.is_some() {
            self.terminal.update(cx, |t, _| t.leaving_host());
        }
        if let Some(id) = &self.connected_host_id
            && let Some(host) = self.connections.hosts.get_mut(id)
        {
            if let State::Live(live) = &mut host.state {
                // A lost foreground visit can outlast a new connection to the same host.
                if self.conn.as_ref().is_some_and(|conn| Arc::ptr_eq(conn.calls(), live.payload.conn.calls())) {
                    host.project = self.active_tree.clone();
                    live.incomplete_project = self.reading_project || self.project_unread.is_some();
                    // Carry deferred or in-flight jobs/slots refreshes onto the parked host so
                    // returning via `SelectHost` flushes them once Board > Jobs/Fleet is open.
                    let pending_reload = self.board_pane.fleet.has_pending_reload();
                    live.dirty_jobs |= self.board_pane.fleet.jobs_dirty || pending_reload;
                    live.dirty_slots |= self.board_pane.fleet.slots_dirty || pending_reload;
                    live.screens = self.screens_pane.park(cx);
                    live.pool.stands = self.pool_pane.stands.take();
                    live.pool.probe = self.pool_pane.probe.take();
                    // (An install goes on with another host in front.)
                    live.pool.doing = self.pool_pane.doing.take();
                    live.pool.failed = self.pool_pane.failed.take();
                    live.pool.install = self.pool_pane.install.take();
                    live.pool.if_behind = self.pool_pane.if_behind;
                    live.pool.left = self.pool_pane.left.take();
                    live.pool.before = self.pool_pane.before.take();
                    if let Some(status) = &self.status {
                        live.payload.status = status.clone();
                    }
                    live.payload.snapshot = FullSnapshot {
                        active_tree: host.project.clone(),
                        trees: std::mem::take(&mut self.trees),
                        agents: self.agents.clone(),
                        board: self.board.clone(),
                        jobs: self.jobs.clone(),
                        slots: std::mem::take(&mut self.slots),
                        locks: std::mem::take(&mut self.locks),
                        pool: std::mem::take(&mut self.pool),
                        providers: std::mem::take(&mut self.providers),
                        agy_auth: std::mem::take(&mut self.agy_auth),
                        vault: self.vault.clone(),
                        screens: std::mem::take(&mut self.screens),
                        screen_completeness: self.screen_completeness.clone(),
                        screens_inventory_revision: Some(self.screens_inventory_revision),
                        screens_helper_revision: Some(self.screens_helper_revision),
                        pins: self.pins.clone(),
                        pin_bands: self.pin_bands.clone(),
                        pins_failed: self.pins_pane.unsure,
                        presence: std::mem::take(&mut self.presence),
                        status: self.status.take(),
                        ..Default::default()
                    };
                    if let Some(profile) = self.profile.take() {
                        live.payload.profile = profile;
                    }
                } else {
                    self.screens_pane.carry_account_into(id, &mut live.screens);
                    self.screens_pane.forget_host(id, cx);
                }
            } else {
                host.project = self.active_tree.clone();
                if let Some(carried) = self.screens_pane.carried_account(id) {
                    host.carried_account.merge(carried);
                }
            }
        }
        self.screens.clear();
        self.set_active_tree(None, cx);
        // Withdraw the numbered visit before changing the connection that owns it.
        self.say_where(cx);
        self.presence_out = None;
        self.conn = None;
        self.screen_completeness = ScreenCompleteness::default();
        self.quick_visit();
        self.place_said = None;
        self.people = Default::default();
        self.pushed = Default::default();
        self.refreshed_through = 0;
        self.reading_for = None;
        self.forget_accounts(cx);
        self.ports = Default::default();
        self.typing_through_conn();
        self.close_fill_sheet();
        self.connected_host_id = None;
        self.connected_host = None;
        self.status = None;
        self.profile = None;
        self.trees.clear();
        self.other_live.clear();
        self.call_trouble = None;
        self.connection_error = None;
        self.connect_generation += 1;
        self.reconnect_try = 0;
        self.connecting = false;
        self.actions_out = 0;
        self.board_pane.fleet.new_connection();
        self.waiting_said = false;
        if let Some(timer) = self.waiting_timer.take() {
            cx.cancel(timer);
        }
    }

    pub(super) fn select_host(&mut self, id: &str, cx: &mut Cx<Self>) -> bool {
        if self.config.active_host_id.as_deref() == Some(id) {
            return false;
        }
        self.leave_host(cx);
        self.config.active_host_id = Some(id.to_owned());
        if let Some(slot) = self.connections.hosts.get(id) {
            slot.sign_in.background.store(false, std::sync::atomic::Ordering::Release);
        }
        true
    }

    pub(super) fn connect_host(&mut self, id: &str, cx: &mut Cx<Self>) {
        if !self.config.hosts.iter().any(|h| h.id == id) {
            return;
        }
        if self.helm.active {
            if self.connected_host_id.as_deref().is_some_and(|front| front != id) {
                self.leave_host(cx);
            }
            self.config.active_host_id = Some(id.to_owned());
            self.reconcile_hosts(cx);
            return;
        }
        if self.new_project_host.as_deref() != Some(id) {
            self.new_project_host = None;
        }
        let switching = self.select_host(id, cx);
        if let Some(slot) = self.connections.hosts.get(id) {
            slot.sign_in.background.store(false, std::sync::atomic::Ordering::Release);
        }
        if switching {
            self.keep_settings(cx);
        }
        if !self.connections.hosts.contains_key(id) {
            self.reconcile_hosts(cx);
        }
        let slot = self.connections.hosts.get_mut(id).unwrap();
        if !switching && self.conn.is_some() && matches!(slot.state, State::Live(_)) {
            return;
        }
        self.connect_gives_keyboard = true;
        self.foreground(id, None, cx);
    }

    pub(super) fn reconnect_host(&mut self, id: &str, inspect_after_connect: bool, cx: &mut Cx<Self>) {
        if self.connections.hosts.get(id).is_some_and(|slot| matches!(slot.state, State::Live(_))) {
            self.disconnect_host(id, cx);
        }
        if inspect_after_connect && let Some(slot) = self.connections.hosts.get_mut(id) {
            slot.retry_host_sync = true;
        }
        self.queue_again(id, cx);
        self.connect_host(id, cx);
        self.pump(cx);
    }

    pub(super) fn retry_helm(&mut self, id: &str, cx: &mut Cx<Self>) {
        if let Some(host) = self.connections.hosts.get_mut(id)
            && let State::Live(live) = &mut host.state
        {
            live.helm = helm::Watch::start(id.to_owned(), host.generation, live.payload.conn.clone(), live.payload.status.helm, cx.messenger());
            host.book.failed = false;
            return;
        }
        self.retry_for_visit(id, cx);
    }

    pub(super) fn retry_for_visit(&mut self, id: &str, cx: &mut Cx<Self>) {
        self.queue_again(id, cx);
        self.pump(cx);
    }

    fn queue_again(&mut self, id: &str, cx: &mut Cx<Self>) {
        if let Some(slot) = self.connections.hosts.get_mut(id)
            && matches!(slot.state, State::Waiting(..) | State::Failed(_) | State::Disconnected)
        {
            slot.stop(cx);
            slot.attempts = 0;
            slot.state = State::Queued;
        }
    }

    pub(super) fn disconnect_host(&mut self, id: &str, cx: &mut Cx<Self>) {
        if self.config.active_host_id.as_deref() == Some(id) || self.connected_host_id.as_deref() == Some(id) {
            self.leave_host(cx);
        }
        self.screens_pane.forget_host(id, cx);
        if let Some(slot) = self.connections.hosts.get_mut(id) {
            slot.stop(cx);
            slot.carried_account = Default::default();
            slot.sign_in = Arc::default();
            slot.attempts = 0;
            let key = format!("{}\n{}", id, slot.entry.address);
            self.left_projects.retain(|(h, _), _| h != &key);
        }
        self.signing.remove_host(id, cx);
        self.helm.prune(&self.connections);
        self.file_managers_disconnected(id, cx);
        cx.invalidate();
    }

    pub(super) fn close_hosts(&mut self, cx: &mut Cx<Self>) {
        self.screens_pane.stop_all(cx);
        self.detach_agent_pty();
        self.jobs_pane.let_go();
        self.presence_out = None;
        self.conn = None;
        self.typing_through_conn();
        self.forget_accounts(cx);
        self.ports = Default::default();
        self.signing = Default::default();
        for (id, mut host) in self.connections.hosts.drain() {
            host.stop(cx);
            crate::file_manager::disconnected(&id);
        }
    }

    /// Host `id`'s live connection `generation` is gone, for `cause`, which the log keeps:
    /// the window says only that it connects again, and a connection dropped again and
    /// again left no word of what dropped it.
    pub(super) fn lost(&mut self, id: &str, generation: u64, cause: &str, cx: &mut Cx<Self>) {
        if !self.connections.hosts.get(id).is_some_and(|s| s.generation == generation && matches!(s.state, State::Live(_))) {
            return;
        }
        tracing::info!("{id}: the live connection is dropped ({cause}); connecting again");
        self.host_failed(id, String::new(), cx);
        self.signing.remove_host(id, cx);
        self.helm.prune(&self.connections);
    }

    fn host_failed(&mut self, id: &str, why: String, cx: &mut Cx<Self>) {
        self.visit_failed(id, cx);
        if self.helm.active { cx.invalidate(); }
        let slot = self.connections.hosts.get_mut(id).unwrap();
        let active = self.connected_host_id.as_deref() == Some(id) || (!self.helm.active && self.config.active_host_id.as_deref() == Some(id));
        let live = matches!(slot.state, State::Live(_));
        if let State::Live(live) = &slot.state {
            if live.since.elapsed() >= Duration::from_secs(30) {
                slot.attempts = 0;
            }
            let owns_visit = self.connected_host_id.as_deref() == Some(id) && self.conn.as_ref().is_some_and(|conn| Arc::ptr_eq(conn.calls(), live.payload.conn.calls()));
            slot.carried_account = if owns_visit { self.screens_pane.carried_account(id).unwrap_or_else(|| live.screens.carried_account()) } else { live.screens.carried_account() };
        }
        slot.stop(cx);
        if !live && slot.sign_in.needs_person() {
            slot.state = State::Failed(why.clone());
            if active {
                self.leave_host(cx);
                self.connection_error = Some(why);
                cx.invalidate();
            }
            self.file_managers_disconnected(id, cx);
            return;
        }
        slot.attempts = slot.attempts.saturating_add(1);
        let tries = slot.attempts;
        let generation = slot.generation;
        let timer = (self.online || slot.entry.is_local()).then(|| {
            let delay = match tries {
                1 => 300,
                n => (1000 << (n - 2).min(4)).min(15_000),
            };
            let id = id.to_owned();
            cx.after_do(Duration::from_millis(if cfg!(test) { 20 } else { delay }), move |app, cx| {
                app.message(Msg::AutoReconnect(id, generation), cx);
            })
        });
        slot.state = State::Waiting(timer, why.clone());
        if live {
            self.file_managers_reconnecting(id, cx);
        }
        if active && self.helm.active {
            self.leave_host(cx);
        } else if active {
            self.connection_gone(tries, Some(why), cx);
        }
    }

    pub(super) fn connection_gone(&mut self, tries: u32, why: Option<String>, cx: &mut Cx<Self>) {
        self.cancel_activity_save_check(cx);
        self.close_lower_alert(cx);
        self.abandon_pending_terminal(cx);
        if self.conn.take().is_some() {
            for window in self.advanced_windows.values() {
                let _ = window.messenger().send(crate::advanced::AdvancedMsg::Disconnected);
            }
            self.connect_generation += 1;
            self.jobs_pane.disconnected(cx);
            // (A question in the page can't be answered without the host, and its card
            // stood with a button that did nothing. What is selected stays.)
            self.pending_confirm = None;
            self.forget_accounts(cx);
            self.ports = Default::default();
            self.presence_out = None;
            self.place_said = None;
            self.cancel_terminal_work();
            self.attached_agent = None;
            self.people.gone();
            self.people_changed();
            self.typing_through_conn();
            self.screens_host_disconnected(cx);
        }
        self.quick_visit();
        self.actions_out = 0;
        self.board_pane.fleet.new_connection();
        self.waiting_said = false;
        self.connecting = self.connected_host_id.is_some() && tries < 4;
        self.reconnect_try = tries;
        self.connection_error = why;
        cx.invalidate();
    }

    pub(super) fn retry_host(&mut self, id: &str, generation: u64, cx: &mut Cx<Self>) {
        if let Some(host) = self.connections.hosts.get_mut(id)
            && host.generation == generation
            && matches!(host.state, State::Waiting(..))
        {
            host.stop(cx);
            host.state = State::Queued;
            self.pump(cx);
        }
    }

    // Broken pipes on the same connection share one independent probe.
    pub(super) fn pipe_failed(&mut self, id: &str, generation: u64, cx: &mut Cx<Self>) {
        if let Some(host) = self.connections.hosts.get(id)
            && host.generation == generation && matches!(&host.state, State::Live(live) if !live.probing)
        {
            self.probe_host(id, cx);
        }
    }

    /// Asks host `id`, on a worker, whether it still answers over its live connection. One
    /// probe of a connection is out at a time. A network switch is several changes in a
    /// few seconds, and each asked again while the last was still out. None is sent with
    /// the network away: it finds no route, and the host is asked when the network is back.
    pub(super) fn probe_host(&mut self, id: &str, cx: &mut Cx<Self>) {
        if !self.online {
            return;
        }
        let Some(host) = self.connections.hosts.get_mut(id) else { return };
        let State::Live(live) = &mut host.state else { return };
        if live.probing {
            live.probe_again = true;
            return;
        }
        live.probing = true;
        live.probe_stale = false;
        #[cfg(test)]
        {
            self.connections.probes += 1;
        }
        let (conn, id, generation, to) = (live.payload.conn.clone(), id.to_owned(), host.generation, cx.messenger());
        std::thread::spawn(move || {
            let answered = conn.probe();
            to.send(Msg::HostProbed(id, generation, answered));
        });
    }

    /// Host `id`'s probe is back: the host is lost if it didn't answer, and asked once more
    /// if the network changed while the probe was out. A probe that fails with the network
    /// away, or that was out when it went, failed for want of a route and says nothing of
    /// the host, whose connection can go on when the route is back. The host is asked again
    /// then: by the probe that waited, if the network is back already.
    pub(super) fn probed(&mut self, id: &str, generation: u64, answered: Result<(), String>, cx: &mut Cx<Self>) {
        let Some(host) = self.connections.hosts.get_mut(id).filter(|h| h.generation == generation) else { return };
        let State::Live(live) = &mut host.state else { return };
        live.probing = false;
        let again = std::mem::take(&mut live.probe_again);
        let stale = std::mem::take(&mut live.probe_stale);
        match answered {
            Err(_) if stale || !self.online => {
                tracing::info!(stage = "probe", reason = "offline", "keeping the connection");
                if again {
                    self.probe_host(id, cx);
                }
            }
            Err(_) => self.lost(id, generation, "independent probe failed", cx),
            Ok(()) if again => self.probe_host(id, cx),
            Ok(()) => {
                // The status probe can be the first answer on a new route.
                // Only the host whose connection is in front can clear its warning.
                let current = self.conn.as_ref().is_some_and(|conn| Arc::ptr_eq(conn.calls(), live.payload.conn.calls()));
                if current && !stale && self.online && self.foreground_host(id) && !self.leaving_host() && self.call_trouble.take().is_some() {
                    cx.invalidate();
                }
            }
        }
    }

    pub(super) fn host_waiting_for_network(&self, id: &str) -> bool {
        self.network_known && !self.online && self.connections.hosts.get(id).is_some_and(|slot| !slot.entry.is_local() && matches!(slot.state, State::Queued))
    }

    pub(super) fn waiting_for_network(&self) -> bool {
        self.connecting && self.config.active_host_id.as_deref().is_some_and(|id| self.host_waiting_for_network(id))
    }

    /// What the network is as the window opens: the remote hosts that waited to know are
    /// dialed if there is a way out. Nothing changed, so no host is probed and no dial is
    /// marked as begun on another network.
    pub(super) fn network_read(&mut self, online: bool, cx: &mut Cx<Self>) {
        self.network_known = true;
        self.online = online;
        self.pump(cx);
        cx.invalidate();
    }

    pub(super) fn network_changed(&mut self, online: bool, cx: &mut Cx<Self>) {
        self.online = online;
        for host in self.connections.hosts.values_mut() {
            // (With the network away, the probe waiting behind one that is out is not sent,
            // and the one that is out has no route to fail on but the one that went.)
            if let (false, State::Live(live)) = (online, &mut host.state) {
                live.probe_again = false;
                live.probe_stale = live.probing;
            }
            if host.entry.is_local() {
                continue;
            }
            match &mut host.state {
                State::Waiting(timer, _) => {
                    if let Some(timer) = timer.take() {
                        cx.cancel(timer);
                    }
                    if online {
                        host.state = State::Queued;
                    }
                }
                State::Dialing => host.moved = true,
                _ => {}
            }
        }
        if online {
            let far: Vec<String> = self.config.hosts.iter().filter(|host| !host.is_local()).map(|host| host.id.clone()).collect();
            for id in far {
                self.probe_host(&id, cx);
            }
            self.pump(cx);
        }
        cx.invalidate();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heard_while_listed::{host, inventory_host, local, window_of};
    use crate::projects::test_host::{WAIT, ask};
    use olo_armada_proto::{HostPieceInfo, HostPiecesStatus, PieceSyncState, RemoteScreenInfo, ScreenInventory};
    use olo_rex_link::screen_wire::{FollowEvent, HostScreen};

    #[test]
    fn issue209_parked_redial_preserves_verified_replacement() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("parked-redial");
        let (a, b) = (dir.join("a.sock"), dir.join("b.sock"));
        let run = RemoteScreenInfo { screen_id: "web@r6".into(), name: "web".into(), running: true, runtime: Some("/fixture/run".into()), tree_id: Some("t".into()), ..Default::default() };
        let (fixture, _a) = inventory_host(&a, ScreenInventory { screens: vec![run.clone()], complete: true, account_complete: true, ..Default::default() });
        let _b = host(&b, true, Vec::new(), Vec::new(), Vec::new());
        let window = window_of(vec![local("box", &a), local("spare", &b)]);
        let wait_for = |id| {
            let deadline = Instant::now() + WAIT;
            while !ask(&window, move |app, _| app.connected_host_id.as_deref() == Some(id) && app.conn.is_some()) {
                assert!(Instant::now() < deadline, "host {id} did not connect");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        wait_for("box");
        ask(&window, |app, cx| app.message(Msg::SelectHost(1), cx));
        wait_for("spare");
        fixture.set_inventory(ScreenInventory { screens: vec![run], account_unknown: Some(true), ..Default::default() });
        let generation = ask(&window, |app, cx| {
            let generation = app.connections.generation("box").unwrap();
            app.lost("box", generation, "a test lost its connection", cx);
            generation
        });
        let deadline = Instant::now() + WAIT;
        while !ask(&window, move |app, _| app.connections.generation("box").is_some_and(|newer| newer > generation) && matches!(app.connections.states().get("box"), Some(HostState::Connected))) {
            assert!(Instant::now() < deadline, "the parked host did not redial");
            std::thread::sleep(Duration::from_millis(10));
        }
        ask(&window, |app, cx| {
            let State::Live(live) = &mut app.connections.hosts.get_mut("box").unwrap().state else { panic!("host A is not parked") };
            let screen: HostScreen = serde_json::from_value(serde_json::json!({"name":"web", "state":"stopped", "width":1280, "height":800, "scale":1.0})).unwrap();
            live.screens.heard(FollowEvent::Screen { screen: Box::new(screen) }, false, cx);
            app.message(Msg::SelectHost(0), cx);
        });
        wait_for("box");
        assert_eq!(ask(&window, |app, _| app.screens_pane.stopped_total), 0, "the parked redial forgot the previously verified replacement");
        assert_eq!(ask(&window, |app, _| app.running_screen_names_for_hold()), ["web@r6"]);
        let generation = ask(&window, |app, cx| {
            let generation = app.connections.generation("box").unwrap();
            app.disconnect_host("box", cx);
            app.connect_host("spare", cx);
            app.retry_for_visit("box", cx);
            generation
        });
        wait_for("spare");
        let deadline = Instant::now() + WAIT;
        while !ask(&window, move |app, _| app.connections.generation("box").is_some_and(|newer| newer > generation) && matches!(app.connections.states().get("box"), Some(HostState::Connected))) {
            assert!(Instant::now() < deadline, "the explicitly disconnected host did not redial");
            std::thread::sleep(Duration::from_millis(10));
        }
        ask(&window, |app, cx| {
            let State::Live(live) = &mut app.connections.hosts.get_mut("box").unwrap().state else { panic!("host A is not parked") };
            let screen: HostScreen = serde_json::from_value(serde_json::json!({"name":"web", "state":"stopped", "width":1280, "height":800, "scale":1.0})).unwrap();
            live.screens.heard(FollowEvent::Screen { screen: Box::new(screen) }, false, cx);
            app.message(Msg::SelectHost(0), cx);
        });
        wait_for("box");
        assert_eq!(ask(&window, |app, _| app.screens_pane.stopped_total), 1, "an explicit disconnect retained the replacement evidence");
        window.close();
    }

    #[test]
    fn issue209_dial_stamp_is_newer_than_carried_helper_evidence() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("dial-revision");
        let sock = dir.join("a.sock");
        let _host = host(&sock, true, Vec::new(), Vec::new(), Vec::new());
        crate::transport::test_roads::shell_answers(&sock, |_| (true, "none\n".into()));
        let entry = local("box", &sock);
        let window = window_of(vec![entry.clone()]);
        let carried = ask(&window, |_, cx| {
            let mut feed = screens_tab::Feed::default();
            feed.heard(FollowEvent::Gone { name: "web".into() }, false, cx);
            feed.account_revision()
        });
        let sign_in = transport::SignIn::default().next(&entry);
        let user = LocalUserConfig { handle: "dana".into(), ..Default::default() };
        let payload = dial(entry, user, &sign_in, None, None, false, &Notices::default()).unwrap();
        assert!(payload.snapshot.screens_inventory_revision.is_some_and(|stamp| stamp > carried), "the new dial baseline predates carried helper rows");
        assert!(!payload.snapshot.screen_completeness.account_complete);
        assert!(payload.snapshot.screens_helper_revision.is_none(), "an incomplete dial claimed fresh account evidence");
        window.close();
    }

    #[test]
    fn issue209_parked_partial_inventory_keeps_its_helper_watermark() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("parked-inventory");
        let a = dir.join("a.sock");
        let b = dir.join("b.sock");
        let _a = host(&a, true, Vec::new(), Vec::new(), Vec::new());
        let _b = host(&b, true, Vec::new(), Vec::new(), Vec::new());
        for sock in [&a, &b] {
            crate::transport::test_roads::shell_answers(sock, |_| (true, "none\n".into()));
        }
        let window = window_of(vec![local("box", &a), local("spare", &b)]);
        let wait_for = |host| {
            let deadline = std::time::Instant::now() + WAIT;
            while !ask(&window, move |app, _| app.connected_host_id.as_deref() == Some(host)) {
                assert!(std::time::Instant::now() < deadline, "host {host} did not connect");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        wait_for("box");
        ask(&window, |app, cx| app.message(Msg::SelectHost(1), cx));
        wait_for("spare");
        ask(&window, |app, cx| {
            let State::Live(live) = &mut app.connections.hosts.get_mut("box").unwrap().state else { panic!("host A is not parked") };
            live.background(
                ServerPush::HostPiecesUpdated(HostPiecesStatus {
                    can_update_running_screens: true,
                    daemon_release: Some("v2026.12.10".into()),
                    screens: HostPieceInfo { installed: true, release: Some("v2026.12.07".into()), sync: PieceSyncState::Held { screens: vec!["web".into()] }, ..Default::default() },
                    ..Default::default()
                }),
                cx,
            );
            let stopped = RemoteScreenInfo { screen_id: "web".into(), name: "web".into(), running: false, ..Default::default() };
            live.background(ServerPush::ScreenInventoryUpdated(ScreenInventory { screens: vec![stopped.clone()], complete: true, account_complete: true, ..Default::default() }), cx);
            let stamp = live.payload.snapshot.screens_helper_revision;
            let screen: HostScreen = serde_json::from_value(serde_json::json!({"name":"web", "state":"running", "width":1280, "height":800, "scale":1.0})).unwrap();
            live.screens.heard(FollowEvent::Screen { screen: Box::new(screen) }, false, cx);
            live.background(
                ServerPush::ScreenInventoryUpdated(ScreenInventory { screens: vec![stopped], complete: false, account_complete: false, account_unknown: Some(false), ..Default::default() }),
                cx,
            );
            assert_eq!(live.payload.snapshot.screens_helper_revision, stamp);
            app.message(Msg::SelectHost(0), cx);
            assert_eq!(app.running_screen_names_for_hold(), ["web"], "the parked partial inventory overwrote the newer helper start");
            let running = RemoteScreenInfo { screen_id: "web".into(), name: "web".into(), running: true, ..Default::default() };
            app.message(Msg::Push(Box::new(ServerPush::ScreensUpdated(vec![running.clone()]))), cx);
            app.message(Msg::SelectHost(1), cx);
            let State::Live(live) = &mut app.connections.hosts.get_mut("box").unwrap().state else { panic!("host A is not parked") };
            let stamp = live.payload.snapshot.screens_helper_revision;
            live.screens.heard(FollowEvent::Gone { name: "web".into() }, false, cx);
            let review =
                RemoteScreenInfo { screen_id: "review@r1".into(), name: "review".into(), running: true, runtime: Some("/fixture/run".into()), tree_id: Some("other".into()), ..Default::default() };
            live.background(
                ServerPush::ScreenInventoryUpdated(ScreenInventory { screens: vec![running, review], complete: false, account_complete: false, account_unknown: Some(false), ..Default::default() }),
                cx,
            );
            assert_eq!(live.payload.snapshot.screens_helper_revision, stamp);
            app.message(Msg::SelectHost(0), cx);
            assert_eq!(app.running_screen_names_for_hold(), ["review@r1"], "the parked partial inventory revived web");
            use olo_armada_proto::{HostScreensUpdate, HostScreensUpdatePhase};
            let mut terminal = app.status.as_ref().unwrap().host_pieces.clone().unwrap();
            let previous_id = olo_armada_proto::new_id();
            terminal.screens_update = Some(HostScreensUpdate { id: olo_armada_proto::new_id(), release: "v2026.12.10".into(), phase: HostScreensUpdatePhase::Finished { reloaded: 1 } });
            app.message(Msg::Push(Box::new(ServerPush::HostPiecesUpdated(terminal.clone()))), cx);
            assert!(app.toast.is_some());
            app.message(Msg::SelectHost(1), cx);
            let State::Live(live) = &mut app.connections.hosts.get_mut("box").unwrap().state else { panic!("host A is not parked") };
            let mut previous = terminal.clone();
            previous.screens_update.as_mut().unwrap().id = previous_id;
            previous.screens_update.as_mut().unwrap().phase = HostScreensUpdatePhase::Failed { reason: "earlier failure".into() };
            live.background(ServerPush::HostPiecesUpdated(previous), cx);
            assert_eq!(live.payload.status.host_pieces.as_ref(), Some(&terminal), "a parked earlier update ID replaced the current receipt");
            let mut progress = terminal.clone();
            progress.screens_update.as_mut().unwrap().phase = HostScreensUpdatePhase::Updating { step: None, permille: None };
            live.background(ServerPush::HostPiecesUpdated(progress), cx);
            assert_eq!(live.payload.status.host_pieces.as_ref(), Some(&terminal), "parked progress regressed the terminal receipt accepted in the foreground");
            app.message(Msg::SelectHost(0), cx);
            assert_eq!(app.status.as_ref().unwrap().host_pieces.as_ref(), Some(&terminal));
            app.toast = None;
            app.message(Msg::Push(Box::new(ServerPush::HostPiecesUpdated(terminal))), cx);
            assert!(app.toast.is_none(), "the matching terminal push repeated the notice after foregrounding");
        });
        window.close();
    }

    #[test]
    fn issue209_parked_inventory_reconciles_only_proven_account_evidence() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("parked-inventory-support");
        let a = dir.join("a.sock");
        let b = dir.join("b.sock");
        let _a = host(&a, true, Vec::new(), Vec::new(), Vec::new());
        let _b = host(&b, true, Vec::new(), Vec::new(), Vec::new());
        for sock in [&a, &b] {
            crate::transport::test_roads::shell_answers(sock, |_| (true, "none\n".into()));
        }
        let window = window_of(vec![local("box", &a), local("spare", &b)]);
        let wait_for = |host| {
            let deadline = std::time::Instant::now() + WAIT;
            while !ask(&window, move |app, _| app.connected_host_id.as_deref() == Some(host)) {
                assert!(std::time::Instant::now() < deadline, "host {host} did not connect");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        wait_for("box");
        ask(&window, |app, cx| app.message(Msg::SelectHost(1), cx));
        wait_for("spare");
        ask(&window, |app, cx| {
            let State::Live(live) = &mut app.connections.hosts.get_mut("box").unwrap().state else { panic!("host A is not parked") };
            live.background(ServerPush::HostPiecesUpdated(HostPiecesStatus { can_update_running_screens: true, ..Default::default() }), cx);
            let web: HostScreen = serde_json::from_value(serde_json::json!({"name":"web", "state":"running", "width":1280, "height":800, "scale":1.0})).unwrap();
            live.screens.heard(FollowEvent::Screen { screen: Box::new(web.clone()) }, false, cx);
            let before = live.payload.snapshot.screens_helper_revision;
            live.background(ServerPush::ScreensUpdated(Vec::new()), cx);
            let unchanged = live.payload.snapshot.screens_helper_revision == before;
            app.message(Msg::SelectHost(0), cx);
            let unproven_kept = app.running_screen_names_for_hold() == ["web"];
            app.message(Msg::SelectHost(1), cx);
            let State::Live(live) = &mut app.connections.hosts.get_mut("box").unwrap().state else { panic!("host A is not parked") };
            live.background(ServerPush::HostPiecesUpdated(HostPiecesStatus::default()), cx);
            live.screens.heard(FollowEvent::Screen { screen: Box::new(web) }, false, cx);
            live.background(ServerPush::ScreenInventoryUpdated(ScreenInventory { complete: true, account_complete: true, ..Default::default() }), cx);
            app.message(Msg::SelectHost(0), cx);
            let proven_reconciled = app.running_screen_names_for_hold().is_empty() && app.screen_completeness.inventory_supported;
            app.message(Msg::SelectHost(1), cx);
            assert!(!app.screen_completeness.inventory_supported, "host B inherited host A's inventory support");
            let State::Live(live) = &mut app.connections.hosts.get_mut("box").unwrap().state else { panic!("host A is not parked") };
            let web: HostScreen = serde_json::from_value(serde_json::json!({"name":"web", "state":"running", "width":1280, "height":800, "scale":1.0})).unwrap();
            live.screens.heard(FollowEvent::Screen { screen: Box::new(web) }, false, cx);
            live.background(ServerPush::ScreensUpdated(Vec::new()), cx);
            app.message(Msg::SelectHost(0), cx);
            assert!(app.screen_completeness.inventory_supported && app.running_screen_names_for_hold().is_empty(), "a complete push lost proven account inventory support after parking");
            assert!(unchanged && unproven_kept && proven_reconciled, "parked unproven stamp unchanged={unchanged}, helper kept={unproven_kept}, modern account reconciled={proven_reconciled}");
        });
        window.close();
    }
}

#[cfg(test)]
impl Connections {
    pub(super) fn set_test_book(&mut self, host_id: &str, live: bool, projects: Vec<Arc<olo_armada_proto::helm::Project>>) {
        let slot = self.hosts.get_mut(host_id).unwrap();
        slot.book.live = live;
        slot.book.projects = projects;
    }
}

#[cfg(test)]
mod fix2_tests {
    use super::*;

    #[test]
    fn dial_lands_post_subscribe_daemon_status_after_hello() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = crate::test_dir::TestDir::new("dial-post-sub-status");
        let sock = dir.join("host.sock");
        let status_calls = Arc::new(AtomicUsize::new(0));
        let sc = status_calls.clone();
        let _asked = crate::projects::test_host::serve(&sock, move |req| {
            let mut st_hello = crate::projects::test_host::status(true);
            st_hello.system_elevation = true;
            let mut st_after = crate::projects::test_host::status(true);
            st_after.system_elevation = false;
            let trees = vec![crate::projects::test_host::project("site", "Site", 0)];
            Ok(match req {
                Request::Hello { .. } => ResponseData::Hello { status: st_hello, profile: Default::default(), trees, presence: Vec::new(), queued_notifications: Vec::new() },
                Request::DaemonStatus => {
                    sc.fetch_add(1, Ordering::SeqCst);
                    ResponseData::DaemonStatus(st_after)
                }
                Request::TreeList => ResponseData::Trees(trees),
                Request::AgentList { .. } => ResponseData::Agents(Vec::new()),
                Request::BoardGet { .. } => ResponseData::Board(Vec::new()),
                Request::JobList { .. } => ResponseData::Jobs(Vec::new()),
                Request::SlotList => ResponseData::Slots(Vec::new()),
                Request::LockList => ResponseData::Locks(Vec::new()),
                Request::VaultList { .. } => ResponseData::VaultSnapshot(VaultSnapshot { tree_id: "site".into(), ..Default::default() }),
                Request::PinList { .. } => ResponseData::Pins(Vec::new()),
                Request::PoolStatus => ResponseData::PoolStatus(Default::default()),
                Request::ProviderList => ResponseData::Providers(Vec::new()),
                Request::AgyAuthStatus => ResponseData::AgyAuthStatus(Default::default()),
                Request::ScreenList => ResponseData::Screens(Vec::new()),
                Request::PresenceList => ResponseData::Presence(Vec::new()),
                _ => ResponseData::Ok,
            })
        });
        let entry: HostEntry = serde_json::from_value(serde_json::json!({"id":"A","label":"Studio","address":"local","socket_path":sock})).unwrap();
        let user = LocalUserConfig { handle: "dana".into(), ..Default::default() };
        let sign_in = transport::SignIn::default();
        let payload = dial(entry, user, &sign_in, Some("site".into()), None, false, &Notices::default()).expect("dial succeeds");
        assert!(status_calls.load(Ordering::SeqCst) >= 1, "dial must read post-subscribe DaemonStatus");
        assert!(!payload.status.system_elevation, "dial must use authoritative post-subscribe DaemonStatus");
    }

    fn preview_host(
        sock: &std::path::Path,
        first_listing: impl FnOnce() -> bool + Send + 'static,
        queued: impl Fn() -> Vec<olo_armada_proto::QueuedNotification> + Send + Sync + 'static,
    ) -> std::sync::mpsc::Receiver<Request> {
        let first = std::sync::Mutex::new(Some(first_listing));
        crate::projects::test_host::serve(sock, move |req| {
            let mut st = crate::projects::test_host::status(true);
            st.helm_preview = olo_armada_proto::helm_preview::VERSION;
            let trees = vec![crate::projects::test_host::project("site", "Site", 1)];
            let ag: AgentView = serde_json::from_value(serde_json::json!({
                "agent_id": "id-a", "handle": "lead", "tree_id": "site", "cli": CliKind::Claude,
                "cwd": "/tmp/site", "state": AgentState::Working, "has_pty": true, "pty_id": "p1", "updated_at": 100
            }))
            .unwrap();
            Ok(match req {
                Request::Hello { .. } => ResponseData::Hello { status: st, profile: Default::default(), trees, presence: Vec::new(), queued_notifications: queued() },
                Request::ProfileGet { .. } => ResponseData::Profile(Default::default()),
                Request::ActivityList { .. } => ResponseData::Activity(Default::default()),
                Request::DaemonStatus => ResponseData::DaemonStatus(st),
                Request::TreeList => {
                    let admit = first.lock().unwrap().take();
                    if admit.is_some_and(|admit| !admit()) {
                        return Err(("busy".into(), "Try again".into()));
                    }
                    ResponseData::Trees(trees)
                }
                Request::AgentList { .. } => ResponseData::Agents(vec![ag]),
                Request::BoardGet { .. } => ResponseData::Board(Vec::new()),
                Request::JobList { .. } => ResponseData::Jobs(Vec::new()),
                Request::SlotList => ResponseData::Slots(Vec::new()),
                Request::LockList => ResponseData::Locks(Vec::new()),
                Request::VaultList { .. } => ResponseData::VaultSnapshot(VaultSnapshot { tree_id: "site".into(), ..Default::default() }),
                Request::PinList { .. } => ResponseData::Pins(Vec::new()),
                Request::PoolStatus => ResponseData::PoolStatus(Default::default()),
                Request::ProviderList => ResponseData::Providers(Vec::new()),
                Request::AgyAuthStatus => ResponseData::AgyAuthStatus(Default::default()),
                Request::ScreenList => ResponseData::Screens(Vec::new()),
                Request::PresenceList => ResponseData::Presence(Vec::new()),
                _ => ResponseData::Ok,
            })
        })
    }

    /// The daemon may miss the app's receipt and offer the same messages
    /// on the next visit. Keep one copy and acknowledge the whole page.
    #[test]
    fn a_lost_notice_receipt_keeps_the_app_copy_once() {
        use crate::projects::test_host::{WAIT, listen, status};
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let dir = crate::test_dir::TestDir::new("notice-receipt");
        let sock = dir.join("host.sock");
        let (report, received) = std::sync::mpsc::channel();
        let _host = listen(UnixListener::bind(&sock).unwrap(), move |listener| {
            for page in [vec![1u64, 3], vec![1, 3, 5]] {
                let (mut terminal, _) = listener.accept().unwrap();
                let (_lists, _) = listener.accept().unwrap();
                terminal.set_read_timeout(Some(WAIT)).unwrap();
                terminal.set_write_timeout(Some(WAIT)).unwrap();
                let mut input = BufReader::new(terminal.try_clone().unwrap()).lines();
                let mut read = || serde_json::from_str::<serde_json::Value>(&input.next().unwrap().unwrap()).unwrap();
                let hello = read();
                if hello["caller"]["notice_receipt"] != serde_json::json!([]) {
                    report.send(hello).unwrap();
                    return;
                }
                let queued_notifications = page
                    .into_iter()
                    .map(|id| olo_armada_proto::QueuedNotification { id, ts: 10, tree_id: "site".into(), handle: None, title: "Site".into(), body: "ready".into(), urgent: false })
                    .collect();
                let data = ResponseData::Hello { status: status(true), profile: Default::default(), trees: vec![], presence: vec![], queued_notifications };
                let reply = olo_armada_proto::RpcReply::ok(hello["id"].as_u64().unwrap(), data);
                writeln!(terminal, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
                report.send(read()).unwrap();
                // Disconnect before the app can tell whether its receipt arrived.
            }
        });
        let host: HostEntry = serde_json::from_value(serde_json::json!({"id":"A","label":"Studio","address":"local","socket_path":sock})).unwrap();
        let user = LocalUserConfig { handle: "dana".into(), ..Default::default() };
        let notices = Notices::default();
        for (all, fresh) in [(vec![1u64, 3], vec![1, 3]), (vec![1, 3, 5], vec![5])] {
            assert!(dial(host.clone(), user.clone(), &transport::SignIn::default(), Some("site".into()), None, false, &notices).is_err());
            let receipt = received.recv_timeout(WAIT).unwrap();
            assert_eq!(receipt["request"]["method"], "daemon_status");
            assert_eq!(receipt["caller"]["notice_receipt"], serde_json::json!(all));
            let page = std::mem::take(&mut *notices.pending.lock().unwrap());
            assert_eq!(page.into_iter().map(|n| n.id).collect::<Vec<_>>(), fresh);
        }
    }

    #[test]
    fn set_up_leaves_queued_notices_for_the_next_connection() {
        let dir = crate::test_dir::TestDir::new("setup-notices");
        let sock = dir.join("host.sock");
        let notice = olo_armada_proto::QueuedNotification { id: 7, ts: 0, tree_id: "site".into(), handle: Some("lead".into()), title: "Site".into(), body: "ready".into(), urgent: false };
        let waiting = std::sync::Mutex::new(Some(notice));
        let _asked = preview_host(
            &sock,
            || true,
            move || {
                let Some(notice) = waiting.lock().unwrap().take() else { return Vec::new() };
                // One more than the daemon's limit. Keep the oldest 200.
                (7..=207).map(|id| olo_armada_proto::QueuedNotification { id, ..notice.clone() }).collect()
            },
        );
        let host: HostEntry = serde_json::from_value(serde_json::json!({"id":"A","label":"Studio","address":"local","socket_path":sock})).unwrap();
        let user = LocalUserConfig { handle: "dana".into(), ..Default::default() };

        drop(ArmadaConn::verify_setup(&host, &user).expect("Set Up verifies the host"));
        let connect = || {
            let notices = Notices::default();
            let _connected = dial(host.clone(), user.clone(), &transport::SignIn::default(), Some("site".into()), None, false, &notices).unwrap();
            notices.pending.into_inner().unwrap()
        };
        let first = connect();
        assert!(matches!(first.first(), Some(n) if n.id == 7 && n.body == "ready"), "Set Up took the notice");
        assert_eq!(first.iter().map(|n| n.id).collect::<Vec<_>>(), (7..=206).collect::<Vec<_>>());
        assert!(connect().is_empty(), "the app got the notice twice");
    }

    #[test]
    fn a_queued_notice_follows_its_host_once_and_uses_the_agent_now_in_front() {
        notice_after_switch(false, Listing::Ready);
    }

    #[test]
    fn a_queued_notice_never_follows_a_change_of_user() {
        notice_after_switch(true, Listing::Ready);
    }

    #[test]
    fn a_queued_notice_survives_a_failed_listing_for_the_same_user() {
        notice_after_switch(false, Listing::Refused);
    }

    #[test]
    fn a_queued_notice_from_a_failed_listing_never_follows_a_change_of_user() {
        notice_after_switch(true, Listing::Refused);
    }

    #[test]
    fn a_queued_notice_survives_reconnecting_while_the_first_listing_is_pending() {
        notice_after_switch(false, Listing::Reconnect);
    }

    #[derive(Clone, Copy)]
    enum Listing {
        Ready,
        Refused,
        Reconnect,
    }

    fn notice_after_switch(change_user: bool, listing: Listing) {
        use crate::projects::test_host::{WAIT, ask};
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("queued-host-notice");
        let (a, b) = (dir.join("a.sock"), dir.join("b.sock"));
        let (asked, entered) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let gate = std::sync::Mutex::new(Some(wait));
        let (listing_started, pending) = std::sync::mpsc::channel();
        let (finish, held) = std::sync::mpsc::channel();
        let first_listing = move || {
            if matches!(listing, Listing::Reconnect) {
                listing_started.send(()).unwrap();
                held.recv_timeout(WAIT).expect("release the first listing");
            }
            !matches!(listing, Listing::Refused)
        };
        let first = preview_host(&a, first_listing, move || {
            let Some(wait) = gate.lock().unwrap().take() else { return Vec::new() };
            asked.send(()).unwrap();
            wait.recv_timeout(WAIT).expect("release the first host");
            let notice =
                |tree: &str, id| olo_armada_proto::QueuedNotification { id, ts: 0, tree_id: tree.into(), handle: Some("lead".into()), title: tree.into(), body: "ready".into(), urgent: false };
            vec![notice("site", 1), notice("garden", 2)]
        });
        let _second = preview_host(&b, || true, Vec::new);
        let host = |id: &str, sock: &std::path::Path| serde_json::from_value(serde_json::json!({"id":id,"label":id,"address":"local","socket_path":sock})).unwrap();
        let config =
            ClientConfig { active_host_id: Some("A".into()), hosts: vec![host("A", &a), host("B", &b)], user: LocalUserConfig { handle: "dana".into(), ..Default::default() }, ..Default::default() };
        let window = open_window(WindowOptions::new("Queued notices", 1060., 680.), move |cx| ArmadaApp::with_config(None, config, cx));
        entered.recv_timeout(WAIT).expect("the first host received Hello");
        ask(&window, |app, cx| app.connect_host("B", cx));
        release.send(()).unwrap();
        if matches!(listing, Listing::Reconnect) {
            pending.recv_timeout(WAIT).expect("the host received the listing request after Hello");
            ask(&window, |app, cx| {
                app.disconnect_host("A", cx);
                app.retry_for_visit("A", cx);
            });
            finish.send(()).unwrap();
        }
        let both_hosts = || {
            let until = Instant::now() + WAIT;
            while !ask(&window, |app, _| app.connected_host_id.as_deref() == Some("B") && app.connections.route("A").is_some()) {
                assert!(Instant::now() < until, "waiting for both private hosts");
            }
        };
        both_hosts();
        if !matches!(listing, Listing::Ready) {
            // A canceled listing may finish after the replacement dial.
            let until = Instant::now() + WAIT;
            let mut lists = 0;
            while lists < 2 {
                if matches!(first.recv_timeout(until.saturating_duration_since(Instant::now())).expect("the app retried the listing"), Request::TreeList) {
                    lists += 1;
                }
            }
        }
        if change_user {
            ask(&window, |app, cx| {
                let user = LocalUserConfig { handle: "sam".into(), ..Default::default() };
                app.message(Msg::HostsUpdated(app.config.hosts.clone(), Some("B".into()), user, crate::host_dialog::Change::Save), cx);
            });
            both_hosts();
        }
        let (before, shown, tree, agent, again, live) = ask(&window, |app, cx| {
            let notice = |app: &ArmadaApp| app.toast.as_ref().map(|(text, _)| text.clone()).filter(|line| line.starts_with("site: ") || line.starts_with("garden: "));
            let before = notice(app);
            app.connect_host("A", cx);
            let shown = notice(app);
            let tree = app.active_tree.clone();
            let agent = app.agent_in_front().map(str::to_owned);
            app.connect_host("B", cx);
            app.connect_host("A", cx);
            let again = notice(app);
            let fresh = olo_armada_proto::QueuedNotification { id: 3, ts: 0, tree_id: "garden".into(), handle: Some("lead".into()), title: "garden".into(), body: "done".into(), urgent: false };
            let generation = app.connections.generation("A").unwrap();
            app.message(Msg::HostPush("A".into(), generation, Box::new(ServerPush::Notification(fresh))), cx);
            (before, shown, tree, agent, again, notice(app))
        });
        window.close();
        assert_eq!(tree.as_deref(), Some("site"));
        assert_eq!(agent.as_deref(), Some("lead"));
        assert_eq!(before, None, "A's notices appeared on B");
        assert_eq!(shown.as_deref(), (!change_user).then_some("garden: ready"), "the notice belongs to the first user and the other project's lead");
        assert_eq!(again, None, "returning to A repeated a notice");
        assert_eq!(live.as_deref(), Some("garden: done"), "the next live notice was missed");
    }

    #[test]
    fn hidden_window_keeps_foreground_preview_hidden_across_trees_and_present() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("hidden-preview-shown");
        let sock = dir.join("host.sock");
        let _asked = preview_host(&sock, || true, Vec::new);
        let entry: HostEntry = serde_json::from_value(serde_json::json!({"id":"A","label":"Studio","address":"local","socket_path":sock})).unwrap();
        let config = ClientConfig { active_host_id: Some("A".into()), hosts: vec![entry], user: LocalUserConfig { handle: "dana".into(), ..Default::default() }, ..Default::default() };
        let window = open_window(WindowOptions::new("Hidden Preview", 1060., 680.), move |cx| ArmadaApp::with_config(None, config, cx));
        // Wait until host A is connected and live with `lead`.
        let deadline = Instant::now() + crate::projects::test_host::WAIT;
        loop {
            let ready = crate::projects::test_host::ask(&window, |app, _| {
                app.connected_host_id.as_deref() == Some("A") && app.agents.iter().any(|a| a.handle == "lead")
            });
            if ready {
                break;
            }
            assert!(Instant::now() < deadline, "host A did not connect");
            std::thread::sleep(Duration::from_millis(20));
        }
        let (shown_hidden, shown_visible) = crate::projects::test_host::ask(&window, |app, cx| {
            app.connections.set_test_book("A", true, Vec::new());
            app.selected_agent = Some("lead".into());
            app.tab = MainTab::Agent;
            app.sync_previews("A", cx);
            app.window_shown(false, cx);
            // Simulate TreesUpdated / Present triggering sync_previews while window is hidden.
            app.sync_previews("A", cx);
            let while_hidden = app.connections.hosts.get("A").and_then(|h| match &h.state {
                State::Live(live) => live.pictures.as_ref().and_then(|p| p.shown()),
                _ => None,
            });
            app.window_shown(true, cx);
            let after_shown = app.connections.hosts.get("A").and_then(|h| match &h.state {
                State::Live(live) => live.pictures.as_ref().and_then(|p| p.shown()),
                _ => None,
            });
            (while_hidden, after_shown)
        });
        window.close();
        assert!(shown_hidden.is_none(), "sync_previews must keep shown=None while window is hidden");
        assert!(shown_visible.is_some(), "window_shown(true) must restore shown preview");
    }
}
