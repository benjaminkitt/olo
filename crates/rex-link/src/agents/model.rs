//! The children of a Rex tab: who they are, whose child each is, and
//! the tree they make. One definition for the host's agents service,
//! which owns them (`olo-rex-link agent`), and the Olo desktop, which
//! shows what the service says.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Supported first-class agent CLIs for native Rex child-tab subagents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentCli {
    Claude,
    Codex,
    Agy,
    /// Not an agent: a command of the caller's own in a child tab
    /// (`olo agent start --command -- CMD…`), running or exited and
    /// nothing else read of its screen.
    Command,
}

impl AgentCli {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" | "claudecode" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "agy" | "antigravity" => Some(Self::Agy),
            "command" | "cmd" => Some(Self::Command),
            _ => None,
        }
    }

    pub fn binary(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Command => "command",
        }
    }

    /// Whether this child is one of the agents (its screen and
    /// transcript read), not a plain command.
    pub fn is_agent(self) -> bool {
        !matches!(self, Self::Command)
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::Agy => "Antigravity",
            Self::Command => "Command",
        }
    }

    /// Lowercase product label for window chrome (sidebar, popover, header);
    /// uses `"antigravity"` instead of the CLI shorthand `"agy"`.
    pub fn chrome_name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "antigravity",
            Self::Command => "command",
        }
    }

    /// The agent whose screens `olo_agent_screen` reads for this child;
    /// none for a plain command.
    pub fn screen_agent(self) -> Option<olo_agent_screen::Agent> {
        match self {
            Self::Claude => Some(olo_agent_screen::Agent::Claude),
            Self::Codex => Some(olo_agent_screen::Agent::Codex),
            Self::Agy => Some(olo_agent_screen::Agent::Antigravity),
            Self::Command => None,
        }
    }

    /// A command can launch Claude Code in its tab. The draft still
    /// owns the keyboard even when the command has no agent status.
    pub fn feedback_draft(self, screen: &str) -> Option<String> {
        olo_agent_screen::feedback_draft(self.screen_agent().unwrap_or(olo_agent_screen::Agent::Claude), screen)
    }
}

/// Per-child desktop access policy enforced server-side by Olo Rex.
/// Default for every child tab is `DesktopPolicy::None` so builders never
/// reach the person's desktop (`op`, `olo screen`, `olo open`, clipboard, etc.).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum DesktopPolicy {
    /// No desktop actions allowed (`op`, `screen`, `open`, `run`, `clipboard`, `send`, `sync`, `get`, `ls`, `forward`, `notify` all refused).
    #[default]
    None,
    /// Only `olo screen` commands targeting one of the listed Agent Screen names are allowed; `op` and all other desktop actions are refused.
    Screens { names: Vec<String> },
    /// Inherit the host's normal desktop bridge policy.
    Inherit,
}

impl DesktopPolicy {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let s = raw.trim();
        let low = s.to_ascii_lowercase();
        if low == "none" || low == "off" || low == "deny" {
            return Ok(Self::None);
        }
        if low == "inherit" || low == "host" || low == "allow" {
            return Ok(Self::Inherit);
        }
        if let Some(rest) = s.strip_prefix("screens=").or_else(|| s.strip_prefix("screen=")) {
            let names: Vec<String> = rest.split(',').map(str::trim).filter(|n| !n.is_empty()).map(str::to_owned).collect();
            if names.is_empty() {
                return Err("--desktop screens=NAME,… requires at least one screen name".into());
            }
            return Ok(Self::Screens { names });
        }
        Err(format!("invalid --desktop policy `{raw}`; expected `none`, `screens=NAME,…`, or `inherit`"))
    }

    pub fn describe(&self) -> String {
        match self {
            Self::None => "none".into(),
            Self::Screens { names } => format!("screens={}", names.join(",")),
            Self::Inherit => "inherit".into(),
        }
    }

    /// Strict allow-list enforcing this policy against EVERY incoming Rex client action
    /// (including `olo.*`, `agent.*`, and catch-all UI actions).
    pub fn check_action(&self, action: &str, args: Option<&Value>) -> Result<(), String> {
        if matches!(self, Self::Inherit) {
            return Ok(());
        }
        // Orchestration (`olo.agent.*`) and bridge plumbing (`olo.wait`, `olo.file`, UUIDv4-addressed)
        // are allowed for every child; target ownership and grandchild policy caps are enforced by
        // `handle_agent_action`. Every other action (including `olo.passwords.*`, `agent.auto_approve_toggle`,
        // `olo.op`, `olo.open`, `olo.clipboard.*`, etc.) is denied unless explicitly permitted below!
        if action.starts_with("olo.agent.") || matches!(action, "olo.wait" | "olo.file") {
            return Ok(());
        }
        match self {
            Self::Inherit => Ok(()),
            Self::None => Err(format!("action `{action}` refused: this child subagent runs with `--desktop none` (desktop access disabled)")),
            Self::Screens { names } => {
                if action != "olo.screen" {
                    return Err(format!("action `{action}` refused: this child subagent is restricted to `--desktop screens={}` (only `olo screen` on those screens is allowed)", names.join(",")));
                }
                let screen_args: Vec<String> = args.and_then(|v| v.get("args")).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default();
                let Some(target_screen) = screen_target_name(&screen_args) else {
                    return Err(format!("`olo screen` command refused: child is restricted to screens [{}] and may only target a named allowed screen", names.join(", ")));
                };
                if names.iter().any(|allowed| allowed == target_screen) {
                    Ok(())
                } else {
                    Err(format!("`olo screen` on `{target_screen}` refused: child is restricted to screens [{}]", names.join(", ")))
                }
            }
        }
    }

    /// Enforces monotonic privilege attenuation (`none ⊂ screens(subset) ⊂ inherit`) when a child
    /// launches a grandchild subagent: a restricted child may NEVER escalate a grandchild's policy.
    pub fn restrict_to(&self, requested: &Self) -> Result<Self, String> {
        match (self, requested) {
            (Self::Inherit, req) => Ok(req.clone()),
            (Self::None, Self::None) => Ok(Self::None),
            (Self::None, req) => Err(format!("cannot launch grandchild with `--desktop {}`: parent child runs with `--desktop none`", req.describe())),
            (Self::Screens { .. }, Self::None) => Ok(Self::None),
            (Self::Screens { names: allowed }, Self::Screens { names: req }) => {
                for n in req {
                    if !allowed.iter().any(|a| a == n) {
                        return Err(format!("cannot grant screen `{n}` to grandchild: parent child is restricted to screens [{}]", allowed.join(", ")));
                    }
                }
                Ok(Self::Screens { names: req.clone() })
            }
            (Self::Screens { names }, Self::Inherit) => Err(format!("cannot launch grandchild with `--desktop inherit`: parent child is restricted to `--desktop screens={}`", names.join(","))),
        }
    }
}

/// Extracts the target Agent Screen name from `olo screen <subcmd> [flags] <NAME> ...`.
/// Strictly rejects unknown subcommands, leading global flags before the subcommand, or
/// unknown value-taking flags so a restricted child can never shift the screen argument.
pub fn screen_target_name(args: &[String]) -> Option<&str> {
    let mut it = args.iter().map(String::as_str);
    let sub = it.next()?;
    if sub.starts_with('-')
        || !matches!(sub, "start" | "run" | "tree" | "click" | "type" | "set" | "key" | "wait" | "look" | "stop" | "scale" | "theme" | "size" | "close" | "scroll" | "hover" | "focus")
    {
        return None;
    }
    let mut skip_next = false;
    for tok in it {
        if skip_next {
            skip_next = false;
            continue;
        }
        if tok == "--" {
            break;
        }
        if matches!(tok, "--size" | "--scale" | "--theme" | "--timeout" | "--home" | "--owner" | "--role" | "--name" | "--text" | "--window" | "--out") {
            skip_next = true;
            continue;
        }
        if tok.starts_with("--") && tok.contains('=') {
            continue;
        }
        if tok.starts_with('-') {
            // Reject unknown bare flags before the screen name so an unknown value-taking flag cannot shift `NAME`.
            if !matches!(tok, "--json" | "--all" | "--wait" | "-q" | "--quiet" | "--dark" | "--light") {
                return None;
            }
            continue;
        }
        return Some(tok);
    }
    None
}

/// One registered native Rex child-tab subagent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeSubagent {
    /// Short unique handle (e.g. `sa-3f9a1c`) for CLI commands.
    pub id: String,
    /// Optional human-chosen unique name under the parent (`--name NAME`).
    #[serde(default)]
    pub name: Option<String>,
    pub host_key: String,
    pub session_id: String,
    /// The child tab's own Rex `window_id`.
    pub window_id: String,
    /// Primary terminal `block_id` inside `window_id`.
    pub block_id: String,
    /// Parent Rex `window_id` (may itself be another `NativeSubagent` for nested trees).
    pub parent_window_id: String,
    #[serde(default)]
    pub parent_block_id: Option<String>,
    pub cli: AgentCli,
    pub model: String,
    pub effort: String,
    pub title: String,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub resume_id: Option<String>,
    /// Real CLI session/conversation UUID discovered on the host (persisted for `--resume` after exit/restart).
    #[serde(default)]
    pub cli_session_id: Option<String>,
    /// On-disk transcript file path on the host (persisted for inspection after exit).
    #[serde(default)]
    pub transcript_path: Option<String>,
    /// Server-enforced desktop isolation policy (`none` by default).
    #[serde(default)]
    pub desktop_policy: DesktopPolicy,
    /// True if launched in non-interactive stream-json mode (e.g. `agy --print --output-format stream-json`).
    #[serde(default)]
    pub stream_mode: bool,
    #[serde(default)]
    pub started_at: i64,
    /// Set when the child tab closed or disappeared after a Rex server restart (kept for `list --all` & `--resume`).
    #[serde(default)]
    pub exited_at: Option<i64>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub last_pid: Option<i32>,
    /// Session view revision at which this child was created (prevents older concurrent views from falsely marking it exited).
    #[serde(default)]
    pub created_rev: u64,
    /// True once observed live in a session view (guards parallel `start` bursts against premature exit).
    #[serde(default)]
    pub seen_live: bool,
    /// True if `exited_at` was set by `sync_live_windows` (so it can heal if the window reappears in a newer view).
    #[serde(default)]
    pub exited_by_sync: bool,
    /// How `cli_session_id` was found: the agent's own record of its
    /// process (`record`), the lock it holds on its own conversation
    /// (`lock`, agy) or its rollout held open (`open`, Codex), Codex's
    /// daemon (`daemon`), its command line (`argv`), given at its start
    /// (`known`). Once also `written` and `guess` (the newest written in
    /// its folder, or since it started), and `open` for an agy by a
    /// database it had open: each of those named another agent's
    /// conversation as often as its own, and none is kept
    /// ([`SubagentRegistry::forget_guesses`]).
    #[serde(default)]
    pub session_confidence: Option<String>,
    /// Extra `--add-dir` paths explicitly passed at launch (used to bound `--trust` auto-confirm).
    #[serde(default)]
    pub add_dirs: Vec<String>,
    /// What a command child runs (`start --command -- CMD…`): its
    /// program and arguments. Empty for an agent, whose own command
    /// line may hold a prompt and is nobody's to show.
    #[serde(default)]
    pub command: Vec<String>,
    /// The agent this one is the minder of, by its id (`agents::minder`):
    /// older 1:1 kind, nested under that single agent. Kept so 1:1
    /// minders already running across an upgrade keep working until they
    /// end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minds: Option<String>,
    /// The shared minder that minds this agent, by its id
    /// (`agents::minder`): this agent is a child tab of that minder, and
    /// what it asks is that minder's to answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minded_by: Option<String>,
    /// True when this child was started by the service itself as a
    /// shared minder (`start_shared_minder`). Never set from a caller's
    /// `--role` or structured start request: a record that merely carries
    /// `role: "minder"` confers no minder authority.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared_minder: bool,
    /// True for a tab the agent in its parent tab made itself (with
    /// `rex run`, `rex window new`: not started through `olo agent`),
    /// which the service placed under that tab by who made it
    /// ([`SubagentRegistry::tabs`]). A place in the tree and nothing
    /// more: the service doesn't run, watch or answer it, and it is in no
    /// agent's `list`, `watch` or `stop`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tab: bool,
}

impl NativeSubagent {
    /// True if this child is a minder of either kind: a service-started
    /// shared minder (`shared_minder: true`, agents nested under it) or
    /// an older 1:1 minder (`minds: Some(agent_id)`).
    pub fn is_minder(&self) -> bool {
        self.minds.is_some() || self.shared_minder
    }

    /// True if this child is a service-started shared minder (`shared_minder: true`
    /// and `minds: None`, agents nested under it).
    pub fn is_shared_minder(&self) -> bool {
        self.shared_minder && self.minds.is_none()
    }
    /// Human-readable label shown in the tab-tree popover and Activity sidebar.
    pub fn display_title(&self) -> String {
        if !self.title.trim().is_empty() {
            self.title.clone()
        } else if let Some(n) = self.name.as_deref().filter(|s| !s.trim().is_empty()) {
            n.to_owned()
        } else if let Some(role) = self.role.as_deref().filter(|r| !r.trim().is_empty()) {
            role.to_owned()
        } else if self.tab {
            "Tab".to_owned()
        } else {
            format!("{} ({})", self.cli.display_name(), self.id)
        }
    }

    /// What it is, in a few words for the line under its name: its
    /// agent, model and effort ("claude · claude-opus-5-5 · max"); a
    /// command of the asker's own is "command" and what it runs
    /// ("command · tail -f build.log": it has neither).
    pub fn what(&self) -> String {
        if self.tab {
            // (A tab its agent made: what runs in it is its pane's to say.)
            return "tab".to_owned();
        }
        if self.cli.is_agent() {
            format!("{} · {} · {}", self.cli.chrome_name(), self.model, self.effort)
        } else if self.command.is_empty() {
            self.cli.chrome_name().to_owned()
        } else {
            // (As it was typed, on one line.)
            format!("{} · {}", self.cli.chrome_name(), self.command.join(" ").split_whitespace().collect::<Vec<_>>().join(" "))
        }
    }

    /// Best known CLI session ID (`cli_session_id` if discovered, else `resume_id`).
    pub fn effective_session_id(&self) -> Option<&str> {
        self.cli_session_id.as_deref().filter(|s| !s.is_empty()).or_else(|| self.resume_id.as_deref().filter(|s| !s.is_empty()))
    }
}

/// Persistent parent/child registry of native Rex child-tab subagents.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SubagentRegistry {
    /// Ordered by launch time so sibling order is stable.
    pub entries: Vec<NativeSubagent>,
    /// Monotonic event cursor persisted across in-place Olo Rex reloads (`H8`).
    #[serde(default)]
    pub event_seq: u64,
    /// Monotonic service incarnation counter incremented on every `serve()`
    /// startup so approval box keys (`b{n}-g{gen}-{inc:08x}-{hash:08x}`) never
    /// collide across handover restarts.
    #[serde(default)]
    pub service_gen: u64,
    /// Each child's approval boxes as the service numbered them, by the
    /// child's id ([`BoxSeq`]): kept with the registry, not only in the
    /// event log's last 2,000 events, so numbers go on across a restart
    /// (an old `--box b1-…` is never a later box's) and a box still open
    /// keeps its number and when it opened.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub boxes: BTreeMap<String, BoxSeq>,
    /// The turn each child is in, or last ended: the cursor of what it
    /// answers (a `start` with a prompt, a `send`), by the child's id.
    /// Written with the registry so the service that takes over tells that
    /// turn's end as the answer to it: a child at work logs no event until
    /// it rests, so the log alone doesn't say (an `olo agent run` waiting
    /// across a replacement was told "unanswered": BUG-49).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub turns: BTreeMap<String, u64>,
    /// The prompt a Codex rollout still needs to answer, even when a
    /// second turn starts during a service handover.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub codex_prompts: BTreeMap<String, super::state::Expected>,
    /// Children whose visible feedback draft already reached the parent's watch.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub feedback_drafts: BTreeSet<String>,
    /// Tabs an agent made itself, placed under the tab it made them from
    /// ([`NativeSubagent::tab`]): the live ones only, each a record with
    /// its window, its parent's, and the tab's label as its title. Kept
    /// apart from `entries`, so nothing that lists, watches, answers or
    /// stops children meets one: they are told to those who draw the
    /// tree (the desktop), and what is under one moves to its parent
    /// when it closes ([`Self::close_tab`]). In the service's file only:
    /// a desktop keeps them among its `entries`, as it was told them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tabs: Vec<NativeSubagent>,
}

/// A child's approval boxes as the service numbered them
/// ([`SubagentRegistry::boxes`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoxSeq {
    /// The last number given to one of its boxes.
    #[serde(default)]
    pub last: u64,
    /// The box that stood open when this was written, where one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open: Option<OpenBox>,
}

/// A box standing open on a child's screen, as kept ([`BoxSeq::open`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenBox {
    pub number: u64,
    /// Its content's hash, as its key says it (`state::box_hash`, low 32 bits).
    pub hash: u32,
    /// When the service first saw it (unix ms).
    pub opened_ms: u64,
    /// When its CLI said it would refuse it by itself (unix ms), as last
    /// read: a restart on a still frame goes on with it, never a later one
    /// (Astra, round 2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocks_at_ms: Option<u64>,
    /// The hash its events are keyed by, where that isn't its own: a box
    /// taken up from the build before by that build's key (round 2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_hash: Option<u32>,
}

const MAX_EXITED_HISTORY: usize = 200;
const EXITED_TTL_MS: i64 = 7 * 86_400 * 1000;

/// Normalizes a Unix timestamp (legacy seconds or milliseconds) to Unix milliseconds.
pub fn to_unix_ms(ts: i64) -> i64 {
    if ts > 0 && ts < 10_000_000_000 { ts.saturating_mul(1000) } else { ts }
}

fn confidence_rank(c: Option<&str>) -> u8 {
    match c {
        Some("record") => 7,
        // (An agy's lock on its own conversation, and a file held open.)
        Some("lock") | Some("open") => 6,
        Some("daemon") => 5,
        Some("argv") => 4,
        Some("written") => 3,
        Some("known") => 2,
        Some("guess") => 1,
        _ => 0,
    }
}

impl SubagentRegistry {
    /// Only a service that saved the entire batch can release the
    /// desktop's copy. Retries can add zero records and still confirm
    /// every id in the request, including duplicates.
    pub fn adoption_confirmed(request: &Value, reply: &Value) -> bool {
        let (Some(records), Some(ids)) = (request["agents"].as_array(), reply["durable_ids"].as_array()) else { return false };
        reply["ok"] == true
            && reply["adopted"].as_u64().is_some_and(|n| n <= records.len() as u64)
            && ids.len() == records.len()
            && records.iter().zip(ids).all(|(entry, id)| entry["id"].as_str().is_some_and(|s| !s.is_empty() && id == s))
    }

    /// Different hosts can finish out of order. Reread the shared
    /// legacy registry under the lock and remove only unchanged entries
    /// whose host confirmed the handover.
    pub fn finish_adoption(path: &Path, request: &Value, reply: &Value) -> std::io::Result<()> {
        if !Self::adoption_confirmed(request, reply) {
            return Ok(());
        }
        let sent = serde_json::from_value::<Vec<NativeSubagent>>(request["agents"].clone()).map_err(std::io::Error::other)?;
        static COMMIT: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _commit = COMMIT.lock().unwrap_or_else(|e| e.into_inner());
        let mut kept = serde_json::from_slice::<Self>(&std::fs::read(path)?).map_err(std::io::Error::other)?;
        let before = kept.entries.len();
        kept.entries.retain(|e| !sent.contains(e));
        if kept.entries.len() == before {
            return Ok(());
        }
        if kept.entries.is_empty() {
            std::fs::remove_file(path)
        } else {
            kept.save_to(path)
        }
    }

    /// What a service reads as it starts: the registry at `path`, an
    /// empty one where there is none yet, and an error where one is
    /// there and can't be read (damaged, or another version's): never
    /// an empty one in its place, which would say of every child that
    /// it isn't (ShiftUp's lead, 2026-11-26: "An empty list where there
    /// were children must not be an answer a parent can get").
    pub fn read_from(path: &Path) -> Result<Self, String> {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("the registry at {} can't be read: {e}", path.display())),
        };
        let mut reg = serde_json::from_str::<Self>(&raw).map_err(|e| format!("the registry at {} can't be read: {e} (it is left as it is; nothing is listed from another)", path.display()))?;
        reg.forget_guesses();
        reg.drop_orphan_boxes();
        Ok(reg)
    }

    /// Forgets every conversation that was guessed for a child and
    /// never its own for sure: the newest written in its folder
    /// (`written`), the newest since it started (`guess`), and an agy's
    /// by a database it had open (`open`: every agy opens the others').
    /// A child that runs is read again at once, by what is sure; one
    /// that has exited has none, which is the truth of what is known
    /// (the ShiftUp lead's item 33: a launcher resumed the conversation
    /// a new agy was said to have, and it was another agent's). How many.
    pub fn forget_guesses(&mut self) -> usize {
        let mut forgot = 0;
        for e in &mut self.entries {
            let guessed = match e.session_confidence.as_deref() {
                Some("written" | "guess") => true,
                Some("open") => e.cli == AgentCli::Agy,
                // ("Known" is the service's own word told back to it:
                // true of what the child was started with, and of
                // nothing else. A guess once kept came back as known
                // and was kept as that: one was still on a host after
                // the guesses had been forgotten, 2026-11-26.)
                Some("known") => e.cli_session_id != e.resume_id,
                _ => false,
            };
            if guessed && e.cli_session_id.is_some() {
                // (What it was started with, `resume_id`, is its own and stays.)
                (e.cli_session_id, e.session_confidence, e.transcript_path) = (None, None, None);
                forgot += 1;
            }
        }
        forgot
    }

    pub fn load_from(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        match serde_json::from_str::<Self>(&raw) {
            Ok(mut reg) => {
                reg.forget_guesses();
                reg.drop_orphan_boxes();
                reg
            }
            Err(e) => {
                let bad = path.with_extension("json.bad");
                let _ = std::fs::write(&bad, &raw);
                eprintln!("olo agents: the registry at {} couldn't be read ({e}); kept aside as {}", path.display(), bad.display());
                Self::default()
            }
        }
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        use std::{
            io::Write as _,
            os::unix::fs::OpenOptionsExt as _,
            sync::atomic::{AtomicU64, Ordering},
        };
        static SAVE_SEQ: AtomicU64 = AtomicU64::new(1);
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        let (tmp, mut f) = loop {
            let n = SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
            let cand = path.with_extension(format!("json.tmp.{}.{n}", std::process::id()));
            match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&cand) {
                Ok(f) => break (cand, f),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        let res = (|| -> std::io::Result<()> {
            f.write_all(json.as_bytes())?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, path)?;
            Ok(())
        })();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res
    }

    pub fn register(&mut self, entry: NativeSubagent) {
        self.entries.retain(|e| !(e.host_key == entry.host_key && e.session_id == entry.session_id && e.window_id == entry.window_id));
        self.entries.push(entry);
    }

    /// True if an active (non-exited) child under the same parent already uses `name`.
    pub fn is_live_name_taken(&self, host_key: &str, session_id: &str, parent_window_id: &str, name: &str, live_windows: &HashSet<String>) -> bool {
        let q = name.trim();
        if q.is_empty() {
            return false;
        }
        self.entries.iter().any(|e| {
            e.host_key == host_key
                && e.session_id == session_id
                && e.parent_window_id == parent_window_id
                && e.exited_at.is_none()
                && live_windows.contains(&e.window_id)
                && e.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(q))
        })
    }

    /// Returns a currently live child already running `cli_session_id` (prevents two live CLIs appending to one transcript).
    pub fn live_using_session_id(&self, host_key: &str, target_sid: &str) -> Option<&NativeSubagent> {
        let q = target_sid.trim();
        if q.is_empty() {
            return None;
        }
        self.entries.iter().find(|e| e.host_key == host_key && e.exited_at.is_none() && e.effective_session_id().is_some_and(|s| s == q))
    }

    /// Marks `window_id` as exited (preserving its `cli_session_id` and metadata for
    /// `list --all` and `--resume`), reparenting any surviving children upward.
    pub fn mark_exited(&mut self, host_key: &str, session_id: &str, window_id: &str) -> bool {
        self.mark_exited_with_code(host_key, session_id, window_id, None)
    }

    pub fn mark_exited_with_code(&mut self, host_key: &str, session_id: &str, window_id: &str, exit_code: Option<i32>) -> bool {
        let ended_info = self.entries.iter().find(|e| e.host_key == host_key && e.session_id == session_id && e.window_id == window_id).map(|e| (e.id.clone(), e.parent_window_id.clone()));
        let mut changed = false;
        let now = now_unix_ms() as i64;
        for e in &mut self.entries {
            if e.host_key == host_key && e.session_id == session_id && e.window_id == window_id && e.exited_at.is_none() {
                e.exited_at = Some(now);
                e.exited_by_sync = false;
                if exit_code.is_some() {
                    e.exit_code = exit_code;
                }
                changed = true;
            }
        }
        if let Some((ended_id, grandparent)) = ended_info {
            // A minder owns only its assigned workers. Their own
            // children move to the lead when a worker exits.
            let parent = self.by_window(host_key, session_id, &grandparent).filter(|e| e.is_shared_minder()).map(|m| (m.id.clone(), m.parent_window_id.clone()));
            for e in &mut self.entries {
                if e.host_key == host_key && e.session_id == session_id && e.exited_at.is_none() {
                    if e.parent_window_id == window_id {
                        e.parent_window_id = match &parent {
                            Some((minder, lead)) if e.minded_by.as_ref() != Some(minder) => lead.clone(),
                            _ => grandparent.clone(),
                        };
                        changed = true;
                    }
                    if e.minded_by.as_deref() == Some(ended_id.as_str()) {
                        e.minded_by = None;
                        changed = true;
                    }
                }
            }
            // (The tabs it made go under its parent with them.)
            for t in &mut self.tabs {
                if t.host_key == host_key && t.session_id == session_id && t.parent_window_id == window_id {
                    t.parent_window_id = parent.as_ref().map_or(&grandparent, |(_, lead)| lead).clone();
                    changed = true;
                }
            }
        }
        self.trim_old_exited();
        changed
    }

    /// Marks entries whose Rex window no longer exists in `live_windows` as `exited`
    /// (preserving `cli_session_id` so after a Rex server restart `list --all` shows
    /// every exited child with its session ID ready for `--resume`).
    /// Guards against concurrent `start` bursts (`H1`) via `created_rev` and `seen_live`,
    /// and heals any entry that reappears in a newer view.
    pub fn sync_live_windows(&mut self, host_key: &str, session_id: &str, live_windows: &HashSet<String>, view_rev: u64) -> (bool, Vec<NativeSubagent>) {
        let parent_map: HashMap<String, String> =
            self.entries.iter().filter(|e| e.host_key == host_key && e.session_id == session_id).map(|e| (e.window_id.clone(), e.parent_window_id.clone())).collect();
        let mut changed = false;
        let mut newly_exited = Vec::new();
        let now = now_unix_ms() as i64;
        for e in &mut self.entries {
            if e.host_key != host_key || e.session_id != session_id {
                continue;
            }
            if live_windows.contains(&e.window_id) {
                if !e.seen_live {
                    e.seen_live = true;
                    changed = true;
                }
                if e.exited_at.is_some() && e.exited_by_sync {
                    e.exited_at = None;
                    e.exited_by_sync = false;
                    changed = true;
                }
            } else if e.exited_at.is_none() {
                // Never mark exited from a view older than the child's own creation view, or while brand-new and unseen.
                if view_rev > 0 && e.created_rev > 0 && view_rev < e.created_rev {
                    continue;
                }
                if !e.seen_live && now.saturating_sub(to_unix_ms(e.started_at)) < 5_000 {
                    continue;
                }
                e.exited_at = Some(now);
                e.exited_by_sync = true;
                newly_exited.push(e.clone());
                changed = true;
            }
        }
        // Reparent any remaining live child whose direct parent died to its nearest living ancestor,
        // and clear `minded_by` if its referenced minder has exited.
        let exited_ids: HashSet<String> = self.entries.iter().filter(|e| e.host_key == host_key && e.session_id == session_id && e.exited_at.is_some()).map(|e| e.id.clone()).collect();
        let minders: HashMap<_, _> = self
            .entries
            .iter()
            .filter(|e| e.host_key == host_key && e.session_id == session_id && e.exited_at.is_none() && e.is_shared_minder())
            .map(|m| (m.window_id.clone(), m.id.clone()))
            .collect();
        for e in &mut self.entries {
            if e.host_key != host_key || e.session_id != session_id || e.exited_at.is_some() {
                continue;
            }
            if let Some(mid) = e.minded_by.as_deref()
                && exited_ids.contains(mid)
            {
                e.minded_by = None;
                changed = true;
            }
            if !live_windows.contains(&e.parent_window_id) {
                let mut cur = e.parent_window_id.clone();
                let mut seen = HashSet::new();
                seen.insert(e.window_id.clone());
                while let Some(next) = parent_map.get(&cur) {
                    if !seen.insert(cur.clone()) {
                        break;
                    }
                    if live_windows.contains(next) && minders.get(next).is_none_or(|m| e.minded_by.as_ref() == Some(m)) {
                        e.parent_window_id = next.clone();
                        changed = true;
                        break;
                    }
                    cur = next.clone();
                }
            }
        }
        if self.trim_old_exited() {
            changed = true;
        }
        (changed, newly_exited)
    }

    /// Lets go of the box records ([`Self::boxes`]) of children no longer
    /// in the registry: pruned, trimmed, a start undone, or left so by a
    /// build before (Astra and Neon, round 1: they were kept for ever).
    /// One whose child exited stays while its entry does: a child seen
    /// again goes on with its numbers. Whether any went.
    pub fn drop_orphan_boxes(&mut self) -> bool {
        if self.boxes.is_empty() && self.feedback_drafts.is_empty() {
            return false;
        }
        let ids: HashSet<&str> = self.entries.iter().map(|e| e.id.as_str()).collect();
        let before = self.boxes.len() + self.feedback_drafts.len();
        self.boxes.retain(|id, _| ids.contains(id.as_str()));
        self.feedback_drafts.retain(|id| ids.contains(id.as_str()));
        self.boxes.len() + self.feedback_drafts.len() != before
    }

    fn trim_old_exited(&mut self) -> bool {
        let cutoff = (now_unix_ms() as i64) - EXITED_TTL_MS;
        let before = self.entries.len();
        self.entries.retain(|e| e.exited_at.is_none_or(|t| to_unix_ms(t) >= cutoff));
        let exited_count = self.entries.iter().filter(|e| e.exited_at.is_some()).count();
        if exited_count > MAX_EXITED_HISTORY {
            let mut to_drop = exited_count - MAX_EXITED_HISTORY;
            self.entries.retain(|e| {
                if to_drop > 0 && e.exited_at.is_some() {
                    to_drop -= 1;
                    false
                } else {
                    true
                }
            });
        }
        self.drop_orphan_boxes();
        self.entries.len() != before
    }

    pub fn update_discovered(&mut self, id: &str, cli_session_id: Option<&str>, confidence: Option<&str>, transcript_path: Option<&str>, pid: Option<i32>) -> bool {
        let Some(e) = self.entries.iter_mut().find(|e| e.id == id) else { return false };
        let mut changed = false;
        if let Some(sid) = cli_session_id.filter(|s| !s.is_empty()) {
            let new_rank = confidence_rank(confidence);
            let old_rank = confidence_rank(e.session_confidence.as_deref());
            // Surer evidence replaces weaker. And what its own process
            // says now (its record, its lock, the file it holds open)
            // replaces what it said before: an agent that began a new
            // conversation is in that one.
            let should_update = e.cli_session_id.is_none() || (e.cli_session_id.as_deref() != Some(sid) && (new_rank > old_rank || (new_rank >= 6 && new_rank == old_rank)));
            if should_update {
                e.cli_session_id = Some(sid.to_owned());
                e.session_confidence = confidence.map(str::to_owned);
                changed = true;
            } else if e.cli_session_id.as_deref() == Some(sid) && new_rank > old_rank && confidence != Some("known") {
                // (Never by "known": what is kept, told back, says
                // nothing more of itself than it did.)
                e.session_confidence = confidence.map(str::to_owned);
                changed = true;
            }
        }
        if let Some(tp) = transcript_path.filter(|s| !s.is_empty())
            && e.transcript_path.as_deref() != Some(tp)
        {
            e.transcript_path = Some(tp.to_owned());
            changed = true;
        }
        if let Some(p) = pid
            && e.last_pid != Some(p)
        {
            e.last_pid = Some(p);
            changed = true;
        }
        changed
    }

    /// The minder of the agent `id`, if it has one that runs: either
    /// the shared minder named in the agent's `minded_by` (new kind) or
    /// an older 1:1 minder whose `minds` names `id`.
    pub fn minder_of(&self, id: &str) -> Option<&NativeSubagent> {
        if let Some(mid) = self.entries.iter().rev().find(|e| e.id == id).and_then(|e| e.minded_by.as_deref())
            && let Some(m) = self.entries.iter().rev().find(|e| e.id == mid && e.exited_at.is_none())
        {
            return Some(m);
        }
        self.entries.iter().rev().find(|e| e.exited_at.is_none() && e.minds.as_deref() == Some(id))
    }

    /// Live agents currently minded by the shared minder `minder_id`.
    pub fn minded_by(&self, minder_id: &str) -> Vec<&NativeSubagent> {
        self.entries.iter().filter(|e| e.exited_at.is_none() && e.minded_by.as_deref() == Some(minder_id)).collect()
    }

    /// All agents (live and exited) whose `minded_by` names `minder_id`.
    pub fn all_minded_by(&self, minder_id: &str) -> Vec<&NativeSubagent> {
        self.entries.iter().filter(|e| e.minded_by.as_deref() == Some(minder_id)).collect()
    }

    pub fn by_window(&self, host_key: &str, session_id: &str, window_id: &str) -> Option<&NativeSubagent> {
        self.entries.iter().find(|e| e.host_key == host_key && e.session_id == session_id && e.window_id == window_id && e.exited_at.is_none())
    }

    pub fn by_block(&self, host_key: &str, session_id: Option<&str>, block_id: &str) -> Option<&NativeSubagent> {
        self.entries
            .iter()
            .find(|e| e.host_key == host_key && session_id.is_none_or(|s| e.session_id == s) && e.block_id == block_id && e.exited_at.is_none())
            .or_else(|| self.entries.iter().find(|e| e.host_key == host_key && e.block_id == block_id && e.exited_at.is_none()))
    }

    /// Finds any child registered for `block_id` on `host_key` regardless of `exited_at` (used for fail-closed desktop isolation `C1`).
    pub fn by_block_any(&self, host_key: &str, session_id: Option<&str>, block_id: &str) -> Option<&NativeSubagent> {
        self.entries
            .iter()
            .rev()
            .find(|e| e.host_key == host_key && session_id.is_none_or(|s| e.session_id == s) && e.block_id == block_id)
            .or_else(|| self.entries.iter().rev().find(|e| e.host_key == host_key && e.block_id == block_id))
    }

    /// True when `host_key` (optionally scoped to `session_id`) has ANY live restricted child (`desktop_policy != Inherit`).
    pub fn has_restricted_children(&self, host_key: &str, session_id: Option<&str>) -> bool {
        self.entries.iter().any(|e| e.host_key == host_key && session_id.is_none_or(|s| e.session_id == s) && e.exited_at.is_none() && !matches!(e.desktop_policy, DesktopPolicy::Inherit))
    }

    /// The tab an agent made itself that is `window_id` ([`Self::tabs`]).
    pub fn tab_by_window(&self, host_key: &str, session_id: &str, window_id: &str) -> Option<&NativeSubagent> {
        self.tabs.iter().find(|t| t.host_key == host_key && t.session_id == session_id && t.window_id == window_id)
    }

    /// Whether `window_id` has a place under another tab: a live child's
    /// window, or a tab its agent made ([`Self::tabs`]).
    pub fn is_placed(&self, host_key: &str, session_id: &str, window_id: &str) -> bool {
        self.by_window(host_key, session_id, window_id).is_some() || self.tab_by_window(host_key, session_id, window_id).is_some()
    }

    /// Places a tab its agent made ([`Self::tabs`]) under
    /// `tab.parent_window_id`. Refused (false) for a window that has a
    /// place already, for one placed under itself, and where its parent
    /// is under it (a ring would hide both).
    pub fn place_tab(&mut self, tab: NativeSubagent) -> bool {
        let (host, session) = (tab.host_key.clone(), tab.session_id.clone());
        if tab.window_id == tab.parent_window_id || self.is_placed(&host, &session, &tab.window_id) || self.placed_under(&host, &session, &tab.window_id, &tab.parent_window_id) {
            return false;
        }
        self.tabs.push(NativeSubagent { tab: true, ..tab });
        true
    }

    /// Whether `window_id` stands under `ancestor_window_id`, through
    /// children and the tabs agents made alike (the tree as it is drawn;
    /// [`Self::ancestor_windows`] is the children's alone, by which what
    /// an agent may reach is told).
    pub fn placed_under(&self, host_key: &str, session_id: &str, ancestor_window_id: &str, window_id: &str) -> bool {
        let mut cur = window_id.to_owned();
        let mut seen = HashSet::new();
        while seen.insert(cur.clone()) {
            let parent = self.by_window(host_key, session_id, &cur).or_else(|| self.tab_by_window(host_key, session_id, &cur)).map(|e| e.parent_window_id.clone());
            match parent {
                Some(p) if p == ancestor_window_id => return true,
                Some(p) => cur = p,
                None => return false,
            }
        }
        false
    }

    /// What stands under `window_id` as the tree is drawn, children and
    /// the tabs agents made alike, the deepest first (the order to stop
    /// them in).
    pub fn placed_below(&self, host_key: &str, session_id: &str, window_id: &str) -> Vec<NativeSubagent> {
        let mut out: Vec<NativeSubagent> = Vec::new();
        let mut at = vec![window_id.to_owned()];
        let mut seen: HashSet<String> = at.iter().cloned().collect();
        while let Some(parent) = at.pop() {
            let here = |e: &&NativeSubagent| e.host_key == host_key && e.session_id == session_id && e.parent_window_id == parent;
            for e in self.entries.iter().filter(|e| e.exited_at.is_none()).filter(here).chain(self.tabs.iter().filter(here)) {
                if seen.insert(e.window_id.clone()) {
                    at.push(e.window_id.clone());
                    out.push(e.clone());
                }
            }
        }
        out.reverse();
        out
    }

    /// A tab an agent made has closed ([`Self::tabs`]): its record goes,
    /// and what stood under it (children, and tabs made from it) stands
    /// under its parent now, never at the top level for want of it. The
    /// record that went, and the ids of the children and of the tabs
    /// that moved.
    pub fn close_tab(&mut self, host_key: &str, session_id: &str, window_id: &str) -> Option<(NativeSubagent, Vec<String>, Vec<String>)> {
        let at = self.tabs.iter().position(|t| t.host_key == host_key && t.session_id == session_id && t.window_id == window_id)?;
        let gone = self.tabs.remove(at);
        let mut moved = (Vec::new(), Vec::new());
        for e in self.entries.iter_mut().filter(|e| e.host_key == host_key && e.session_id == session_id && e.exited_at.is_none() && e.parent_window_id == window_id) {
            e.parent_window_id = gone.parent_window_id.clone();
            e.parent_block_id = gone.parent_block_id.clone();
            moved.0.push(e.id.clone());
        }
        for t in self.tabs.iter_mut().filter(|t| t.host_key == host_key && t.session_id == session_id && t.parent_window_id == window_id) {
            t.parent_window_id = gone.parent_window_id.clone();
            t.parent_block_id = gone.parent_block_id.clone();
            moved.1.push(t.id.clone());
        }
        Some((gone, moved.0, moved.1))
    }

    /// The tabs agents made in `session_id` whose windows are no longer
    /// among `live_windows`, closed ([`Self::close_tab`]): a closing the
    /// service wasn't there to hear of. Not one placed in the last five
    /// seconds before `now_ms`: a reading of the session asked before
    /// its tab was made may be answered after it was placed (its closing,
    /// if it has closed, is said by the server's own word of it). The
    /// records that went, and the ids of the children and of the tabs
    /// that moved.
    pub fn close_tabs_gone(&mut self, host_key: &str, session_id: &str, live_windows: &HashSet<String>, now_ms: i64) -> (Vec<NativeSubagent>, Vec<String>, Vec<String>) {
        let gone: Vec<String> = self
            .tabs
            .iter()
            .filter(|t| t.host_key == host_key && t.session_id == session_id && !live_windows.contains(&t.window_id) && now_ms.saturating_sub(to_unix_ms(t.started_at)) >= 5_000)
            .map(|t| t.window_id.clone())
            .collect();
        let mut out = (Vec::new(), Vec::new(), Vec::new());
        for window in gone {
            if let Some((tab, children, tabs)) = self.close_tab(host_key, session_id, &window) {
                out.0.push(tab);
                out.1.extend(children);
                out.2.extend(tabs);
            }
        }
        // (One that moved and then went itself isn't one that moved.)
        out.2.retain(|id| self.tabs.iter().any(|t| t.id == *id));
        out
    }

    /// Returns the full ancestor chain `[parent_window_id, grandparent_window_id, ...]` for `window_id` (`M11`).
    pub fn ancestor_windows(&self, host_key: &str, session_id: &str, window_id: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = window_id.to_owned();
        let mut seen = HashSet::new();
        seen.insert(cur.clone());
        while let Some(e) = self.entries.iter().rev().find(|e| e.host_key == host_key && e.session_id == session_id && e.window_id == cur) {
            if !seen.insert(e.parent_window_id.clone()) {
                break;
            }
            out.push(e.parent_window_id.clone());
            cur = e.parent_window_id.clone();
        }
        out
    }

    /// True if `target_window_id` is a strict descendant of `ancestor_window_id` (never self, never ancestor, never sibling!).
    pub fn is_strict_descendant(&self, host_key: &str, session_id: &str, ancestor_window_id: &str, target_window_id: &str) -> bool {
        if ancestor_window_id == target_window_id {
            return false;
        }
        self.ancestor_windows(host_key, session_id, target_window_id).iter().any(|w| w == ancestor_window_id)
    }

    /// True when `window_id` is a registered live child tab whose ancestor chain still connects to a live parent window.
    pub fn is_child_window(&self, host_key: &str, session_id: &str, window_id: &str, live_windows: &HashSet<String>) -> bool {
        self.by_window(host_key, session_id, window_id).is_some_and(|e| e.parent_window_id != window_id && live_windows.contains(&e.parent_window_id))
    }

    /// Walks up `parent_window_id` to find the top-level parent tab `window_id` shown in `TabStrip`.
    pub fn root_ancestor(&self, host_key: &str, session_id: &str, window_id: &str, live_windows: &HashSet<String>) -> String {
        let mut cur = window_id.to_owned();
        let mut visited = HashSet::new();
        visited.insert(cur.clone());
        while let Some(entry) = self.by_window(host_key, session_id, &cur) {
            if !live_windows.contains(&entry.parent_window_id) || !visited.insert(entry.parent_window_id.clone()) {
                break;
            }
            cur = entry.parent_window_id.clone();
        }
        cur
    }

    /// Direct live children of `parent_window_id` in stable launch order.
    pub fn direct_children(&self, host_key: &str, session_id: &str, parent_window_id: &str, live_windows: &HashSet<String>) -> Vec<NativeSubagent> {
        self.entries
            .iter()
            .filter(|e| {
                e.host_key == host_key
                    && e.session_id == session_id
                    && e.exited_at.is_none()
                    && e.parent_window_id == parent_window_id
                    && e.window_id != parent_window_id
                    && live_windows.contains(&e.window_id)
            })
            .cloned()
            .collect()
    }

    /// Exited entries for `host_key` (optionally scoped to `session_id` / `parent_window_id`).
    pub fn exited_entries(&self, host_key: &str, session_id: Option<&str>, parent_window_id: Option<&str>) -> Vec<NativeSubagent> {
        self.entries
            .iter()
            .filter(|e| e.host_key == host_key && e.exited_at.is_some() && session_id.is_none_or(|sid| e.session_id == sid) && parent_window_id.is_none_or(|p| e.parent_window_id == p))
            .cloned()
            .collect()
    }

    /// All live descendants of `root_window_id` in DFS tree order with `(depth, is_last_sibling, ancestor_continuations, entry)`.
    /// `depth` starts at `1` for direct children of `root_window_id`.
    pub fn descendants_tree(&self, host_key: &str, session_id: &str, root_window_id: &str, live_windows: &HashSet<String>) -> Vec<TreeRow> {
        let mut out = Vec::new();
        let mut visited = HashSet::new();
        visited.insert(root_window_id.to_owned());
        self.walk_tree(host_key, session_id, root_window_id, live_windows, 1, &[], &mut visited, &mut out);
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_tree(
        &self,
        host_key: &str,
        session_id: &str,
        parent_window_id: &str,
        live_windows: &HashSet<String>,
        depth: usize,
        guides: &[bool],
        visited: &mut HashSet<String>,
        out: &mut Vec<TreeRow>,
    ) {
        let kids = self.direct_children(host_key, session_id, parent_window_id, live_windows);
        let len = kids.len();
        for (idx, kid) in kids.into_iter().enumerate() {
            if !visited.insert(kid.window_id.clone()) {
                continue;
            }
            let is_last = idx + 1 == len;
            let wid = kid.window_id.clone();
            out.push(TreeRow { depth, is_last, guides: guides.to_vec(), entry: kid });
            let mut next_guides = guides.to_vec();
            next_guides.push(!is_last);
            self.walk_tree(host_key, session_id, &wid, live_windows, depth + 1, &next_guides, visited, out);
        }
    }

    /// Resolve a target (`id`, `name`, `PARENT/NAME`, CLI `session_id`, `window_id`, `block_id`, or unique title/prefix)
    /// enforcing strict subtree authorization (`C3`) and disambiguation (`H16`):
    /// - When `caller_is_child` is true, ONLY strict descendants of `caller_win` may be targeted (never self, parent, sibling, or other session).
    /// - When top-level, prefers caller's own subtree first, then unambiguous match in `session_id`, erroring on ambiguity with candidate IDs.
    pub fn resolve_target_scoped(&self, host_key: &str, session_id: Option<&str>, caller_win: Option<&str>, caller_is_child: bool, target: &str) -> Result<NativeSubagent, String> {
        let q = target.trim();
        if q.is_empty() {
            return Err("empty subagent target".into());
        }
        // Optional `PARENT/NAME` syntax (`H16`).
        let (parent_hint, leaf) = match q.split_once('/') {
            Some((p, n)) if !p.is_empty() && !n.is_empty() => (Some(p), n),
            _ => (None, q),
        };
        let parent_hint_win: Option<String> = parent_hint.and_then(|ph| {
            self.entries
                .iter()
                .rev()
                .find(|e| e.host_key == host_key && session_id.is_none_or(|s| e.session_id == s) && (e.id == ph || e.window_id == ph || e.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(ph))))
                .map(|e| e.window_id.clone())
                .or_else(|| Some(ph.to_owned()))
        });
        let ql = leaf.to_ascii_lowercase();

        let find_in = |pool: &[&NativeSubagent]| -> Result<Option<NativeSubagent>, String> {
            for live_only in [true, false] {
                let candidates: Vec<&NativeSubagent> =
                    pool.iter().copied().filter(|e| (!live_only || e.exited_at.is_none()) && parent_hint_win.as_deref().is_none_or(|pw| e.parent_window_id == pw)).collect();
                // 1. Globally unique IDs (`id`, `window_id`, `block_id`, `cli_session_id`).
                let id_hits: Vec<&NativeSubagent> = candidates
                    .iter()
                    .copied()
                    .filter(|e| e.id == leaf || e.window_id == leaf || e.block_id == leaf || e.cli_session_id.as_deref() == Some(leaf) || e.resume_id.as_deref() == Some(leaf))
                    .collect();
                if id_hits.len() == 1 {
                    return Ok(Some(id_hits[0].clone()));
                } else if id_hits.len() > 1 {
                    let list: Vec<String> = id_hits.iter().map(|e| format!("{} ({})", e.id, e.display_title())).collect();
                    return Err(format!("ambiguous target `{target}`; matches: {} (use exact ID)", list.join(", ")));
                }
                // 2. Name match (error on ambiguity across different parents!).
                let name_hits: Vec<&NativeSubagent> = candidates.iter().copied().filter(|e| e.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(leaf))).collect();
                if name_hits.len() == 1 {
                    return Ok(Some(name_hits[0].clone()));
                } else if name_hits.len() > 1 {
                    let list: Vec<String> = name_hits.iter().map(|e| format!("{} (parent={})", e.id, e.parent_window_id)).collect();
                    return Err(format!("ambiguous name `{target}` matches multiple children: {} (use ID or PARENT/NAME)", list.join(", ")));
                }
                // 3. Unique exact title match.
                let title_hits: Vec<&NativeSubagent> = candidates.iter().copied().filter(|e| e.title.to_ascii_lowercase() == ql).collect();
                if title_hits.len() == 1 {
                    return Ok(Some(title_hits[0].clone()));
                }
                // 4. Unique prefix match.
                let pref: Vec<&NativeSubagent> =
                    candidates.iter().copied().filter(|e| e.id.starts_with(leaf) || e.window_id.starts_with(leaf) || e.cli_session_id.as_deref().is_some_and(|s| s.starts_with(leaf))).collect();
                if pref.len() == 1 {
                    return Ok(Some(pref[0].clone()));
                }
            }
            Ok(None)
        };

        // Strict descendant confinement for child subagent callers (`C3`).
        if caller_is_child {
            let (Some(sid), Some(cwin)) = (session_id, caller_win) else {
                return Err(format!("target `{target}` refused: child subagents may only address their own descendants"));
            };
            let descendants: Vec<&NativeSubagent> =
                self.entries.iter().filter(|e| e.host_key == host_key && e.session_id == sid && self.is_strict_descendant(host_key, sid, cwin, &e.window_id)).collect();
            if let Some(hit) = find_in(&descendants)? {
                return Ok(hit);
            }
            return Err(format!("subagent `{target}` is not a descendant of this child tab (children may not act on themselves, their parent, or siblings)"));
        }

        // Top-level orchestrator: prefer own subtree first, then session scope, then exited host history.
        if let (Some(sid), Some(cwin)) = (session_id, caller_win) {
            let own_tree: Vec<&NativeSubagent> =
                self.entries.iter().filter(|e| e.host_key == host_key && e.session_id == sid && self.is_strict_descendant(host_key, sid, cwin, &e.window_id)).collect();
            if let Some(hit) = find_in(&own_tree)? {
                return Ok(hit);
            }
        }
        if let Some(sid) = session_id {
            let in_sess: Vec<&NativeSubagent> = self.entries.iter().filter(|e| e.host_key == host_key && e.session_id == sid).collect();
            if let Some(hit) = find_in(&in_sess)? {
                return Ok(hit);
            }
        }
        // Fallback: exited entries from earlier Rex sessions on this host (or any session if caller has no session_id).
        let host_pool: Vec<&NativeSubagent> = self.entries.iter().filter(|e| e.host_key == host_key && (session_id.is_none() || e.exited_at.is_some())).collect();
        if let Some(hit) = find_in(&host_pool)? {
            return Ok(hit);
        }
        Err(format!("subagent `{target}` not found (run `olo agent list --all` to see active and exited child tabs)"))
    }

    /// Resolve a user/agent target by `id`, `name`, CLI `session_id`, `window_id`, `block_id`, or unique title/prefix.
    /// Live children are preferred over exited children when a name was reused.
    pub fn resolve_target(&self, host_key: &str, session_id: Option<&str>, target: &str) -> Option<NativeSubagent> {
        self.resolve_target_scoped(host_key, session_id, None, false, target).ok()
    }
}

/// One row in a flattened DFS child-tab tree for popup menus and the Activity sidebar.
#[derive(Clone, Debug)]
pub struct TreeRow {
    pub depth: usize,
    pub is_last: bool,
    /// For each ancestor level `0..depth-1`, true if that ancestor has more siblings below.
    pub guides: Vec<bool>,
    pub entry: NativeSubagent,
}

impl TreeRow {
    /// Clean ASCII/box-drawing tree prefix for CLI list/table output (`├─ `, `└─ `, `│  ├─ `).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn menu_prefix(&self) -> String {
        let mut s = String::new();
        for &more in &self.guides {
            s.push_str(if more { "│  " } else { "   " });
        }
        s.push_str(if self.is_last { "└─ " } else { "├─ " });
        s
    }
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// An id for a tab an agent made ([`SubagentRegistry::tabs`]): `tab-…`,
/// never a child's (`sa-…`), so nothing that names a child names one.
pub fn new_tab_id() -> String {
    format!("tab-{}", new_subagent_id().trim_start_matches("sa-"))
}

/// A child's handle: `sa-` and six hex digits, of chance (the kernel's,
/// where it can be read; the clock's and this process's otherwise).
pub fn new_subagent_id() -> String {
    use std::io::Read as _;
    let mut raw = [0u8; 3];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut raw)).is_err() {
        let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0) as u64;
        let mixed = (t ^ (u64::from(std::process::id()) << 32)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        raw = [(mixed >> 40) as u8, (mixed >> 48) as u8, (mixed >> 56) as u8];
    }
    format!("sa-{:02x}{:02x}{:02x}", raw[0], raw[1], raw[2])
}
