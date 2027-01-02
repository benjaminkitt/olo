//! Desktop activation reserves known destinations and query-only forms
//! for sessions, saved hosts and what another program asks to see.
//! Tracker owns other rex://HOST/PATH links.
use super::*;
use crate::ui::host_actions::saved::{self, HostAction};
use olo_rex_manage::open::Request;
use std::{
    collections::VecDeque,
    path::Component,
    sync::atomic::{AtomicBool, Ordering},
};
use tokio::sync::Notify;

const MAX_REQUESTS: usize = 16;
const MAX_FOLDERS: usize = 64;
const LIMIT: usize = 4096;
const STARTUP: Duration = Duration::from_secs(30);
const BAD_LINK: &str = "This Rex session link is incomplete or invalid.";
const CHANGED: &str = "The linked Rex session, tab or pane is no longer available.";

#[derive(Debug, PartialEq, Eq)]
enum Activation {
    Server,
    Preferences(Option<&'static str>),
    Pairing,
    Diagnostics,
    Host { id: String, action: HostAction },
    Session(SessionLink),
    Folders(Vec<PathBuf>),
    Show(Option<Place>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SessionLink {
    instance: String,
    session: String,
    window: Option<String>,
    block: Option<String>,
}

fn no_host() -> &'static str {
    olo_kit::tr!("The host you asked for isn’t in Olo Rex Client.")
}

/// What another program of the desktop asks to see (`rex://show`). It
/// can be shown and nothing more. No host is connected for it, nothing
/// starts and nothing is typed.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Place {
    host: String,
    session: Option<String>,
    block: Option<String>,
}

fn identifier(value: &str) -> bool {
    (1..=256).contains(&value.len()) && !matches!(value, "." | "..") && value.bytes().all(|b| b.is_ascii_alphanumeric() || b":._~-".contains(&b))
}

fn parse(raw: &str) -> Result<Option<Activation>, String> {
    match raw {
        "rex://settings/server" => return Ok(Some(Activation::Server)),
        "rex://settings" => return Ok(Some(Activation::Preferences(None))),
        "rex://pairing" => return Ok(Some(Activation::Pairing)),
        "rex://diagnostics" => return Ok(Some(Activation::Diagnostics)),
        "rex://show" => return Ok(Some(Activation::Show(None))),
        _ => {}
    }
    if let Some(path) = raw.strip_prefix("rex://settings/") {
        let setting = crate::settings::otalk::SETTINGS.iter().find(|s| s.id.strip_prefix("client.setting.") == Some(path));
        return Ok(setting.map(|s| Activation::Preferences(Some(s.id))));
    }
    if let Some(query) = raw.strip_prefix("rex://host?") {
        const INVALID: &str = "This saved host link is incomplete or invalid.";
        if raw.len() > LIMIT || query.split('&').any(str::is_empty) {
            return Err(INVALID.into());
        }
        let (mut id, mut action) = (None, None);
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            match key.as_ref() {
                "host_id" if id.is_none() && value != "local" && identifier(&value) => id = Some(value.into_owned()),
                "action" if action.is_none() => {
                    action = Some(match value.as_ref() {
                        "edit" => HostAction::Edit,
                        "connect" => HostAction::Connect,
                        _ => return Err(INVALID.into()),
                    });
                }
                _ => return Err(INVALID.into()),
            }
        }
        return Ok(Some(Activation::Host { id: id.ok_or(INVALID)?, action: action.ok_or(INVALID)? }));
    }
    if let Some(query) = raw.strip_prefix("rex://show?") {
        const INVALID: &str = "This Rex link is incomplete or invalid.";
        if raw.len() > LIMIT || query.split('&').any(str::is_empty) {
            return Err(INVALID.into());
        }
        let (mut host, mut session, mut block) = (None, None, None);
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            let (slot, valid) = match key.as_ref() {
                // A host can go by its label.
                "host" => (&mut host, !value.is_empty() && !value.contains(char::is_control)),
                "session" => (&mut session, identifier(&value)),
                "block" => (&mut block, identifier(&value)),
                _ => return Err(INVALID.into()),
            };
            if slot.is_some() || !valid {
                return Err(INVALID.into());
            }
            *slot = Some(value.into_owned());
        }
        if block.is_some() && session.is_none() {
            return Err(INVALID.into());
        }
        return Ok(Some(Activation::Show(Some(Place { host: host.ok_or(INVALID)?, session, block }))));
    }
    let Some(query) = raw.strip_prefix("rex://session?") else { return Ok(None) };
    if raw.len() > LIMIT || query.split('&').any(str::is_empty) {
        return Err(BAD_LINK.into());
    }
    let (mut instance, mut session, mut window, mut block) = (None, None, None, None);
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        let slot = match key.as_ref() {
            "instance_id" => &mut instance,
            "session_id" => &mut session,
            "window_id" => &mut window,
            "block_id" => &mut block,
            _ => return Err(BAD_LINK.into()),
        };
        if slot.is_some() || !identifier(&value) {
            return Err(BAD_LINK.into());
        }
        *slot = Some(value.into_owned());
    }
    Ok(Some(Activation::Session(SessionLink { instance: instance.ok_or(BAD_LINK)?, session: session.ok_or(BAD_LINK)?, window, block })))
}

fn folders(paths: Vec<PathBuf>) -> Result<Activation, String> {
    if !(1..=MAX_FOLDERS).contains(&paths.len()) {
        return Err("Choose between 1 and 64 folders.".into());
    }
    if !paths.iter().all(|path| {
        path.is_absolute()
            && path.as_os_str().len() <= LIMIT
            && path.to_str().is_some_and(|s| !s.contains(char::is_control))
            && path.components().all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
    }) {
        return Err("Choose local folders by their full paths.".into());
    }
    Ok(Activation::Folders(paths))
}

impl crate::HostedRex {
    /// Match the same set of destinations on cold launch and when
    /// forwarding a request to another workspace in this profile.
    pub fn accepts_link(raw: &str) -> Result<bool, String> {
        parse(raw).map(|target| target.is_some())
    }

    /// What a link asks for, as any program of the desktop can ask for it.
    /// This is for a launch that goes to the standalone client, which takes
    /// no links.
    pub(crate) fn request(raw: &str) -> Request {
        let Ok(Some(Activation::Show(place))) = parse(raw) else { return Request::Link(raw.to_owned()) };
        let Some(Place { host, session, block }) = place else { return Request::Client };
        let key = host.strip_prefix(crate::hub::KEY_AUTHORITY).map(str::to_owned);
        match (key, session, block) {
            (Some(host), Some(session), Some(block)) => Request::Pane { host, session, block },
            (Some(host), Some(session), None) => Request::Session { host, session },
            _ => Request::Host { host },
        }
    }

    /// Queue an activation from the trusted launcher. False leaves the URI
    /// with its existing handler. Only an accepted link calls done.
    pub fn activate_link(raw: &str, done: impl FnOnce(Result<(), String>) + Send + 'static) -> Result<bool, String> {
        let Some(target) = parse(raw)? else { return Ok(false) };
        enqueue(target, Box::new(done))?;
        Ok(true)
    }

    /// Show a pane of this computer in this client's own workspace, for
    /// the agent's terminal in Ask for a Change. That window belongs to
    /// this process and can outlast every workspace.
    pub async fn show_pane(session: &str, block: &str) -> Result<(), String> {
        // With no window open, a request waits for a launch to bring one.
        if !wins().map.values().any(|w| w.role == WinRole::Workspace && w.handle.is_open()) {
            new_workspace().await?;
        }
        let place = Place { host: "id:local".into(), session: Some(session.to_owned()), block: Some(block.to_owned()) };
        let (done, shown) = oneshot::channel();
        enqueue(
            Activation::Show(Some(place)),
            Box::new(move |result| {
                let _ = done.send(result);
            }),
        )?;
        shown.await.map_err(|_| CHANGED)?
    }

    /// The launcher supplies absolute paths on this computer. A worker
    /// checks them all before creating the first tab.
    pub fn open_folders(paths: Vec<PathBuf>) -> Result<(), String> {
        enqueue(
            folders(paths)?,
            Box::new(|result| {
                if let Err(e) = result {
                    widgets::open_app_alert("Open Folders in Rex", "warning", &e, &["OK"], |_| {});
                }
            }),
        )
    }
}

/// What `olo-rex` does for another program of the desktop.
impl RexWindow {
    /// Bring the workspaces forward as they are, or open one.
    pub(crate) fn come_forward() {
        match crate::ui::workspace() {
            Some(window) => olo_kit::raise_app(&window),
            None => open_workspace_window(None),
        }
    }

    /// Show the host that `name` names, by its label or its key.
    pub(crate) fn show_host(name: &str, launch: LaunchTarget) {
        let key = crate::files_sock::host_asked(&the_hub().state.lock().unwrap_or_else(|e| e.into_inner()), name);
        Self::go_to(Target::Host(key.unwrap_or_else(|| name.to_owned())), launch);
    }

    /// Go where a launch asks. If this client no longer has the host, the
    /// workspace comes forward where it was and says so.
    pub(crate) fn go_to(target: Target, launch: LaunchTarget) {
        let (Target::Host(host) | Target::Session { host_key: host, .. } | Target::Pane(BlockKey { host_key: host, .. })) = &target;
        let here = the_hub().state.lock().unwrap_or_else(|e| e.into_inner()).hosts.contains_key(host);
        if launch == LaunchTarget::Existing {
            if here {
                return show_target(target, None);
            }
            Self::come_forward();
        }
        // A new workspace opens in front already. Another activation can
        // hide the host key question that opened alongside it.
        if let Some(window) = crate::ui::workspace() {
            window.messenger().send(if here { WinMsg::StartAt(target) } else { WinMsg::Said(no_host().into()) });
        }
    }
}

impl Place {
    /// What is there now that comes nearest to this place. None: this
    /// client has no such host.
    fn nearest(&self, state: &HubState) -> Option<Target> {
        let key = crate::files_sock::host_asked(state, &self.host)?;
        let host = state.hosts.get(&key)?;
        let connected = host.conn_state == HostConnState::Connected;
        // (A host that isn't connected may still have the session.)
        let Some(session) = self.session.as_ref().filter(|id| !connected || host.session_summaries.iter().any(|s| s.session_id == **id)) else { return Some(Target::Host(key)) };
        let shown = |block: &String| host.sessions.get(session)?.find_block(block).filter(|(_, _, pane)| pane.availability.as_ref().is_none_or(|a| a.is_ready()));
        Some(match self.block.as_ref().filter(|block| connected && shown(block).is_some()) {
            Some(block) => Target::Pane(BlockKey { host_key: key, session_id: session.clone(), block_id: block.clone() }),
            None => Target::Session { host_key: key, session_id: session.clone() },
        })
    }

    /// Whether the host has yet to say if the pane is there.
    fn unsettled(&self, state: &HubState) -> bool {
        let (Some(session), Some(_)) = (&self.session, &self.block) else { return false };
        let Some(host) = crate::files_sock::host_asked(state, &self.host).and_then(|key| state.hosts.get(&key)) else { return false };
        match host.conn_state {
            HostConnState::Connecting | HostConnState::Reconnecting { .. } => true,
            HostConnState::Connected => host.session_summaries.iter().any(|s| s.session_id == *session) && !host.sessions.contains_key(session),
            _ => false,
        }
    }
}

impl SessionLink {
    fn encode(&self) -> Result<String, String> {
        let fields = [("instance_id", Some(self.instance.as_str())), ("session_id", Some(self.session.as_str())), ("window_id", self.window.as_deref()), ("block_id", self.block.as_deref())];
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        for (key, value) in fields {
            if let Some(value) = value {
                if !identifier(value) {
                    return Err(BAD_LINK.into());
                }
                query.append_pair(key, value);
            }
        }
        Ok(format!("rex://session?{}", query.finish()))
    }
}

fn pane_link(state: &HubState, key: &BlockKey) -> Result<String, String> {
    let host = state.hosts.get(&key.host_key).ok_or(CHANGED)?;
    let control = host.control.as_ref().ok_or(CHANGED)?;
    let instance = control.capabilities().instance_id().or_else(|| host.server_status.as_ref().map(|s| s.instance_id.clone())).ok_or(CHANGED)?;
    let view = host.sessions.get(&key.session_id).ok_or(CHANGED)?;
    let (tab, _, _) = view.find_block(&key.block_id).ok_or(CHANGED)?;
    let link = SessionLink { instance, session: key.session_id.clone(), window: Some(tab.window_id.clone()), block: Some(key.block_id.clone()) };
    // A second connection to the same server makes the return route ambiguous.
    let destination = locate(state, &link)?.ok_or(CHANGED)?;
    if destination.host != key.host_key || !destination.control.same_connection(control) {
        return Err(CHANGED.into());
    }
    link.encode()
}

pub(in crate::ui) fn current_pane_link(view: &RexWindow) -> Result<String, String> {
    let key = view.current_destination().and_then(|target| target.block()).ok_or(CHANGED)?;
    let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
    pane_link(&state, &key)
}

type Done = Box<dyn FnOnce(Result<(), String>) + Send>;
struct Pending {
    target: Activation,
    done: Done,
    since: Instant,
}

static QUEUE: std::sync::Mutex<VecDeque<Pending>> = std::sync::Mutex::new(VecDeque::new());
static PENDING: AtomicBool = AtomicBool::new(false);
static RUNNING: AtomicBool = AtomicBool::new(false);
static CHANGED_STATE: Notify = Notify::const_new();

fn enqueue(target: Activation, done: Done) -> Result<(), String> {
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if queue.len() >= MAX_REQUESTS {
        return Err("Rex has too many pending requests. Try again after the current ones finish.".into());
    }
    queue.push_back(Pending { target, done, since: Instant::now() });
    PENDING.store(true, Ordering::Release);
    drop(queue);
    changed();
    Ok(())
}

// Startup, workspace publication and connection changes all arrive on
// existing event paths. A pending request waits without a refresh loop.
pub(in crate::ui) fn changed() {
    if !PENDING.load(Ordering::Acquire) || crate::alternate::profile().is_none() {
        return;
    }
    if RUNNING.swap(true, Ordering::AcqRel) {
        CHANGED_STATE.notify_one();
        return;
    }
    let Some(hub) = app_hub() else {
        RUNNING.store(false, Ordering::Release);
        return;
    };
    hub.rt.spawn(async {
        loop {
            let next = {
                let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                let Some(next) = queue.pop_front() else {
                    PENDING.store(false, Ordering::Release);
                    RUNNING.store(false, Ordering::Release);
                    break;
                };
                next
            };
            let deadline = STARTUP.saturating_sub(next.since.elapsed());
            let outcome = match tokio::time::timeout(deadline, wait_for(&next.target)).await {
                Ok(Ok(ready)) => dispatch(ready, next.target).await,
                Ok(Err(e)) => Err(e),
                Err(_) => Err("Rex couldn’t find the requested workspace or connection in time.".into()),
            };
            (next.done)(outcome);
        }
    });
}

struct Located {
    host: String,
    instance: u64,
    control: olo_rex_client::ControlClient,
    view: olo_rex_client::SessionView,
    tab: String,
}

fn tab_for(link: &SessionLink, view: &olo_rex_client::SessionView) -> Result<String, String> {
    if view.session_id != link.session {
        return Err(CHANGED.into());
    }
    let tab = if let Some(block) = &link.block {
        let (window, _, info) = view.find_block(block).ok_or(CHANGED)?;
        if info.availability.as_ref().is_some_and(|a| !a.is_ready()) {
            return Err("The linked pane is unavailable.".into());
        }
        window
    } else if let Some(id) = &link.window {
        view.windows.iter().find(|w| &w.window_id == id).ok_or(CHANGED)?
    } else {
        view.active_window().or_else(|| view.windows.first()).ok_or(CHANGED)?
    };
    if link.window.as_ref().is_some_and(|id| id != &tab.window_id) {
        return Err(CHANGED.into());
    }
    Ok(tab.window_id.clone())
}

fn locate(state: &HubState, link: &SessionLink) -> Result<Option<Located>, String> {
    let mut connecting = false;
    let mut disconnected = false;
    let mut connected = false;
    let mut matched = false;
    let mut found = None;
    for host in state.hosts.values() {
        if host.conn_state != HostConnState::Connected {
            connecting |= matches!(host.conn_state, HostConnState::Connecting | HostConnState::Reconnecting { .. });
            disconnected |= host.conn_state == HostConnState::Disconnected;
            continue;
        }
        let Some(control) = host.control.as_ref().filter(|c| !c.is_closed()) else { continue };
        connected = true;
        let status = host.server_status.as_ref().map(|s| s.instance_id.as_str()).filter(|s| !s.is_empty());
        let actual = control.capabilities().instance_id();
        if status.or(actual.as_deref()) != Some(link.instance.as_str()) || actual.as_ref().is_some_and(|id| id != &link.instance) {
            continue;
        }
        if matched {
            return Err("More than one connection matches this Rex link.".into());
        }
        matched = true;
        let Some(view) = host.sessions.get(&link.session) else {
            if !host.session_summaries.iter().any(|s| s.session_id == link.session) {
                return Err(CHANGED.into());
            }
            continue;
        };
        found = Some(Located { host: host.key.clone(), instance: host.host_instance_id, control: control.clone(), view: view.clone(), tab: tab_for(link, view)? });
    }
    if !matched && !connecting && (connected || !disconnected) {
        return Err(CHANGED.into());
    }
    Ok(found)
}

fn local_ready(state: &HubState) -> Result<bool, String> {
    let host = state.hosts.get("local").ok_or("Rex has no local server.")?;
    if !host.is_local {
        return Err("Rex can only open desktop folders on this computer.".into());
    }
    if let HostConnState::Error(reason) = &host.conn_state {
        return Err(reason.clone());
    }
    Ok(host.conn_state == HostConnState::Connected && host.control.as_ref().is_some_and(|c| !c.is_closed()))
}

struct Ready {
    id: WinId,
    window: WindowHandle<RexWindow>,
    linked: Option<Located>,
}

fn workspace(linked: Option<Located>) -> Option<Ready> {
    let last = automation::last_activated();
    let registry = wins();
    let (&id, win) = registry
        .map
        .iter()
        .filter(|(_, w)| {
            w.role == WinRole::Workspace
                && w.selection.pinned.as_ref().is_none_or(|pin| linked.as_ref().is_some_and(|l| pin.location() == (l.host.as_str(), l.view.session_id.as_str()) && pin.tab() == l.tab))
        })
        .min_by_key(|(id, w)| (w.selection.pinned.is_none(), !w.selection.active, **id != last, **id))?;
    Some(Ready { id, window: win.handle.clone(), linked })
}

async fn new_workspace() -> Result<(), String> {
    let (opened, window) = oneshot::channel();
    let mut request = crate::NewWorkspace::restore(None);
    request.opened = Some(opened);
    olo_kit::proxy().send(request);
    window.await.map(|_| ()).map_err(|_| "The workspace closed before it appeared.".into())
}

async fn wait_for(activation: &Activation) -> Result<Ready, String> {
    if matches!(activation, Activation::Host { .. }) {
        crate::ui::sign_in::wait_for_desktop().await;
    }
    let mut raised = None;
    loop {
        let changed = CHANGED_STATE.notified();
        let ready = {
            let hub = the_hub();
            let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            match activation {
                Activation::Server | Activation::Preferences(_) | Activation::Pairing | Activation::Diagnostics | Activation::Host { .. } | Activation::Show(_) => {
                    state.hosts.contains_key("local").then_some(None)
                }
                Activation::Folders(_) => local_ready(&state)?.then_some(None),
                Activation::Session(link) => locate(&state, link)?.map(Some),
            }
        };
        let placed = ready.is_some();
        if let Some(owner) = ready.and_then(workspace) {
            let active = wins().map.get(&owner.id).is_some_and(|w| w.selection.active && !w.selection.host.is_empty());
            if active || matches!(activation, Activation::Server | Activation::Preferences(_) | Activation::Show(_)) {
                return Ok(owner);
            }
            if raised != Some(owner.id) {
                raised = Some(owner.id);
                if let (Activation::Session(link), Some(destination)) = (activation, owner.linked) {
                    let link = link.clone();
                    owner.window.update(move |view, cx| {
                        let Some(pin) = view.presentation.pinned.as_ref().filter(|pin| pin.quick() && cx.is_shell_surface()) else {
                            view.message(WinMsg::Raise, cx);
                            return;
                        };
                        // A layer cannot take focus through xdg_activation.
                        // Only hand it the keyboard from our own workspace.
                        let ours = wins().map.values().any(|slot| slot.role == WinRole::Workspace && slot.selection.active && slot.selection.pinned.is_none() && slot.selection.prompt.is_none());
                        if !ours || view.overlay.is_some() {
                            return;
                        }
                        let live = {
                            let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
                            locate(&state, &link).ok().flatten()
                        };
                        if let Some(now) = live
                            && now.control.same_connection(&destination.control)
                            && now.host == destination.host
                            && now.instance == destination.instance
                            && now.tab == destination.tab
                            && pin.location() == (now.host.as_str(), link.session.as_str())
                            && pin.tab() == now.tab
                        {
                            view.reveal_presentation(cx);
                        }
                    });
                } else {
                    owner.window.messenger().send(WinMsg::Raise);
                }
            }
        } else if placed && wins().map.values().any(|w| w.role == WinRole::Workspace && w.handle.is_open()) {
            // Quick Terminal and a detached tab stay at their own session.
            // With no window at all, the launcher is opening one.
            new_workspace().await?;
            continue;
        }
        changed.await;
    }
}

async fn dispatch(owner: Ready, target: Activation) -> Result<(), String> {
    match target {
        Activation::Host { id, action } => saved::activate(owner.id, &id, action).await,
        Activation::Show(place) => {
            show(owner, place).await;
            Ok(())
        }
        Activation::Preferences(id) => preferences::open(id),
        Activation::Diagnostics | Activation::Pairing => {
            use automation::{ActionRef, Intent, Selection};
            let id = if matches!(target, Activation::Diagnostics) { "client.diagnostics" } else { "client.pair_device" };
            let action = Selection::One(ActionRef::Text(id.into()));
            automation::perform_in(owner.id, Intent::RunRexActionIntent { action }).await?;
            Ok(())
        }
        Activation::Server => {
            if the_hub().listener_host("local").is_none() {
                return Err("The local Rex server is unavailable.".into());
            }
            routes::open("local");
            Ok(())
        }
        Activation::Folders(folders) => {
            automation::perform_in(owner.id, automation::Intent::OpenFoldersInRexIntent { folders }).await?;
            Ok(())
        }
        Activation::Session(link) => {
            let destination = owner.linked.ok_or(CHANGED)?;
            let hub = the_hub();
            if link.window.is_some() || link.block.is_some() {
                hub.reveal_workspace(&destination.host, &destination.control, &destination.view, &destination.tab, link.block.as_deref()).await?;
            }
            let (send, receive) = oneshot::channel();
            owner.window.update(move |view, cx| {
                if !send.is_closed() {
                    let result = show_session(view, cx, &link, &destination);
                    let _ = send.send(result);
                }
            });
            tokio::time::timeout(Duration::from_secs(10), receive).await.map_err(|_| "The workspace didn’t respond.")?.map_err(|_| CHANGED)?
        }
    }
}

/// Bring the workspace forward at `place`. The host comes up at once. If
/// it is still connecting, its pane follows when the host has named it,
/// unless the person has gone somewhere else or asked for something else
/// by then.
async fn show(owner: Ready, place: Option<Place>) {
    let at = || wins().map.get(&owner.id).map(|w| w.selection.clone()).unwrap_or_default();
    // Going to a place dismisses an open question. Only the person can.
    let Some(place) = place.filter(|_| at().prompt.is_none()) else { return olo_kit::raise_app(&owner.window) };
    let look = || {
        let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
        (place.nearest(&state), place.unsettled(&state))
    };
    let (found, mut unsettled) = look();
    let Some(target) = found else {
        olo_kit::raise_app(&owner.window);
        owner.window.messenger().send(WinMsg::Said(no_host().into()));
        return;
    };
    let Target::Session { host_key, session_id } = target.clone() else {
        // (A detached tab can have the pane.)
        if matches!(target, Target::Pane(_)) {
            show_target(target, None);
        } else {
            owner.window.messenger().send(WinMsg::ShowTarget(target, None));
        }
        return;
    };
    owner.window.messenger().send(WinMsg::ShowTarget(target, None));
    let end = tokio::time::Instant::now() + STARTUP;
    let asked_again = || !QUEUE.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
    let mut arrived = false;
    while unsettled && !asked_again() && tokio::time::timeout_at(end, CHANGED_STATE.notified()).await.is_ok() {
        let now = at();
        let here = now.matches(&host_key, Some(&session_id), None) && now.prompt.is_none();
        if arrived && !here {
            return;
        }
        arrived |= here;
        let (found, waits) = look();
        unsettled = waits;
        if let Some(pane @ Target::Pane(_)) = found {
            return show_target(pane, None);
        }
    }
}

fn show_session(view: &mut RexWindow, cx: &mut Cx<RexWindow>, link: &SessionLink, destination: &Located) -> Result<(), String> {
    if view.overlay.is_some() {
        return Err("Finish the open Rex request before showing this session.".into());
    }
    let current = {
        let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
        locate(&state, link)?.ok_or(CHANGED)?
    };
    if current.host != destination.host
        || current.instance != destination.instance
        || !current.control.same_connection(&destination.control)
        || current.tab != destination.tab
        || current
            .view
            .active_window()
            .or_else(|| current.view.windows.first())
            .is_none_or(|w| w.window_id != current.tab || link.block.as_ref().is_some_and(|b| crate::workspace::focused(w) != Some(b.as_str())))
    {
        return Err(CHANGED.into());
    }
    if let Some(pin) = &view.presentation.pinned {
        if pin.location() != (current.host.as_str(), link.session.as_str()) || pin.tab() != current.tab {
            return Err(CHANGED.into());
        }
    } else {
        view.message(WinMsg::SelectSession(current.host, link.session.clone()), cx);
    }
    cx.activate_window();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{hub::HostRuntime, ui::client_tests::Desk};
    use olo_kit::lint::{drawn, until_drawn};
    use olo_rex_client::{ServerStatus, SessionView};

    fn link() -> SessionLink {
        SessionLink { instance: "server-1".into(), session: "session:A".into(), window: Some("window:W".into()), block: Some("block:B".into()) }
    }

    fn session() -> SessionView {
        serde_json::from_value(json!({
            "session_id":"session:A", "revision":1, "active_window_id":"window:W",
            "windows":[
                {"window_id":"window:W", "layers":[{"layer_id":"layer:L","kind":"tiled","blocks":[{"block_id":"block:B"}]}]},
                {"window_id":"window:other"}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn only_explicit_activation_forms_belong_to_the_terminal_client() {
        assert_eq!(parse("rex://settings/server").unwrap(), Some(Activation::Server));
        assert_eq!(parse("rex://settings").unwrap(), Some(Activation::Preferences(None)));
        assert_eq!(parse("rex://diagnostics").unwrap(), Some(Activation::Diagnostics));
        assert_eq!(parse("rex://pairing").unwrap(), Some(Activation::Pairing));
        for setting in crate::settings::otalk::SETTINGS {
            let url = format!("rex://settings/{}", setting.id.strip_prefix("client.setting.").unwrap());
            assert!(crate::HostedRex::accepts_link(&url).unwrap());
            assert_eq!(parse(&url).unwrap(), Some(Activation::Preferences(Some(setting.id))));
        }
        let session = parse("rex://session?instance_id=server-1&session_id=session%3AA&block_id=block:B&window_id=window:W").unwrap();
        assert_eq!(session, Some(Activation::Session(link())));
        for other in [
            "rex://settings/server/log",
            "rex://settings/terminal.typography.size?value=20",
            "rex://settings/client.close",
            "rex://settings/../diagnostics",
            "rex://pairing?invite=yes",
            "rex://diagnostics/anything",
            "rex://session",
            "rex://session/folder%20name",
            "rex://id%3Ahost/var/log?file",
            "rex-agent://local/block:B?name=shell",
            "rex-screen://local/X",
            "file:///tmp/local",
            "https://example.org",
            "/tmp/a folder",
        ] {
            assert_eq!(parse(other).unwrap(), None, "{other}");
        }
    }

    #[test]
    fn only_a_saved_id_and_an_explicit_action_can_open_a_host_link() {
        for (query, action) in [("host_id=host%3Astudio&action=edit", HostAction::Edit), ("action=connect&host_id=host:studio", HostAction::Connect)] {
            let link = format!("rex://host?{query}");
            assert!(crate::HostedRex::accepts_link(&link).unwrap());
            assert_eq!(parse(&link).unwrap(), Some(Activation::Host { id: "host:studio".into(), action }));
        }
        for query in [
            "host_id=local&action=edit",
            "action=connect",
            "host_id=studio",
            "host_id=studio&action=add",
            "host_id=studio&action=disconnect",
            "host_id=studio&action=edit&host%5fid=other",
            "host_id=studio&action=edit&action=connect",
            "host_id=studio&action=connect&address=ssh://other",
            "host_id=studio&action=connect&",
            "host_id=studio&action=connect#account",
            "host_id=ssh%3A%2F%2Fstudio&action=connect",
            "host_id=studio%00&action=connect",
        ] {
            assert!(parse(&format!("rex://host?{query}")).is_err(), "{query}");
        }
        assert!(parse(&format!("rex://host?host_id={}&action=edit", "x".repeat(257))).is_err());
        assert_eq!(parse("rex://host/folder?file").unwrap(), None);
        assert_eq!(parse("rex://host").unwrap(), None);
    }

    #[test]
    fn a_show_link_names_a_place_and_nothing_to_run_or_connect() {
        let place = |host: &str, session: Option<&str>, block: Option<&str>| Place { host: host.into(), session: session.map(Into::into), block: block.map(Into::into) };
        assert_eq!(parse("rex://show").unwrap(), Some(Activation::Show(None)));
        for (query, expected) in [
            ("host=Studio%20%26%20Co", place("Studio & Co", None, None)),
            ("host=id%3Alocal&session=session%3AA", place("id:local", Some("session:A"), None)),
            ("host=id%3Astudio&session=session%3AA&block=block%3AB", place("id:studio", Some("session:A"), Some("block:B"))),
        ] {
            let link = format!("rex://show?{query}");
            assert!(crate::HostedRex::accepts_link(&link).unwrap());
            assert_eq!(parse(&link).unwrap(), Some(Activation::Show(Some(expected))));
        }
        for query in
            ["", "host=", "host=a%0Ab", "host=a&", "host=a&host=b", "session=s", "host=a&block=b", "host=a&session=s&block=", "host=a&session=s%2Ft", "host=a&action=connect", "host=a&dir=%2Ftmp"]
        {
            assert!(parse(&format!("rex://show?{query}")).is_err(), "{query}");
        }
        assert!(parse(&format!("rex://show?host={}", "x".repeat(LIMIT))).is_err());
        for file in ["rex://show/etc/hosts", "rex://showroom/work"] {
            assert_eq!(parse(file).unwrap(), None, "Tracker opens {file}");
        }
    }

    /// A client with a pane open on Studio. Attic isn't connected.
    fn client(test: &str, open: fn(&str) -> Option<Desk>) -> Option<Desk> {
        let desk = open(&format!("ui::files::activation::tests::{test}"))?;
        let control = desk.hub.state.lock().unwrap().hosts["local"].control.clone().unwrap();
        let pane = crate::hub::files::install_test_pane(&desk.hub, control);
        let mut state = desk.hub.state.lock().unwrap();
        let studio = state.hosts.get_mut(&pane.host_key).unwrap();
        studio.label = "Studio".into();
        studio.session_summaries.push(olo_rex_client::SessionSummary { session_id: pane.session_id, label: "Notes".into() });
        let mut attic = HostRuntime::test_connected("attic-key", HashMap::new());
        attic.label = "Attic".into();
        attic.conn_state = HostConnState::Disconnected;
        state.hosts.insert("attic-key".into(), attic);
        drop(state);
        Some(desk)
    }

    fn shown(desk: &Desk) -> (String, Option<String>) {
        drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| (v.active_host.clone(), v.active_session.clone())).unwrap())
    }

    fn notice(desk: &Desk) -> Option<String> {
        drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.notice.text().map(ToString::to_string)).unwrap())
    }

    fn start(link: &str) -> oneshot::Receiver<Result<(), String>> {
        let (done, outcome) = oneshot::channel();
        let taken = crate::HostedRex::activate_link(link, move |result| {
            let _ = done.send(result);
        });
        assert!(taken.unwrap(), "{link}");
        outcome
    }

    fn finish(desk: &Desk, outcome: oneshot::Receiver<Result<(), String>>) -> Result<(), String> {
        desk.hub.rt.block_on(async { tokio::time::timeout(Duration::from_secs(5), outcome).await }).expect("the request was still waiting").unwrap()
    }

    /// The fixture's runtime moves only while the test runs it.
    fn run_waiting(desk: &Desk) {
        desk.hub.rt.block_on(async {
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
        });
    }

    #[test]
    fn a_show_request_goes_to_the_nearest_place_still_there_and_connects_nothing() {
        let Some(desk) = client("a_show_request_goes_to_the_nearest_place_still_there_and_connects_nothing", Desk::open_otalk) else { return };
        let notes = ("work".to_owned(), Some("S".to_owned()));
        let local = ("local".to_owned(), None);
        let attic = ("attic-key".to_owned(), None);
        for (query, expected) in [
            ("host=id%3Awork&session=S&block=B", &notes),
            ("host=id%3Alocal", &local),
            // The pane closed, then its session ended.
            ("host=id%3Awork&session=S&block=closed", &notes),
            ("host=id%3Alocal", &local),
            ("host=studio&session=ended", &notes),
            ("host=Attic", &attic),
            ("host=Basement", &attic),
        ] {
            assert_eq!(notice(&desk), None, "{query}");
            assert_eq!(finish(&desk, start(&format!("rex://show?{query}"))), Ok(()), "{query}");
            assert_eq!(shown(&desk), *expected, "{query}");
        }
        assert_eq!(notice(&desk).as_deref(), Some(no_host()));
        assert_eq!(finish(&desk, start("rex://show")), Ok(()));
        assert_eq!(shown(&desk), attic);
        assert_eq!(desk.hub.state.lock().unwrap().hosts["attic-key"].conn_state, HostConnState::Disconnected);
    }

    #[test]
    fn a_pane_on_a_connecting_host_follows_unless_something_else_was_asked_for() {
        let Some(desk) = client("a_pane_on_a_connecting_host_follows_unless_something_else_was_asked_for", Desk::open_otalk) else { return };
        let link = "rex://show?host=id%3Awork&session=S&block=B";
        let host = |state: HostConnState| {
            desk.hub.state.lock().unwrap().hosts.get_mut("work").unwrap().conn_state = state;
            changed();
        };
        let waits = || {
            host(HostConnState::Connecting);
            let outcome = start(link);
            run_waiting(&desk);
            assert_eq!(shown(&desk), ("work".into(), Some("S".into())));
            run_waiting(&desk);
            outcome
        };
        let focused = || desk.hub.state.lock().unwrap().hosts["work"].sessions["S"].windows[0].focused_block_id.clone();

        let pane = waits();
        assert_eq!(focused(), None);
        host(HostConnState::Connected);
        assert_eq!(finish(&desk, pane), Ok(()));
        assert_eq!(shown(&desk).0, "work");
        assert_eq!(focused().as_deref(), Some("B"));

        // A newer request isn't held up behind the one that waits.
        let pane = waits();
        assert_eq!(finish(&desk, start("rex://show?host=id%3Alocal")), Ok(()));
        assert_eq!(finish(&desk, pane), Ok(()));
        assert_eq!(shown(&desk).0, "local");

        // The person chose another host before the pane was there.
        let pane = waits();
        desk.window.messenger().send(WinMsg::SelectHost("local".into()));
        assert_eq!(shown(&desk).0, "local");
        assert_eq!(finish(&desk, pane), Ok(()));
        host(HostConnState::Connected);
        run_waiting(&desk);
        assert_eq!(shown(&desk).0, "local");
    }

    #[test]
    fn a_detached_tab_takes_its_own_session_and_other_requests_ask_for_a_workspace() {
        let Some(desk) = client("a_detached_tab_takes_its_own_session_and_other_requests_ask_for_a_workspace", Desk::open_otalk) else { return };
        desk.hub.state.lock().unwrap().hosts.get_mut("work").unwrap().server_status = Some(ServerStatus { instance_id: "server-1".into(), ..Default::default() });
        drawn(&desk.window, |cx| {
            cx.headless_active(true);
            cx.update_main_view(|v: &mut RexWindow, cx| {
                let pin: PinnedWorkspace = serde_json::from_value(json!({"address": {"host": "work", "session": "S", "tab": "W"}, "quick": false})).unwrap();
                wins().map.get_mut(&v.id).unwrap().selection.pinned = Some(pin.clone());
                v.presentation.pinned = Some(pin);
                cx.invalidate();
            })
            .unwrap();
        });
        until_drawn(&desk.window, "the detached tab in front", |v: &mut RexWindow, _| v.window_active && v.active_host == "work");
        assert_eq!(finish(&desk, start("rex://session?instance_id=server-1&session_id=S")), Ok(()));
        // Nothing runs the client here, so the window it asks for can't
        // open. The request says so and doesn't wait to time out.
        let closed = Err("The workspace closed before it appeared.".to_owned());
        assert_eq!(finish(&desk, start("rex://show?host=Attic")), closed);
        let (done, outcome) = oneshot::channel();
        enqueue(folders(vec!["/work".into()]).unwrap(), Box::new(move |result| done.send(result).unwrap())).unwrap();
        assert_eq!(finish(&desk, outcome), closed);
        assert_eq!(shown(&desk), ("work".into(), Some("S".into())));
    }

    #[test]
    fn an_agents_pane_comes_up_in_this_client_which_asks_for_a_workspace_if_it_has_none() {
        let Some(desk) = client("an_agents_pane_comes_up_in_this_client_which_asks_for_a_workspace_if_it_has_none", Desk::open_otalk) else { return };
        {
            // This computer has a pane like Studio's.
            let mut state = desk.hub.state.lock().unwrap();
            let studio = BlockKey { host_key: "work".into(), session_id: "S".into(), block_id: "B".into() };
            let (view, block) = (state.hosts["work"].sessions["S"].clone(), state.blocks[&studio].clone());
            state.blocks.insert(BlockKey { host_key: "local".into(), ..studio }, block);
            let here = state.hosts.get_mut("local").unwrap();
            here.session_summaries.push(olo_rex_client::SessionSummary { session_id: "S".into(), label: "otalk".into() });
            here.sessions.insert("S".into(), view);
        }
        let show = || desk.hub.rt.block_on(async { tokio::time::timeout(Duration::from_secs(5), crate::HostedRex::show_pane("S", "B")).await }).expect("the request was still waiting");
        assert_eq!(show(), Ok(()));
        assert_eq!(shown(&desk), ("local".into(), Some("S".into())));
        assert_eq!(desk.hub.state.lock().unwrap().hosts["local"].sessions["S"].windows[0].focused_block_id.as_deref(), Some("B"));
        // (Nothing runs the client here, so no workspace opens.)
        wins().map.clear();
        assert_eq!(show(), Err("The workspace closed before it appeared.".into()));
    }

    /// `olo-rex` started from `/home/test` with these arguments.
    fn launch(args: &[&str], launch: LaunchTarget) {
        let args: Vec<_> = args.iter().map(ToString::to_string).collect();
        crate::follow_launch(crate::parse_args(&args, Some("/home/test".as_ref())), launch);
    }

    fn raises(desk: &Desk) -> u64 {
        drawn(&desk.window, |cx| cx.headless_activations()).recv_timeout(Duration::from_secs(5)).unwrap()
    }

    #[test]
    fn a_launch_goes_to_its_place_and_says_so_when_its_host_is_gone() {
        let Some(desk) = client("a_launch_goes_to_its_place_and_says_so_when_its_host_is_gone", Desk::open) else { return };
        for at in [LaunchTarget::Opening, LaunchTarget::Existing] {
            let before = raises(&desk);
            let places: [(&[&str], &str); 6] = [
                (&["--focus-host", "Studio"], "work"),
                (&["--focus-host", "id:local"], "local"),
                (&["--session", "work", "S"], "work"),
                (&["--focus-host", "attic"], "attic-key"),
                (&["--focus-block", "work", "S", "B"], "work"),
                (&["--focus-host", "attic-key"], "attic-key"),
            ];
            for (args, host) in places {
                launch(args, at);
                assert_eq!(shown(&desk).0, host, "{args:?}");
            }
            // SSH Authentication can have opened in front of a new
            // workspace by now.
            let raised = if at == LaunchTarget::Opening { 0 } else { places.len() as u64 };
            assert_eq!(raises(&desk), before + raised);
            for args in [&["--focus-host", "Basement"][..], &["--session", "basement", "S"], &["--focus-block", "basement", "S", "B"]] {
                assert_eq!(notice(&desk), None, "{args:?}");
                launch(args, at);
                assert_eq!(shown(&desk), ("attic-key".into(), None), "{args:?}");
                assert_eq!(notice(&desk).as_deref(), Some(no_host()), "{args:?}");
                desk.window.messenger().send(WinMsg::SelectHost("attic-key".into()));
            }
            if at == LaunchTarget::Opening {
                assert_eq!(raises(&desk), before);
            }
        }
    }

    #[test]
    fn a_launch_opens_its_folder_once_this_computer_answers() {
        let Some(desk) = client("a_launch_opens_its_folder_once_this_computer_answers", Desk::open) else { return };
        let (control, mut requests) = desk.hub.rt.block_on(desk.hub.test_requests());
        let server = |state: HostConnState| {
            let mut hub = desk.hub.state.lock().unwrap();
            let here = hub.hosts.get_mut("local").unwrap();
            here.control = (state == HostConnState::Connected).then(|| control.clone());
            here.endpoint = Some(olo_rex_client::RexEndpoint::Unix("/server".into()));
            here.conn_state = state;
            drop(hub);
            crate::ui::handle_hub_notice(HubNotice::StateChanged);
        };
        let mut opened = || loop {
            let (request, reply) = desk.hub.rt.block_on(async { tokio::time::timeout(Duration::from_secs(5), requests.recv()).await }).expect("the folder never opened").unwrap();
            let _ = reply.send(json!({}));
            if request["method"] == "session.create" {
                break request["payload"]["initial_windows"][0]["layout"]["block"]["options"]["cwd"].clone();
            }
        };
        let problem = || {
            drawn(&desk.window, |_| ());
            drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.problem.is_some()).unwrap())
        };
        server(HostConnState::Connecting);
        launch(&["--dir", "notes"], LaunchTarget::Opening);
        assert!(!problem(), "the folder didn’t wait for the server to start");
        server(HostConnState::Connected);
        assert_eq!(opened(), "/home/test/notes");

        // If the server doesn't start, Try Again still has the folder.
        server(HostConnState::Connecting);
        launch(&["--dir", "/work"], LaunchTarget::Opening);
        server(HostConnState::Reconnecting { attempt: 1, last_error: "No such file".into() });
        until_drawn(&desk.window, "what happened to the folder", |v: &mut RexWindow, _| v.problem.is_some());
        server(HostConnState::Connected);
        desk.window.messenger().send(WinMsg::TryAgain);
        assert_eq!(opened(), "/work");

        let before = raises(&desk);
        launch(&["--dir", "/shared"], LaunchTarget::Existing);
        assert_eq!(opened(), "/shared");
        assert_eq!(raises(&desk), before + 1, "the folder opened behind the other windows");
    }

    #[test]
    fn malformed_or_executable_activation_text_is_never_an_id() {
        for args in [
            "",
            "instance_id=i",
            "session_id=s",
            "instance_id=i&session_id=",
            "instance_id=i&session_id=s&",
            "instance_id=i&session_id=s&command=anything",
            "instance_id=i&session_id=s&session_id=t",
            "instance_id=i&session_id=s&%73ession_id=t",
            "instance_id=i&session_id=s%00",
            "instance_id=i&session_id=s%0A",
            "instance_id=i&session_id=s%2ft",
            "instance_id=i&session_id=%FF",
            "instance_id=i&session_id=..",
            "instance_id=i&session_id=s#pane",
            "instance_id=i&session_id=s;cmd",
        ] {
            assert!(parse(&format!("rex://session?{args}")).is_err(), "{args}");
        }
        assert!(parse(&format!("rex://session?instance_id=i&session_id={}", "s".repeat(257))).is_err());
        assert!(parse(&format!("rex://session?instance_id=i&session_id={}", "s".repeat(LIMIT))).is_err());
    }

    #[test]
    fn folder_activation_requires_bounded_absolute_paths_and_a_local_endpoint() {
        let paths = vec![PathBuf::from("/work/forest notes"), PathBuf::from("/work/採集")];
        assert_eq!(folders(paths.clone()).unwrap(), Activation::Folders(paths));
        for paths in [vec![], vec!["relative".into()], vec!["/tmp/../other".into()], vec!["/a\nb".into()], vec!["rex://dev/tmp".into()], vec!["/a".into(); MAX_FOLDERS + 1]] {
            assert!(folders(paths).is_err());
        }
        let hub = RexHub::test_offline(|_| {});
        let (ctrl, _peer) = hub.rt.block_on(hub.test_requests());
        let mut state = hub.state.lock().unwrap();
        let mut host = HostRuntime::test_connected("local", HashMap::new());
        host.control = Some(ctrl);
        host.is_local = false;
        state.hosts.insert("local".into(), host);
        assert!(local_ready(&state).is_err(), "a remote endpoint can have the local key");
        let host = state.hosts.get_mut("local").unwrap();
        host.is_local = true;
        host.conn_state = HostConnState::Connecting;
        assert!(!local_ready(&state).unwrap());
        state.hosts.get_mut("local").unwrap().conn_state = HostConnState::Connected;
        assert!(local_ready(&state).unwrap());
    }

    #[test]
    fn session_ownership_must_be_unambiguous_and_the_tab_must_contain_the_pane() {
        let hub = RexHub::test_offline(|_| {});
        let (control, _peer) = hub.rt.block_on(hub.test_requests());
        let mut state = hub.state.lock().unwrap();
        let make = |key: &str| {
            let mut host = HostRuntime::test_connected(key, HashMap::from([("session:A".into(), session())]));
            host.server_status = Some(ServerStatus { instance_id: "server-1".into(), ..Default::default() });
            host.control = Some(control.clone());
            host
        };
        state.hosts.insert("host-1".into(), make("host-1"));
        let key = BlockKey { host_key: "host-1".into(), session_id: "session:A".into(), block_id: "block:B".into() };
        let raw = pane_link(&state, &key).unwrap();
        assert_eq!(parse(&raw).unwrap(), Some(Activation::Session(link())));
        assert!(!raw.contains("host-1"));
        assert!(SessionLink { session: "a/b".into(), ..link() }.encode().is_err());
        assert_eq!(locate(&state, &link()).unwrap().unwrap().host, "host-1");
        assert!(locate(&state, &SessionLink { instance: "stale".into(), ..link() }).is_err());
        assert!(locate(&state, &SessionLink { window: Some("window:other".into()), ..link() }).is_err());
        assert!(locate(&state, &SessionLink { block: Some("block:gone".into()), ..link() }).is_err());
        assert_eq!(tab_for(&SessionLink { window: None, ..link() }, &session()).unwrap(), "window:W");
        state.hosts.insert("host-2".into(), make("host-2"));
        assert!(pane_link(&state, &key).is_err());
        assert!(locate(&state, &link()).is_err());
    }
}
