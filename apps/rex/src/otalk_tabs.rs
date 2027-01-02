//! The local pane where an agent receives a reviewed prompt. Rex owns
//! the connection, the session list and each terminal. A target lasts for
//! one connection and one foreground process. Call these functions on a
//! worker.

use std::{
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    task::{Context, Waker},
};

use olo_rex_client::{ControlClient, ProcessInfo, RexEndpoint, SessionView};
use serde_json::{Value, json};

use crate::{
    agent::Agent,
    hub::{BlockKey, HostConnState, HostRuntime, HubState, RexHub},
};

mod migration;
pub(crate) use migration::MigrationAnchor;

const LOCAL: &str = "local";
const OFFLINE: &str = "Connect to the Rex server on this computer.";
const CHANGED: &str = "The selected tab changed. Choose an agent again.";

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
        // directory the client was started from.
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
    pub pid: u32,
    pub start_ticks: Option<u64>,
    process: ProcessInfo,
    split: Arc<migration::Split>,
}

impl LocalAgent {
    pub(crate) fn target_ready(&self) -> bool {
        self.split.visible(&self.key)
    }

    pub(crate) fn same_split(&self, view: &SessionView) -> bool {
        self.split.matches(view, &self.key)
    }

    pub(crate) fn split_current(&self, st: &HubState, host: &HostRuntime, view: &SessionView) -> bool {
        self.split.ready(st, host, view, &self.key) == Some(true)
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
    Ok(Harness::identify(p).map(|harness| Pane { process: p.clone(), harness }))
}

/// A fresh pane may still be waiting for its first process and terminal
/// snapshots. Only its first interactive agent may take the request.
#[derive(Clone)]
pub struct LocalTab {
    pub key: BlockKey,
    pub window_id: String,
    pub control: ControlClient,
    pub harness: Harness,
    first: Arc<OnceLock<LocalAgent>>,
    split: Arc<migration::Split>,
}

impl LocalTab {
    /// Check again on the next Rex notice if the new pane is still opening.
    pub fn agent(&self, hub: &RexHub) -> Result<Option<LocalAgent>, String> {
        // Opening OpenCode gives the review a pane to show. Its activity
        // indicator cannot tell whether the editor contains a draft.
        if self.harness == Harness::OpenCode {
            return Err(opencode_copy_hint().into());
        }
        let pane = {
            let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            let host = pinned(&st, &self.control)?;
            let Some(session) = host.sessions.get(&self.key.session_id) else { return self.opening() };
            let Some((w, _, _)) = session.find_block(&self.key.block_id) else { return self.opening() };
            if w.window_id != self.window_id {
                return Err(CHANGED.into());
            }
            if !self.split.ready(&st, host, session, &self.key).ok_or(CHANGED)? {
                return self.opening();
            }
            let Some(pane) = pane(&st, &self.key, &self.window_id)? else { return self.opening() };
            if pane.harness != self.harness {
                return Err(CHANGED.into());
            }
            pane
        };
        // Read the process start time outside both hub and terminal locks.
        let pid = pane.process.pid;
        let agent = LocalAgent {
            key: self.key.clone(),
            window_id: self.window_id.clone(),
            control: self.control.clone(),
            harness: self.harness,
            pid,
            start_ticks: Some(started(pid).ok_or(CHANGED)?),
            process: pane.process,
            split: self.split.clone(),
        };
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt as _, symlink};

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
}
