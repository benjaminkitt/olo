//! Agent references name a pane on one server. Resolve both ends from
//! this desktop's session views before asking either service anything.

use super::*;
use bridge::BridgeResponse;
use olo_rex_client::ClientPerformRequested;
use olo_rex_link::agents::{AgentTell, DesktopPolicy};

#[cfg(test)]
mod tests;

const DENIED: &str = "the sending host needs “Control Rex windows and panes” in Preferences";
const GONE: &str = "the Rex connection, session or pane changed. Copy its reference again in Rex Activity";
const NO_SENDER: &str = "couldn't verify the sending Rex pane";

fn refusal(why: &str) -> BridgeResponse {
    BridgeResponse::refused(format!("olo agent: {why}\n"))
}

// A host can still be running an older service under an upgrade hold.
// Only its explicit unknown-command reply identifies that case.
fn unknown_operation(reply: &BridgeResponse, op: &str) -> bool {
    !reply.ok
        && reply.data.as_ref().is_some_and(|data| data["code"] == 2)
        && reply.stderr.as_deref().and_then(|s| s.lines().next()).is_some_and(|line| line == format!("olo agent: unknown command `{op}`"))
}

// A key is explicit. A bare name must match exactly one saved label,
// counting disconnected hosts too. Never try a key as a label or vice versa.
fn host_for(st: &HubState, authority: &str) -> Result<String, &'static str> {
    let mut found = st.hosts.values().filter(|h| {
        if authority == olo_kit_base::tracker::LOCAL_HOST {
            h.is_local
        } else if let Some(id) = authority.strip_prefix(KEY_AUTHORITY) {
            !h.is_local && h.key == id
        } else {
            !h.is_local && h.label == authority && !authority.eq_ignore_ascii_case(olo_kit_base::tracker::LOCAL_HOST)
        }
    });
    let host = found.next().ok_or("unknown Rex host")?;
    if found.next().is_some() {
        return Err("more than one Rex host has that name. Copy the reference again in Rex Activity");
    }
    Ok(host.key.clone())
}

fn bare_block(id: &str) -> &str {
    id.strip_prefix("block:").unwrap_or(id)
}

struct Pane {
    server: client::Source,
    pin: (u64, u64),
    key: BlockKey,
    window: String,
    program: Option<(u32, Option<olo_agent_screen::Agent>)>,
    runtime: Option<std::sync::Weak<Mutex<BlockRuntime>>>,
}

impl Pane {
    fn find(st: &HubState, host: &str, block: &str) -> Result<Self, &'static str> {
        let server = client::Source::capture(st, host).ok_or("the Rex host isn't connected")?;
        let pin = host_live_pin_in(&st.hosts, host).ok_or(GONE)?;
        let h = &st.hosts[host];
        if h.is_local && h.server_socket.is_none() {
            return Err("no local Rex server socket is available");
        }
        if !h.is_local && (!matches!(h.helper, HostHelper::Used | HostHelper::Ready) || h.helper_current != Some(true)) {
            return Err("this Rex host needs a current Olo helper");
        }
        let id = bare_block(block);
        let mut found = None;
        for (sid, session) in &h.sessions {
            for window in &session.windows {
                for info in window.all_blocks().filter(|b| bare_block(&b.block_id) == id) {
                    if found.is_some() || sid != &session.session_id || !files::terminal(info) || !files::ready(info) {
                        return Err(GONE);
                    }
                    let key = BlockKey { host_key: host.into(), session_id: sid.clone(), block_id: info.block_id.clone() };
                    found = Some((key, window.window_id.clone()));
                }
            }
        }
        let (key, window) = found.ok_or("this host has no connected pane with that ID")?;
        let runtime = st.blocks.get(&key);
        let program = if let Some(pane) = runtime {
            let pane = pane.lock().unwrap_or_else(|e| e.into_inner());
            if pane.has_ended() {
                return Err(GONE);
            }
            pane.process.as_ref().and_then(terminal_program).map(|p| (p.pid, coding_agent(p)))
        } else {
            None
        };
        Ok(Self { server, pin, key, window, program, runtime: runtime.map(Arc::downgrade) })
    }

    fn current(&self, st: &HubState) -> bool {
        if !self.server.current(st) || !host_matches_pin_in(&st.hosts, &self.key.host_key, self.pin.0, self.pin.1) {
            return false;
        }
        let Ok(now) = Self::find(st, &self.key.host_key, &self.key.block_id) else { return false };
        now.key == self.key
            && now.window == self.window
            && self.program.is_none_or(|program| now.program == Some(program))
            && self.runtime.as_ref().is_none_or(|r| now.runtime.as_ref().is_some_and(|n| r.ptr_eq(n)))
    }
}

struct Delivery {
    source: Pane,
    pid: u32,
    command: Command,
}

enum Command {
    Tell { target: Box<Pane>, message: AgentTell },
    Targets { json: bool },
    // Keep lookup failures private until the service verifies the caller.
    Unavailable(&'static str),
}

fn address(host: &HostRuntime) -> String {
    if host.is_local { olo_kit_base::tracker::LOCAL_HOST.to_owned() } else { format!("{KEY_AUTHORITY}{}", host.key) }
}

// Use the current session views and process reports. Discovery never
// starts a helper, connects to another server or reads a terminal.
fn targets(st: &HubState, as_json: bool) -> BridgeResponse {
    use std::collections::BTreeMap;
    use std::fmt::Write as _;
    let mut hosts: Vec<_> = st.hosts.values().filter(|h| h.conn_state == HostConnState::Connected && h.control.as_ref().is_some_and(|c| !c.is_closed())).collect();
    hosts.sort_by_key(|host| (&host.label, &host.key));
    let mut rows = Vec::new();
    let mut out = String::new();
    for host in hosts {
        let authority = address(host);
        // Pane::find needs a unique ID on this host. A second pane
        // with that ID counts even if it never ran an agent.
        let mut unique = HashMap::new();
        for block in host.sessions.values().flat_map(|s| &s.windows).flat_map(|w| w.all_blocks()) {
            unique.entry(bare_block(&block.block_id)).and_modify(|only| *only = false).or_insert(true);
        }
        let mut sessions: BTreeMap<_, _> = host.session_summaries.iter().map(|s| (s.session_id.as_str(), s.label.as_str())).collect();
        sessions.extend(host.sessions.values().map(|s| (s.session_id.as_str(), s.label.as_str())));
        let mut listed = Vec::new();
        if !as_json {
            let _ = writeln!(out, "Host {:?} ({authority:?})", host.label);
        }
        for (id, label) in sessions {
            if !as_json {
                let _ = writeln!(out, "  Session {label:?} ({id:?})");
            }
            let mut agents = Vec::new();
            for window in host.sessions.get(id).into_iter().flat_map(|s| &s.windows) {
                for info in window.all_blocks().filter(|b| files::terminal(b) && files::ready(b)) {
                    if unique.get(bare_block(&info.block_id)) != Some(&true) {
                        continue;
                    }
                    let key = BlockKey { host_key: host.key.clone(), session_id: id.into(), block_id: info.block_id.clone() };
                    let child = st.subagent_for_block(&key).filter(|c| c.exited_at.is_none());
                    let process = st.blocks.get(&key).map(|r| r.lock().unwrap_or_else(|e| e.into_inner()));
                    if process.as_ref().is_some_and(|r| r.has_ended()) {
                        continue;
                    }
                    let agent = if let Some(p) = process.as_ref().and_then(|r| r.process.as_ref()) {
                        terminal_program(p).and_then(coding_agent)
                    } else {
                        child.and_then(|c| c.cli.screen_agent())
                    };
                    let Some(agent) = agent else { continue };
                    let name = child
                        .and_then(|c| c.name.as_deref())
                        .or_else(|| (!window.label.is_empty()).then_some(window.label.as_str()))
                        .filter(|name| !name.contains(char::is_control))
                        .unwrap_or_else(|| agent.name());
                    let reference = agent_reference(&authority, &key.block_id, name);
                    if as_json {
                        agents.push(json!({"name":name,"reference":reference}));
                    } else {
                        let _ = writeln!(out, "    {name:?}  {reference}");
                    }
                }
            }
            if as_json {
                listed.push(json!({"id":id,"label":label,"agents":agents}));
            }
        }
        if as_json {
            rows.push(json!({"host":authority,"label":host.label,"sessions":listed}));
        }
    }
    if as_json {
        out = format!("{}\n", json!({"hosts":rows}));
    }
    if out.len() > 400 * 1024 {
        return refusal("the list of connected agents is too large for one Rex reply");
    }
    BridgeResponse { ok: true, stdout: Some(out), ..Default::default() }
}

// Rex can report only the terminal child. Pin the same process that
// discovery and the final check use, even when no foreground is listed.
fn terminal_program(snapshot: &TerminalProcessSnapshot) -> Option<&olo_rex_client::ProcessInfo> {
    snapshot.foreground.as_ref().or(snapshot.child.as_ref()).filter(|p| p.pid > 0)
}

fn coding_agent(p: &olo_rex_client::ProcessInfo) -> Option<olo_agent_screen::Agent> {
    let args = [p.argv0.clone(), p.script.clone(), p.invoked_path.clone()].into_iter().flatten().collect::<Vec<_>>();
    olo_agent_screen::identify(&p.name, p.path.as_deref().unwrap_or_default(), &args)
}

struct ServiceRequest {
    host: String,
    pin: (u64, u64),
    op: &'static str,
    args: Value,
    sender: Option<BlockKey>,
}

impl Delivery {
    fn receive(st: &mut HubState, host: &str, ctrl: &ControlClient, req: &ClientPerformRequested) -> Option<Result<Self, &'static str>> {
        let origin = st.hosts.get_mut(host).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(ctrl)))?;
        if req.call_id.is_empty() || !origin.client_calls.remember(&req.call_id) {
            return None;
        }
        Some(Self::capture(st, host, ctrl, req))
    }

    fn capture(st: &HubState, host: &str, ctrl: &ControlClient, req: &ClientPerformRequested) -> Result<Self, &'static str> {
        let principal = &req.requester.principal;
        let pid = principal.pid.filter(|p| *p > 1 && principal.kind == "peer").ok_or(NO_SENDER)?;
        let source = Pane::find(st, host, req.block_id.as_deref().ok_or(NO_SENDER)?)?;
        if !ctrl.same_connection(&source.server.control) || req.session_id.as_ref() != Some(&source.key.session_id) {
            return Err(NO_SENDER);
        }
        let command = match req.action.as_str() {
            "olo.targets" if source.server.allowed(st) => {
                let json = req.args.as_ref().and_then(|v| v.get("json")).and_then(Value::as_bool).unwrap_or(false);
                Command::Targets { json }
            }
            "olo.tell" => {
                let message = AgentTell::from_wire(req.args.as_ref().ok_or(AgentTell::USAGE)?)?;
                let authority = message.target.host.as_deref().ok_or(AgentTell::USAGE)?;
                let same = authority == address(&st.hosts[host]) || reference_authority_in(&st.hosts, host).as_deref() == Some(authority);
                if !same && !source.server.allowed(st) {
                    return Err(DENIED);
                }
                match host_for(st, authority).and_then(|key| Pane::find(st, &key, &message.target.block)) {
                    Ok(target) if source.key == target.key => return Err("that reference names your own pane"),
                    Ok(target) => Command::Tell { target: Box::new(target), message },
                    Err(why) => Command::Unavailable(why),
                }
            }
            _ => return Err(DENIED),
        };
        let call = Self { source, pid, command };
        if !call.current(st) {
            return Err(GONE);
        }
        Ok(call)
    }

    fn needs_desktop(&self) -> bool {
        !matches!(&self.command, Command::Tell { target, .. } if target.key.host_key == self.source.key.host_key)
    }

    fn current(&self, st: &HubState) -> bool {
        if !self.source.current(st) || self.needs_desktop() && !self.source.server.allowed(st) {
            return false;
        }
        if let Some(child) = st.subagent_for_block(&self.source.key).filter(|child| !child.tab)
            && (child.exited_at.is_some() || child.is_shared_minder() || child.minds.is_some() || self.needs_desktop() && child.desktop_policy != DesktopPolicy::Inherit)
        {
            return false;
        }
        match &self.command {
            Command::Targets { .. } | Command::Unavailable(_) => true,
            Command::Tell { target, message } => target.current(st) && message.target.host.as_deref().and_then(|a| host_for(st, a).ok()).as_ref() == Some(&target.key.host_key),
        }
    }

    async fn send<F: Future<Output = BridgeResponse>>(self, state: &Mutex<HubState>, mut ask: impl FnMut(ServiceRequest) -> F) -> BridgeResponse {
        let source = &self.source;
        if !self.current(&state.lock().unwrap_or_else(|e| e.into_inner())) {
            return refusal(GONE);
        }
        let verified = ask(ServiceRequest { host: source.key.host_key.clone(), pin: source.pin, op: "tell-origin", args: json!({"pid":self.pid}), sender: Some(source.key.clone()) }).await;
        if unknown_operation(&verified, "tell-origin") {
            return refusal("the sending host needs an update to its Olo agents service before it can verify the sender");
        }
        let Some(data) = verified.data.filter(|d| verified.ok && d["verified"] == true && d["reply"].is_boolean() && d.get("desktop").is_some()) else {
            return refusal(NO_SENDER);
        };
        if self.needs_desktop() && !data["desktop"].is_null() && data["desktop"].as_str().and_then(|s| DesktopPolicy::parse(s).ok()) != Some(DesktopPolicy::Inherit) {
            return refusal("the sending agent doesn't have permission to use the desktop");
        }
        let (target, message) = {
            let st = state.lock().unwrap_or_else(|e| e.into_inner());
            if !self.current(&st) {
                return refusal(GONE);
            }
            match &self.command {
                Command::Targets { json } => return targets(&st, *json),
                Command::Unavailable(why) => return refusal(why),
                Command::Tell { target, message } => (target, message),
            }
        };
        // Use the target server's own process report. The address contains
        // no session, window, process ID or reply address to trust.
        let to = &target.key;
        let Ok(process) = target.server.control.terminal_process(&to.session_id, &to.block_id).await else { return refusal(GONE) };
        let Some(fg) = terminal_program(&process.payload) else { return refusal(GONE) };
        // An exec can change the program without changing its PID.
        let agent = coding_agent(fg);
        if target.program.is_some_and(|observed| observed != (fg.pid, agent)) {
            return refusal(GONE);
        }
        let program = match agent {
            Some(olo_agent_screen::Agent::Claude) => "claude",
            Some(olo_agent_screen::Agent::Codex) => "codex",
            Some(olo_agent_screen::Agent::Antigravity) => "agy",
            None => return refusal("no coding agent is running in the receiving pane"),
        };
        let from = {
            let st = state.lock().unwrap_or_else(|e| e.into_inner());
            if !self.current(&st) {
                return refusal(GONE);
            }
            let authority = address(&st.hosts[&source.key.host_key]);
            (data["reply"] == true).then(|| agent_reference(&authority, &source.key.block_id, data["name"].as_str().unwrap_or_default()))
        };
        let answer = ask(ServiceRequest {
            host: to.host_key.clone(),
            pin: target.pin,
            op: "tell-routed",
            sender: None,
            args: json!({
                "message":message, "session":to.session_id, "window":target.window, "block":to.block_id,
                "pid":fg.pid, "program":program, "from":from, "shared":from.is_none()
            }),
        })
        .await;
        if unknown_operation(&answer, "tell-routed") {
            return refusal("the receiving host needs an update to its Olo agents service before it can accept this message");
        }
        if answer.data.as_ref().is_some_and(|d| d["unreached"] == true) {
            return BridgeResponse { data: Some(json!({"code":75})), ..BridgeResponse::err("olo agent tell: the receiving service's answer was lost. Check before sending again\n") };
        }
        answer
    }
}

impl RexHubInner {
    pub(super) fn tell_agent(self: &Arc<Self>, host: &str, ctrl: &ControlClient, req: ClientPerformRequested) {
        let Some(delivery) = Delivery::receive(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()), host, ctrl, &req) else { return };
        let (inner, ctrl) = (self.clone(), ctrl.clone());
        tokio::spawn(async move {
            let result = match delivery {
                Err(why) => json!(refusal(why)),
                Ok(delivery) => {
                    let run = inner.clone();
                    inner
                        .bridge_calls
                        .answer(async move {
                            delivery
                                .send(&run.state, |request| {
                                    let hub = run.clone();
                                    async move {
                                        let (session, block) = match request.sender {
                                            Some(key) => (Some(key.session_id), Some(key.block_id)),
                                            None => (None, None),
                                        };
                                        let within = if request.op == "tell-origin" { 10 } else { 120 };
                                        hub.ask_agents_pinned(&request.host, Some(request.pin), request.op, Some(request.args), session, block, Some(Duration::from_secs(within))).await
                                    }
                                })
                                .await
                        })
                        .await
                }
            };
            let _ = ctrl.client_reply_ok(&req.call_id, result).await;
        });
    }
}
