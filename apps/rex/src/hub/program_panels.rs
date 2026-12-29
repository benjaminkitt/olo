//! A program panel belongs to one terminal on one Rex connection. The
//! command that talks to the client often exits before its panel does.
use super::*;
use crate::otalk_tabs::Harness;
use olo_rex_client::{ClientPerformRequested, ProcessInfo};
use std::sync::Weak;
use tokio::sync::watch;

const GONE: &str = "The Rex pane or its program is no longer available.";
const HIDDEN: &str = "Bring the Rex pane to the front before opening a panel.";
const DENIED: &str = "Turn on UI Remote Control for this Rex host first.";

#[derive(PartialEq, Eq)]
struct Process {
    pid: u32,
    uid: u32,
    name: String,
}

impl Process {
    fn pin(p: &ProcessInfo) -> Option<Self> {
        (p.pid != 0 && !p.name.is_empty()).then(|| Self { pid: p.pid, uid: p.user_id, name: p.name.clone() })
    }

    fn matches(&self, p: &ProcessInfo) -> bool {
        self.pid == p.pid && self.uid == p.user_id && self.name == p.name
    }
}

#[derive(PartialEq, Eq)]
struct Program {
    child: Process,
    owner: Option<Process>,
}

impl Program {
    fn capture(snapshot: &TerminalProcessSnapshot, requester: Option<u32>) -> Option<Self> {
        let child = Process::pin(snapshot.child.as_ref()?)?;
        // A foreground helper can briefly stand between the terminal and
        // its agent. Use only the process chain supplied by the server.
        let candidate = |p: &&ProcessInfo| p.pid != child.pid && Some(p.pid) != requester && !matches!(p.name.as_str(), "olo" | "rex");
        let foreground = snapshot.foreground.as_ref().filter(candidate);
        let agent = foreground.into_iter().chain(snapshot.ancestors.iter().flatten().filter(candidate)).find(|p| Harness::identify(p).is_some());
        let owner = match agent.or(foreground) {
            Some(p) => Some(Process::pin(p)?),
            None => None,
        };
        Some(Self { child, owner })
    }

    fn live(&self, snapshot: &TerminalProcessSnapshot) -> bool {
        snapshot.child.as_ref().is_some_and(|p| self.child.matches(p))
            && self.owner.as_ref().is_none_or(|owner| snapshot.foreground.iter().chain(snapshot.ancestors.iter().flatten()).any(|p| owner.matches(p)))
    }
}

fn child<'a>(agents: &'a crate::subagents::SubagentRegistry, key: &BlockKey) -> Option<&'a crate::subagents::NativeSubagent> {
    agents.by_block_any(&key.host_key, Some(&key.session_id), &key.block_id).filter(|entry| !entry.tab)
}

fn shown(st: &HubState, key: &BlockKey, window: &olo_rex_client::WindowView) -> bool {
    if !st.visible_panes.values().any(|front| front.host_key == key.host_key && front.session_id == key.session_id && window.find_block(&front.block_id).is_some()) {
        return false;
    }
    if let Some(top) = crate::workspace::surfaces(window).find(|s| s.zoomed && s.layer.layer_kind() == olo_rex_client::LayerKind::Floating) {
        return top.head.block_id == key.block_id;
    }
    panes_shown(window).contains(&key.block_id.as_str())
}

fn short(text: &str) -> String {
    let mut part = String::new();
    let mut space = false;
    for c in text.trim().chars().take(60) {
        if c.is_whitespace() || c.is_control() || matches!(c, '·' | '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}') {
            space = !part.is_empty();
            continue;
        }
        if space {
            part.push(' ');
            space = false;
        }
        part.push(c);
    }
    if part.is_empty() { "…".to_owned() } else { part }
}

struct Binding {
    state: Weak<Mutex<HubState>>,
    source: client::Source,
    key: BlockKey,
    pane: Weak<Mutex<BlockRuntime>>,
    program: Program,
    agent: Option<(String, i64)>,
    label: String,
    closed: watch::Sender<bool>,
}

impl Binding {
    fn agent_current(&self, agents: &crate::subagents::SubagentRegistry) -> bool {
        match (&self.agent, child(agents, &self.key)) {
            (None, None) => true,
            (Some((id, started)), Some(entry)) => {
                entry.session_id == self.key.session_id && entry.id == *id && entry.started_at == *started && entry.exited_at.is_none() && entry.desktop_policy.check_action("olo.ui", None).is_ok()
            }
            _ => false,
        }
    }

    fn check(&self, st: &HubState, visible: bool) -> bool {
        if *self.closed.borrow() || !self.source.allowed(st) || !self.agent_current(&st.subagents) {
            return false;
        }
        let key = &self.key;
        let Some((window, _, info)) = st.hosts[&key.host_key].sessions.get(&key.session_id).and_then(|s| s.find_block(&key.block_id)) else { return false };
        if !files::terminal(info) || !files::ready(info) || visible && !shown(st, key, window) {
            return false;
        }
        let Some(pane) = st.blocks.get(key).filter(|p| self.pane.ptr_eq(&Arc::downgrade(p))) else { return false };
        let pane = pane.lock().unwrap_or_else(|e| e.into_inner());
        pane.shell_provider() && !pane.has_ended() && (!visible || pane.data_connected && pane.input_ready) && pane.process.as_ref().is_some_and(|p| self.program.live(p))
    }
}

/// An opaque grant for a program in the OTalk Rex client. A new program
/// in the same pane must request its own panel.
#[derive(Clone)]
pub struct ProgramOrigin(Arc<Binding>);

impl ProgramOrigin {
    fn capture(state: &Arc<Mutex<HubState>>, ctrl: &ControlClient, host: &str, req: &ClientPerformRequested, visible: bool) -> Result<Self, String> {
        let id = |value: &Option<String>| value.as_ref().filter(|s| !s.is_empty() && s.trim() == s.as_str()).cloned().ok_or("Specify both the Rex session and pane.");
        let key = BlockKey { host_key: host.into(), session_id: id(&req.session_id)?, block_id: id(&req.block_id)? };
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        let source = client::Source::capture(&st, host).filter(|s| s.control.same_connection(ctrl) && s.allowed(&st)).ok_or(DENIED)?;
        let session = st.hosts[host].sessions.get(&key.session_id).ok_or(GONE)?;
        let (window, _, info) = session.find_block(&key.block_id).ok_or(GONE)?;
        if !files::terminal(info) || !files::ready(info) {
            return Err(GONE.into());
        }
        if visible && !shown(&st, &key, window) {
            return Err(HIDDEN.into());
        }
        let pane = st.blocks.get(&key).ok_or(GONE)?.clone();
        let mut block = pane.lock().unwrap_or_else(|e| e.into_inner());
        if !block.shell_provider() || block.has_ended() || visible && !(block.data_connected && block.input_ready) {
            return Err(GONE.into());
        }
        let program = Program::capture(block.process.as_ref().ok_or(GONE)?, req.requester.principal.pid).ok_or(GONE)?;
        let agent = child(&st.subagents, &key).map(|entry| (entry.id.clone(), entry.started_at));
        let host_name = reference_authority_in(&st.hosts, host).ok_or(GONE)?;
        let recipient = program.owner.as_ref().unwrap_or(&program.child);
        let session = if session.label.trim().is_empty() { &key.session_id } else { &session.label };
        // The panel shortens the middle of a long label. Keep the PID at the end.
        let label = format!("{} · {} · {} · PID {}", short(&host_name), short(session), short(&recipient.name), recipient.pid);
        let binding = Arc::new(Binding { state: Arc::downgrade(state), source, key, pane: Arc::downgrade(&pane), program, agent, label, closed: watch::channel(false).0 });
        block.program_panels.track(&binding);
        st.hosts.get_mut(host).unwrap().client_calls.program_panels.track(&binding);
        Ok(Self(binding))
    }

    pub fn label(&self) -> &str {
        &self.0.label
    }

    pub fn same(&self, other: &Self) -> bool {
        self.0.key == other.0.key
            && self.0.program == other.0.program
            && self.0.agent == other.0.agent
            && self.0.pane.ptr_eq(&other.0.pane)
            && self.0.source.control.same_connection(&other.0.source.control)
            && self.current()
            && other.current()
    }

    fn check(&self, visible: bool) -> bool {
        self.0.state.upgrade().is_some_and(|state| self.0.check(&state.lock().unwrap_or_else(|e| e.into_inner()), visible))
    }

    /// An existing panel may receive events while the user views another tab.
    pub fn current(&self) -> bool {
        self.check(false)
    }

    /// Check again before opening a window.
    pub fn visible(&self) -> bool {
        self.check(true)
    }

    /// Wait for a terminal, permission or connection event. A caller can
    /// drop the future as soon as the user closes the panel.
    pub async fn ended(&self) {
        let mut closed = self.0.closed.subscribe();
        if self.current() {
            tokio::select! {
                _ = closed.changed() => {}
                _ = self.0.source.control.disconnected() => {}
            }
        }
    }
}

// Both the pane and host know which tasks to wake, without owning the
// panels or their event queues. An expired request leaves no live task.
#[derive(Default)]
pub(super) struct Watches(Vec<Weak<Binding>>);

impl Watches {
    fn track(&mut self, binding: &Arc<Binding>) {
        self.0.retain(|item| item.strong_count() > 0);
        self.0.push(Arc::downgrade(binding));
    }

    fn keep(&mut self, valid: impl Fn(&Binding) -> bool) {
        self.0.retain(|item| {
            let Some(binding) = item.upgrade() else { return false };
            if valid(&binding) {
                return true;
            }
            binding.closed.send_replace(true);
            false
        });
    }

    pub(super) fn end(&mut self) {
        self.keep(|_| false);
    }

    pub(super) fn process(&mut self, process: Option<&TerminalProcessSnapshot>) {
        self.keep(|binding| process.is_some_and(|p| binding.program.live(p)));
    }

    pub(super) fn agents(&mut self, agents: &crate::subagents::SubagentRegistry) {
        self.keep(|binding| binding.agent_current(agents));
    }

    pub(super) fn closed(&mut self, session: &str, block: &str) {
        self.keep(|binding| binding.key.session_id != session || binding.key.block_id != block);
    }
}

impl Drop for Watches {
    fn drop(&mut self) {
        self.end();
    }
}

impl RexHubInner {
    /// Capture the connection and program before the child policy lookup
    /// can yield. A later permission grant cannot revive this request.
    pub(super) fn program_origin(
        self: &Arc<Self>,
        ctrl: &ControlClient,
        host: &str,
        req: &ClientPerformRequested,
        visible: bool,
    ) -> impl Future<Output = Result<ProgramOrigin, String>> + Send + 'static + use<> {
        let captured = if req.action == "olo.ui" && crate::alternate::profile().is_some() {
            ProgramOrigin::capture(&self.state, ctrl, host, req, visible)
        } else {
            Err("This action requires the OTalk Rex client.".into())
        };
        let (inner, args, pid) = (self.clone(), req.args.clone(), req.requester.principal.pid);
        async move {
            let origin = captured?;
            let key = &origin.0.key;
            if let Some(reason) = inner.child_refusal(&key.host_key, "olo.ui", args.as_ref(), Some(&key.session_id), Some(&key.block_id), pid).await {
                return Err(reason);
            }
            if !origin.check(visible) {
                return Err(if visible && origin.current() { HIDDEN } else { GONE }.into());
            }
            Ok(origin)
        }
    }
}
