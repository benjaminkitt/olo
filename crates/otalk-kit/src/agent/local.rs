//! Interactive agents in this account's local Rex server. The embedded
//! terminal has its own connection. Only Open in Olo Rex Client asks
//! another window to show the selected pane.

use std::{
    collections::{HashMap, HashSet},
    fs::{File, Metadata, OpenOptions, TryLockError},
    io::{BufReader, ErrorKind, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use olo_agent_screen::Agent;
use olo_rex_client::{AttachResponse, BlockInfo, ClientIdentity, ControlClient, ControlEvent, ControlEventEnvelope, ProcessInfo, RexEndpoint, SessionSummary, SessionView, WindowView};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{net::UnixStream, sync::mpsc::UnboundedReceiver, time::timeout};

const SESSION: &str = "otalk";
const OFFLINE: &str = "Couldn’t connect to the Rex server on this computer.";
const CHANGED: &str = "The selected agent or tab changed. Choose an agent again.";
const UNCONFIRMED: &str = "The tab may have opened. Check the “otalk” session before trying again.";
const TRANSFER: &str = "Couldn’t confirm the transfer. Check the selected tab in Olo Rex Client.";
const REGISTRY: &str = "Couldn’t check which tabs the agents service manages.";
const QUERY: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Harness {
    Codex,
    Claude,
    Agy,
    Droid,
    Pi,
}

impl Harness {
    pub const ALL: [Self; 5] = [Self::Codex, Self::Claude, Self::Agy, Self::Droid, Self::Pi];

    pub fn name(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude",
            Self::Agy => "Antigravity",
            Self::Droid => "Droid",
            Self::Pi => "Pi",
        }
    }

    pub fn screen(self) -> Option<Agent> {
        match self {
            Self::Codex => Some(Agent::Codex),
            Self::Claude => Some(Agent::Claude),
            Self::Agy => Some(Agent::Antigravity),
            Self::Droid | Self::Pi => None,
        }
    }

    fn executable(self) -> Option<PathBuf> {
        let binary = match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Agy => "agy",
            Self::Droid => "droid",
            Self::Pi => "pi",
        };
        let path = std::env::var_os("PATH").unwrap_or_default();
        let home = olo_xdg::home_dir();
        let extra = home.iter().map(|h| h.join(".local/bin")).chain(home.iter().filter(|_| self == Self::Pi).map(|h| h.join(".pi/agent/bin")));
        std::env::split_paths(&path).chain(extra).filter(|dir| dir.is_absolute()).map(|dir| dir.join(binary)).find(|p| executable(p))
    }

    pub fn available(self) -> bool {
        self.executable().is_some()
    }

    fn identify(p: &ProcessInfo) -> Option<Self> {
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

fn executable(path: &Path) -> bool {
    path.is_absolute() && path.to_str().is_some() && path.metadata().is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0 && m.mode() & 0o6000 == 0)
}

fn uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn started(pid: i32) -> Option<u64> {
    olo_protocol::program::started(pid).ok().flatten()
}

// The service writes its registry by atomic rename. Read only the IDs
// that own panes. Its separate “tabs” list contains ordinary terminals
// that the service has placed in the tree but does not manage.
#[derive(Deserialize)]
struct Entry {
    session_id: String,
    window_id: String,
    block_id: String,
}

#[derive(Deserialize)]
struct Entries {
    entries: Vec<Entry>,
}

#[derive(Default, Debug)]
struct Managed {
    windows: HashMap<String, HashSet<String>>,
    blocks: HashSet<String>,
}

impl Managed {
    fn includes(&self, session: &str, window: &str, block: &str) -> bool {
        self.blocks.contains(block) || self.windows.get(session).is_some_and(|windows| windows.contains(window))
    }
}

#[derive(PartialEq, Eq, Debug)]
struct Version(u64, u64, i64, i64);

fn version(meta: &Metadata) -> Version {
    Version(meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
}

#[derive(Debug)]
struct Registry {
    path: PathBuf,
    cached: Mutex<Option<(Version, Arc<Managed>)>>,
}

impl Registry {
    fn new(path: PathBuf) -> Self {
        Self { path, cached: Mutex::new(None) }
    }

    fn read(&self) -> Result<Arc<Managed>> {
        const LIMIT: u64 = 32 << 20;
        let meta = match self.path.symlink_metadata() {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound && self.cached.lock().unwrap_or_else(|e| e.into_inner()).is_none() => return Ok(Arc::default()),
            Err(_) => bail!(REGISTRY),
        };
        ensure!(meta.is_file() && meta.uid() == uid() && meta.len() <= LIMIT, REGISTRY);
        let stamp = version(&meta);
        if let Some((_, known)) = self.cached.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|(v, _)| *v == stamp) {
            return Ok(known.clone());
        }
        let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&self.path).context(REGISTRY)?;
        ensure!(version(&file.metadata().context(REGISTRY)?) == stamp, REGISTRY);
        let entries: Entries = serde_json::from_reader(BufReader::new(file.take(LIMIT + 1))).map_err(|_| anyhow::anyhow!(REGISTRY))?;
        ensure!(version(&self.path.symlink_metadata().context(REGISTRY)?) == stamp, REGISTRY);
        let mut managed = Managed::default();
        for entry in entries.entries {
            managed.windows.entry(entry.session_id).or_default().insert(entry.window_id);
            managed.blocks.insert(entry.block_id);
        }
        let managed = Arc::new(managed);
        *self.cached.lock().unwrap_or_else(|e| e.into_inner()) = Some((stamp, managed.clone()));
        Ok(managed)
    }
}

// Save opaque identities in the request. Labels, executable arguments
// and working directories are read again on Resume.
type Stamp = [u8; 32];

fn program(p: &ProcessInfo) -> Stamp {
    let bytes = serde_json::to_vec(&(&p.path, &p.invoked_path, &p.argv0, &p.script)).expect("strings");
    *blake3::hash(&bytes).as_bytes()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Target {
    pub session_id: String,
    pub window_id: String,
    pub block_id: String,
    pub harness: Harness,
    pub pid: u32,
    pub start_ticks: u64,
    image: Stamp,
    server: Arc<Stamp>,
    #[serde(skip)]
    pub session: String,
    #[serde(skip)]
    pub tab: String,
    #[serde(skip)]
    pub folder: String,
    #[serde(skip)]
    registry: Option<Arc<Registry>>,
}

impl Target {
    pub fn matches(&self, fg: &ProcessInfo) -> bool {
        fg.pid == self.pid
            && fg.user_id == uid()
            && Harness::identify(fg) == Some(self.harness)
            && program(fg) == self.image
            && i32::try_from(self.pid).ok().and_then(started) == Some(self.start_ticks)
    }

    pub fn unmanaged(&self) -> bool {
        self.registry.as_ref().is_some_and(|r| r.read().is_ok_and(|known| !known.includes(&self.session_id, &self.window_id, &self.block_id)))
    }
}

#[derive(Clone)]
pub enum Choice {
    Start(Harness, super::Launch),
    Attach(Target),
}

pub struct Connected {
    pub control: ControlClient,
    pub client_id: String,
    pub endpoint: RexEndpoint,
    pub target: Target,
    pub events: UnboundedReceiver<ControlEventEnvelope>,
}

impl Connected {
    /// Check the data socket too, before sending a ticket for this server.
    pub async fn stream(&self) -> Result<UnixStream> {
        let RexEndpoint::Unix(socket) = &self.endpoint else { bail!(OFFLINE) };
        let stream = timeout(QUERY, UnixStream::connect(socket)).await.context(OFFLINE)?.context(OFFLINE)?;
        ensure!(peer(&stream, socket)? == *self.target.server, CHANGED);
        Ok(stream)
    }

    pub async fn current(&self) -> bool {
        let t = &self.target;
        let check = async {
            let Ok((view, p)) = tokio::try_join!(self.control.session_view(&t.session_id), self.control.terminal_process(&t.session_id, &t.block_id)) else { return false };
            member(&view.payload, t) && p.payload.foreground.as_ref().is_some_and(|fg| t.matches(fg)) && t.unmanaged()
        };
        timeout(QUERY, check).await.unwrap_or(false)
    }
}

fn peer(stream: &UnixStream, socket: &Path) -> Result<Stamp> {
    let cred = stream.peer_cred().context(OFFLINE)?;
    ensure!(cred.uid() == uid(), "Use a Rex server running under your account.");
    let pid = cred.pid().filter(|pid| *pid > 0).context(OFFLINE)?;
    let mut key = blake3::Hasher::new();
    key.update(&pid.to_le_bytes());
    key.update(&started(pid).context(OFFLINE)?.to_le_bytes());
    key.update(socket.as_os_str().as_encoded_bytes());
    Ok(*key.finalize().as_bytes())
}

struct Server {
    control: ControlClient,
    events: UnboundedReceiver<ControlEventEnvelope>,
    socket: PathBuf,
    identity: Arc<Stamp>,
    registry: Arc<Registry>,
}

async fn socket(start: bool) -> Result<Option<(PathBuf, UnixStream)>> {
    // A named socket is authoritative, including in an isolated session.
    // Merely opening the chooser must never start a server or invoke a CLI.
    let named = std::env::var_os("REX_SERVER_SOCKET").filter(|s| !s.is_empty());
    ensure!(named.as_ref().is_none_or(|s| s.to_str().is_some()), OFFLINE);
    let mut paths = olo_rex_client::local_socket_candidates();
    if named.is_none() {
        paths.push(PathBuf::from(format!("/run/user/{}/rex/server.sock", uid())));
    }
    for path in paths {
        ensure!(path.is_absolute(), OFFLINE);
        match UnixStream::connect(&path).await {
            Ok(stream) => return Ok(Some((path, stream))),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => (),
            Err(_) => bail!(OFFLINE),
        }
    }
    if !start || named.is_some() {
        return Ok(None);
    }
    let path = olo_rex_client::discover_or_start_local_socket(true).await.context(OFFLINE)?;
    ensure!(path.is_absolute(), OFFLINE);
    let stream = UnixStream::connect(&path).await.context(OFFLINE)?;
    Ok(Some((path, stream)))
}

impl Server {
    async fn open(start: bool) -> Result<Option<Self>> {
        let Some((socket, stream)) = socket(start).await? else { return Ok(None) };
        let identity = Arc::new(peer(&stream, &socket)?);
        let registry = olo_rex_link::agents::wire::Paths::of(&socket, &olo_xdg::home_dir().context(REGISTRY)?, uid()).registry;
        let registry = Arc::new(Registry::new(registry));
        // An app client would compete with Olo Rex Client for desktop actions.
        let client = ClientIdentity { kind: Some("other".into()), platform: Some("linux".into()), name: Some("otalk".into()), ..Default::default() };
        let (control, events) = ControlClient::connect_unix(stream, client).await.context(OFFLINE)?;
        Ok(Some(Self { control, events, socket, identity, registry }))
    }

    fn target(&self, session: &SessionView, window: &WindowView, block: &BlockInfo, fg: &ProcessInfo, harness: Harness) -> Option<Target> {
        let start_ticks = started(i32::try_from(fg.pid).ok()?)?;
        let generic = window.label.trim().strip_prefix("Window ").is_some_and(|suffix| suffix.len() == 8 && window.window_id.ends_with(suffix));
        Some(Target {
            session_id: session.session_id.clone(),
            window_id: window.window_id.clone(),
            block_id: block.block_id.clone(),
            harness,
            pid: fg.pid,
            start_ticks,
            image: program(fg),
            server: self.identity.clone(),
            session: session.label.clone(),
            tab: if generic || window.label.trim().is_empty() { harness.name().into() } else { window.label.clone() },
            folder: fg.cwd.clone().unwrap_or_default(),
            registry: Some(self.registry.clone()),
        })
    }

    // Rex requires attachment for session and terminal queries, including
    // the first one after session.create. Only the stream claims a size.
    async fn subscribe(&self, id: &str) -> Result<AttachResponse> {
        let attached = self.control.session_attach(id).await.context(CHANGED)?.payload;
        ensure!(attached.view.session_id == id && !attached.client_id.is_empty() && self.control.client_id().is_none_or(|c| c == attached.client_id), CHANGED);
        Ok(attached)
    }

    fn connected(self, target: Target, client_id: String) -> Connected {
        Connected { control: self.control, client_id, endpoint: RexEndpoint::Unix(self.socket), target, events: self.events }
    }
}

fn terminal(block: &BlockInfo) -> bool {
    block.creator_name == "com.superlogical.terminal" || block.flavor == "com.superlogical.terminal.shell"
}

fn member(view: &SessionView, target: &Target) -> bool {
    view.session_id == target.session_id && view.find_block(&target.block_id).is_some_and(|(w, _, block)| w.window_id == target.window_id && terminal(block))
}

async fn foreground(control: &ControlClient, session: &str, block: &str) -> Result<Option<(ProcessInfo, Harness)>> {
    let info = control.terminal_process(session, block).await.context(CHANGED)?.payload;
    ensure!(info.last_exit.is_none() || info.child.is_some() || info.foreground.is_some(), "The program in this tab has exited.");
    let Some(fg) = info.foreground.filter(|p| p.pid > 0 && p.user_id == uid()) else { return Ok(None) };
    let Some(harness) = Harness::identify(&fg) else { return Ok(None) };
    let mode = control.terminal_input_mode(session, block).await.context(CHANGED)?.payload;
    Ok((!mode.echo && !mode.canonical).then_some((fg, harness)))
}

/// Inspect one session at a time in Rex's order. Drop each subscription
/// without asking for focus, ownership or a terminal data stream.
pub async fn list() -> Result<Vec<Target>> {
    timeout(QUERY, async {
        let Some(server) = Server::open(false).await? else { return Ok(Vec::new()) };
        let sessions = server.control.session_list().await.context(OFFLINE)?.payload;
        let managed = server.registry.read()?;
        let mut targets = Vec::new();
        for summary in sessions {
            let Ok(subscription) = server.subscribe(&summary.session_id).await else { continue };
            let session = &subscription.view;
            for window in &session.windows {
                for block in window.all_blocks() {
                    if !terminal(block) || managed.includes(&session.session_id, &window.window_id, &block.block_id) {
                        continue;
                    }
                    if let Ok(Some((fg, harness))) = foreground(&server.control, &session.session_id, &block.block_id).await
                        && let Some(agent) = server.target(session, window, block, &fg, harness)
                    {
                        targets.push(agent);
                    }
                }
            }
            server.control.session_detach(&summary.session_id).await.context(OFFLINE)?;
        }
        Ok(targets)
    })
    .await
    .context("The Rex server didn’t finish listing agents.")?
}

fn options(dir: &Path, binary: &Path) -> Result<Value> {
    // The host supplies its private staging folder. Never fall back to the
    // current directory of a different tab when Rex cannot enter it.
    ensure!(
        dir.is_absolute() && dir.to_str().is_some() && dir.symlink_metadata().is_ok_and(|m| m.is_dir() && m.uid() == uid() && m.mode() & 0o077 == 0) && dir.canonicalize().is_ok_and(|p| p == dir),
        "Choose a private otalk folder you own."
    );
    // Rex allocates a PTY for a direct command. Its “interactive” option
    // applies only to commands interpreted by a shell.
    Ok(json!({"shell":"none", "command":[binary], "cwd":dir, "exit":{"on_completion":false}}))
}

fn existing(sessions: &[SessionSummary]) -> Result<Option<&str>> {
    let mut found = sessions.iter().filter(|s| s.label == SESSION);
    let first = found.next().map(|s| s.session_id.as_str());
    ensure!(found.next().is_none(), "More than one Rex session is named “otalk”. Rename one before starting an agent.");
    Ok(first)
}

fn label(harness: Harness, view: &SessionView) -> String {
    let labels: HashSet<_> = view.windows.iter().map(|w| w.label.as_str()).collect();
    let mut name = harness.name().to_owned();
    let mut n = 2;
    while labels.contains(name.as_str()) {
        name = format!("{} {n}", harness.name());
        n += 1;
    }
    name
}

struct Created {
    session: String,
    window: String,
    block: String,
}

// Use the IDs returned by the creation request. A timed-out request may
// already have created a tab, so never retry it or guess by title.
fn created(reply: &Value, sessions: &[SessionSummary], previous: Option<&SessionView>) -> Result<Created> {
    let (session, window) = match previous {
        Some(view) => (view.session_id.as_str(), reply),
        None => {
            let id = reply["session_id"].as_str().context(UNCONFIRMED)?;
            ensure!(!sessions.iter().any(|s| s.session_id == id), UNCONFIRMED);
            (id, &reply["initial_windows"][0])
        }
    };
    let wid = window["window_id"].as_str().context(UNCONFIRMED)?;
    let bid = window["block_ids"][0].as_str().context(UNCONFIRMED)?;
    ensure!(!session.is_empty() && !wid.is_empty() && !bid.is_empty(), UNCONFIRMED);
    ensure!(!previous.is_some_and(|v| v.windows.iter().any(|w| w.window_id == wid) || v.find_block(bid).is_some()), UNCONFIRMED);
    Ok(Created { session: session.into(), window: wid.into(), block: bid.into() })
}

impl Server {
    async fn attach(self, target: Target) -> Result<Connected> {
        ensure!(self.identity == target.server, CHANGED);
        let attached = self.subscribe(&target.session_id).await?;
        let session = attached.view;
        ensure!(member(&session, &target), CHANGED);
        let (window, _, block) = session.find_block(&target.block_id).context(CHANGED)?;
        let managed = self.registry.read()?;
        ensure!(!managed.includes(&target.session_id, &target.window_id, &target.block_id), CHANGED);
        let (fg, harness) = foreground(&self.control, &target.session_id, &target.block_id).await?.context(CHANGED)?;
        ensure!(target.matches(&fg), CHANGED);
        let live = self.target(&session, window, block, &fg, harness).context(CHANGED)?;
        ensure!(live.start_ticks == target.start_ticks && live.unmanaged(), CHANGED);
        Ok(self.connected(live, attached.client_id))
    }

    async fn create(&self, harness: Harness, binary: &Path, launch: super::Launch) -> Result<(Created, String)> {
        let sessions = self.control.session_list().await.context(OFFLINE)?.payload;
        let previous = if let Some(id) = existing(&sessions)? {
            let subscription = self.subscribe(id).await?;
            ensure!(subscription.view.label == SESSION, CHANGED);
            Some(subscription)
        } else {
            None
        };
        // The picker may have stayed open while the request changed.
        // Hold its locks only across the RPC that starts the program.
        let (dir, guards) = launch()?;
        let opts = options(&dir, binary)?;
        // Leave every other client's selected tab alone. The first
        // session.create already includes the first terminal.
        let reply = match &previous {
            Some(sub) => self.control.session_new_window_with_focus(&sub.view.session_id, Some(&label(harness, &sub.view)), Some(opts), false).await,
            None => self.control.session_create(Some(SESSION), Some(opts)).await,
        }
        .context(UNCONFIRMED)?;
        drop(guards);
        let pane = created(&reply.payload, &sessions, previous.as_ref().map(|sub| &sub.view))?;
        let client_id = if let Some(sub) = previous {
            sub.client_id
        } else {
            let sub = self.subscribe(&pane.session).await.context(UNCONFIRMED)?;
            ensure!(sub.view.find_block(&pane.block).is_some_and(|(w, _, block)| w.window_id == pane.window && terminal(block)), UNCONFIRMED);
            // session.create has no label option for the initial window.
            let _ = timeout(Duration::from_secs(1), self.control.session_set_window_label(&pane.session, &pane.window, harness.name())).await;
            sub.client_id
        };
        Ok((pane, client_id))
    }

    async fn started(self, pane: Created, client_id: String, harness: Harness) -> Result<Connected> {
        let mut delay = Duration::from_millis(25);
        // A shell-free launcher can still be a short-lived interpreter.
        // Wait for the interactive foreground process before pinning it.
        let fg = loop {
            if let Some((fg, actual)) = foreground(&self.control, &pane.session, &pane.block).await? {
                ensure!(actual == harness, CHANGED);
                break fg;
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_millis(400));
        };
        let session = self.control.session_view(&pane.session).await.context(UNCONFIRMED)?.payload;
        let (window, _, block) = session.find_block(&pane.block).context(UNCONFIRMED)?;
        ensure!(session.session_id == pane.session && window.window_id == pane.window && terminal(block), UNCONFIRMED);
        let target = self.target(&session, window, block, &fg, harness).context(CHANGED)?;
        ensure!(target.unmanaged(), CHANGED);
        Ok(self.connected(target, client_id))
    }
}

// Two apps can start an agent at the same time. Keep discovery and the
// first session.create together across processes, releasing the lock
// before either app waits for its agent to start. Never unlink a lock
// another process may already have open.
async fn creation_lock(runtime: &Path) -> Result<File> {
    let lock = runtime.join(format!("olo-otalk-rex-{}.lock", uid()));
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(lock)?;
    let m = file.metadata()?;
    ensure!(m.is_file() && m.uid() == uid() && m.nlink() == 1 && m.mode() & 0o077 == 0, "Check the permissions of the otalk session lock.");
    let mut delay = Duration::from_millis(20);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::Error(e)) => return Err(e.into()),
            Err(TryLockError::WouldBlock) => {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_millis(250));
            }
        }
    }
}

pub async fn connect(choice: Choice) -> Result<Connected> {
    match choice {
        Choice::Attach(t) => timeout(QUERY, async { Server::open(false).await?.context(OFFLINE)?.attach(t).await }).await.context(OFFLINE)?,
        Choice::Start(harness, launch) => {
            let binary = harness.executable().with_context(|| format!("Install {} before starting it here.", harness.name()))?;
            let (server, (pane, client_id)) = timeout(Duration::from_secs(8), async {
                let _turn = timeout(QUERY, creation_lock(&olo_xdg::runtime_dir())).await.context("Another app is opening the “otalk” session. Try again.")??;
                let server = Server::open(true).await?.context(OFFLINE)?;
                server.registry.read()?;
                let pane = server.create(harness, &binary, launch).await?;
                Ok::<_, anyhow::Error>((server, pane))
            })
            .await
            .context(UNCONFIRMED)??;
            timeout(Duration::from_secs(8), server.started(pane, client_id, harness)).await.context("The agent hasn’t opened a prompt. Check the “otalk” session in Olo Rex Client.")?
        }
    }
}

fn owner<'a>(view: &'a SessionView, target: &Target) -> Option<&'a str> {
    if !member(view, target) {
        return None;
    }
    view.find_block(&target.block_id)?.2.owner.as_deref().filter(|s| !s.is_empty())
}

fn takeover<'a>(view: &'a SessionView, target: &Target, previous: &str) -> Option<&'a str> {
    let window = view.active_window()?;
    if window.window_id != target.window_id || window.focused_block_id.as_ref() != Some(&target.block_id) {
        return None;
    }
    owner(view, target).filter(|client| *client != previous)
}

async fn handoff(connected: &mut Connected) -> Result<()> {
    let RexEndpoint::Unix(socket) = &connected.endpoint else { bail!(OFFLINE) };
    let binary = olo_xdg::find_program("olo-rex").filter(|p| executable(p)).context("Install Olo Rex Client to open this tab there.")?;
    let t = &connected.target;
    let ctrl = &connected.control;
    let before = ctrl.session_view(&t.session_id).await.context(CHANGED)?;
    let previous = owner(&before.payload, t).context(CHANGED)?;
    let clients = ctrl.client_list().await.context(CHANGED)?;
    ensure!(clients.payload.iter().any(|c| c.client_id == previous && c.principal.pid == Some(std::process::id())), CHANGED);
    // --focus-block takes a host, session and block and raises the workspace.
    let child = Command::new(binary)
        .args(["--focus-block", "local", &t.session_id, &t.block_id])
        .env("REX_SERVER_SOCKET", socket)
        .env_remove(olo_xdg::NEW_INSTANCE)
        .env_remove("OLO_RESTORE")
        .env_remove("OLO_RESTARTED")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .context("Couldn’t open Olo Rex Client.")?;
    olo_xdg::reap_child(child);

    // Olo Rex Client claims a pane only while another client owns it.
    // Keep the embedded terminal alive until both ownership and focus
    // have changed. Either notice can reach us first.
    while let Some(notice) = connected.events.recv().await {
        if notice.seq != 0 && notice.seq <= before.seq {
            continue;
        }
        match notice.event {
            ControlEvent::BlockOwnerChanged { session_id, block_id, .. } if session_id == t.session_id && block_id == t.block_id => (),
            ControlEvent::ActiveWindowChanged { session_id, .. } | ControlEvent::SessionViewChanged { session_id, .. } if session_id == t.session_id => (),
            ControlEvent::BlockClosed { session_id, block_id, .. } if session_id == t.session_id && block_id == t.block_id => bail!(CHANGED),
            ControlEvent::SessionDestroyed { session_id } if session_id == t.session_id => bail!(CHANGED),
            _ => continue,
        }
        let view = ctrl.session_view(&t.session_id).await.context(TRANSFER)?;
        let Some(client) = takeover(&view.payload, t, previous) else { continue };
        let clients = ctrl.client_list().await.context(TRANSFER)?;
        let desktop = clients
            .payload
            .iter()
            .any(|c| c.client_id == client && c.principal.uid == Some(uid()) && c.info.as_ref().is_some_and(|info| info.kind.as_deref() == Some("app") && info.name.as_deref() == Some("Olo Rex")));
        if desktop && connected.current().await {
            return Ok(());
        }
    }
    bail!(TRANSFER)
}

/// Only the IDs of a verified local pane go to the desktop client.
pub async fn open_in_rex(target: Target) -> Result<()> {
    let mut connected = connect(Choice::Attach(target)).await?;
    let result = timeout(Duration::from_secs(6), handoff(&mut connected)).await.context(TRANSFER);
    let _ = timeout(Duration::from_millis(250), connected.control.session_detach(&connected.target.session_id)).await;
    connected.control.close();
    result?
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_rex_client::LayerView;
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt as _, symlink},
    };

    fn selected() -> (Target, ProcessInfo) {
        let pid = std::process::id();
        let p = ProcessInfo { pid, user_id: uid(), name: "node".into(), path: Some("/usr/bin/node".into()), script: Some("/private/@openai/codex/bin/codex.js".into()), ..Default::default() };
        let t = Target {
            session_id: "s".into(),
            window_id: "w".into(),
            block_id: "b".into(),
            harness: Harness::Codex,
            pid,
            start_ticks: started(pid as i32).unwrap(),
            image: program(&p),
            server: Arc::new([1; 32]),
            session: "private session".into(),
            tab: "private tab".into(),
            folder: "/private/work".into(),
            registry: None,
        };
        (t, p)
    }

    #[test]
    fn resume_keeps_process_identity_without_program_arguments_or_display_text() {
        let (target, mut p) = selected();
        let saved = serde_json::to_string(&target).unwrap();
        assert!(!saved.contains("private") && !saved.contains("node"));
        let mut restored: Target = serde_json::from_str(&saved).unwrap();
        assert!(restored.matches(&p));
        restored.start_ticks += 1;
        assert!(!restored.matches(&p));
        restored.start_ticks -= 1;
        let original = p.script.replace("/another/@openai/codex/bin/codex.js".into());
        assert!(!restored.matches(&p), "the same PID now runs a different program");
        p.script = original;
        p.user_id = uid().wrapping_add(1);
        assert!(!target.matches(&p));
    }

    #[test]
    fn a_new_owner_blocks_an_already_selected_pane() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("registry.json");
        let (mut t, _) = selected();
        t.registry = Some(Arc::new(Registry::new(path.clone())));
        assert!(t.unmanaged());
        let entry = json!({"session_id":"s", "window_id":"w", "block_id":"b"});
        fs::write(&path, json!({"entries":[], "tabs":[entry]}).to_string()).unwrap();
        assert!(t.unmanaged(), "an ordinary tab in the tree");
        let replacement = dir.path().join("new");
        fs::write(&replacement, json!({"entries":[entry]}).to_string()).unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert!(!t.unmanaged());
        t.block_id = "a second pane".into();
        assert!(!t.unmanaged(), "another pane of the managed tab");
        fs::write(&path, b"{").unwrap();
        assert!(!t.unmanaged(), "unreadable ownership");
        fs::remove_file(&path).unwrap();
        assert!(!t.unmanaged(), "the known registry disappeared");
    }

    #[tokio::test]
    async fn two_launchers_cannot_both_create_the_first_session() {
        let dir = tempfile::tempdir().unwrap();
        let first = creation_lock(dir.path()).await.unwrap();
        let mut second = std::pin::pin!(creation_lock(dir.path()));
        assert!(std::future::poll_fn(|cx| std::task::Poll::Ready(second.as_mut().poll(cx).is_pending())).await);
        drop(first);
        let _held = timeout(Duration::from_secs(2), second).await.unwrap().unwrap();
    }

    #[test]
    fn a_launch_uses_only_the_private_workspace_and_direct_argv() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().canonicalize().unwrap();
        let path = parent.join("agent's $folder");
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        let binary = parent.join("bin with spaces/codex");
        let opts = options(&path, &binary).unwrap();
        assert_eq!(opts["command"], json!([binary]));
        assert_eq!(opts["cwd"], json!(path));
        assert_eq!(opts["shell"], "none");
        assert!(opts.get("interactive").is_none());
        let link = parent.join("other");
        symlink(&path, &link).unwrap();
        assert!(options(&link, &binary).is_err());
        assert!(options(&path.join("missing"), &binary).is_err());
    }

    #[test]
    fn a_create_reply_cannot_select_an_existing_agent() {
        let (t, _) = selected();
        let blocks = vec![BlockInfo { block_id: t.block_id.clone(), creator_name: "com.superlogical.terminal".into(), ..Default::default() }];
        let layers = vec![LayerView { blocks, ..Default::default() }];
        let windows = vec![WindowView { window_id: t.window_id.clone(), label: "Codex".into(), layers, ..Default::default() }];
        let view = SessionView { session_id: t.session_id.clone(), label: SESSION.into(), windows, ..Default::default() };
        let row = SessionSummary { session_id: t.session_id.clone(), label: SESSION.into() };
        assert!(member(&view, &t));
        assert_eq!(existing(std::slice::from_ref(&row)).unwrap(), Some("s"));
        assert_eq!(label(Harness::Codex, &view), "Codex 2");
        assert!(created(&json!({"window_id":"n", "block_ids":["b"]}), &[], Some(&view)).is_err());
        assert!(created(&json!({"window_id":"w", "block_ids":["fresh"]}), &[], Some(&view)).is_err());
        let first = json!({"session_id":"s","initial_windows":[{"window_id":"w", "block_ids":["b"]}]});
        assert!(created(&first, &[row], None).is_err());
        assert_eq!(created(&first, &[], None).unwrap().block, "b");
        assert_eq!(created(&json!({"window_id":"n", "block_ids":["fresh"]}), &[], Some(&view)).unwrap().block, "fresh");
    }

    #[test]
    fn opening_in_rex_requires_a_new_owner_and_focus_on_the_exact_pane() {
        let (t, _) = selected();
        let blocks = vec![BlockInfo { block_id: t.block_id.clone(), creator_name: "com.superlogical.terminal".into(), ..Default::default() }];
        let layers = vec![LayerView { blocks, ..Default::default() }];
        let windows = vec![WindowView { window_id: t.window_id.clone(), focused_block_id: Some(t.block_id.clone()), layers, ..Default::default() }];
        let mut view = SessionView { session_id: t.session_id.clone(), active_window_id: Some(t.window_id.clone()), windows, ..Default::default() };
        assert!(takeover(&view, &t, "embedded").is_none());
        view.windows[0].layers[0].blocks[0].owner = Some("embedded".into());
        assert!(takeover(&view, &t, "embedded").is_none());
        view.windows[0].layers[0].blocks[0].owner = Some("desktop".into());
        view.active_window_id = Some("another tab".into());
        assert!(takeover(&view, &t, "embedded").is_none());
        view.active_window_id = Some(t.window_id.clone());
        view.windows[0].focused_block_id = Some("another split".into());
        assert!(takeover(&view, &t, "embedded").is_none());
        view.windows[0].focused_block_id = Some(t.block_id.clone());
        assert_eq!(takeover(&view, &t, "embedded"), Some("desktop"));
        view.session_id = "another session".into();
        assert!(takeover(&view, &t, "embedded").is_none());
    }
}
