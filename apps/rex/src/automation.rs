//! Native activation for the hosted workspace. Only the desktop launcher
//! calls these methods. Rex peers use client.perform with separate grants.

use super::*;
use crate::hub::client::Source;
use olo_rex_client::SessionView;
use std::sync::atomic::{AtomicU64, Ordering};

#[path = "automation/deadline.rs"]
mod deadline;
pub(crate) use deadline::Permit;
pub use deadline::{Status, Submission, submit_until};
#[path = "automation/history.rs"]
mod history;
#[cfg(test)]
#[path = "automation/tests.rs"]
mod tests;

static LAST: AtomicU64 = AtomicU64::new(0);

pub(super) fn last_activated() -> WinId {
    WinId(LAST.load(Ordering::Relaxed))
}

pub(super) fn activated(id: WinId) {
    LAST.store(id.0, Ordering::Relaxed);
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum SessionRef {
    Text(String),
    Object(Session),
    Named {
        #[serde(alias = "session_id")]
        id: String,
        #[serde(alias = "host_id")]
        host: Option<String>,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum ActionRef {
    Text(String),
    Object(Action),
    Named { id: String, args: Option<Value> },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Selection<T> {
    One(T),
    Many(Vec<T>),
}

impl<T> Selection<T> {
    fn items(self) -> Vec<T> {
        match self {
            Selection::One(one) => vec![one],
            Selection::Many(many) => many,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "intent", deny_unknown_fields)]
pub enum Intent {
    GetRexSessionsIntent {
        #[serde(default, rename = "onlyCurrent", alias = "only_current")]
        only_current: bool,
    },
    NewRexSessionIntent {
        name: Option<String>,
        host: Option<String>,
        folder: Option<PathBuf>,
        command: Option<String>,
    },
    OpenFoldersInRexIntent {
        folders: Vec<PathBuf>,
    },
    OpenRexSessionIntent {
        session: Selection<SessionRef>,
    },
    RunRexActionIntent {
        action: Selection<ActionRef>,
    },
    RunRexCommandIntent {
        command: String,
        folder: Option<PathBuf>,
        session: Option<SessionRef>,
    },
}

#[derive(Clone, Debug, Serialize)]
pub struct Host {
    pub id: String,
    pub name: String,
    pub connected: bool,
    pub remote: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Session {
    pub id: String,
    pub name: String,
    pub host: String,
    pub host_name: String,
    pub remote: bool,
    pub window_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    pub id: String,
    pub title: String,
    pub category: String,
    pub summary: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Inventory {
    pub name: &'static str,
    pub version: &'static str,
    pub frontmost: bool,
    pub hosts: Vec<Host>,
    pub sessions: Vec<Session>,
    pub current: Option<Session>,
    pub actions: Vec<Action>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Outcome {
    Sessions { sessions: Vec<Session> },
    Session { session: Session },
    Folders { tabs: Vec<Session> },
    Actions { results: Vec<Value> },
    Interrupted { completed: usize, results: Vec<Value>, operation: usize, status: Status, reason: String },
}

#[derive(Clone)]
struct Workspace {
    id: WinId,
    handle: WindowHandle<RexWindow>,
    selection: WorkspaceSelection,
}

fn workspace(id: Option<WinId>) -> Result<Workspace, String> {
    let last = last_activated();
    let registry = wins();
    let (&id, slot) = registry
        .map
        .iter()
        .filter(|(number, slot)| slot.role == WinRole::Workspace && id.is_none_or(|requested| requested == **number))
        .min_by_key(|(number, slot)| (!slot.selection.active, **number != last, **number))
        .ok_or("Open a Rex workspace first.")?;
    Ok(Workspace { id, handle: slot.handle.clone(), selection: slot.selection.clone() })
}

/// Raise this instance's windows together as Deskbar does. A minimized
/// Wayland surface has no recent input serial for a focus request.
pub fn activate_workspace() -> bool {
    let Ok(owner) = workspace(None) else { return false };
    if !owner.handle.is_open() {
        return false;
    }
    olo_kit::raise_app(&owner.handle);
    true
}

fn steps_find(spec: &keymap::CommandSpec) -> bool {
    matches!(spec.id, "client.find.next" | "client.find.previous")
}

fn usable(spec: &keymap::CommandSpec, target: &WorkspaceSelection, copying: bool) -> bool {
    use keymap::Scope::*;
    match spec.scope {
        Application | Window => true,
        Host => !target.host.is_empty(),
        Session => target.session.is_some(),
        Tab => target.tab.is_some(),
        Pane => target.block.is_some(),
        // Find takes the keyboard. Only its two navigation commands can
        // still act on the terminal while the field has focus.
        Terminal => target.block.is_some() && (target.terminal || target.find_focused && steps_find(spec)),
        CopyMode => copying,
        Picker | Prefix | Key => false,
    }
}

fn takes_no_arguments(schema: Option<&Value>) -> bool {
    schema.is_none_or(|s| s["required"].as_array().is_none_or(Vec::is_empty) && s["minProperties"].as_u64().unwrap_or(0) == 0)
}

/// Take a snapshot without exposing a connection, local path or command line.
pub fn inventory() -> Result<Inventory, String> {
    let target = workspace(None).ok().map(|w| w.selection).unwrap_or_default();
    inventory_for(&target, false)
}

/// The local connection supplies the desktop shortcuts, even when the
/// active terminal is remote. Only the local profile owner can ask for
/// this report. Bindings may contain user-defined arguments.
pub fn keymap_report() -> Result<serde_json::Value, String> {
    let hub = app_hub().ok_or("The Rex client has not started.")?;
    let (control, mut response) = {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let host = state.hosts.get("local").ok_or("Connect to the local Rex server first.")?;
        let ctrl = host.control.clone().ok_or("The local server disconnected.")?;
        let config = host.keymap_config.clone().ok_or("Wait for Rex to load the shortcuts.")?;
        (
            ctrl,
            olo_rex_client::KeymapResponse {
                bindings: host.keymap_bindings.clone(),
                modes: Some(host.keymap_modes.clone()),
                actions: Some(host.keymap_actions.clone()),
                diagnostics: Vec::new(),
                config,
            },
        )
    };
    {
        let current = app();
        if !current.keymap_version.as_ref().is_some_and(|(active, generation, hash)| active.same_connection(&control) && *generation == response.config.generation && hash == &response.config.hash) {
            return Err("The shortcuts changed. Try again.".into());
        }
        response.diagnostics = current.keymap.diagnostics.clone();
    }
    serde_json::to_value(response).map_err(|error| error.to_string())
}

pub fn command_report() -> Result<serde_json::Value, String> {
    let hub = app_hub().ok_or("The Rex client has not started.")?;
    let revision = {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let host = state.hosts.get("local").ok_or("Connect to the local Rex server first.")?;
        host.control.as_ref().ok_or("The local server disconnected.")?.api_revision()
    };
    Ok(keymap::command_report(revision))
}

fn inventory_for(target: &WorkspaceSelection, include_args: bool) -> Result<Inventory, String> {
    let hub = app_hub().ok_or("The Rex client has not started.")?;
    let mut hosts = Vec::new();
    let mut sessions = Vec::new();
    let mut current = None;
    let mut copying = false;
    let mut creator = None;
    let active;
    {
        // A background launch has no workspace to refresh the generated name.
        let mut state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        state.set_local_host_label(olo_kit::words::tr("This computer"));
        active = state.hosts.get(&target.host).and_then(|host| host.control.clone());
        let mut rows: Vec<_> = state.hosts.values().collect();
        rows.sort_by_key(|h| (!h.is_local, &h.label, &h.key));
        for host in rows {
            let connected = host.conn_state == HostConnState::Connected;
            hosts.push(Host { id: host.key.clone(), name: host.label.clone(), connected, remote: !host.is_local });
            if !connected {
                continue;
            }
            for row in &host.session_summaries {
                let session = Session {
                    id: row.session_id.clone(),
                    name: row.label.clone(),
                    host: host.key.clone(),
                    host_name: host.label.clone(),
                    remote: !host.is_local,
                    window_id: host.sessions.get(&row.session_id).and_then(|s| s.active_window_id.clone()),
                };
                if target.host == host.key && target.session.as_ref() == Some(&row.session_id) {
                    current = Some(session.clone());
                    if let Some(block_id) = &target.block {
                        let key = BlockKey { host_key: host.key.clone(), session_id: row.session_id.clone(), block_id: block_id.clone() };
                        if let Some(block) = state.blocks.get(&key) {
                            let block = block.lock().unwrap_or_else(|e| e.into_inner());
                            copying = block.copy_mode.is_some();
                            creator = Some(block.creator_name.clone());
                        }
                    }
                }
                sessions.push(session);
            }
        }
    }
    let mut actions: Vec<_> = keymap::action_catalog()
        .iter()
        .filter(|spec| spec.automatable() && spec.supports_connection(active.as_ref()) && (spec.palette || include_args && spec.args_schema.is_some()) && usable(spec, target, copying))
        .map(|spec| Action { id: spec.id.into(), title: spec.title.into(), category: spec.category.into(), summary: spec.keywords.join(", ") })
        .collect();
    if let Some(app) = APP.get() {
        let app = app.lock().unwrap_or_else(|e| e.into_inner());
        for a in app.keymap.server_actions().filter(|a| keymap::action_spec(&a.name).is_none() && (include_args || takes_no_arguments(a.args.as_ref()))) {
            if app.keymap.target(&a.name) == Some(keymap::KeyTarget::Block) && !creator.as_deref().is_some_and(|id| a.name.strip_prefix(id).is_some_and(|tail| tail.starts_with('.'))) {
                continue;
            }
            actions.push(Action {
                id: a.name.clone(),
                title: a.title.clone().unwrap_or_default(),
                category: a.category.clone().unwrap_or_default(),
                summary: a.description.clone().unwrap_or_default(),
            });
        }
    }
    Ok(Inventory { name: "Olo Rex Client", version: env!("CARGO_PKG_VERSION"), frontmost: target.active, hosts, sessions, current, actions })
}

fn unique<T>(mut rows: impl Iterator<Item = T>, kind: &str) -> Result<T, String> {
    let row = rows.next().ok_or_else(|| format!("No matching {kind} is available."))?;
    if rows.next().is_some() {
        return Err(format!("More than one {kind} matches. Choose a host and use the ID."));
    }
    Ok(row)
}

impl Inventory {
    fn host(&self, name: &str) -> Result<&Host, String> {
        if let Some(host) = self.hosts.iter().find(|h| h.id == name) {
            return Ok(host);
        }
        unique(self.hosts.iter().filter(|h| !name.is_empty() && h.name == name), "host")
    }

    fn local(&self) -> Result<&Host, String> {
        self.hosts.iter().find(|h| h.id == "local" && !h.remote).ok_or_else(|| "The local Rex server is unavailable.".to_owned())
    }

    fn session(&self, reference: &SessionRef) -> Result<&Session, String> {
        let (name, host) = match reference {
            SessionRef::Text(name) => (name, None),
            SessionRef::Object(session) => (&session.id, Some(session.host.as_str())),
            SessionRef::Named { id, host } => (id, host.as_deref()),
        };
        let rows = self.sessions.iter().filter(|s| host.is_none_or(|id| s.host == id));
        if !matches!(reference, SessionRef::Text(_)) || rows.clone().any(|s| s.id == *name) {
            unique(rows.filter(|s| s.id == *name), "session")
        } else {
            unique(rows.filter(|s| !name.is_empty() && s.name == *name), "session")
        }
    }

    fn action(&self, input: ActionRef) -> Result<(String, Option<Value>), String> {
        let (mut name, args, by_title) = match input {
            ActionRef::Text(name) => (name, None, true),
            ActionRef::Object(action) => (action.id, None, false),
            ActionRef::Named { id, args } => (id, args, false),
        };
        if args.as_ref().is_some_and(|a| !a.is_object()) {
            return Err("Use an object for the command arguments.".into());
        }
        if by_title && keymap::action_spec(&name).is_none() && !self.actions.iter().any(|a| a.id == name) {
            name = unique(self.actions.iter().filter(|a| a.title.eq_ignore_ascii_case(&name)), "action")?.id.clone();
        }
        let spec = keymap::action_spec(&name);
        let canonical = spec.map_or(name.as_str(), |spec| spec.id);
        if !self.actions.iter().any(|a| a.id == canonical) || spec.is_some_and(|spec| !spec.automatable()) {
            return Err("That Rex command is unavailable for this selection.".into());
        }
        if spec.is_some() {
            keymap::decode_action(&name, args.clone())?;
        }
        Ok((name, args))
    }
}

/// Queue exactly one operation on the captured workspace. Closing the
/// window drops the sender and ends the wait.
async fn in_window<T: Send + 'static>(workspace: &Workspace, apply: impl FnOnce(&mut RexWindow, &mut olo_kit::Cx<RexWindow>) -> Result<T, String> + Send + 'static) -> Result<T, String> {
    let (send, receive) = tokio::sync::oneshot::channel();
    let id = workspace.id;
    workspace.handle.update(move |view, cx| {
        if !send.is_closed() && view.id == id {
            let _ = send.send(apply(view, cx));
        }
    });
    tokio::time::timeout(Duration::from_secs(10), receive).await.map_err(|_| "The workspace did not answer.")?.map_err(|_| "The workspace closed.")?
}

fn source(hub: &RexHub, host: &str, session: Option<&str>) -> Result<(Source, Option<SessionView>), String> {
    let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
    let pin = Source::capture(&state, host).ok_or("The host is disconnected.")?;
    let view = session.map(|sid| state.hosts[host].sessions.get(sid).cloned().ok_or("The session is no longer attached.")).transpose()?;
    Ok((pin, view))
}

/// The registry publishes a window's current session during layout. A
/// second activation must see the result of the preceding command.
async fn published(owner: &Workspace) -> Result<Workspace, String> {
    let (send, receive) = tokio::sync::oneshot::channel();
    owner.handle.with(move |cx| {
        cx.flush_then(move |_| {
            let _ = send.send(());
        })
    });
    tokio::time::timeout(Duration::from_secs(10), receive).await.map_err(|_| "The workspace did not update.")?.map_err(|_| "The workspace closed.")?;
    workspace(Some(owner.id))
}

async fn present(owner: &Workspace, pin: Source, session: Session, permit: Permit) -> Result<Session, String> {
    let session = in_window(owner, move |view, cx| {
        {
            let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
            if !pin.current(&state)
                || !state.hosts[&session.host]
                    .sessions
                    .get(&session.id)
                    .is_some_and(|current| session.window_id.as_deref().is_none_or(|tab| current.active_window().is_some_and(|w| w.window_id == tab)))
            {
                return Err("The host, session or selected tab changed before it could be shown.".into());
            }
        }
        permit.begin()?;
        view.message(WinMsg::SelectSession(session.host.clone(), session.id.clone()), cx);
        cx.activate_window();
        Ok(session)
    })
    .await?;
    let current = published(owner).await?.selection;
    if current.host != session.host || current.session.as_ref() != Some(&session.id) || session.window_id.as_ref().is_some_and(|tab| current.tab.as_ref() != Some(tab)) {
        return Err("The requested session could not be shown in this workspace.".into());
    }
    Ok(session)
}

async fn explicit_folder(path: PathBuf, remote: bool) -> Result<String, String> {
    let path = if !remote && let Ok(rest) = path.strip_prefix("~") { PathBuf::from(std::env::var_os("HOME").ok_or("No home folder is available.")?).join(rest) } else { path };
    let text = path.to_str().filter(|s| !s.contains('\0')).ok_or("The folder needs a valid text path.")?.to_owned();
    if !path.is_absolute() {
        return Err("Choose a folder by its full path on the requested host.".into());
    }
    if !remote && !tokio::task::spawn_blocking(move || path.is_dir()).await.map_err(|e| e.to_string())? {
        return Err(format!("The folder {text:?} is unavailable."));
    }
    Ok(text)
}

async fn current_folder(hub: &RexHub, pin: &Source, session: &SessionView) -> Option<String> {
    let block = selected_block(session)?;
    let key = BlockKey { host_key: pin.host.clone(), session_id: session.session_id.clone(), block_id: block.into() };
    let cached = {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let block = state.blocks.get(&key)?.lock().unwrap_or_else(|e| e.into_inner());
        if !block.is_terminal {
            return None;
        }
        block.pwd.clone()
    };
    let live = tokio::time::timeout(Duration::from_secs(2), pin.control.terminal_process(&session.session_id, block)).await;
    let paths = live.ok().and_then(Result::ok).map(|r| r.payload);
    let process = paths.as_ref().and_then(|p| p.foreground.as_ref().and_then(|t| t.cwd.clone()).or_else(|| p.child.as_ref().and_then(|t| t.cwd.clone())));
    process.into_iter().chain(std::iter::once(cached)).find(|p| p.starts_with('/') && !p.ends_with(" (deleted)") && !p.contains('\0'))
}

async fn approve(parent: olo_kit::WindowId, command: &str, host: &Host, folder: Option<&str>, permit: &Permit) -> Result<(), String> {
    if command.trim().is_empty() || command.contains('\0') {
        return Err("Supply a command line.".into());
    }
    let directory = folder.unwrap_or_else(|| olo_kit::tr!("Host default"));
    let message = format!(
        "{}\n{} {:?} ({:?})\n{} {directory:?}\n{} {command:?}",
        olo_kit::tr!("Run this command?"),
        olo_kit::tr!("Host:"),
        host.name,
        host.id,
        olo_kit::tr!("Folder:"),
        olo_kit::tr!("Command:"),
    );
    let (send, receive) = tokio::sync::oneshot::channel();
    let choice = std::sync::Mutex::new(Some(send));
    let alert = widgets::alert::open_protected_alert_over(parent, "Run Command", "warning", &message, &["Run", "Cancel"], move |button| {
        if let Some(reply) = choice.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = reply.send(button == Some(0));
        }
    });
    permit.prompt(&alert)?;
    let approved = tokio::time::timeout(Duration::from_secs(120), receive).await;
    alert.close();
    if matches!(approved, Ok(Ok(true))) { permit.waiting() } else { Err("The command was canceled.".into()) }
}

async fn create(
    workspace: &Workspace,
    host: &Host,
    label: Option<String>,
    session: Option<&Session>,
    folders: Vec<Option<PathBuf>>,
    command: Option<String>,
    caller: Permit,
) -> Result<Vec<Session>, String> {
    if workspace.selection.pinned.is_some() {
        return Err("Choose a regular workspace before opening a session or tab.".into());
    }
    let hub = app_hub().ok_or("The workspace closed.")?;
    let (pin, mut view) = source(&hub, &host.id, session.map(|s| s.id.as_str()))?;
    // Pin the connection before any disk checks and validate all folders
    // before creating the first tab.
    let mut paths = Vec::with_capacity(folders.len());
    for folder in folders {
        caller.waiting()?;
        paths.push(match folder {
            Some(path) => Some(explicit_folder(path, host.remote).await?),
            None => None,
        });
    }
    let mut opened = Vec::new();
    let count = paths.len();
    for (index, folder) in paths.into_iter().enumerate() {
        let permit = caller.item(index);
        permit.waiting()?;
        let folder = match (folder, &view) {
            (None, Some(current)) => current_folder(&hub, &pin, current).await,
            (folder, _) => folder,
        };
        if let Some(line) = &command {
            permit.waiting()?;
            approve(workspace.handle.id(), line, host, folder.as_deref(), &permit).await?;
        }
        if !workspace.handle.is_open() || !pin.current(&hub.state.lock().unwrap_or_else(|e| e.into_inner())) {
            return Err("The window or host changed.".into());
        }
        let created = hub
            .automation_create_until(&host.id, &pin.control, view.as_ref(), label.clone(), folder, command.clone(), permit.tracked())
            .await
            .map_err(|e| if opened.is_empty() { e } else { format!("Opened {} folders before the request stopped. {e}", opened.len()) })?;
        opened.push(Session {
            id: created.session_id.clone(),
            name: created.label.clone(),
            host: host.id.clone(),
            host_name: host.name.clone(),
            remote: host.remote,
            window_id: created.active_window_id.clone(),
        });
        if index + 1 < count {
            permit.record(|| json!(opened[index]));
        }
        view = Some(created);
    }
    if let Some(session) = opened.last() {
        present(workspace, pin, session.clone(), caller.item(count - 1)).await?;
    }
    Ok(opened)
}

/// Run on the client's worker runtime. Calling code must be a trusted
/// local activation, never a script or a VM message.
pub async fn perform(intent: Intent) -> Result<Outcome, String> {
    dispatch(workspace(None)?, intent, Permit::default()).await
}

pub(super) async fn perform_in(id: WinId, intent: Intent) -> Result<Outcome, String> {
    dispatch(workspace(Some(id))?, intent, Permit::default()).await
}

async fn dispatch(workspace: Workspace, intent: Intent, caller: Permit) -> Result<Outcome, String> {
    caller.waiting()?;
    let available = inventory_for(&workspace.selection, false)?;
    let session = match intent {
        Intent::GetRexSessionsIntent { only_current } => {
            return Ok(Outcome::Sessions { sessions: if only_current { available.current.into_iter().collect() } else { available.sessions } });
        }
        Intent::OpenRexSessionIntent { session } => {
            let requested = session.items().into_iter().next().ok_or("Choose a session.")?;
            let session = available.session(&requested)?.clone();
            let (pin, _) = source(the_hub(), &session.host, Some(&session.id))?;
            present(&workspace, pin, session, caller).await?
        }
        Intent::NewRexSessionIntent { name, host, folder, command } => {
            let host = match host {
                Some(name) => available.host(&name)?,
                None => available.local()?,
            };
            create(&workspace, host, name, None, vec![folder], command, caller).await?.remove(0)
        }
        Intent::RunRexCommandIntent { session, command, folder } => {
            let session = match &session {
                Some(query) => Some(available.session(query)?),
                None => available.current.as_ref(),
            };
            let host = match session {
                Some(s) => available.host(&s.host)?,
                None if workspace.selection.session.is_some() => return Err("The selected session closed.".into()),
                None => available.local()?,
            };
            create(&workspace, host, None, session, vec![folder], Some(command), caller).await?.remove(0)
        }
        Intent::OpenFoldersInRexIntent { folders } => {
            if folders.is_empty() {
                return Err("Choose at least one folder.".into());
            }
            let local = available.local()?;
            let paths = folders.into_iter().map(Some).collect();
            let current = available.current.as_ref().filter(|s| s.host == local.id);
            return Ok(Outcome::Folders { tabs: create(&workspace, local, None, current, paths, None, caller).await? });
        }
        Intent::RunRexActionIntent { action } => {
            let mut results = Vec::new();
            for (index, requested) in action.items().into_iter().enumerate() {
                let permit = caller.item(index);
                permit.waiting()?;
                if !results.is_empty() {
                    published(&workspace).await?;
                }
                // A preceding command can legitimately change the selected
                // pane, but the batch stays with its original window.
                let target = CommandTarget::capture(workspace.id)?;
                let include_args = matches!(&requested, ActionRef::Named { args: Some(_), .. })
                    || matches!(&requested, ActionRef::Text(name) | ActionRef::Named { id: name, .. } if name.starts_with("window.select_"));
                let (id, args) = inventory_for(&target.owner.selection, include_args)?.action(requested)?;
                let start = permit.clone();
                let run = in_window(&workspace, move |view, cx| {
                    target.check(view, &id, args.as_ref())?;
                    start.invoke(|| view.run_command(&id, args, cx))
                })
                .await?;
                let result = run.finish().await.map_err(|error| {
                    if error.code != "internal" {
                        permit.failed();
                    }
                    error.message
                })?;
                permit.record(|| result.clone());
                results.push(result);
            }
            if results.is_empty() {
                return Err("Choose at least one action.".into());
            }
            return Ok(Outcome::Actions { results });
        }
    };
    Ok(Outcome::Session { session })
}

pub fn submit(intent: Intent, done: impl FnOnce(Result<Outcome, String>) + Send + 'static) -> Result<(), String> {
    let hub = app_hub().ok_or("The Rex client has not started.")?;
    let owner = workspace(None)?;
    hub.rt.spawn(async move { done(dispatch(owner, intent, Permit::default()).await) });
    Ok(())
}

/// The command chooser may take focus but must never follow a changed pane.
#[derive(Clone)]
pub(crate) struct CommandTarget {
    owner: Workspace,
    source: Option<Source>,
    config: Option<(Source, u64, String)>,
}

pub(super) struct PalettePicker {
    owner: CommandTarget,
    pane: crate::hub::files::Pane,
    action: String,
    args: Option<Value>,
    activation: u64,
    until: Instant,
    timer: olo_kit::TimerId,
}

impl PalettePicker {
    fn source(action: &str, view: &mut RexWindow) -> Option<crate::hub::files::Pane> {
        let quick = matches!(action, "client.quick_look" | "files.quick_look");
        if !quick && !matches!(action, "pane.insert_file" | "pane.insert_photo" | "pane.insert_path" | "pane.go_to_directory") {
            return None;
        }
        let pane = the_hub().file_pane(&view.focused_block_key()?).ok()?;
        (!quick || pane.is_terminal() && !pane.has_selection()).then_some(pane)
    }
}

impl RexWindow {
    pub(super) fn resume_palette_picker(&mut self, cx: &mut olo_kit::Cx<Self>) {
        let Some(request) = self.pending_picker.take() else { return };
        cx.cancel(request.timer);
        if last_activated() != self.id || request.activation != cx.asked_forward() || Instant::now() >= request.until || !cx.is_window_active() {
            return;
        }
        if request.owner.check(self, &request.action, request.args.as_ref()) != Ok(keymap::KeyTarget::Client)
            || request.pane.check().is_err()
            || PalettePicker::source(&request.action, self).is_none_or(|pane| pane.key != request.pane.key)
        {
            ProviderRun::refused("The workspace changed. Choose the command again.").local(self.id);
            return;
        }
        self.execute_action(&request.action, request.args, cx);
    }
}

impl CommandTarget {
    pub(crate) fn palette_location(&self) -> Option<(&str, Option<&str>, Option<&str>)> {
        let from = &self.owner.selection;
        from.pinned.is_none().then_some((from.host.as_str(), from.session.as_deref(), from.tab.as_deref()))
    }

    pub(crate) fn connection(&self) -> Option<&olo_rex_client::ControlClient> {
        self.source.as_ref().map(|s| &s.control)
    }

    pub(crate) fn capture(id: WinId) -> Result<Self, String> {
        let owner = workspace(Some(id))?;
        let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
        let source = Source::capture(&state, &owner.selection.host);
        let config = state.hosts.get("local").and_then(|host| {
            let version = host.keymap_config.as_ref()?;
            Some((Source::capture(&state, "local")?, version.generation, version.hash.clone()))
        });
        Ok(Self { owner, source, config })
    }

    fn check(&self, view: &RexWindow, action: &str, args: Option<&Value>) -> Result<keymap::KeyTarget, String> {
        let before = &self.owner.selection;
        let changed = "The workspace changed. Choose the command again.";
        if self.owner.id != view.id || view.active_host != before.host || view.active_session != before.session {
            return Err(changed.into());
        }
        if before.find_focused && keymap::action_spec(action).is_some_and(steps_find) && (!view.find_open || !view.terminals_shown.get() || view.pending_focus.is_some() || view.overlay.is_some()) {
            return Err(changed.into());
        }
        let target = app().keymap.target(action).ok_or("The selected command is no longer available.")?;
        if keymap::action_spec(action).is_some_and(|spec| !spec.supports_connection(self.connection())) {
            return Err("This Rex server cannot run the selected command.".into());
        }
        let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
        if !self.source.as_ref().map_or_else(|| Source::capture(&state, &before.host).is_none(), |s| s.current(&state)) {
            return Err(changed.into());
        }
        if let Some(id) = &before.session {
            let Some(session) = state.hosts.get(&before.host).and_then(|h| h.sessions.get(id)) else {
                // An offline workspace keeps the session ID to restore. Connect and
                // Disconnect check the named host and its connection in host_actions.
                if self.source.is_none()
                    && before.tab.is_none()
                    && before.block.is_none()
                    && target == keymap::KeyTarget::Client
                    && matches!(action, "client.host.connect" | "client.host.disconnect")
                    && args.and_then(|a| a["host"].as_str()).is_some_and(|host| !host.trim().is_empty())
                {
                    return Ok(target);
                }
                return Err(changed.into());
            };
            let tab = session.active_window().or_else(|| session.windows.first());
            if tab.map(|w| &w.window_id) != before.tab.as_ref() || selected_block(session) != before.block.as_deref() {
                return Err(changed.into());
            }
            if target == keymap::KeyTarget::Block {
                let (_, _, info) = session.find_block(before.block.as_deref().ok_or(changed)?).ok_or(changed)?;
                if !action.strip_prefix(&info.creator_name).is_some_and(|s| s.starts_with('.')) {
                    return Err("Select a pane that supports this command.".into());
                }
            }
        } else if target == keymap::KeyTarget::Block {
            return Err("Select a pane first.".into());
        }
        if target == keymap::KeyTarget::Server
            && !self
                .config
                .as_ref()
                .is_some_and(|(source, generation, hash)| source.current(&state) && state.hosts["local"].keymap_config.as_ref().is_some_and(|c| c.generation == *generation && c.hash == *hash))
        {
            return Err("The Rex configuration changed. Choose the command again.".into());
        }
        Ok(target)
    }

    // A palette selection can reveal a setting without submitting a value.
    // It never enters command dispatch or changes the profile.
    pub(crate) fn open_setting(&self, id: &'static str) {
        let target = self.clone();
        self.owner.handle.update(move |view, _| {
            let opened = target.check(view, id, None).and_then(|kind| {
                if kind != keymap::KeyTarget::Client || !id.starts_with("client.setting.") {
                    return Err("Unknown setting.".into());
                }
                preferences::open(Some(id))
            });
            if let Err(reason) = opened {
                ProviderRun::refused(reason).local(view.id);
            }
        });
    }

    pub(crate) fn run(&self, action: String, args: Option<Value>) {
        let target = self.clone();
        self.owner.handle.update(move |view, cx| {
            let kind = match target.check(view, &action, args.as_ref()) {
                Ok(kind) => kind,
                Err(reason) => {
                    ProviderRun::refused(reason).local(view.id);
                    return;
                }
            };
            cx.activate_window();
            // The palette still has focus until the compositor activates
            // this window. Keep the original pane until that one activation.
            if kind == keymap::KeyTarget::Client
                && !(view.window_active && cx.is_window_active())
                && let Some(pane) = PalettePicker::source(&action, view)
            {
                if let Some(previous) = view.pending_picker.take() {
                    cx.cancel(previous.timer);
                }
                let patience = Duration::from_secs(2);
                let activation = cx.asked_forward();
                let timer = cx.after_do(patience, move |view, _| {
                    let _ = view.pending_picker.take_if(|p| p.activation == activation);
                });
                view.pending_picker = Some(Box::new(PalettePicker { owner: target, pane, action, args, activation, until: Instant::now() + patience, timer }));
                return;
            }
            if matches!(kind, keymap::KeyTarget::Server | keymap::KeyTarget::Block) {
                view.server_action(action, args, kind == keymap::KeyTarget::Block, "palette").local(view.id);
            } else {
                view.execute_action(&action, args, cx);
            }
        });
    }
}

pub(crate) fn shortcuts_changed() {
    // User overrides can change while init.lua keeps its generation and hash.
    app().keymap_version = None;
    handle_hub_notice(HubNotice::StateChanged);
}
