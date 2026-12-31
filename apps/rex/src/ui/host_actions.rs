//! Host operations start from a local command. A picker captures both the
//! saved record and its current destination. Recheck those before acting.

pub(super) mod saved;

use super::automation::Permit;
use super::*;
use olo_kit::{Cx, widgets::MenuField};
use olo_rex_client::RexEndpoint;
use tokio::sync::{oneshot, watch};

type Answer = Result<Value, String>;

static CHANGED: std::sync::OnceLock<watch::Sender<()>> = std::sync::OnceLock::new();

pub(super) fn changed() {
    if let Some(notice) = CHANGED.get() {
        let _ = notice.send(());
    }
}

fn changes() -> watch::Receiver<()> {
    CHANGED.get_or_init(|| watch::channel(()).0).subscribe()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Operation {
    Account,
    Permissions,
    Switch,
    Connect,
    Disconnect,
    Remove,
    Restart,
    RestartSelected,
    Forward,
    StopForward,
}

impl Operation {
    fn named(provider: &str) -> Option<Self> {
        Some(match provider {
            "client.host.switch" => Self::Switch,
            "client.host.connect" => Self::Connect,
            "client.host.disconnect" => Self::Disconnect,
            "client.host.remove" => Self::Remove,
            "client.server.restart" => Self::Restart,
            "client.host.forward_port" => Self::Forward,
            "client.host.close_port_forward" => Self::StopForward,
            _ => return None,
        })
    }

    fn verb(self) -> &'static str {
        match self {
            Self::Account | Self::Permissions => "Open",
            Self::Switch => "Switch",
            Self::Connect => "Connect",
            Self::Disconnect => "Disconnect",
            Self::Remove => "Remove…",
            Self::Restart | Self::RestartSelected => "Restart…",
            Self::Forward => "Open Forward…",
            Self::StopForward => "Stop Forward…",
        }
    }

    fn eligible(self, local: bool, state: &HostConnState, saved: bool) -> bool {
        match self {
            Self::Account => !local,
            Self::Permissions => local || saved,
            Self::Connect => !local && matches!(state, HostConnState::Disconnected | HostConnState::Error(_) | HostConnState::Reconnecting { .. }),
            Self::Disconnect => !local && !matches!(state, HostConnState::Disconnected),
            Self::Remove => !local && saved,
            Self::Switch | Self::Restart | Self::RestartSelected | Self::Forward | Self::StopForward => true,
        }
    }
}

#[derive(Clone)]
struct Choice {
    key: String,
    label: String,
    address: String,
    original: Option<String>,
    instance: u64,
    connection: u64,
    waiting: bool,
    preferred: Option<(String, String)>,
}

const UNMANAGED: &str = "Ask this server’s administrator to restart it.";
const GONE: &str = "The host or its connection changed. Choose the host again.";

impl Choice {
    fn capture(state: &HubState, key: &str, operation: Operation) -> Option<Self> {
        let host = state.hosts.get(key)?;
        let mut saved = state.settings.saved_hosts.iter().filter(|h| h.id == key);
        let original = saved.next().map(|h| h.endpoint.clone());
        if saved.next().is_some() || !operation.eligible(host.is_local, &host.conn_state, original.is_some()) {
            return None;
        }
        let waiting = host.awaiting_connection();
        let preferred = if operation == Operation::Connect && !waiting { crate::hub::routes::preferred(state, key) } else { None };
        let address = preferred.as_ref().map_or(&host.endpoint_raw, |(endpoint, _)| endpoint);
        if !host.is_local && crate::hub::routes::validate(address).is_err() {
            return None;
        }
        Some(Self { key: key.to_owned(), label: host.label.clone(), address: address.clone(), original, instance: host.host_instance_id, connection: host.control_generation(), waiting, preferred })
    }

    fn check(&self, state: &HubState, operation: Operation) -> Result<(), String> {
        let now = Self::capture(state, &self.key, operation).ok_or(GONE)?;
        if self.instance != now.instance || self.label != now.label || self.original != now.original || self.address != now.address {
            return Err(GONE.into());
        }
        if matches!(operation, Operation::Connect | Operation::Disconnect | Operation::Restart | Operation::RestartSelected)
            && (self.connection != now.connection || self.waiting != now.waiting || self.preferred != now.preferred)
        {
            return Err(GONE.into());
        }
        Ok(())
    }

    fn current(&self, operation: Operation) -> bool {
        self.check(&the_hub().state.lock().unwrap_or_else(|e| e.into_inner()), operation).is_ok()
    }
}

// Resolve against the whole inventory. An unavailable ID or a second
// matching name cannot disappear merely because the picker filtered it out.
fn pick<'a>(state: &'a HubState, name: &'a str) -> Result<&'a str, String> {
    if name.trim().is_empty() {
        return Err("Choose an available host by name or ID.".into());
    }
    if name == "local" || state.hosts.contains_key(name) || state.settings.saved_hosts.iter().any(|h| h.id == name) {
        return Ok(name);
    }
    let mut matching = state.hosts.iter().filter(|(_, h)| h.label.eq_ignore_ascii_case(name));
    let (key, _) = matching.next().ok_or("Choose an available host by name or ID.")?;
    if matching.next().is_some() {
        return Err("More than one host has this name. Use its ID.".into());
    }
    Ok(key)
}

enum Selection {
    Exact(Choice),
    Picker(Vec<Choice>),
}

fn selection(state: &HubState, operation: Operation, host: Option<&Value>, active: &str) -> Result<Selection, String> {
    let requested = match host {
        // The public restart always targets this computer. Even the home
        // entry can point at a remote server or an unmanaged socket.
        _ if operation == Operation::Restart => {
            if host.is_some() || !state.hosts.get("local").is_some_and(|h| h.is_local && matches!(h.endpoint, Some(RexEndpoint::Local { autostart: true }))) {
                return Err(UNMANAGED.into());
            }
            Some("local")
        }
        Some(name) => Some(pick(state, name.as_str().ok_or("Choose an available host by name or ID.")?)?),
        None if matches!(operation, Operation::Forward | Operation::StopForward | Operation::RestartSelected) => Some(active),
        None => None,
    };
    let mut rows = Vec::new();
    for key in &state.host_order {
        if requested.is_some_and(|id| key != id) {
            continue;
        }
        let Some(choice) = Choice::capture(state, key, operation) else { continue };
        if requested.is_some() {
            return Ok(Selection::Exact(choice));
        }
        rows.push(choice);
    }
    if rows.is_empty() {
        return Err("There’s no available host for this action.".into());
    }
    Ok(Selection::Picker(rows))
}

fn unchanged_process(before: &olo_rex_client::ServerStatus, after: &olo_rex_client::ServerStatus) -> bool {
    after.pid != 0
        && after.pid == before.pid
        && !before.instance_id.is_empty()
        && before.instance_id == after.instance_id
        && before.host_id == after.host_id
        && before.session_count == after.session_count
}

const PICKER_TITLE: &str = "Choose a Host";

struct Picker {
    choices: Vec<Choice>,
    index: usize,
    operation: Operation,
    done: Option<oneshot::Sender<Choice>>,
}

impl View for Picker {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        cx.set_window_title(olo_kit::words::of(PICKER_TITLE));
        let labels = self.choices.iter().map(|h| h.label.clone().into()).collect();
        let list = MenuField::new("select-host", labels, self.index).label("Host:").on_change(cx.listener(|v: &mut Self, i: &usize, cx| {
            if *i < v.choices.len() {
                v.index = *i;
                cx.invalidate();
            }
        }));
        let host = &self.choices[self.index];
        div()
            .w_full()
            .p(px(m::WINDOW_INSET))
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .child(list)
            .child(StringView::new(host.address.clone()).wrap(true))
            .child(StringView::new(host.key.clone()).dim(true).wrap(true))
            .child(div().flex().justify_end().gap(px(m::SPACING)).mt(px(m::SPACING)).child(Button::new("Cancel").on_click(cx.listener(|_: &mut Self, _, cx| cx.request_close()))).child(
                Button::new(self.operation.verb()).default(true).on_click(cx.listener(|v: &mut Self, _, cx| {
                    if let Some(sender) = v.done.take() {
                        let _ = sender.send(v.choices[v.index].clone());
                    }
                    cx.request_close();
                })),
            ))
    }
}

async fn approved(win: WinId, permit: &Permit, title: &str, question: &str, verb: &str) -> Result<bool, String> {
    let parent = wins().map.get(&win).map(|slot| slot.handle.id()).ok_or("The workspace closed.")?;
    let (send, answer) = oneshot::channel();
    let sender = Mutex::new(Some(send));
    let window = widgets::alert::open_protected_alert_over(parent, title, "warning", question, &[verb, "Cancel"], move |selected| {
        if let Some(sender) = sender.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = sender.send(selected == Some(0));
        }
    });
    permit.prompt(&window)?;
    let accepted = answer.await.unwrap_or(false);
    permit.waiting()?;
    Ok(accepted)
}

async fn confirm(win: WinId, permit: &Permit, title: &str, question: &str, verb: &str) -> Result<(), String> {
    if approved(win, permit, title, question, verb).await? { Ok(()) } else { Err("The request was canceled.".into()) }
}

async fn select(win: WinId, choice: Choice, permit: Permit) -> Answer {
    let window = {
        let registry = wins();
        registry
            .map
            .iter()
            .filter(|(_, w)| w.role == WinRole::Workspace && w.selection.pinned.is_none() && w.selection.terminal && w.selection.host == choice.key)
            .min_by_key(|(id, w)| (!w.selection.active, **id))
            .map(|(_, w)| w.handle.clone())
            .or_else(|| registry.map.get(&win).filter(|w| w.selection.pinned.is_none()).map(|w| w.handle.clone()))
            .ok_or("Choose an unpinned workspace first.")?
    };
    let (tx, rx) = oneshot::channel();
    window.update(move |v, cx| {
        if !choice.current(Operation::Switch) || v.role != WinRole::Workspace || v.presentation.pinned.is_some() || v.active_screen.is_some() {
            let _ = tx.send(Err(GONE.into()));
            return;
        }
        if let Err(why) = permit.begin() {
            let _ = tx.send(Err(why));
            return;
        }
        if v.active_host != choice.key {
            v.message(WinMsg::SelectHost(choice.key), cx);
        }
        cx.activate_window();
        let _ = tx.send(Ok(json!({"host":v.active_host, "session":v.active_session})));
    });
    rx.await.map_err(|_| "The workspace closed.".to_owned())?
}

fn forget(hosts: &mut Vec<olo_protocol::RexHost>, expected: &olo_protocol::RexHost, permit: &Permit) -> Result<(), String> {
    let mut matching = hosts.iter().enumerate().filter(|(_, host)| host.id == expected.id);
    let (index, record) = matching.next().ok_or(GONE)?;
    if matching.next().is_some() || record != expected || record.moved_to.is_some() {
        return Err(GONE.into());
    }
    permit.begin()?;
    hosts.remove(index);
    Ok(())
}

async fn remove(win: WinId, choice: Choice, permit: Permit) -> Answer {
    let record = saved::read_record(&choice).await?;
    let destination = format!("{} · {}", record.id, record.endpoint.trim());
    let inspect = || crate::vault::removal(&choice.key).map_err(crate::vault::Failure::caption);
    let copy = inspect()?;
    let needs_pause = copy.as_ref().filter(|c| !c.paused || c.pending);
    let pending = || olo_kit::tr!("Rex kept the address. Check the original host in Host Sync. Remove it when you see “Access paused”.").to_string();
    let (question, verb) = match needs_pause {
        Some(c) if !c.connected && c.paused => return Err(pending()),
        Some(c) if !c.connected => {
            (olo_kit::tr!("Pause vault access for “{}” ({})? Rex can’t sync now. The original host can use its copies until they expire or it syncs.", c.name, destination), "Pause Access")
        }
        Some(c) => (
            olo_kit::tr!(
                "Pause vault access for “{}” ({}) in this profile and remove the address from all Rex clients here? Rex waits for the host to confirm. Programs keep running.",
                c.name,
                destination
            ),
            "Pause and Remove",
        ),
        None => (
            olo_kit::tr!(
                "Remove “{}” ({}) and its desktop permissions? Rex disconnects this address in every profile. Programs keep running. Copies from another vault may still work.",
                choice.label,
                destination
            ),
            "Remove Host",
        ),
    };
    confirm(win, &permit, "Remove Host", &question, verb).await?;
    if !choice.current(Operation::Remove) || inspect()? != copy {
        return Err(GONE.into());
    }
    if let Some(target) = needs_pause {
        permit.begin()?;
        let result = target.revoke().await;
        let current = inspect()?;
        if current.as_ref().is_some_and(|c| c.id == target.id && c.paused && (c.pending || !target.connected)) {
            return Err(pending());
        }
        result.map_err(crate::vault::Failure::caption)?;
    }
    if !choice.current(Operation::Remove) {
        return Err(GONE.into());
    }
    let mut notices = changes();
    let key = choice.key;
    let key_for_check = key.clone();
    let (tx, rx) = oneshot::channel();
    if !olo_kit::settings::update(move |settings| {
        // A second window can resume sharing while this request waits
        // for the settings service. Keep the address until the copy is clear.
        let ready = crate::vault::removal(&key_for_check).map_err(crate::vault::Failure::caption).and_then(|now| match (copy.as_ref(), now.as_ref()) {
            (None, None) => Ok(()),
            (Some(was), Some(current)) if was.id == current.id && current.paused && !current.pending => Ok(()),
            _ => Err(GONE.into()),
        });
        let _ = tx.send(ready.and_then(|()| forget(&mut settings.rex.hosts, &record, &permit)));
    }) {
        return Err("Couldn’t reach the desktop settings service.".into());
    }
    rx.await.map_err(|_| GONE)??;
    tokio::time::timeout(Duration::from_secs(10), async move {
        loop {
            if !the_hub().state.lock().unwrap_or_else(|e| e.into_inner()).hosts.contains_key(&key) {
                return Ok(json!({"removed":key}));
            }
            notices.changed().await.map_err(|_| GONE)?;
        }
    })
    .await
    .map_err(|_| "The desktop didn’t confirm the removal.".to_owned())?
}

fn connection_ready(previous: Option<&olo_rex_client::ServerStatus>, current: Option<&olo_rex_client::ServerStatus>) -> Result<bool, &'static str> {
    let Some(previous) = previous else { return Ok(true) };
    let Some(current) = current else { return Ok(false) };
    if previous.host_id.as_deref().is_some_and(|id| !id.is_empty()) && current.host_id != previous.host_id {
        return Err(GONE);
    }
    Ok(!current.instance_id.is_empty() && current.instance_id != previous.instance_id)
}

async fn connected(key: &str, instance: u64, previous: Option<&olo_rex_client::ServerStatus>) -> Answer {
    let mut notices = changes();
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            {
                let state = the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
                let host = state.hosts.get(key).filter(|h| h.host_instance_id == instance).ok_or(GONE)?;
                match &host.conn_state {
                    HostConnState::Error(why) if !host.awaiting_connection() => return Err(why.clone()),
                    HostConnState::Disconnected if !host.awaiting_connection() => return Err("The host was disconnected.".to_owned()),
                    HostConnState::Connected if connection_ready(previous, host.server_status.as_ref())? => {
                        let mut result = json!({"host":key, "endpoint":host.endpoint_raw, "api_revision":host.api_revision()});
                        if let Some(known) = crate::hub::routes::duplicate(&state, key) {
                            result["also_saved_as"] = json!(known.key);
                        }
                        return Ok(result);
                    }
                    _ => {}
                }
            }
            notices.changed().await.map_err(|_| GONE)?;
        }
    })
    .await
    .map_err(|_| "Rex hasn’t confirmed the connection. Check the host’s status.".to_owned())?
}

fn restart_question(address: &str, sessions: usize, shared: bool) -> String {
    let warning = if shared { "Restarting the shared server needs administrator access and ends everyone’s programs." } else { "Restarting the server ends every program in its open sessions." };
    olo_kit::tr!("Restart Rex on {}? Open sessions on this server · {}\n{}", address, sessions, olo_kit::words::tr(warning))
}

async fn restart(win: WinId, choice: Choice, operation: Operation, permit: Permit) -> Answer {
    use olo_rex_client::{
        provision::{self, RootBy, Runner},
        tune::RexScope,
    };
    let hub = the_hub();
    let (control, endpoint) = {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let host = state.hosts.get(&choice.key).ok_or(GONE)?;
        (host.control.clone().ok_or(GONE)?, host.endpoint.clone().ok_or(GONE)?)
    };
    let mut over = match endpoint {
        RexEndpoint::Local { autostart: true } if choice.key == "local" => None,
        RexEndpoint::Ssh { target, .. } if operation == Operation::RestartSelected => {
            let runner = hub.over_ssh(target, None, RootBy::Login);
            if runner.rex_scope().is_none() {
                return Err("Manage this custom socket on the server.".into());
            }
            Some(runner)
        }
        _ => return Err(UNMANAGED.into()),
    };
    let status = control.server_status().await.map_err(|e| e.to_string())?.payload;
    let sessions = control.session_list().await.map_err(|e| e.to_string())?.payload;
    let shared = over.as_ref().is_some_and(|r| r.rex_scope() == Some(RexScope::Shared));
    let question = restart_question(&choice.address, status.session_count, shared);
    confirm(win, &permit, "Restart Rex Server", &question, "Restart").await?;
    if !choice.current(operation) {
        return Err(GONE.into());
    }
    let current = control.server_status().await.map_err(|e| e.to_string())?.payload;
    if !unchanged_process(&status, &current) || sessions != control.session_list().await.map_err(|e| e.to_string())?.payload {
        return Err(GONE.into());
    }
    if let Some(runner) = &mut over {
        if shared && provision::can_sudo(runner).await {
            runner.root_by = RootBy::Sudo;
        }
        let service = if shared { "systemctl" } else { "systemctl --user" };
        let command = format!(r#"[ "$({service} show --value --property=MainPID rex.service)" = "{}" ] && {service} try-restart rex.service"#, current.pid);
        permit.begin()?;
        let ran = runner.run(shared, &command, &mut |_| {}).await.map_err(|e| e.why)?;
        if !ran.ok() {
            return Err("The managed service didn’t confirm the restart. Check its Server window.".into());
        }
    } else {
        permit.begin()?;
        control.server_stop().await.map_err(|e| e.to_string())?;
    }
    connected(&choice.key, choice.instance, Some(&current)).await
}

impl RexWindow {
    pub(super) fn host_action(&mut self, provider: &str, args: Option<&Value>, _cx: &mut Cx<Self>) -> Option<ProviderRun> {
        crate::alternate::profile()?;
        if matches!(provider, "app.add_host" | "client.host.add") {
            return Some(windows::blocking(|| {
                windows::preferences("rex", Some("add-saved-host".into()))?;
                Ok(json!({"requested":"add-host"}))
            }));
        }
        Some(self.run_host_action(Operation::named(provider)?, args))
    }

    pub(super) fn restart_selected_host(&self) -> ProviderRun {
        self.run_host_action(Operation::RestartSelected, None)
    }

    /// A personal app can offer a tool. Only this native picker sees or
    /// chooses the destination, even when just one host is eligible.
    pub(super) fn choose_tool_host(&self, account: bool) -> ProviderRun {
        self.run_host_action(if account { Operation::Account } else { Operation::Permissions }, None)
    }

    fn run_host_action(&self, operation: Operation, args: Option<&Value>) -> ProviderRun {
        let permit = Permit::current().unwrap_or_default();
        if let Err(why) = permit.waiting() {
            return ProviderRun::refused(why);
        }
        if self.role != WinRole::Workspace || self.active_screen.is_some() {
            return ProviderRun::refused("Choose the Rex workspace first.");
        }
        let hub = the_hub();
        let selection = {
            let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            selection(&state, operation, args.and_then(|a| a.get("host")), &self.active_host)
        };
        let win = self.id;
        let (tx, rx) = oneshot::channel();
        match selection {
            Err(why) => return ProviderRun::refused(why),
            Ok(Selection::Exact(choice)) => {
                let _ = tx.send(choice);
            }
            Ok(Selection::Picker(rows)) => {
                let index = rows.iter().position(|r| r.key == self.active_host).unwrap_or(0);
                let window = olo_kit::open_window(WindowOptions::new(PICKER_TITLE, 400., 180.).dialog(), move |cx| {
                    if matches!(operation, Operation::Account | Operation::Permissions) {
                        olo_kit::agent::protect(cx, true);
                    }
                    Picker { choices: rows, index, operation, done: Some(tx) }
                });
                if let Err(why) = permit.prompt(&window) {
                    return ProviderRun::refused(why);
                }
            }
        }
        ProviderRun::pending(async move {
            let choice = rx.await.map_err(|_| "Host selection canceled.")?;
            permit.waiting()?;
            if !choice.current(operation) {
                return Err(GONE.into());
            }
            match operation {
                Operation::Account | Operation::Permissions => {
                    permit.begin()?;
                    if operation == Operation::Account {
                        super::open_account(hub, &choice.key);
                    } else {
                        windows::preferences("rex", Some(olo_rex_manage::host_tab(&choice.key, Some("permissions"))))?;
                    }
                    Ok(Value::Null)
                }
                Operation::Switch => select(win, choice, permit).await,
                Operation::Disconnect => {
                    hub.disconnect_host_checked(&choice.key, |state| {
                        choice.check(state, operation)?;
                        permit.begin()
                    })
                    .await?;
                    Ok(json!({"disconnected":choice.key}))
                }
                Operation::Connect => {
                    hub.connect_host_checked(&choice.key, |state| {
                        choice.check(state, operation)?;
                        permit.begin()
                    })?;
                    connected(&choice.key, choice.instance, None).await
                }
                Operation::Remove => remove(win, choice, permit).await,
                Operation::Restart | Operation::RestartSelected => restart(win, choice, operation, permit).await,
                Operation::Forward | Operation::StopForward => routes::request(&choice.key, operation == Operation::StopForward, permit).await,
            }
        })
    }
}

#[cfg(test)]
mod tests;
