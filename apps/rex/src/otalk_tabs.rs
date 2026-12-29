//! Local interactive panes offered to otalk. Rex owns the connection, the
//! session list and each terminal. A selection lasts for one connection
//! and one foreground process. Call these functions on a worker.

use std::{
    collections::HashSet,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    task::{Context, Waker},
    time::Duration,
};

use olo_rex_client::{ControlClient, ProcessInfo, RexEndpoint, SessionSummary, SessionView};
use serde_json::{Value, json};

use crate::{
    agent::{Agent, AgentActivity},
    hub::{BlockKey, HostConnState, HostRuntime, HubState, RexHub, session_tab_names},
};

mod migration;
pub(crate) use migration::MigrationAnchor;

const LOCAL: &str = "local";
const SESSION: &str = "otalk";
const OFFLINE: &str = "Connect to the Rex server on this computer.";
const CHANGED: &str = "The selected tab changed. Choose an agent again.";
const UNCONFIRMED: &str = "Check the “otalk” session in Olo Rex Client before trying again. The tab may have opened.";

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Harness {
    Codex,
    Claude,
    Agy,
    Droid,
    OpenCode,
    Pi,
}

pub(crate) fn opencode_copy_hint() -> &'static str {
    olo_kit::words::tr("Copy the prompt, then paste it into OpenCode.")
}

impl Harness {
    pub const ALL: [Self; 5] = [Self::Codex, Self::Claude, Self::Agy, Self::Droid, Self::Pi];

    pub fn name(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude",
            Self::Agy => "Antigravity",
            Self::Droid => "Droid",
            Self::OpenCode => "OpenCode",
            Self::Pi => "Pi",
        }
    }

    pub fn binary(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Agy => "agy",
            Self::Droid => "droid",
            Self::OpenCode => "opencode",
            Self::Pi => "pi",
        }
    }

    pub fn screen(self) -> Option<Agent> {
        match self {
            Self::Codex => Some(Agent::Codex),
            Self::Claude => Some(Agent::Claude),
            Self::Agy => Some(Agent::Antigravity),
            Self::Droid | Self::OpenCode | Self::Pi => None,
        }
    }

    fn executable(self) -> Option<PathBuf> {
        // An empty or relative PATH component could resolve inside the
        // directory of the app that opened the chooser.
        let path = std::env::var_os("PATH").unwrap_or_default();
        let home = olo_xdg::home_dir();
        let extra = home.iter().map(|home| home.join(".local/bin")).chain(home.iter().filter(|_| self == Self::Pi).map(|home| home.join(".pi/agent/bin")));
        std::env::split_paths(&path)
            .chain(extra)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(self.binary()))
            .find(|file| file.to_str().is_some() && file.metadata().is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0 && m.mode() & 0o6000 == 0))
    }

    pub fn available(self) -> bool {
        self.executable().is_some()
    }

    pub(crate) fn identify(p: &ProcessInfo) -> Option<Self> {
        let path = p.path.as_deref().unwrap_or_default();
        let args: Vec<String> = [&p.argv0, &p.script, &p.invoked_path].into_iter().flatten().cloned().collect();
        let mut names = [path, p.name.as_str()].into_iter().chain(args.iter().map(String::as_str)).map(|s| s.rsplit('/').next().unwrap_or_default());
        if names.clone().take(2).any(|n| matches!(n, "bash" | "fish" | "zsh" | "sh" | "dash" | "tmux" | "screen")) {
            return None;
        }
        match olo_agent_screen::identify(&p.name, path, &args) {
            Some(Agent::Codex) => Some(Self::Codex),
            Some(Agent::Claude) => Some(Self::Claude),
            Some(Agent::Antigravity) => Some(Self::Agy),
            None if names.clone().any(|n| n == "droid") => Some(Self::Droid),
            None if names.any(|n| n == "pi") || p.script.as_deref().is_some_and(|s| s.contains("/pi-coding-agent/") && s.ends_with("/cli.js")) => Some(Self::Pi),
            None => None,
        }
    }
}

/// The server's “local” slot can point at a remote home server. Check the
/// actual transport before reading a pane or asking for a new tab.
fn connected(st: &HubState) -> Result<(&HostRuntime, &ControlClient), String> {
    let host = st.hosts.get(LOCAL).ok_or(OFFLINE)?;
    if !host.is_local || !matches!(host.endpoint, Some(RexEndpoint::Local { .. } | RexEndpoint::Unix(_))) || host.server_socket.is_none() || host.conn_state != HostConnState::Connected {
        return Err(OFFLINE.into());
    }
    // The control loop can close before its disconnect notice reaches
    // the hub. Check once without waiting for the next notice.
    let control = host.control.as_ref().ok_or(OFFLINE)?;
    if std::pin::pin!(control.disconnected()).poll(&mut Context::from_waker(Waker::noop())).is_ready() {
        return Err(OFFLINE.into());
    }
    Ok((host, control))
}

fn pinned<'a>(st: &'a HubState, control: &ControlClient) -> Result<&'a HostRuntime, String> {
    let (host, here) = connected(st)?;
    here.same_connection(control).then_some(host).ok_or_else(|| CHANGED.into())
}

fn uid() -> u32 {
    // SAFETY: geteuid has no arguments.
    unsafe { libc::geteuid() }
}

fn started(pid: u32) -> Option<u64> {
    olo_protocol::program::started(i32::try_from(pid).ok()?).ok().flatten()
}

/// The pane to show and, after checking its prompt, prefill. Keep the
/// process info Rex reported at selection to detect an exec in place.
#[derive(Clone)]
pub struct LocalAgent {
    pub key: BlockKey,
    pub window_id: String,
    pub control: ControlClient,
    pub harness: Harness,
    pub session: String,
    pub tab: String,
    pub folder: String,
    pub activity: Option<AgentActivity>,
    pub pid: u32,
    pub start_ticks: Option<u64>,
    process: ProcessInfo,
    split: Option<Arc<migration::Split>>,
}

impl LocalAgent {
    pub(crate) fn target_ready(&self) -> bool {
        match &self.split {
            Some(split) => split.visible(&self.key),
            None => crate::ui::otalk_target_ready(&self.key, &self.window_id),
        }
    }

    pub(crate) fn same_split(&self, view: &SessionView) -> bool {
        self.split.as_ref().is_none_or(|split| split.matches(view, &self.key))
    }

    pub(crate) fn split_current(&self, st: &HubState, host: &HostRuntime, view: &SessionView) -> bool {
        self.split.as_ref().is_none_or(|split| split.ready(st, host, view, &self.key) == Some(true))
    }

    fn same_program(&self, foreground: &ProcessInfo) -> bool {
        let original = &self.process;
        foreground.pid == self.pid
            && foreground.user_id == original.user_id
            && foreground.path == original.path
            && foreground.invoked_path == original.invoked_path
            && foreground.argv0 == original.argv0
            && foreground.script == original.script
            && Harness::identify(foreground) == Some(self.harness)
    }

    pub fn matches(&self, foreground: &ProcessInfo) -> bool {
        self.same_program(foreground) && self.start_ticks.is_some() && started(self.pid) == self.start_ticks
    }

    pub fn current(&self, hub: &RexHub) -> bool {
        let process = {
            let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            let Ok(host) = pinned(&st, &self.control) else { return false };
            let Some(session) = host.sessions.get(&self.key.session_id) else { return false };
            let Some((w, _, _)) = session.find_block(&self.key.block_id) else { return false };
            if w.window_id != self.window_id || !self.split_current(&st, host, session) {
                return false;
            }
            pane(&st, &self.key, &self.window_id)
        };
        matches!(process, Ok(Some(p)) if self.matches(&p.process))
    }
}

struct Pane {
    process: ProcessInfo,
    harness: Harness,
    activity: Option<AgentActivity>,
    folder: String,
}

fn pane(st: &HubState, key: &BlockKey, window_id: &str) -> Result<Option<Pane>, String> {
    // An interactive tab that Rex indexed under another tab has only
    // acquired a place in the tree. Managed children have their own owner.
    if st.subagents.by_block_any(LOCAL, Some(&key.session_id), &key.block_id).is_some_and(|child| !child.tab)
        || st.subagents.by_window(LOCAL, &key.session_id, window_id).is_some_and(|child| !child.tab)
    {
        return Err(CHANGED.into());
    }
    let Some(block) = st.blocks.get(key) else { return Ok(None) };
    let g = block.lock().unwrap_or_else(|e| e.into_inner());
    if g.has_ended() || !g.is_terminal {
        return Err(CHANGED.into());
    }
    if !g.data_connected || !g.terminal.bracketed_paste_mode() {
        return Ok(None);
    }
    let Some(p) = g.process.as_ref().and_then(|p| p.foreground.as_ref()) else { return Ok(None) };
    if p.pid == 0 || p.user_id != uid() {
        return Err(CHANGED.into());
    }
    let Some(harness) = Harness::identify(p) else { return Ok(None) };
    let known = harness.screen().is_some() || g.program_statuses.iter().any(|record| record.owner.as_ref().is_some_and(|owner| owner.pid == p.pid));
    let folder = p.cwd.clone().unwrap_or_else(|| g.pwd.clone());
    Ok(Some(Pane { process: p.clone(), harness, activity: known.then_some(g.agent_activity), folder }))
}

struct Row {
    key: BlockKey,
    window_id: String,
    session: String,
    tab: String,
    pane: Pane,
}

impl Row {
    fn agent(self, control: &ControlClient) -> Option<LocalAgent> {
        let pid = self.pane.process.pid;
        Some(LocalAgent {
            key: self.key,
            window_id: self.window_id,
            control: control.clone(),
            harness: self.pane.harness,
            session: self.session,
            tab: self.tab,
            folder: self.pane.folder,
            activity: self.pane.activity,
            pid,
            start_ticks: Some(started(pid)?),
            process: self.pane.process,
            split: None,
        })
    }
}

fn rows(st: &HubState, host: &HostRuntime) -> Vec<Row> {
    let mut rows = Vec::new();
    for summary in &host.session_summaries {
        let Some(session) = host.sessions.get(&summary.session_id) else { continue };
        let names = session_tab_names(st, LOCAL, session);
        for (window, tab) in session.windows.iter().zip(names) {
            for block in window.all_blocks() {
                let key = BlockKey { host_key: LOCAL.into(), session_id: session.session_id.clone(), block_id: block.block_id.clone() };
                if let Ok(Some(pane)) = pane(st, &key, &window.window_id) {
                    rows.push(Row { key, window_id: window.window_id.clone(), session: session.label.clone(), tab: tab.clone(), pane });
                }
            }
        }
    }
    rows
}

pub fn local(hub: &RexHub) -> Result<Vec<LocalAgent>, String> {
    let (rows, control) = {
        let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let (host, control) = connected(&st)?;
        (rows(&st, host), control.clone())
    };
    // Read process start times outside both hub and terminal locks.
    Ok(rows.into_iter().filter_map(|row| row.agent(&control)).collect())
}

/// A fresh tab may still be waiting for its first process and terminal
/// snapshots. Only its first interactive agent may take the request.
#[derive(Clone)]
pub struct LocalTab {
    pub key: BlockKey,
    pub window_id: String,
    pub control: ControlClient,
    pub harness: Harness,
    first: Arc<OnceLock<LocalAgent>>,
    split: Option<Arc<migration::Split>>,
}

impl LocalTab {
    /// Check again on the next Rex notice if the new pane is still opening.
    pub fn agent(&self, hub: &RexHub) -> Result<Option<LocalAgent>, String> {
        // Opening OpenCode gives the review a pane to show. Its activity
        // indicator cannot tell whether the editor contains a draft.
        if self.harness == Harness::OpenCode {
            return Err(opencode_copy_hint().into());
        }
        let row = {
            let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            let host = pinned(&st, &self.control)?;
            let Some(session) = host.sessions.get(&self.key.session_id) else { return self.opening() };
            let Some((w, _, _)) = session.find_block(&self.key.block_id) else { return self.opening() };
            if w.window_id != self.window_id {
                return Err(CHANGED.into());
            }
            if let Some(split) = &self.split
                && !split.ready(&st, host, session, &self.key).ok_or(CHANGED)?
            {
                return self.opening();
            }
            let Some(pane) = pane(&st, &self.key, &self.window_id)? else { return self.opening() };
            if pane.harness != self.harness {
                return Err(CHANGED.into());
            }
            let tab = crate::hub::tab_label(w).unwrap_or(self.harness.name()).to_owned();
            Row { key: self.key.clone(), window_id: self.window_id.clone(), session: session.label.clone(), tab, pane }
        };
        let mut agent = row.agent(&self.control).ok_or(CHANGED)?;
        agent.split.clone_from(&self.split);
        let first = self.first.get_or_init(|| agent.clone());
        if !first.same_program(&agent.process) || first.start_ticks != agent.start_ticks {
            return Err(CHANGED.into());
        }
        Ok(Some(agent))
    }

    fn opening(&self) -> Result<Option<LocalAgent>, String> {
        if self.first.get().is_none() { Ok(None) } else { Err(CHANGED.into()) }
    }
}

pub(crate) fn check_folder(dir: &Path) -> Result<(), String> {
    // The caller supplies the private, canonical workspace of the profile.
    // Never retry with another directory if Rex cannot open this one.
    if !dir.is_absolute() || dir.to_str().is_none() || !dir.symlink_metadata().is_ok_and(|m| m.is_dir() && m.uid() == uid() && m.mode() & 0o077 == 0) || !dir.canonicalize().is_ok_and(|p| p == dir) {
        return Err("Choose a private otalk folder you own.".into());
    }
    Ok(())
}

fn options(dir: &Path, binary: &Path) -> Result<Value, String> {
    check_folder(dir)?;
    // Rex allocates a terminal for the program. Its “interactive” option
    // applies only when a shell interprets the command.
    Ok(json!({"shell":"none", "command":[binary], "cwd":dir, "exit":{"on_completion":false}}))
}

async fn launch_options(harness: Harness, trusted_dir: &Path) -> Result<Value, String> {
    let dir = trusted_dir.to_owned();
    tokio::task::spawn_blocking(move || {
        let binary = harness.executable().ok_or_else(|| format!("Install {} before starting it in Olo Rex Client.", harness.name()))?;
        options(&dir, &binary)
    })
    .await
    .map_err(|_| "Couldn’t check the otalk folder.")?
}

fn existing(sessions: &[SessionSummary]) -> Result<Option<&str>, String> {
    let mut matches = sessions.iter().filter(|s| s.label == SESSION);
    let first = matches.next().map(|s| s.session_id.as_str());
    if matches.next().is_some() {
        return Err("More than one Rex session is named “otalk”. Rename one before starting an agent.".into());
    }
    Ok(first)
}

fn label(harness: Harness, session: &SessionView) -> String {
    let names: HashSet<_> = session.windows.iter().map(|w| w.label.as_str()).collect();
    let mut name = harness.name().to_owned();
    let mut number = 2;
    while names.contains(name.as_str()) {
        name = format!("{} {number}", harness.name());
        number += 1;
    }
    name
}

fn created(reply: &Value, sessions: &[SessionSummary], previous: Option<&SessionView>) -> Option<(BlockKey, String)> {
    let (sid, window) = match previous {
        Some(session) => (session.session_id.as_str(), reply),
        None => {
            let id = reply["session_id"].as_str()?;
            if sessions.iter().any(|s| s.session_id == id) {
                return None;
            }
            (id, &reply["initial_windows"][0])
        }
    };
    let wid = window["window_id"].as_str()?;
    let bid = window["block_ids"][0].as_str()?;
    if sid.is_empty() || wid.is_empty() || bid.is_empty() || previous.is_some_and(|s| s.windows.iter().any(|w| w.window_id == wid) || s.find_block(bid).is_some()) {
        return None;
    }
    Some((BlockKey { host_key: LOCAL.into(), session_id: sid.into(), block_id: bid.into() }, wid.into()))
}

/// Start one interactive program by argv. Rex focuses a new window on
/// creation. The caller can raise its workspace by the returned block key.
pub async fn start(hub: &RexHub, harness: Harness, trusted_dir: &Path) -> Result<LocalTab, String> {
    if harness == Harness::OpenCode {
        return Err(opencode_copy_hint().into());
    }
    tokio::time::timeout(Duration::from_secs(8), open(hub, harness, trusted_dir)).await.map_err(|_| UNCONFIRMED.to_owned())?
}

async fn open(hub: &RexHub, harness: Harness, trusted_dir: &Path) -> Result<LocalTab, String> {
    // Two requests opened together must agree on the first “otalk” session.
    static START: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let control = {
        let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        connected(&st)?.1.clone()
    };
    let _turn = START.lock().await;
    let opts = launch_options(harness, trusted_dir).await?;
    let sessions = control.session_list().await.map_err(|_| OFFLINE)?.payload;
    let prior = if let Some(id) = existing(&sessions)? {
        let view = control.session_view(id).await.map_err(|_| CHANGED)?.payload;
        if view.session_id != id || view.label != SESSION {
            return Err(CHANGED.into());
        }
        Some(view)
    } else {
        None
    };
    pinned(&hub.state.lock().unwrap_or_else(|e| e.into_inner()), &control)?;
    let reply = match &prior {
        Some(view) => control.session_new_window(&view.session_id, Some(&label(harness, view)), Some(opts)).await,
        None => control.session_create(Some(SESSION), Some(opts)).await,
    }
    .map_err(|_| UNCONFIRMED)?;
    let (key, window_id) = created(&reply.payload, &sessions, prior.as_ref()).ok_or(UNCONFIRMED)?;
    let view = control.session_view(&key.session_id).await.map_err(|_| UNCONFIRMED)?.payload;
    if view.session_id != key.session_id || !view.find_block(&key.block_id).is_some_and(|(w, _, _)| w.window_id == window_id) {
        return Err(UNCONFIRMED.into());
    }
    pinned(&hub.state.lock().unwrap_or_else(|e| e.into_inner()), &control)?;
    if prior.is_none() {
        // The initial window has no label option. A failed rename leaves
        // the agent running in its original tab.
        let _ = tokio::time::timeout(Duration::from_secs(1), control.session_set_window_label(&key.session_id, &window_id, harness.name())).await;
        pinned(&hub.state.lock().unwrap_or_else(|e| e.into_inner()), &control)?;
    }
    Ok(LocalTab { key, window_id, control, harness, first: Arc::default(), split: None })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::BlockRuntime;
    use olo_rex_client::{BlockInfo, LayerView, TerminalProcessSnapshot, WindowView};
    use olo_rex_vt::TerminalTheme;
    use std::os::unix::fs::{DirBuilderExt as _, symlink};

    fn session() -> SessionView {
        let mut view = SessionView { session_id: "s1".into(), label: "otalk".into(), ..Default::default() };
        for (id, label) in [("a", "Codex"), ("b", "Claude"), ("c", "shell"), ("d", "Other"), ("e", "Other"), ("f", "Child")] {
            let block = BlockInfo { block_id: id.into(), creator_name: "com.superlogical.terminal".into(), ..Default::default() };
            let layer = LayerView { blocks: vec![block], ..Default::default() };
            view.windows.push(WindowView { window_id: format!("w-{id}"), label: label.into(), layers: vec![layer], ..Default::default() });
        }
        view
    }

    #[test]
    fn only_interactive_unmanaged_panes_appear_in_the_chooser() {
        let mut st = HubState::test_empty();
        let host = HostRuntime::demo_connected(LOCAL, LOCAL, LOCAL, vec![session()]);
        for (id, name, path, script) in [
            ("a", "node", "/usr/bin/node", Some("/local/@openai/codex/bin/codex.js")),
            ("b", "2.3.1", "/home/me/claude/versions/2.3.1", None),
            ("c", "bash", "/usr/bin/bash", None),
            ("d", "droid", "/bin/droid", None),
            ("e", "node", "/usr/bin/node", Some("/opt/pi-coding-agent/dist/cli.js")),
            ("f", "agy", "/bin/agy", None),
        ] {
            let mut b = BlockRuntime::new(32, 10, &TerminalTheme::default());
            b.data_connected = true;
            b.terminal.vt_write(b"\x1b[?2004h");
            b.title = "OpenAI Codex".into();
            b.agent_activity = AgentActivity::Working;
            let p = ProcessInfo { pid: 44, user_id: uid(), name: name.into(), path: Some(path.into()), script: script.map(str::to_owned), ..Default::default() };
            b.process = Some(TerminalProcessSnapshot { foreground: Some(p), ..Default::default() });
            let key = BlockKey { host_key: LOCAL.into(), session_id: "s1".into(), block_id: id.into() };
            st.blocks.insert(key, Arc::new(olo_sync::Mutex::new(b)));
        }
        let entry = |id: &str, tab| {
            serde_json::from_value(json!({
                "id":id, "host_key":LOCAL, "session_id":"s1", "window_id":format!("w-{id}"), "block_id":id,
                "parent_window_id":"w-c", "cli":"agy", "model":"test", "effort":"test", "title":"Test agent", "tab":tab
            }))
            .unwrap()
        };
        st.subagents.register(entry("f", false));
        st.subagents.tabs.push(entry("a", true));
        let listed = rows(&st, &host);
        let labels: Vec<_> = listed.iter().map(|r| (r.tab.as_str(), r.pane.harness, r.pane.activity)).collect();
        assert_eq!(
            labels,
            [("Codex", Harness::Codex, Some(AgentActivity::Working)), ("Claude", Harness::Claude, Some(AgentActivity::Working)), ("Other", Harness::Droid, None), ("Other", Harness::Pi, None),]
        );
        for row in listed {
            let mut b = st.blocks[&row.key].lock().unwrap();
            match row.pane.harness {
                Harness::Codex => b.data_connected = false,
                Harness::Claude => b.terminal.vt_write(b"\x1b[?2004l"),
                Harness::Droid => b.process.as_mut().unwrap().foreground.as_mut().unwrap().user_id = uid().wrapping_add(1),
                Harness::Pi => b.process.as_mut().unwrap().foreground = None,
                Harness::Agy | Harness::OpenCode => unreachable!(),
            }
        }
        st.subagents = Default::default();
        let listed = rows(&st, &host);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].pane.harness, Harness::Agy);
    }

    #[test]
    fn a_disconnected_home_server_cannot_list_or_launch_agents() {
        let hub = RexHub::test_offline(|_| {});
        assert!(local(&hub).is_err());
        let host = HostRuntime::demo_connected(LOCAL, "This computer", "ssh://elsewhere", vec![session()]);
        hub.state.lock().unwrap().hosts.insert(LOCAL.to_owned(), host);
        assert!(local(&hub).is_err());
        let result = hub.rt.block_on(start(&hub, Harness::Codex, Path::new("/no-workspace")));
        assert!(matches!(result, Err(message) if message == OFFLINE));
    }

    #[test]
    fn a_new_agent_gets_one_program_argument_and_a_private_working_directory() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let directory = root.join("a profile with 'quotes' and $dollars");
        std::fs::DirBuilder::new().mode(0o700).create(&directory).unwrap();
        let binary = root.join("bin with spaces/codex");
        let opts = options(&directory, &binary).unwrap();
        assert_eq!(opts["command"], json!([binary]));
        assert_eq!(opts["shell"], "none");
        assert_eq!(opts["cwd"], json!(directory));
        assert!(opts.get("interactive").is_none());
        let link = root.join("link");
        symlink(&directory, &link).unwrap();
        assert!(options(&link, &binary).is_err());
        assert!(options(&directory.join("missing"), &binary).is_err());
    }

    #[test]
    fn a_fresh_agent_never_takes_over_a_previous_tab() {
        let view = session();
        let reply = json!({"session_id":"s1", "initial_windows":[{"window_id":"w-a", "block_ids":["a"]}]});
        let (first, _) = created(&reply, &[], None).unwrap();
        assert_eq!(first.block_id, "a");
        let sessions = [SessionSummary { session_id: view.session_id.clone(), label: view.label.clone() }];
        assert_eq!(existing(&sessions).unwrap(), Some("s1"));
        assert_eq!(label(Harness::Codex, &view), "Codex 2");
        assert!(created(&reply, &sessions, None).is_none());
        assert!(created(&json!({"window_id":"w-a", "block_ids":["fresh"]}), &sessions, Some(&view)).is_none());
        assert!(created(&json!({"window_id":"fresh", "block_ids":["a"]}), &sessions, Some(&view)).is_none());
        let (second, window) = created(&json!({"window_id":"w-new", "block_ids":["new"]}), &sessions, Some(&view)).unwrap();
        assert_eq!(second.session_id, first.session_id);
        assert_eq!(second.block_id, "new");
        assert_eq!(window, "w-new");
    }
}
