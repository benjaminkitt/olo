//! Olo's bridge for Rex's hosts: what programs in a Rex session may
//! ask of the Olo desktop the session is shown on.
//!
//! - On this computer: a folder put first on the PATH of Rex's own
//!   shells with Olo's `xdg-open` (`olo-open`), `sudo` (`olo-sudo`)
//!   and `op` (`olo-op`).
//! - On a far host: nothing of the bridge's is installed. The Olo app
//!   offers its actions to the host's Rex server, as every Rex client
//!   offers its own, and a program in a session there asks with Rex's
//!   own command: `rex do olo.open target=URL`, `rex do olo.op
//!   --args '{"args":[…]}'`, `rex do olo.screen --args '{"args":[…]}'`
//!   (`rex actions` lists them). Each is answered with what the
//!   command wrote here. The one way, and Rex's (Ben, 2026-11-23: "we
//!   should leverage rex as much as we can to do things 'the rex way'
//!   … making the olo functionality available via rex. and we don't
//!   need that PLUS another way just the one best way"). Until then
//!   shims were put in the account's home there (`xdg-open`, `op`,
//!   `olo-screen`) that looked for a port and a token nothing set, in
//!   a folder no session had on its PATH: they did nothing (an agent
//!   there: "The olo-screen and xdg-open commands the skill describes
//!   aren't installed on this machine"), and where a host still has
//!   them they are taken off as it is connected to ([`OLD_SHIMS`]).
//! - What a host may ask is its permissions' to say
//!   ([`HostBridgePolicy`], Preferences ▸ Rex), read at each request.

use std::{
    collections::HashMap,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use olo_xdg::open::Target;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{links::parse_localhost_url, settings::HostBridgePolicy};

#[cfg(test)]
pub(crate) static TEST_OPEN: std::sync::OnceLock<Box<dyn Fn(&Target) -> std::io::Result<()> + Send + Sync>> = std::sync::OnceLock::new();

// (A coding agent the skill is put for, and how the skill stands for one
// on a host: the Host page's, which Preferences draws too.)
pub use olo_rex_panels::records::{Agent, SkillFor};

/// The bridge's folder, `~/.local/state/olo/rex/bin`, where it is (a
/// shell's PATH names it before the links are written: what is in it is
/// written on an IO worker, and a pane made a moment too early finds them
/// there when it runs anything — BUG-29).
pub fn local_bin_dir() -> PathBuf {
    olo_xdg::state_dir().join("rex").join("bin")
}

/// Prepare `~/.local/state/olo/rex/bin` with symlinks to `olo-open` (`xdg-open`),
/// `olo-sudo` (`sudo`), and `olo-op` (`op`), plus the `olo` + `olo.lua` Rex bridge
/// command (for `olo agent ...`, `olo open`, etc.), so local Rex shells work
/// seamlessly with Olo's native tools and child-tab subagents!
pub fn ensure_local_bin_dir() -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = local_bin_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let pairs = [("xdg-open", "olo-open"), ("sudo", "olo-sudo"), ("op", "olo-op")];
    for (link_name, prog) in pairs {
        if let Some(target) = olo_xdg::find_program(prog) {
            let link = dir.join(link_name);
            let needs = std::fs::read_link(&link).ok().as_ref() != Some(&target);
            if needs {
                let _ = std::fs::remove_file(&link);
                let _ = symlink(&target, &link);
            }
        }
    }
    let write_if_changed = |name: &str, body: &str, exec: bool| -> std::io::Result<()> {
        let path = dir.join(name);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(body) {
            let tmp = dir.join(format!(".{name}.tmp.{}", uuid::Uuid::new_v4().simple()));
            let install = || {
                std::fs::write(&tmp, body)?;
                if exec {
                    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
                }
                std::fs::rename(&tmp, &path)
            };
            install().inspect_err(|_| {
                let _ = std::fs::remove_file(&tmp);
            })?;
        } else if exec {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        }
        Ok(())
    };
    // The shell leaves stdin alone on invalid switches. Lua must know to reject them.
    let ready = write_if_changed("olo.lua", SKILL_LUA, false).and_then(|()| write_if_changed("olo", SKILL_OLO, true)).is_ok();
    // Olo's helper beside it: `olo agent` asks this computer's agents
    // service through it (`bridge_olo.sh`), as on any host.
    if let Some(helper) = crate::activity_watch::local_helper_path() {
        let link = dir.join("olo-rex-link");
        if std::fs::read_link(&link).ok().as_ref() != Some(&helper) {
            let _ = std::fs::remove_file(&link);
            let _ = symlink(&helper, &link);
        }
    }
    // Expose `olo` on standard user PATH (`~/.local/bin/olo`) when missing or already an Olo symlink,
    // so non-interactive subshells and scripts find `olo` without needing the full skill path.
    // Only where this app's own folder is in the account's home: a link in the account's bin
    // folder never points out of it. (A test session keeps its state under /var/tmp with the
    // person's own HOME: one of them repointed `~/.local/bin/olo` at its folder on a host that
    // thirty agents were using `olo` on, and stopping it would have left the link hanging,
    // 2026-11-26.)
    // Keep a working launcher if either half of the new command failed.
    if ready && let Some(home) = std::env::var_os("HOME").map(PathBuf::from).filter(|home| dir.starts_with(home)) {
        let local_bin = home.join(".local/bin");
        let link = local_bin.join("olo");
        let target = dir.join("olo");
        let replace = match std::fs::symlink_metadata(&link) {
            Err(_) => true,
            Ok(meta) if meta.file_type().is_symlink() => std::fs::read_link(&link).ok().is_some_and(|cur| {
                let s = cur.to_string_lossy();
                s.contains("olo-rex-bridge") || s.contains("rex-commands") || s.contains("state/olo/rex/bin")
            }),
            Ok(_) => false,
        };
        if replace && std::fs::create_dir_all(&local_bin).is_ok() {
            let _ = std::fs::remove_file(&link);
            let _ = symlink(&target, &link);
        }
    }
    Some(dir)
}

/// What a session asks of the desktop: the command (`open`, `op`,
/// `screen`, `notify`) and its arguments as they were given there.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BridgeRequest {
    pub cmd: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub block_id: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub payload: Value,
    /// Which host this is, for Passwords' question about its `op`. This
    /// client fills it in, and nothing that the host sends can set it.
    #[serde(skip)]
    pub origin: olo_keychain::carrier::OpOrigin,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BridgeResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    /// Files for the host, named by the command that made them (never
    /// found in what it printed: an item's value naming a file of this
    /// computer isn't one): fetched in pieces ([`Calls::piece`]).
    #[serde(skip)]
    pub carried: Vec<Carried>,
}

/// A file of an answer's, for the host.
#[derive(Debug, Clone, Default)]
pub struct Carried {
    /// What the answer calls it (an Agent Screen's picture: its path
    /// here, which the host writes in its own place).
    pub path: String,
    /// Where on the host it goes, as the command there named it (`op
    /// read -o FILE`); none: the host's own place for it.
    pub to: Option<String>,
    /// It is what the command printed (not text: a document's bytes).
    pub stdout: bool,
    pub bytes: Vec<u8>,
}

impl BridgeResponse {
    /// (The host's `olo` prints this as it is, so it ends its own line.)
    pub fn err(msg: impl Into<String>) -> Self {
        let mut said = msg.into();
        if !said.ends_with('\n') {
            said.push('\n');
        }
        Self { ok: false, stdout: None, stderr: Some(said), data: None, carried: Vec::new() }
    }

    /// Not something this host may do (its permission is off in
    /// Preferences ▸ Rex): said, with status 69 ([`REFUSED`]), as when no
    /// Olo desktop is connected. It is what the skill tells agents, and
    /// what the host's stand-ins wait for (`bridge_shim.sh`: on 69 the
    /// host's own `xdg-open`, `op` or `olo-screen` is run instead). A
    /// refusal came back as 1 until 2026-11-27, so with a permission off
    /// a host's `xdg-open` failed where it should have been the host's
    /// own again.
    pub fn refused(msg: impl Into<String>) -> Self {
        Self { data: Some(json!({ "code": REFUSED })), ..Self::err(msg) }
    }
}

/// The status of a command the desktop couldn't be asked, here or for
/// this: no Olo desktop connected, or not something this host may do
/// (sysexits' `EX_UNAVAILABLE`).
pub const REFUSED: i32 = 69;

/// What a host's `op` is given here, so that nothing of this computer's
/// is its to name: the files its flags read are the host's, sent with
/// the request (`payload.files`, base64 by the path the host gave), and
/// written for the run in a folder of its own here; those it writes
/// (`-o`) are written there and carried back; what it reads on standard
/// input is the host's (`payload.stdin`). `op run`, which runs its
/// command where `op` runs, isn't carried: here it would run on this
/// computer. (Before 2026-11-24 a host's `op run` ran here, `-i` read
/// this computer's files and `-o` wrote them.)
pub struct OpCarry {
    pub args: Vec<String>,
    pub stdin: Option<Vec<u8>>,
    /// The host's path for each file the command writes, and where it
    /// is written here.
    pub outputs: Vec<(String, PathBuf)>,
    writes_output: bool,
    pub dir: PathBuf,
    _files: Option<OpFiles>,
}

/// Own only the directory this request created. The caller can cancel
/// the task while op waits for Passwords to answer.
struct OpFiles(PathBuf);

impl Drop for OpFiles {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `op`'s flags that read a file, and those that write one.
const OP_READS: [&str; 4] = ["i", "in-file", "template", "env-file"];
const OP_WRITES: [&str; 2] = ["o", "out-file"];
/// Switches and optional recipes never consume the next argument (apps/op's Args::parse).
const OP_STANDALONE: &[&str] = &[
    "reveal",
    "otp",
    "force",
    "f",
    "no-newline",
    "n",
    "no-masking",
    "raw",
    "help",
    "h",
    "version",
    "v",
    "debug",
    "no-color",
    "iso-timestamps",
    "cache",
    "include-archive",
    "all",
    "favorite",
    "long",
    "dry-run",
    "archive",
    "no-warning",
    "strict",
    "generate-password",
    "ssh-generate-key",
];

impl OpCarry {
    pub fn of(args: &[String], payload: &Value, dir: PathBuf) -> Result<OpCarry, String> {
        use base64::Engine as _;
        let decode = |b64: &str| base64::engine::general_purpose::STANDARD.decode(b64.as_bytes()).map_err(|e| format!("a file sent oddly: {e}"));
        let files = payload.get("files").and_then(Value::as_object);
        let mut out = Vec::with_capacity(args.len());
        let mut paths = Vec::new();
        let (mut last_input, mut last_template) = (None, None);
        let mut words = Vec::new();
        let (mut help, mut strict) = (false, false);
        let mut it = args.iter();
        while let Some(a) = it.next() {
            if a == "--" {
                out.push(Some(a.clone()));
                out.extend(it.cloned().map(Some));
                break;
            }
            let Some(flag) = a.strip_prefix("--").or_else(|| a.strip_prefix('-').filter(|f| !f.is_empty())) else {
                if words.is_empty() && a == "run" {
                    return Err("`op run` isn't carried to the Olo desktop: its command would run there. Run the command here with the values from `olo op read` or `olo op inject`.".into());
                }
                words.push(a.as_str());
                out.push(Some(a.clone()));
                continue;
            };
            let (name, attached) = flag.split_once('=').map_or((flag, None), |(k, v)| (k, Some(v)));
            if matches!(name, "config" | "encoding" | "session") {
                return Err(format!("Olo's op does not support --{name}."));
            }
            if OP_STANDALONE.contains(&name) {
                if matches!(name, "help" | "h") {
                    help = attached.is_none_or(|v| v.eq_ignore_ascii_case("true"));
                } else if name == "strict" {
                    strict = attached.is_none_or(|v| v.eq_ignore_ascii_case("true"));
                }
                out.push(Some(a.clone()));
                continue;
            }
            // A value can itself look like a file option or the end of options.
            let value = attached.or_else(|| it.next().map(String::as_str));
            if !OP_READS.contains(&name) && !OP_WRITES.contains(&name) {
                // Only the host file gets the requested mode. Leave invalid modes
                // for op to diagnose on commands that use them.
                if name == "file-mode" && value.is_some_and(|v| u32::from_str_radix(v.trim_start_matches("0o"), 8).is_ok_and(|mode| mode <= 0o777)) {
                    out.push(Some("--file-mode=0600".into()));
                } else {
                    out.push(Some(a.clone()));
                    if attached.is_none()
                        && let Some(value) = value
                    {
                        out.push(Some(value.to_owned()));
                    }
                }
                continue;
            }
            // Wait for the final spelling of each input flag before
            // asking for the host's copy. Keep the argument position.
            let index = out.len();
            match name {
                "i" | "in-file" => last_input = Some(index),
                "template" => last_template = Some(index),
                _ => {}
            }
            paths.push((index, name, value));
            out.push(None);
        }
        let skip_files = help || matches!(words.as_slice(), [] | ["help"]) || (strict && words.as_slice() == ["inject"]);
        let stdin = if skip_files { None } else { payload.get("stdin").and_then(Value::as_str).map(decode).transpose()? };
        let (mut outputs, mut folder) = (Vec::new(), None);
        for (index, name, value) in paths {
            if skip_files || (matches!(name, "i" | "in-file") && last_input != Some(index)) || (name == "template" && last_template != Some(index)) {
                continue;
            }
            let Some(value) = value else {
                return Err(format!("--{name} needs a file name"));
            };
            if value.is_empty() {
                out[index] = Some(format!("--{name}="));
                continue;
            }
            if folder.is_none() {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new().mode(0o700).create(&dir).map_err(|e| e.to_string())?;
                folder = Some(OpFiles(dir.clone()));
            }
            let here = dir.join(format!("{}-{index}", if OP_READS.contains(&name) { "in" } else { "out" }));
            if OP_READS.contains(&name) {
                let b64 = files.and_then(|f| f.get(value)).and_then(Value::as_str).ok_or_else(|| format!("the host's file {value} wasn't sent with the request"))?;
                use std::os::unix::fs::OpenOptionsExt;
                let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&here).map_err(|e| e.to_string())?;
                std::io::Write::write_all(&mut f, &decode(b64)?).map_err(|e| e.to_string())?;
            } else {
                outputs.push((value.to_owned(), here.clone()));
            }
            out[index] = Some(format!("--{name}={}", here.display()));
        }
        // Only these commands call Output::claim, and only the last -o wins.
        let writes_output = !skip_files && matches!(words.as_slice(), ["inject"] | ["read", _] | ["document", "get", _] | ["item", "template", "get", _]);
        Ok(OpCarry { args: out.into_iter().flatten().collect(), stdin, outputs, writes_output, dir, _files: folder })
    }
}

/// How long the app takes to answer one action: the Rex server waits
/// thirty seconds at most for a client's answer (and its command line
/// ten, unless told `--timeout`). What takes longer (a question
/// Passwords asks the person, a screen being started) is answered
/// `pending` with a name to wait by (`rex do olo.wait id=…`).
pub const ANSWER_WITHIN: Duration = Duration::from_secs(8);
/// A picture goes to the host in pieces of so many bytes (a request
/// and its answer through a Rex server are a megabyte at most; this is
/// under that once written as text, and most pictures of a screen are
/// one piece).
pub const PIECE: usize = 600 * 1024;
/// The largest file sent to a host for one answer, and how long what
/// was not fetched or asked after is kept.
const FILE_MOST: u64 = 32 << 20;
const KEPT_FOR: Duration = Duration::from_secs(300);

/// What sessions have asked that isn't over: commands still
/// running here, and the pictures their answers named, until the host
/// has fetched them.
pub struct Calls {
    /// [`ANSWER_WITHIN`] (shorter in a test).
    within: Duration,
    running: Arc<std::sync::Mutex<HashMap<String, (Instant, tokio::task::JoinHandle<BridgeResponse>)>>>,
    files: std::sync::Mutex<HashMap<String, (Instant, Arc<Vec<u8>>)>>,
}

impl Default for Calls {
    fn default() -> Self {
        Calls::answering_within(ANSWER_WITHIN)
    }
}

impl Calls {
    pub fn answering_within(within: Duration) -> Self {
        Calls { within, running: Default::default(), files: Default::default() }
    }

    /// `work`'s answer as the asker is given it, if it comes within
    /// [`ANSWER_WITHIN`]; else a name to wait for it by ([`Self::wait`]).
    pub async fn answer(&self, work: impl std::future::Future<Output = BridgeResponse> + Send + 'static) -> Value {
        self.settle(uuid::Uuid::new_v4().simple().to_string(), tokio::spawn(work)).await
    }

    /// The same for a command asked before and not answered in time.
    pub async fn wait(&self, id: &str) -> Value {
        let running = self.running.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
        match running {
            Some((_, work)) => self.settle(id.to_owned(), work).await,
            None => json!(BridgeResponse::err("Olo Bridge: that command is no longer waited for")),
        }
    }

    async fn settle(&self, id: String, mut work: tokio::task::JoinHandle<BridgeResponse>) -> Value {
        match tokio::time::timeout(self.within, &mut work).await {
            Ok(Ok(response)) => self.with_files(response),
            Ok(Err(e)) => json!(BridgeResponse::err(format!("Olo Bridge: the command failed here: {e}"))),
            Err(_) => {
                // Cancel abandoned pending calls (e.g. a caller killed by its harness tool timeout)
                // after 3 * ANSWER_WITHIN (24s in prod) with no follow-up `olo.wait`!
                let orphan_ttl = (self.within * 3).max(Duration::from_secs(2));
                {
                    let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
                    running.retain(|_, (since, work)| {
                        let keep = since.elapsed() < orphan_ttl;
                        if !keep {
                            work.abort();
                        }
                        keep
                    });
                    running.insert(id.clone(), (Instant::now(), work));
                }
                // Schedule a single zero-polling timer to reap `id` if nobody calls `olo.wait` within `orphan_ttl`.
                let running_arc = self.running.clone();
                let id_check = id.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(orphan_ttl + Duration::from_millis(250)).await;
                    let mut running = running_arc.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some((since, _)) = running.get(&id_check)
                        && since.elapsed() >= orphan_ttl
                        && let Some((_, handle)) = running.remove(&id_check)
                    {
                        handle.abort();
                    }
                });
                json!({ "pending": id })
            }
        }
    }

    /// The answer with the files it carries made fetchable (a file of
    /// this computer is no use to a program on the host): each listed
    /// under `files` with a name to fetch it by ([`Self::piece`]: `rex do
    /// olo.file id=…`, whose answer holds it in base64), and where on the
    /// host it goes (`to`) or that it is what the command printed
    /// (`stdout`).
    fn with_files(&self, mut response: BridgeResponse) -> Value {
        let mut files = Vec::new();
        let carried = std::mem::take(&mut response.carried);
        if !carried.is_empty() {
            let mut kept = self.files.lock().unwrap_or_else(|e| e.into_inner());
            kept.retain(|_, (since, _)| since.elapsed() < KEPT_FOR);
            for c in carried {
                let id = uuid::Uuid::new_v4().simple().to_string();
                let mut listed = json!({ "path": c.path, "id": id, "size": c.bytes.len() });
                if let Some(to) = c.to {
                    listed["to"] = json!(to);
                }
                if c.stdout {
                    listed["stdout"] = json!(true);
                }
                files.push(listed);
                kept.insert(id, (Instant::now(), Arc::new(c.bytes)));
            }
        }
        let mut answer = json!(response);
        if !files.is_empty() {
            answer["files"] = Value::Array(files);
        }
        answer
    }

    /// A piece of a file an answer named, from `offset`: its bytes in
    /// base64, how many they are, and whether they are the last.
    pub fn piece(&self, id: &str, offset: usize) -> Value {
        use base64::Engine as _;
        let mut kept = self.files.lock().unwrap_or_else(|e| e.into_inner());
        let Some((_, bytes)) = kept.get(id).cloned() else {
            return json!(BridgeResponse::err("Olo Bridge: that file is no longer kept"));
        };
        let from = offset.min(bytes.len());
        let to = (from + PIECE).min(bytes.len());
        let done = to == bytes.len();
        if done {
            kept.remove(id);
        }
        json!({ "ok": true, "base64": base64::engine::general_purpose::STANDARD.encode(&bytes[from..to]), "count": to - from, "done": done })
    }
}

/// A picture file of this computer's, to carry (none past the most).
fn picture(path: &str) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(path).ok()?;
    (meta.is_file() && meta.len() <= FILE_MOST).then(|| std::fs::read(path).ok()).flatten()
}

/// A host's `op` run here as [`OpCarry`] has it: what it wrote to its
/// `-o` files and, where it isn't text, what it printed, carried back.
async fn run_op(op: &Path, carry: &OpCarry, host_label: &str, origin: &olo_keychain::carrier::OpOrigin) -> BridgeResponse {
    use olo_keychain::carrier::{HOST_LABEL, HOST_ORIGIN};
    use tokio::io::AsyncWriteExt;
    let mut command = tokio::process::Command::new(op);
    // (Always set, so that neither comes from this client's environment.)
    command.env(HOST_LABEL, host_label).env(HOST_ORIGIN, json!(origin).to_string());
    // (`OLO_REX_OP_DIR`: the only folder it may read or write a file in.)
    command.args(&carry.args).env("OLO_REX_OP_DIR", &carry.dir).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    // (Its folder, so no path it is given means one of this computer's.)
    if carry.dir.is_dir() {
        command.current_dir(&carry.dir);
    }
    command.kill_on_drop(true).stdin(if carry.stdin.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() });
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => return BridgeResponse::err(format!("failed to invoke olo-op: {e}")),
    };
    let pipe = child.stdin.take();
    let send = async move {
        if let (Some(input), Some(mut pipe)) = (&carry.stdin, pipe) {
            let _ = pipe.write_all(input).await;
        }
    };
    let (output, ()) = tokio::join!(child.wait_with_output(), send);
    let o = match output {
        Ok(o) => o,
        Err(e) => return BridgeResponse::err(format!("failed to invoke olo-op: {e}")),
    };
    let mut carried = Vec::new();
    let mut stdout = match String::from_utf8(o.stdout) {
        Ok(text) => Some(text),
        Err(e) => {
            carried.push(Carried { path: "stdout".into(), to: None, stdout: true, bytes: e.into_bytes() });
            None
        }
    };
    if o.status.success()
        && carry.writes_output
        && let Some((to, here)) = carry.outputs.last()
    {
        let bytes = match std::fs::read(here) {
            Ok(bytes) => bytes,
            Err(e) => return BridgeResponse::err(format!("{}{to}: {e}\n", String::from_utf8_lossy(&o.stderr))),
        };
        // read and inject print the path they wrote. Never search arbitrary output for paths.
        if stdout.as_deref().and_then(|s| s.strip_suffix('\n')) == Some(here.to_string_lossy().as_ref()) {
            stdout = Some(format!("{to}\n"));
        }
        carried.push(Carried { path: to.clone(), to: Some(to.clone()), stdout: false, bytes });
    }
    BridgeResponse { ok: o.status.success(), stdout, stderr: Some(String::from_utf8_lossy(&o.stderr).into_owned()), data: Some(json!({ "code": o.status.code() })), carried }
}

/// The picture files a command's output names: every `"…/x.png"` in
/// it that is a whole path (Agent Screens answer in JSON, a picture's
/// path under `picture`; a path alone on a line is one too).
fn pictures_named(out: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut note = |path: &str| {
        if path.starts_with('/') && path.ends_with(".png") && !found.iter().any(|f| f == path) {
            found.push(path.to_owned());
        }
    };
    fn walk(v: &Value, note: &mut dyn FnMut(&str)) {
        match v {
            Value::String(s) => note(s),
            Value::Array(a) => a.iter().for_each(|v| walk(v, note)),
            Value::Object(o) => o.values().for_each(|v| walk(v, note)),
            _ => {}
        }
    }
    match serde_json::from_str::<Value>(out) {
        Ok(v) => walk(&v, &mut note),
        Err(_) => out.lines().for_each(|line| note(line.trim())),
    }
    found
}

/// A program of Olo's the bridge runs for a host (`olo-op`,
/// `olo-screen`). (`OLO_REX_BRIDGE_BIN`: looked for in that folder
/// first, for the rig's stand-ins.)
fn program(name: &str) -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("OLO_REX_BRIDGE_BIN") {
        let candidate = PathBuf::from(dir).join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    olo_xdg::find_program(name).filter(|p| {
        let s = p.to_string_lossy();
        // Never recursively invoke our own Rex bridge shims!
        !s.contains("rex-commands/") && !s.contains("state/olo/rex/bin/")
    })
}

/// Callback used by the bridge to request an ephemeral `-L` port forward on a remote
/// Rex host before opening a remote `localhost:<port>` URL locally.
pub type LocalhostForwardFn = Arc<dyn Fn(String, u16) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<u16, String>> + Send>> + Send + Sync>;

/// What a session asked, done here as its host's permissions allow.
pub async fn handle_bridge_request(
    host_label: &str,
    policy: &HostBridgePolicy,
    req: BridgeRequest,
    forward_localhost: &LocalhostForwardFn,
    notify: &(dyn Fn(&BridgeRequest) + Sync),
) -> BridgeResponse {
    match req.cmd.as_str() {
        "open" => {
            if !policy.allow_open_url {
                return may_not(host_label, "open links or files on the Olo desktop", "Open links on this computer");
            }
            let [target] = req.args.as_slice() else { return BridgeResponse::err("expected one URL or file path") };
            if target.contains('\0') || target.trim().is_empty() {
                return BridgeResponse::err("expected a URL or an absolute file path");
            }
            // The host sends its files as absolute paths. A relative name
            // here would open a file in the desktop client's working folder.
            let opened = if crate::links::is_file_url(target) || target.starts_with('/') {
                let path = match resolve_desktop_path(target) {
                    Ok(path) => path,
                    Err(e) => return BridgeResponse::err(e),
                };
                open_target(Target::Path(path), target.clone()).await
            } else {
                let valid = target.trim() == target
                    && !target.chars().any(char::is_control)
                    && url::Url::parse(target).is_ok_and(|parsed| match parsed.scheme() {
                        "http" | "https" | "mailto" => olo_kit::links::Policy::WebAndMail.allows(target),
                        "file" | "rex" => false,
                        _ => target.contains("://"),
                    });
                if !valid {
                    return BridgeResponse::err("expected a URL or an absolute file path");
                }
                open_remote_pane_url_with_autoforward(target, policy.allow_localhost_autoforward, Some(forward_localhost)).await
            };
            match opened {
                Ok(opened) => BridgeResponse { ok: true, stdout: Some(format!("Opened {opened}\n")), stderr: None, data: Some(json!({ "opened": opened })), carried: Vec::new() },
                Err(e) => BridgeResponse::err(e),
            }
        }
        "op" => {
            if !policy.allow_passwords_op {
                return may_not(host_label, "get items from Passwords on the Olo desktop", "Get items from Passwords");
            }
            // Olo's `olo-op` answers it here, asking Passwords (which asks
            // the person, naming the host), with nothing of this
            // computer's for the host to name: `OpCarry`.
            let Some(op_bin) = program("olo-op") else {
                return BridgeResponse::err("olo-op is not installed on this Olo desktop");
            };
            let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
            let dir = runtime.join(format!("olo-rex-op-{}", uuid::Uuid::new_v4().simple()));
            match OpCarry::of(&req.args, &req.payload, dir) {
                Ok(carry) => run_op(&op_bin, &carry, host_label, &req.origin).await,
                Err(e) => BridgeResponse::err(format!("Olo Bridge: {e}")),
            }
        }
        "screen" => {
            if !policy.allow_agent_screens {
                return may_not(host_label, "use Agent Screens on the Olo desktop", "Use Agent Screens and start programs on them without asking");
            }
            let Some(screen_bin) = program("olo-screen") else {
                return BridgeResponse::err("olo-screen is not installed on this Olo desktop");
            };
            // A `http://localhost:PORT` of the host's, where the screen
            // opens it (`run`'s program's address, `start`'s), reached
            // through a forward; never in what is typed or set into a page,
            // or a name looked for: an agent's page address typed into a
            // field became the forward's (an agent's report, 2026-11-24).
            let opens = screen_opens_addresses(&req.args);
            // (`look NAME PATH` from a host: PATH is the host's, where the
            // picture is to go. The desktop makes it where it makes its
            // own, and the host's `olo` saves it at PATH: given to the
            // desktop, it failed for want of the host's folder there, an
            // agent's report, 2026-11-24.)
            let (args, look_to) = screen_look_to(&req.args);
            let mut rewritten_args = Vec::with_capacity(args.len());
            for a in &args {
                if opens
                    && policy.allow_localhost_autoforward
                    && let Some((h, p, tmpl)) = parse_localhost_url(a)
                    && let Ok(local_port) = forward_localhost(h, p).await
                {
                    rewritten_args.push(url_at_forwarded_port(&tmpl, local_port));
                } else {
                    rewritten_args.push(a.clone());
                }
            }
            let out = bridge_screen_command(&screen_bin, &rewritten_args).output().await;
            match out {
                Ok(o) => {
                    let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
                    // (Its pictures, named in what it printed: Agent
                    // Screens' own, and the only files carried so.)
                    let carried = pictures_named(&stdout).into_iter().filter_map(|path| picture(&path).map(|bytes| Carried { path, to: look_to.clone(), stdout: false, bytes })).collect();
                    BridgeResponse {
                        ok: o.status.success(),
                        stdout: Some(stdout),
                        stderr: Some(String::from_utf8_lossy(&o.stderr).into_owned()),
                        data: Some(json!({ "code": o.status.code() })),
                        carried,
                    }
                }
                Err(e) => BridgeResponse::err(format!("failed to invoke olo-screen: {e}")),
            }
        }
        "get" => handle_get_local_file(host_label, policy, &req.args).await,
        "ls" => handle_ls_local_dir(host_label, policy, &req.args).await,
        "notify" => {
            notify(&req);
            BridgeResponse { ok: true, stdout: None, stderr: None, data: None, carried: Vec::new() }
        }
        other => BridgeResponse::err(format!("unknown Olo Bridge command '{other}'")),
    }
}

/// Build the desktop `olo-screen` command for a bridged host request, clearing
/// any inherited Rex pane environment variables so bridged calls never
/// misattribute a remote agent's desktop screen to whichever local Rex pane
/// happened to launch the desktop Rex process (Neon #9).
fn bridge_screen_command(screen_bin: &std::path::Path, args: &[String]) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(screen_bin);
    cmd.args(args).env_remove("REX_BLOCK").env_remove("REX_SESSION").env_remove("REX_SOCKET").env_remove("REX_SERVER_SOCKET").stdin(std::process::Stdio::null());
    cmd
}

fn bridge_rex_path(raw: &str) -> Result<olo_kit_base::tracker::RexPath, String> {
    let invalid = || "invalid rex:// URI".to_owned();
    // Tracker accepts links as typed. A request must identify an exact
    // file, so reject bytes that would decode to a replacement character.
    let decoded = crate::links::percent_decode_bytes_strict(raw).ok_or_else(invalid)?;
    if raw.trim() != raw || raw.chars().any(char::is_control) || decoded.contains(&0) || std::str::from_utf8(&decoded).is_err() {
        return Err(invalid());
    }
    let path = olo_kit_base::tracker::RexPath::parse(raw).filter(|path| !path.host.trim().is_empty()).ok_or_else(invalid)?;
    if path.is_local() && (path.path == "~" || path.path.starts_with("~/")) && olo_xdg::home_dir().is_none() {
        return Err("the desktop home folder is unavailable".into());
    }
    Ok(path)
}

/// Resolve an exact desktop filename or a local file or Rex URI.
pub fn resolve_desktop_path(raw: &str) -> Result<PathBuf, String> {
    if raw.contains('\0') || raw.trim().is_empty() {
        return Err("expected a desktop file path".into());
    }
    if raw.starts_with(olo_kit_base::tracker::REX_SCHEME) {
        let rp = bridge_rex_path(raw)?;
        return rp.local_path().ok_or_else(|| format!("Use a rex://local/ path to read desktop files. This path is on {}.", rp.host));
    }
    if crate::links::is_file_url(raw) {
        let (_, path) = crate::links::parse_file_url(raw).filter(|(host, _)| crate::links::is_local_hostname(host)).ok_or("expected a local file URI")?;
        return Ok(PathBuf::from(path));
    }
    if raw == "~" || raw.starts_with("~/") {
        let home = olo_xdg::home_dir().ok_or("the desktop home folder is unavailable")?;
        return Ok(home.join(raw[1..].trim_start_matches('/')));
    }
    if raw.starts_with('/') {
        return Ok(PathBuf::from(raw));
    }
    Err(format!("expected a `rex://local/…` URI or absolute path on the desktop, got `{raw}`"))
}

/// The answer to a host that asks for what it may not do. It says where
/// the person can allow that, and names the permission as Preferences does.
fn may_not(host_label: &str, what: &str, permission: &str) -> BridgeResponse {
    BridgeResponse::refused(format!("Olo Bridge: host '{host_label}' may not {what} (Preferences ▸ Olo Rex Client: {permission})"))
}

/// The answer to a host that may not read files here. Leave to send them
/// (`olo send`, `olo sync`) isn't leave to read: until 2027.01.01 it was,
/// and nothing in Preferences said so.
fn may_not_read(host_label: &str) -> BridgeResponse {
    may_not(host_label, "read files on the Olo desktop", "Read any file on this computer")
}

async fn handle_get_local_file(host_label: &str, policy: &HostBridgePolicy, args: &[String]) -> BridgeResponse {
    if !policy.allow_read_files {
        return may_not_read(host_label);
    }
    let mut as_json = false;
    let mut dest: Option<String> = None;
    let mut positionals: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => as_json = true,
            "-o" | "--out" | "--output" => {
                if let Some(v) = args.get(i + 1) {
                    dest = Some(v.clone());
                    i += 1;
                }
            }
            a if a.starts_with("--out=") => dest = Some(a["--out=".len()..].to_owned()),
            a if a.starts_with("--output=") => dest = Some(a["--output=".len()..].to_owned()),
            a if a.starts_with('-') => {}
            a => positionals.push(a),
        }
        i += 1;
    }
    let Some(raw_target) = positionals.first().copied() else {
        return BridgeResponse::err("usage: olo get rex://local/PATH [DEST] [--json]");
    };
    if dest.is_none()
        && let Some(d) = positionals.get(1)
    {
        dest = Some((*d).to_owned());
    }
    let path = match resolve_desktop_path(raw_target) {
        Ok(p) => p,
        Err(e) => return BridgeResponse::err(format!("olo get: {e}")),
    };
    let meta = match tokio::fs::metadata(&path).await {
        Ok(m) => m,
        Err(e) => return BridgeResponse::err(format!("olo get: {}: {e}", path.display())),
    };
    if meta.is_dir() {
        let mut resp = list_desktop_dir(&path, false, as_json).await;
        if resp.ok
            && !as_json
            && let Some(local) = olo_kit_base::tracker::RexPath::local(&path)
        {
            let uri = local.to_uri();
            let note = format!("\n(Directory on desktop: run `olo get {uri}/<name>` to fetch a file, or `olo ls {uri}` to list.)\n");
            resp.stdout.get_or_insert_default().push_str(&note);
        }
        return resp;
    }
    if !meta.is_file() {
        return BridgeResponse::err(format!("olo get: {} is not a regular file", path.display()));
    }
    if meta.len() > FILE_MOST {
        return BridgeResponse::err(format!(
            "olo get: {} is {} bytes, over the {} MiB limit. Ask the person to put it in Downloads ▸ Rex ▸ {host_label} ▸ NAME on the desktop, then run `olo sync NAME --to-host`.",
            path.display(),
            meta.len(),
            FILE_MOST >> 20
        ));
    }
    let Some(abs) = path.to_str() else {
        return BridgeResponse::err("olo get: the desktop path isn't valid UTF-8");
    };
    let bytes = match tokio::fs::read(&path).await {
        Ok(b) => b,
        Err(e) => return BridgeResponse::err(format!("olo get: couldn't read {}: {e}", path.display())),
    };
    let abs = abs.to_owned();
    let size = bytes.len();
    let stdout = if as_json { format!("{}\n", json!({ "ok": true, "kind": "file", "path": abs, "size": size })) } else { format!("{abs}\n") };
    BridgeResponse { ok: true, stdout: Some(stdout), stderr: None, data: Some(json!({ "kind": "file", "size": size })), carried: vec![Carried { path: abs, to: dest, stdout: false, bytes }] }
}

async fn handle_ls_local_dir(host_label: &str, policy: &HostBridgePolicy, args: &[String]) -> BridgeResponse {
    if !policy.allow_read_files {
        return may_not_read(host_label);
    }
    let mut as_json = false;
    let mut show_all = false;
    let mut raw_target: Option<&str> = None;
    for a in args {
        match a.as_str() {
            "--json" => as_json = true,
            "-a" | "--all" => show_all = true,
            s if s.starts_with('-') => {}
            s if raw_target.is_none() => raw_target = Some(s),
            _ => {}
        }
    }
    let path = match resolve_desktop_path(raw_target.unwrap_or("~")) {
        Ok(p) => p,
        Err(e) => return BridgeResponse::err(format!("olo ls: {e}")),
    };
    list_desktop_dir(&path, show_all, as_json).await
}

async fn list_desktop_dir(path: &Path, show_all: bool, as_json: bool) -> BridgeResponse {
    let Some(directory) = olo_kit_base::tracker::RexPath::local(path) else {
        return BridgeResponse::err("olo ls: this desktop folder cannot be named by a rex://local URI");
    };
    let mut rd = match tokio::fs::read_dir(path).await {
        Ok(r) => r,
        Err(e) => return BridgeResponse::err(format!("olo ls: {}: {e}", path.display())),
    };
    let mut rows: Vec<(bool, String, u64, String)> = Vec::new();
    let mut omitted_names = 0;
    while rows.len() + omitted_names < 500 {
        let ent = match rd.next_entry().await {
            Ok(Some(ent)) => ent,
            Ok(None) => break,
            Err(e) => return BridgeResponse::err(format!("olo ls: {}: {e}", path.display())),
        };
        if !show_all && ent.file_name().as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let full = ent.path();
        let Some(local) = olo_kit_base::tracker::RexPath::local(&full) else {
            omitted_names += 1;
            continue;
        };
        let meta = tokio::fs::metadata(&full).await.ok();
        let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
        let size = if is_dir { 0 } else { meta.as_ref().map_or(0, |m| m.len()) };
        rows.push((is_dir, local.file_name().to_owned(), size, local.to_uri()));
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase())));
    if as_json {
        let items: Vec<Value> = rows.iter().map(|(is_dir, name, size, uri)| json!({ "name": name, "kind": if *is_dir { "dir" } else { "file" }, "size": size, "uri": uri })).collect();
        let out = format!("{}\n", json!({ "ok": true, "kind": "dir", "uri": directory.to_uri(), "entries": items, "omitted_names": omitted_names }));
        return BridgeResponse { ok: true, stdout: Some(out), stderr: None, data: Some(json!({ "kind": "dir", "count": rows.len() })), carried: Vec::new() };
    }
    let mut out = String::new();
    for (is_dir, _name, size, uri) in &rows {
        if *is_dir {
            out.push_str(&format!("d  {:>10}  {uri}/\n", "-"));
        } else {
            out.push_str(&format!("-  {:>10}  {uri}\n", size));
        }
    }
    let stderr = match omitted_names {
        0 => None,
        1 => Some("Skipped one name that cannot be written as a UTF-8 rex://local URI.\n".into()),
        n => Some(format!("Skipped {n} names that cannot be written as UTF-8 rex://local URIs.\n")),
    };
    BridgeResponse { ok: true, stdout: Some(out), stderr, data: Some(json!({ "kind": "dir", "count": rows.len() })), carried: Vec::new() }
}

/// An `olo-screen look NAME [PATH]` from a host: its arguments without
/// PATH, and PATH, the host's, where the host's `olo` is to save the
/// picture. Any other command, as given. (`look`'s options that take a
/// value: `--window` and `--crop`.)
pub fn screen_look_to(args: &[String]) -> (Vec<String>, Option<String>) {
    let Some(at) = args.iter().position(|a| !a.starts_with('-')) else { return (args.to_vec(), None) };
    if args[at] != "look" {
        return (args.to_vec(), None);
    }
    let mut positionals = Vec::new();
    let mut i = at + 1;
    while i < args.len() {
        match args[i].as_str() {
            "--window" | "--crop" => i += 1,
            a if a.starts_with('-') => {}
            _ => positionals.push(i),
        }
        i += 1;
    }
    match positionals.get(1) {
        Some(&out) => {
            let mut kept = args.to_vec();
            let to = kept.remove(out);
            (kept, Some(to))
        }
        None => (args.to_vec(), None),
    }
}

/// Whether an `olo-screen` command opens what it is given (`run NAME
/// PROGRAM ARGS…`, `start NAME [PROGRAM ARGS…]`): only then is a host's
/// localhost address among its arguments made a forward's. Its command is
/// its first argument that isn't an option.
pub fn screen_opens_addresses(args: &[String]) -> bool {
    matches!(args.iter().find(|a| !a.starts_with('-')).map(String::as_str), Some("run" | "start"))
}

fn url_at_forwarded_port(template: &str, port: u16) -> String {
    template.replacen("{PORT}", &port.to_string(), 1)
}

/// Open a URL or file via Olo's native `olo_xdg::open` (triggering Olo Chrome's
/// window picker for web URLs), automatically creating a `-L` forward when a remote
/// `localhost:<port>` URL is given and `autoforward` is allowed.
pub async fn open_url_with_autoforward(raw: &str, autoforward: bool, forward_localhost: Option<&LocalhostForwardFn>) -> Result<String, String> {
    open_with_autoforward(raw, autoforward, forward_localhost, Target::parse).await
}

/// Open a remote pane's validated web or mail URL as a URL.
pub(crate) async fn open_remote_pane_url_with_autoforward(raw: &str, autoforward: bool, forward_localhost: Option<&LocalhostForwardFn>) -> Result<String, String> {
    open_with_autoforward(raw, autoforward, forward_localhost, |url| Target::Url(url.to_owned())).await
}

async fn open_with_autoforward(raw: &str, autoforward: bool, forward_localhost: Option<&LocalhostForwardFn>, target: fn(&str) -> Target) -> Result<String, String> {
    let final_target = if autoforward
        && let Some(fwd) = forward_localhost
        && let Some((host, port, tmpl)) = parse_localhost_url(raw)
    {
        let local_port = fwd(host, port).await?;
        url_at_forwarded_port(&tmpl, local_port)
    } else {
        raw.to_owned()
    };

    open_target(target(&final_target), final_target).await
}

async fn open_target(parsed: Target, final_target: String) -> Result<String, String> {
    #[cfg(test)]
    if let Some(open) = TEST_OPEN.get() {
        open(&parsed).map_err(|e| e.to_string())?;
        return Ok(final_target);
    }
    let target_clone = final_target.clone();
    tokio::task::spawn_blocking(move || olo_xdg::open::open(&parsed)).await.map_err(|e| format!("open task failed: {e}"))?.map_err(|e| format!("failed to open {target_clone}: {e}"))?;
    Ok(final_target)
}

/// Query Olo Passwords for an `op://` secret reference on a worker thread.
pub fn fetch_op_reference(reference: &str, purpose: &str) -> Result<String, String> {
    let req = olo_keychain::Request::Reference { reference: reference.to_owned(), purpose: purpose.to_owned(), app: crate::app_ssh::identity() };
    match olo_keychain::call(&req) {
        Ok(olo_keychain::Response::Secrets { ref values }) => values.first().cloned().ok_or_else(|| "No matching secret returned from Olo Passwords".to_owned()),
        Ok(olo_keychain::Response::Locked) => Err("Olo Passwords is locked".to_owned()),
        Ok(olo_keychain::Response::Declined) => Err("Request declined in Olo Passwords".to_owned()),
        Ok(olo_keychain::Response::Error { ref message }) => Err(message.clone()),
        Ok(_) => Err("Unexpected response from Olo Passwords".to_owned()),
        Err(e) => Err(format!("Could not reach Olo Passwords: {e}")),
    }
}

/// Asks a host whether the skill for agents is on it (what
/// [`generate_remote_skill_install_script`] puts there), and whether
/// the shims of before are ([`OLD_SHIMS`]): a word for each that is.
pub const PRESENT: &str = r#"sh -c 'if [ -d "$HOME/.local/share/olo-rex-bridge" ]; then echo shims; fi; if [ -f "$HOME/.claude/skills/olo-rex-bridge/SKILL.md" ]; then echo skill; echo "skill-of $(cat "$HOME/.claude/skills/olo-rex-bridge/.olo-skill" 2> /dev/null)"; fi; if [ -f "$HOME/.local/share/olo/rex-commands/.olo-commands" ]; then echo commands; echo "commands-of $(cat "$HOME/.local/share/olo/rex-commands/.olo-commands" 2> /dev/null)"; fi'"#;

/// Which skill this Olo carries, by its words and its command's: what
/// the install leaves beside it on the host (`.olo-skill`), so that a
/// host with another Olo's skill is seen to have it and given this
/// one (an agent goes by what the skill there says, and one from
/// before said to do by hand what the command now does).
pub fn skill_stamp() -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in SKILL.bytes().chain(SKILL_OLO.bytes()).chain(SKILL_LUA.bytes()) {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

/// Whether what a host answered [`PRESENT`] says its skill is this
/// Olo's ([`skill_stamp`]).
pub fn skill_is_current(output: &str) -> bool {
    output.lines().any(|l| l.trim().strip_prefix("skill-of ").is_some_and(|stamp| stamp.trim() == skill_stamp()))
}

/// Asks a host how the skill stands for each coding agent there (Ben,
/// 2026-12-01, of a Host window that said "Up to date" of Claude Code's
/// alone: "shouldn't there also be codex on there and agy too … this
/// needs to make sure they're up to date and if they're not then have
/// an Update button"). Claude Code reads the skill where
/// [`generate_remote_skill_install_script`] puts it; Codex and
/// Antigravity read its copy in `~/.agents/skills`, which the host's
/// helper keeps the same (`olo-rex-link context`), with the note each
/// agent has in its own standing instructions. A line for each agent
/// whose folder is there (`has NAME`), how the copy stands (`shared
/// same|differs|missing|theirs`), what the helper says of each note
/// (`context NAME: STATE (PATH)`, or `context none` where no helper
/// with that command is there), and `context off` where the host's
/// person turned the notes off. Run as `sh -c`.
pub const AGENTS_THERE: &str = r#"echo agents
for a in claude codex; do if [ -d "$HOME/.$a" ]; then echo "has $a"; fi; done
if [ -d "$HOME/.gemini" ]; then echo "has agy"; fi
d="$HOME/.agents/skills/olo-rex-bridge"
source_dir="$HOME/.claude/skills/olo-rex-bridge"
# Match rex-link's context::change_shared. A link to Claude's own
# directory already exposes its copy and needs no separate install.
managed_copy() {
  if [ ! "$d" -ef "$source_dir" ]; then
    for dir in "$HOME/.agents" "$HOME/.agents/skills" "$d"; do
      [ ! -L "$dir" ] && { [ ! -e "$dir" ] || [ -d "$dir" ]; } || return 1
    done
  fi
  for file in "$d/.olo-skill" "$d/SKILL.md"; do
    [ ! -L "$file" ] || return 1
    [ -e "$file" ] || continue
    [ -f "$file" ] && [ "$(stat -c %h -- "$file" 2>/dev/null)" = 1 ] || return 1
  done
}
if ! managed_copy; then echo "shared theirs"
elif [ ! -f "$d/SKILL.md" ]; then echo "shared missing"
elif [ ! -f "$d/.olo-skill" ]; then echo "shared theirs"
elif cmp -s "$d/SKILL.md" "$source_dir/SKILL.md"; then echo "shared same"
else echo "shared differs"; fi
if [ -e "$HOME/.config/olo/agent-context.off" ]; then echo "context off"; fi
h=$(ls -t "$HOME"/.local/share/olo/rex-link/olo-rex-link-*-"$(uname -m)" 2>/dev/null | head -n 1)
if [ -n "$h" ] && grep -q 'usage: olo-rex-link context ' "$h" 2>/dev/null; then "$h" context status </dev/null 2>/dev/null | sed 's/^/context /'; else echo "context none"; fi"#;

/// What a host answered [`AGENTS_THERE`], with whether Claude Code's
/// skill is this Olo's (`claude_current`, [`skill_is_current`]): how
/// the skill stands for each agent, in [`Agent::ALL`]'s order. None
/// where the host didn't answer it.
pub fn agents_there(output: &str, claude_current: bool) -> Option<[SkillFor; 3]> {
    let lines: Vec<&str> = output.lines().map(str::trim).collect();
    if !lines.contains(&"agents") {
        return None;
    }
    let has = |agent: Agent| lines.iter().any(|l| l.strip_prefix("has ") == Some(agent.key()));
    let shared = lines.iter().find_map(|l| l.strip_prefix("shared ")).unwrap_or("missing");
    let off = lines.contains(&"context off");
    let no_helper = lines.contains(&"context none");
    // (Its note, as the helper says it: "there" alone is this Olo's.)
    let note = |agent: Agent| lines.iter().find_map(|l| l.strip_prefix("context ")?.strip_prefix(agent.key())?.strip_prefix(": ")).map(|said| said.starts_with("there ("));
    Some(Agent::ALL.map(|agent| {
        if !has(agent) {
            return SkillFor::NotThere;
        }
        let noted = note(agent);
        match agent {
            // (Its skill is put by Olo Rex Client itself: its note alone
            // is the helper's, and one that can't be asked is not counted.)
            Agent::Claude if !claude_current => SkillFor::Behind,
            Agent::Claude if off || no_helper => SkillFor::Current,
            Agent::Claude => {
                if noted == Some(false) {
                    SkillFor::Behind
                } else {
                    SkillFor::Current
                }
            }
            _ if off => SkillFor::Off,
            _ if shared == "theirs" => SkillFor::Theirs,
            _ if no_helper => SkillFor::NeedsHelper,
            _ if shared == "same" && claude_current && noted != Some(false) => SkillFor::Current,
            _ => SkillFor::Behind,
        }
    }))
}

/// Takes off a host the shims Olo put there until 2026-11-23, which
/// did nothing (the module's head).
pub const OLD_SHIMS: &str = r#"rm -rf "$HOME/.local/share/olo-rex-bridge""#;

/// Takes the skill for agents off a host (what
/// [`generate_remote_skill_install_script`] put there; the skill that
/// Rex's own `rex skill setup` installs is Rex's, and stays).
/// (First what the agents there were told with it: the section in each
/// one's standing instructions and the skill's copy for Codex and
/// Antigravity, `olo-rex-link context remove`, by the host's helper
/// where it has the command. The skill's stamp gone, the helper puts
/// neither back.)
pub const REMOVE_SKILL: &str = r#"h=$(ls -t "$HOME"/.local/share/olo/rex-link/olo-rex-link-*-"$(uname -m)" 2>/dev/null | head -n 1); if [ -n "$h" ] && grep -q 'usage: olo-rex-link context ' "$h" 2>/dev/null; then "$h" context remove </dev/null >/dev/null 2>&1 || true; fi; rm -rf "$HOME/.claude/skills/olo-rex-bridge"; if [ -L "$HOME/.local/bin/olo" ] && [ ! -e "$HOME/.local/bin/olo" ]; then rm -f "$HOME/.local/bin/olo"; fi"#;

/// What a host answered [`PRESENT`]: whether the old shims are there,
/// and the skill.
pub fn present(output: &str) -> (bool, bool) {
    (output.lines().any(|l| l.trim() == "shims"), output.lines().any(|l| l.trim() == "skill"))
}

/// The skill for agents on a far host: what the Olo app offers through
/// Rex and how to ask for it; and its one command, `olo`, with the Lua
/// that `rex do` runs for it (which Olo desktop among the server's
/// clients, an answer that is pending waited for, a picture fetched
/// whole and written on the host: each took an agent a loop or a guess
/// by hand, "A helper on this host that saves a picture by its ID in
/// one step would make this much easier", 2026-11-23).
pub const SKILL: &str = include_str!("bridge_skill.md");
pub const SKILL_OLO: &str = include_str!("bridge_olo.sh");
pub const SKILL_LUA: &str = include_str!("bridge_olo.lua");

/// A shell script that puts [`SKILL`] on a far host with its command,
/// for Claude Code and the agents that read its skills.
pub fn generate_remote_skill_install_script() -> String {
    format!(
        r#"set -eu
SKILL_DIR="$HOME/.claude/skills/olo-rex-bridge"
mkdir -p "$SKILL_DIR"
cat <<'OLO_SKILL_EOF' > "$SKILL_DIR/.SKILL.md.tmp.$$"
{SKILL}OLO_SKILL_EOF
mv -f "$SKILL_DIR/.SKILL.md.tmp.$$" "$SKILL_DIR/SKILL.md"
cat <<'OLO_SKILL_EOF' > "$SKILL_DIR/.olo.lua.tmp.$$"
{SKILL_LUA}OLO_SKILL_EOF
[ ! -d "$SKILL_DIR/olo.lua" ]
mv -f "$SKILL_DIR/.olo.lua.tmp.$$" "$SKILL_DIR/olo.lua"
cat <<'OLO_SKILL_EOF' > "$SKILL_DIR/.olo.tmp.$$"
{SKILL_OLO}OLO_SKILL_EOF
chmod +x "$SKILL_DIR/.olo.tmp.$$"
mv -f "$SKILL_DIR/.olo.tmp.$$" "$SKILL_DIR/olo"
mkdir -p "$HOME/.local/bin"
if [ ! -e "$HOME/.local/bin/olo" ] || [ -L "$HOME/.local/bin/olo" ]; then
  ln -sf "$SKILL_DIR/olo" "$HOME/.local/bin/olo"
fi
echo '{stamp}' > "$SKILL_DIR/.olo-skill.tmp.$$" && mv -f "$SKILL_DIR/.olo-skill.tmp.$$" "$SKILL_DIR/.olo-skill"
if command -v rex >/dev/null 2>&1; then
  rex skill setup 2>/dev/null || true
fi
{CONTEXT_PUT}
echo "Installed Olo's skill for agents in $SKILL_DIR"
"#,
        stamp = skill_stamp()
    )
}

/// With the skill: what every coding agent on the host is told before
/// it begins (`olo-rex-link context install`, `crates/agent-context`:
/// a section of Olo's in each agent's own standing instructions, and
/// the skill where Codex and Antigravity look). By the host's helper,
/// where it is there and has the command; where it isn't yet (a first
/// connection, before the helper is put), the helper does it itself at
/// its next connection (`context::keep`). It fails nothing of the
/// skill's own.
const CONTEXT_PUT: &str = r#"h=$(ls -t "$HOME"/.local/share/olo/rex-link/olo-rex-link-*-"$(uname -m)" 2>/dev/null | head -n 1); if [ -z "$h" ] || ! grep -q 'usage: olo-rex-link context ' "$h" 2>/dev/null; then h=; fi
if [ -n "$h" ]; then "$h" context install </dev/null >/dev/null 2>&1 || true; fi"#;

/// The desktop commands on a host (Ben, 2026-11-23: "have the rex client
/// support installing shims for xdg-open and other desktop integration
/// commands so that apps running remotely can operate like they're on the
/// local desktop"): one script ([`SHIM`]) under each of these names in a
/// folder of the account's home, beside the `olo` command it asks through,
/// put first on PATH by the shells' startup, and only in a Rex session.
/// A link or a file opened, a notification, the clipboard both ways, a
/// secret of Passwords: on the Olo desktop the session is shown on, as the
/// host may (Preferences ▸ Rex); anywhere else, the host's own command.
pub const SHIM: &str = include_str!("bridge_shim.sh");
pub const COMMANDS: [&str; 11] = ["xdg-open", "x-www-browser", "sensible-browser", "www-browser", "notify-send", "wl-copy", "wl-paste", "xclip", "xsel", "op", "olo-screen"];
/// Where they go, under the account's home.
pub const COMMANDS_DIR: &str = ".local/share/olo/rex-commands";
/// The line each shell's startup file is given (and only that line is
/// taken off again): the folder first on PATH, and `$BROWSER` its
/// `xdg-open`, in a Rex session alone. (Rex 1.0.1 sets `REX_BLOCK` in a
/// pane and no longer `REX_SESSION`.)
const COMMANDS_LINE: &str = r#"[ -n "${REX_BLOCK:-}${REX_SESSION:-}" ] && [ -d "$HOME/.local/share/olo/rex-commands" ] && case ":$PATH:" in *":$HOME/.local/share/olo/rex-commands:"*) ;; *) PATH="$HOME/.local/share/olo/rex-commands:$PATH"; BROWSER=xdg-open; export PATH BROWSER ;; esac # Olo Rex: desktop commands"#;
/// The same for fish, in a file of its own.
const COMMANDS_FISH: &str = "if set -q REX_BLOCK; or set -q REX_SESSION; and test -d $HOME/.local/share/olo/rex-commands; and not contains $HOME/.local/share/olo/rex-commands $PATH; set -gx PATH $HOME/.local/share/olo/rex-commands $PATH; set -gx BROWSER xdg-open; end # Olo Rex: desktop commands\n";

/// Which desktop commands this Olo carries (what the install leaves
/// beside them, `.olo-commands`): a host with another Olo's is given
/// this one's as it is connected to.
pub fn commands_stamp() -> String {
    let mut hash = 0xcbf29ce484222325u64;
    // (Its names too: one added is put on every host as it connects.)
    let names = COMMANDS.join(" ");
    for byte in SHIM.bytes().chain(SKILL_OLO.bytes()).chain(SKILL_LUA.bytes()).chain(COMMANDS_LINE.bytes()).chain(COMMANDS_FISH.bytes()).chain(names.bytes()) {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

/// What a host answered [`PRESENT`]: whether the desktop commands are
/// there, and whether they are this Olo's.
pub fn commands_there(output: &str) -> (bool, bool) {
    let there = output.lines().any(|l| l.trim() == "commands");
    let current = output.lines().any(|l| l.trim().strip_prefix("commands-of ").is_some_and(|stamp| stamp.trim() == commands_stamp()));
    (there, there && current)
}

/// A shell script that puts the desktop commands on a far host: the
/// folder, its files, and the line in each shell's startup that there is
/// (`~/.profile` always, for a login shell's PATH), once.
pub fn install_commands_script() -> String {
    let links: String = COMMANDS.iter().map(|c| format!("ln -sf olo-desktop-command \"$DIR/{c}\"\n")).collect();
    format!(
        r#"set -eu
DIR="$HOME/{COMMANDS_DIR}"
mkdir -p "$DIR"
cat <<'OLO_COMMANDS_EOF' > "$DIR/.olo.lua.tmp.$$"
{SKILL_LUA}OLO_COMMANDS_EOF
[ ! -d "$DIR/olo.lua" ]
mv -f "$DIR/.olo.lua.tmp.$$" "$DIR/olo.lua"
cat <<'OLO_COMMANDS_EOF' > "$DIR/.olo-desktop-command.tmp.$$"
{SHIM}OLO_COMMANDS_EOF
chmod +x "$DIR/.olo-desktop-command.tmp.$$"
mv -f "$DIR/.olo-desktop-command.tmp.$$" "$DIR/olo-desktop-command"
cat <<'OLO_COMMANDS_EOF' > "$DIR/.olo.tmp.$$"
{SKILL_OLO}OLO_COMMANDS_EOF
chmod +x "$DIR/.olo.tmp.$$"
mv -f "$DIR/.olo.tmp.$$" "$DIR/olo"
mkdir -p "$HOME/.local/bin"
if [ ! -e "$HOME/.local/bin/olo" ] || [ -L "$HOME/.local/bin/olo" ]; then
  ln -sf "$DIR/olo" "$HOME/.local/bin/olo"
fi
{links}LINE='{line}'
for rc in "$HOME/.profile" "$HOME/.bashrc" "$HOME/.zshrc"; do
  case $rc in "$HOME/.profile") ;; *) [ -f "$rc" ] || continue ;; esac
  grep -qxF "$LINE" "$rc" 2> /dev/null || {{ sed -i '/# Olo Rex: desktop commands$/d' "$rc" 2> /dev/null || true; printf '%s\n' "$LINE" >> "$rc"; }}
done
if [ -d "$HOME/.config/fish" ]; then
  mkdir -p "$HOME/.config/fish/conf.d"
  printf '{fish}' > "$HOME/.config/fish/conf.d/olo-rex.fish"
fi
echo '{stamp}' > "$DIR/.olo-commands.tmp.$$" && mv -f "$DIR/.olo-commands.tmp.$$" "$DIR/.olo-commands"
echo "Installed Olo's desktop commands in $DIR"
"#,
        line = COMMANDS_LINE.replace('\'', "'\\''"),
        fish = COMMANDS_FISH,
        stamp = commands_stamp()
    )
}

/// Takes the desktop commands off a host: their folder, and the line of
/// theirs in each shell's startup (nothing else of those files).
pub const REMOVE_COMMANDS: &str = r#"rm -rf "$HOME/.local/share/olo/rex-commands"; if [ -L "$HOME/.local/bin/olo" ] && [ ! -e "$HOME/.local/bin/olo" ]; then rm -f "$HOME/.local/bin/olo"; fi; for rc in "$HOME/.profile" "$HOME/.bashrc" "$HOME/.zshrc"; do [ -f "$rc" ] && sed -i '/# Olo Rex: desktop commands$/d' "$rc"; done; rm -f "$HOME/.config/fish/conf.d/olo-rex.fish""#;

/// Check if a local directory path is safe to open in Olo Tracker.
pub fn open_folder_in_tracker(path: &Path) {
    let p = path.to_path_buf();
    let _ = std::thread::Builder::new().name("rex-tracker".into()).spawn(move || {
        if let Err(e) = olo_kit_base::tracker::open(&p) {
            tracing::warn!("open {} in Tracker failed: {e}", p.display());
        }
    });
}

/// Open a local path or `rex://HOST/PATH` URI in Olo Tracker, off the UI thread.
pub fn open_uri_in_tracker(uri: &str) {
    let target = uri.to_owned();
    let _ = std::thread::Builder::new().name("rex-tracker".into()).spawn(move || {
        if let Err(e) = launch_tracker(&target) {
            tracing::warn!("open {target} in Tracker failed: {e}");
        }
    });
}

fn launch_tracker(target: &str) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(open) = TEST_OPEN.get() {
        return open(&Target::Url(target.to_owned()));
    }
    olo_kit_base::tracker::open_uri(target)
}

/// A host waiting for `olo open` needs to know whether Tracker took the request.
pub(crate) async fn reveal_bridge_uri(target: String) -> BridgeResponse {
    let mut shown = match bridge_rex_path(&target) {
        Ok(path) => path,
        Err(e) => return BridgeResponse::err(e),
    };
    let uri = target;
    let target = if let Some(name) = olo_kit_base::tracker::reveal_name(&shown.host) {
        shown.host = name.to_owned();
        shown.to_uri()
    } else {
        uri.clone()
    };
    match tokio::task::spawn_blocking(move || launch_tracker(&uri)).await {
        Ok(Ok(())) => BridgeResponse { ok: true, stdout: Some(format!("Opening {target} in Tracker\n")), ..Default::default() },
        Ok(Err(e)) => BridgeResponse::err(format!("Tracker couldn’t open {target}: {e}")),
        Err(e) => BridgeResponse::err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwarding_preserves_literal_port_text_in_the_url_suffix() {
        let (_, _, template) = parse_localhost_url("http://localhost:8080?label={PORT}#part-{PORT}").unwrap();
        assert_eq!(url_at_forwarded_port(&template, 5180), "http://localhost:5180?label={PORT}#part-{PORT}");
    }

    /// A host's localhost address is made a forward's only where the
    /// screen opens it: never in text typed or set into a page.
    #[test]
    fn only_what_a_screen_opens_is_forwarded() {
        let args = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(screen_opens_addresses(&args(&["run", "qa", "olo-chrome", "http://localhost:5176/"])));
        assert!(screen_opens_addresses(&args(&["start", "qa"])));
        assert!(!screen_opens_addresses(&args(&["type", "qa", "http://localhost:5176/signin"])));
        assert!(!screen_opens_addresses(&args(&["set", "qa", "--name", "URL", "http://localhost:5176/"])));
        assert!(!screen_opens_addresses(&args(&["wait", "qa", "--text", "http://localhost:5176"])));
        assert!(!screen_opens_addresses(&args(&[])));
    }

    #[test]
    fn install_heredocs_have_trailing_newlines_and_no_terminator_collisions() {
        for (name, body) in [("SKILL", SKILL), ("SKILL_OLO", SKILL_OLO), ("SKILL_LUA", SKILL_LUA), ("SHIM", SHIM)] {
            assert!(body.ends_with('\n'), "{name} must end with a trailing newline for install heredoc");
            assert!(!body.lines().any(|l| l == "OLO_SKILL_EOF" || l == "OLO_COMMANDS_EOF"), "{name} must not contain heredoc terminator line");
        }
    }

    /// A host's `look NAME PATH`: PATH taken out of what the desktop runs,
    /// and kept for the host's `olo` to save the picture at; any other
    /// command as given.
    #[test]
    fn a_hosts_look_keeps_its_own_path() {
        let args = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(screen_look_to(&args(&["look", "qa", "/var/tmp/qa/01.png"])), (args(&["look", "qa"]), Some("/var/tmp/qa/01.png".to_owned())));
        assert_eq!(
            screen_look_to(&args(&["look", "qa", "--crop", "1,2,3,4", "shots/02.png", "--no-pointer"])),
            (args(&["look", "qa", "--crop", "1,2,3,4", "--no-pointer"]), Some("shots/02.png".to_owned()))
        );
        assert_eq!(screen_look_to(&args(&["look", "qa", "--window", "3"])), (args(&["look", "qa", "--window", "3"]), None));
        assert_eq!(screen_look_to(&args(&["tree", "qa", "x.png"])), (args(&["tree", "qa", "x.png"]), None));
    }

    #[tokio::test]
    async fn a_notice_keeps_the_callers_pane() {
        let (sent, mut delivered) = tokio::sync::mpsc::unbounded_channel();
        let notify = move |req: &BridgeRequest| {
            sent.send((req.session_id.clone(), req.block_id.clone(), req.payload.clone())).unwrap();
        };
        let forward: LocalhostForwardFn = Arc::new(|_, _| Box::pin(async { unreachable!() }));
        let payload = json!({"title":"Ready","body":"Output is available."});
        let req = BridgeRequest { cmd: "notify".into(), session_id: Some("work".into()), block_id: Some("two".into()), payload: payload.clone(), ..Default::default() };
        assert!(handle_bridge_request("Fixture", &HostBridgePolicy::remote_default(), req, &forward, &notify).await.ok);
        assert_eq!(delivered.try_recv().unwrap(), (Some("work".into()), Some("two".into()), payload));
    }

    /// What isn't granted is refused, and nothing is run. The answer names
    /// the permission and ends its line. It has the status the skill
    /// promises and the host's stand-ins wait for (69: then the host's own
    /// program is run), not a plain failure's.
    #[tokio::test]
    async fn what_a_host_isnt_granted_is_refused() {
        let forward: LocalhostForwardFn = Arc::new(|_, _| Box::pin(async { unreachable!() }));
        let refused = |answer: &BridgeResponse, permission: &str| {
            let said = answer.stderr.as_deref().unwrap_or_default();
            let names = said.contains("'build'") && said.ends_with(&format!("(Preferences ▸ Olo Rex Client: {permission})\n"));
            names && !answer.ok && serde_json::to_value(answer).unwrap()["data"]["code"] == 69
        };
        for (cmd, permission) in [("open", "Open links on this computer"), ("op", "Get items from Passwords"), ("screen", "Use Agent Screens and start programs on them without asking")] {
            let req = BridgeRequest { cmd: cmd.into(), args: vec!["x".into()], ..Default::default() };
            let answer = handle_bridge_request("build", &HostBridgePolicy::remote_default(), req, &forward, &|_| {}).await;
            assert!(refused(&answer, permission), "{cmd}: {answer:?}");
        }
        // (Everything else is allowed here, sending files too. That is no
        // leave to read a file of this computer or to list a folder.)
        let all_but_reading = HostBridgePolicy { allow_read_files: false, ..HostBridgePolicy::local_default() };
        for (cmd, path) in [("get", "/etc/hostname"), ("ls", "/etc")] {
            let req = BridgeRequest { cmd: cmd.into(), args: vec![path.into()], ..Default::default() };
            let answer = handle_bridge_request("build", &all_but_reading, req, &forward, &|_| {}).await;
            assert!(refused(&answer, "Read any file on this computer"), "{cmd}: {answer:?}");
            assert!(answer.stdout.is_none() && answer.carried.is_empty(), "{cmd}: {answer:?}");
        }
        // (A failure that isn't a refusal stays one: the host's own program isn't its answer.)
        let allowed = HostBridgePolicy { allow_open_url: true, ..Default::default() };
        let answer = handle_bridge_request("build", &allowed, BridgeRequest { cmd: "open".into(), ..Default::default() }, &forward, &|_| {}).await;
        assert!(!answer.ok && answer.data.is_none() && answer.stderr.as_deref().is_some_and(|e| e.ends_with('\n')), "{answer:?}");
    }

    /// A command that answers in time is answered at once; one that
    /// doesn't is answered with a name, and by that name when it has.
    #[tokio::test]
    async fn a_long_command_is_waited_for_by_name() {
        let within = Duration::from_millis(80);
        let calls = Calls::answering_within(within);
        let quick = calls.answer(async { BridgeResponse { ok: true, stdout: Some("done\n".into()), stderr: None, data: None, carried: Vec::new() } }).await;
        assert_eq!((quick["ok"].as_bool(), quick["stdout"].as_str()), (Some(true), Some("done\n")));
        let slow = calls
            .answer(async move {
                tokio::time::sleep(within * 2 + within / 2).await;
                BridgeResponse { ok: true, stdout: Some("at last\n".into()), stderr: None, data: None, carried: Vec::new() }
            })
            .await;
        let id = slow["pending"].as_str().expect("a name to wait by").to_owned();
        let again = calls.wait(&id).await;
        assert_eq!(again["pending"].as_str(), Some(id.as_str()), "still at it after a second wait");
        let over = calls.wait(&id).await;
        assert_eq!(over["stdout"].as_str(), Some("at last\n"));
        assert_eq!(calls.wait(&id).await["ok"].as_bool(), Some(false), "asked after once it was answered");
    }

    /// A picture an answer names goes to the host in pieces, whole.
    #[tokio::test]
    async fn a_picture_named_is_fetched_in_pieces() {
        use base64::Engine as _;
        let scratch = crate::test_dir::new("bridge-test-");
        let dir = scratch.path().to_owned();
        let picture = dir.join("look.png");
        let bytes: Vec<u8> = (0..PIECE * 2 + 1234).map(|i| (i * 7 % 251) as u8).collect();
        std::fs::write(&picture, &bytes).unwrap();
        let calls = Calls::default();
        let out = json!({"after": {"picture": picture, "windows": []}, "note": "/not/there.png"}).to_string();
        // (As the screen's answer carries them: the pictures it names
        // that are there.)
        let carried = pictures_named(&out).into_iter().filter_map(|path| super::picture(&path).map(|bytes| Carried { path, to: None, stdout: false, bytes })).collect();
        let answer = calls.answer(async move { BridgeResponse { ok: true, stdout: Some(out), stderr: None, data: None, carried } }).await;
        let files = answer["files"].as_array().expect("the picture listed");
        assert_eq!(files.len(), 1, "only a file that is there");
        assert_eq!((files[0]["path"].as_str(), files[0]["size"].as_u64()), (picture.to_str(), Some(bytes.len() as u64)));
        let id = files[0]["id"].as_str().unwrap();
        let (mut got, mut pieces) = (Vec::new(), 0);
        loop {
            let piece = calls.piece(id, got.len());
            got.extend(base64::engine::general_purpose::STANDARD.decode(piece["base64"].as_str().unwrap()).unwrap());
            pieces += 1;
            if piece["done"].as_bool() == Some(true) {
                break;
            }
        }
        assert_eq!((got == bytes, pieces), (true, 3));
        assert_eq!(calls.piece(id, 0)["ok"].as_bool(), Some(false), "fetched once");
        assert_eq!(pictures_named("/var/tmp/a.png\nnot a path.png\n/var/tmp/b.txt\n"), vec!["/var/tmp/a.png".to_owned()]);
        // An answer that only names a picture (an item's value, `op`'s
        // output) carries nothing: only what its command carries.
        let named = json!({ "value": picture }).to_string();
        let answer = calls.answer(async move { BridgeResponse { ok: true, stdout: Some(named), stderr: None, data: None, carried: Vec::new() } }).await;
        assert!(answer.get("files").is_none(), "{answer}");
    }

    /// A host's `op` names nothing of this computer's: `op run` isn't
    /// carried; a file its flags read is the host's, sent with the
    /// request (else refused), written here in a folder of its own; one
    /// it writes is written there and carried back to the host's path.
    #[test]
    fn a_hosts_op_reaches_no_file_of_this_computer() {
        use base64::Engine as _;
        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        let scratch = crate::test_dir::new("op-carry-");
        let dir = scratch.path().join("carry");
        let args = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // `op run`: refused, whatever comes after.
        assert!(OpCarry::of(&args(&["run", "--", "sh", "-c", "id"]), &Value::Null, dir.clone()).is_err());
        assert!(OpCarry::of(&args(&["--account", "x", "run", "--", "id"]), &Value::Null, dir.clone()).is_err());
        // A file it reads that wasn't sent: refused, never this
        // computer's file of that name.
        let e = OpCarry::of(&args(&["inject", "-i", "/etc/passwd"]), &Value::Null, dir.clone()).err().unwrap();
        assert!(e.contains("wasn't sent"), "{e}");
        assert!(OpCarry::of(&args(&["item", "create", "--template=/home/me/t.json"]), &json!({}), dir.clone()).is_err());
        // Sent: written here, the argument this copy's path.
        let payload = json!({ "files": { "tpl.json": b64(br#"{"title":"T"}"#) }, "stdin": b64(b"from the host") });
        let c = OpCarry::of(&args(&["item", "create", "--template", "tpl.json", "--vault", "V", "-o", "out.json", "username=x"]), &payload, dir.clone()).unwrap();
        assert_eq!(c.stdin.as_deref(), Some(&b"from the host"[..]));
        let template = c.args.iter().find_map(|a| a.strip_prefix("--template=")).unwrap();
        assert!(template.starts_with(dir.to_str().unwrap()), "{template}");
        assert_eq!(std::fs::read_to_string(template).unwrap(), r#"{"title":"T"}"#);
        // (Its other arguments as they were.)
        assert!(c.args.contains(&"--vault".to_string()) && c.args.contains(&"V".to_string()) && c.args.contains(&"username=x".to_string()));
        // Written: there, and carried back to where the host said.
        let (to, here) = &c.outputs[0];
        assert_eq!(to, "out.json");
        assert!(here.starts_with(&dir) && c.args.contains(&format!("--o={}", here.display())));
    }

    #[test]
    fn only_the_last_input_option_needs_a_file_from_the_host() {
        use base64::Engine as _;
        let scratch = crate::test_dir::new("op-inputs-");
        for (i, argv) in [
            &["item", "edit", "ID", "--template=old", "--template", "chosen"][..],
            &["inject", "--in-file", "old", "-i=chosen"],
            &["item", "create", "--template=old", "--help"],
            &["inject", "--strict", "-i", "old"],
        ]
        .into_iter()
        .enumerate()
        {
            let dir = scratch.path().join(i.to_string());
            let payload = json!({"files":{"chosen":base64::engine::general_purpose::STANDARD.encode(b"dummy")}});
            let carry = OpCarry::of(&argv.iter().map(|s| s.to_string()).collect::<Vec<_>>(), &payload, dir.clone()).unwrap();
            if i < 2 {
                let copy = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
                assert_eq!(std::fs::read(&copy).unwrap(), b"dummy");
                assert!(carry.args.iter().any(|a| a.ends_with(copy.to_str().unwrap())));
            } else {
                assert!(!dir.exists());
            }
        }
    }

    #[tokio::test]
    async fn canceling_a_forwarded_op_stops_its_helper_and_removes_its_inputs() {
        use tokio::{io::AsyncReadExt as _, time::timeout};

        // Run this test binary as the waiting helper. Its private socket
        // closes when the helper exits, even if it never got an answer.
        if std::env::var("OLO_REX_REMOTE_HOST").as_deref() == Ok("waiting-op-fixture") {
            let mut peer = tokio::net::UnixStream::connect("../ready").await.unwrap();
            let _ = timeout(Duration::from_secs(10), peer.read(&mut [0])).await;
            return;
        }
        let scratch = crate::test_dir::with_limit("op-cancel-", 99);
        let listener = tokio::net::UnixListener::bind(scratch.path().join("ready")).unwrap();
        let dir = scratch.path().join("input");
        let mut carry = OpCarry::of(&["inject".into(), "-i".into(), "from".into()], &json!({"files":{"from":"e30="}}), dir.clone()).unwrap();
        carry.args = vec!["--exact".into(), "bridge::tests::canceling_a_forwarded_op_stops_its_helper_and_removes_its_inputs".into()];
        let task = tokio::spawn(async move { run_op(&std::env::current_exe().unwrap(), &carry, "waiting-op-fixture", &Default::default()).await });
        let (mut peer, _) = timeout(Duration::from_secs(5), listener.accept()).await.unwrap().unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let closed = matches!(timeout(Duration::from_secs(2), peer.read(&mut [0])).await, Ok(Ok(0)));
        drop(peer);
        assert_eq!((closed, dir.exists()), (true, false));
    }

    #[test]
    fn op_only_carries_files_named_by_options() {
        let scratch = crate::test_dir::new("op-flags-");
        let carry = |args: &[&str]| OpCarry::of(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>(), &Value::Null, scratch.path().join("carry"));
        for args in [&["inject", "--", "-i", "from", "--out-file=to"][..], &["--account", "-i", "inject", "--vault", "--template"], &["--account", "--file-mode=0200", "inject", "--", "-o"]] {
            let c = carry(args).unwrap();
            assert_eq!(c.args, args);
            assert!(c.outputs.is_empty());
        }
        for flag in ["--strict=false", "-f", "--no-warning", "--generate-password", "--ssh-generate-key"] {
            assert!(carry(&["inject", flag, "-i", "missing"]).is_err(), "{flag}");
        }
        assert!(carry(&["--account", "--", "run", "--", "id"]).is_err());
        assert!(carry(&["inject", "--file-mode=888"]).unwrap().args.contains(&"--file-mode=888".into()));
    }

    #[tokio::test]
    async fn op_carries_only_the_final_output_in_a_readable_private_file() {
        if !crate::test_isolated::here(op_carries_only_the_final_output_in_a_readable_private_file) {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let scratch = crate::test_dir::new("op-draft-");
        let op = scratch.path().join("op");
        // Like op, set the requested mode while the writer still has the file open.
        std::fs::write(
            &op,
            r#"#!/bin/sh
set -eu
mode=600
while [ "$#" -gt 0 ]; do
    case $1 in
        --file-mode) shift; mode=$1 ;;
        --file-mode=*) mode=${1#*=} ;;
        --o=*|--out-file=*) file=${1#*=} ;;
    esac
    shift
done
{ chmod "$mode" "$file"; printf 'payload'; } > "$file"
printf '%s\n' "$file"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&op, std::fs::Permissions::from_mode(0o700)).unwrap();
        for (i, args) in
            [vec!["inject", "-o", "result", "--file-mode=0200"], vec!["read", "REF", "-o", "ignored", "--file-mode", "000", "--out-file=result", "--file-mode", "+644"]].into_iter().enumerate()
        {
            let c = OpCarry::of(&args.into_iter().map(String::from).collect::<Vec<_>>(), &Value::Null, scratch.path().join(i.to_string())).unwrap();
            let r = run_op(&op, &c, "test", &Default::default()).await;
            assert!(r.ok, "{r:?}");
            assert_eq!(r.carried.len(), 1, "{r:?}");
            assert_eq!(r.carried[0].to.as_deref(), Some("result"));
            assert_eq!(r.carried[0].bytes, b"payload");
            assert_eq!(r.stdout.as_deref(), Some("result\n"));
            assert_eq!(std::fs::metadata(&c.outputs.last().unwrap().1).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[tokio::test]
    async fn op_reports_a_missing_output_only_when_the_command_writes_one() {
        let scratch = crate::test_dir::new("op-missing-");
        for (command, expected) in [("inject", false), ("read REF -h=false", false), ("document get ID", false), ("item template get login", false), ("inject -h", true), ("item list", true)] {
            let args = format!("{command} -o result").split_whitespace().map(String::from).collect::<Vec<_>>();
            let c = OpCarry::of(&args, &Value::Null, scratch.path().join("carry")).unwrap();
            let r = run_op(Path::new("/bin/true"), &c, "test", &Default::default()).await;
            assert_eq!(r.ok, expected, "{command}: {r:?}");
            if !expected {
                assert!(r.stderr.unwrap().contains("result"));
            }
            let failure = run_op(Path::new("/bin/false"), &c, "test", &Default::default()).await;
            assert_eq!(failure.data.unwrap()["code"], 1);
        }
    }
}

#[cfg(test)]
#[path = "../../../crates/rex/tests/scratch/mod.rs"]
mod bridge_scratch;

#[cfg(test)]
#[path = "../../../tools/dev/test_invocation.rs"]
mod bridge_invocation;

#[cfg(test)]
mod present_tests {
    use super::*;

    #[tokio::test]
    async fn a_failed_local_bridge_update_keeps_the_working_launcher() {
        let test = "bridge::present_tests::a_failed_local_bridge_update_keeps_the_working_launcher";
        let invocation = bridge_invocation::Invocation { marker: "OLO_BRIDGE_INSTALL_TEST", test, args: &["--exact", test] };
        if invocation.is_child() {
            let _ = ensure_local_bin_dir();
            return;
        }
        let scratch = crate::test_dir::new("bridge-install-");
        let home = scratch.path();
        let installed = home.join("state/olo/rex/bin");
        let launcher = home.join(".local/bin/olo");
        let previous = home.join(".local/share/olo/rex-commands/olo");
        std::fs::create_dir_all(launcher.parent().unwrap()).unwrap();
        std::fs::create_dir_all(previous.parent().unwrap()).unwrap();
        std::fs::write(&previous, "previous").unwrap();
        symlink(&previous, &launcher).unwrap();
        let install = || {
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.env_clear().env("HOME", home).env("XDG_STATE_HOME", home.join("state")).env("PATH", home).env(crate::activity_watch::LOCAL_HELPER_ENV, &previous).current_dir(home);
            invocation.prepare(&mut cmd);
            async move {
                let out = tokio::time::timeout(Duration::from_secs(10), tokio::process::Command::from(cmd).kill_on_drop(true).output()).await.unwrap().unwrap();
                assert!(out.status.success(), "{out:?}");
            }
        };
        for name in ["olo.lua", "olo"] {
            let blocked = installed.join(name);
            std::fs::create_dir_all(&blocked).unwrap();
            install().await;
            assert_eq!(std::fs::read_link(&launcher).unwrap(), previous, "{name}");
            std::fs::remove_dir(blocked).unwrap();
        }
        install().await;
        assert_eq!(std::fs::read_link(&launcher).unwrap(), installed.join("olo"));
        assert_eq!(std::fs::read_to_string(&launcher).unwrap(), SKILL_OLO);
        assert_eq!(std::fs::read_to_string(installed.join("olo.lua")).unwrap(), SKILL_LUA);
    }

    // Run the shipped scripts on a private server. Only this test
    // answers olo.op. No Passwords service or personal session is used.
    #[tokio::test]
    async fn desktop_requests_keep_the_sender_when_rex_has_several_sessions() -> bridge_scratch::Result {
        use olo_rex_client::{ControlEvent, KeymapAction};
        use tokio::time::timeout;

        let Some(server) = bridge_scratch::Scratch::start().await? else { return Ok(()) };
        let old_client = "client:11111111-1111-7111-8111-111111111112";
        let stream = tokio::net::UnixStream::connect(&server.sock).await?;
        let identity = olo_rex_client::ClientIdentity::olo_rex(Some(old_client.into()));
        let (desktop, mut events) = olo_rex_client::ControlClient::connect_unix(stream, identity).await?;
        let actions = [KeymapAction { name: "olo.op".into(), kind: Some("client".into()), args: Some(json!({"type":"object"})), ..Default::default() }];
        desktop.client_keymap(&actions, &[], &[]).await?;
        let (first, _, _) = server.session(&desktop, "First").await?;
        let (second, _, block) = server.session(&desktop, "Second").await?;
        desktop.session_attach(&first).await?;
        desktop.session_attach(&second).await?;
        let (send, mut calls) = tokio::sync::mpsc::unbounded_channel();
        let client = desktop.clone();
        let _answers = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let ControlEvent::ClientPerformRequested(req) = event.event else { continue };
                let id = req.call_id.clone();
                let refused = req.args.as_ref().is_some_and(|a| a["args"] == json!(["inject", "--strict"]));
                send.send(req).unwrap();
                let reply = if refused { json!({"ok":false,"data":{"code":69}}) } else { json!({"ok":true,"stdout":"test desktop"}) };
                client.client_reply_ok(&id, reply).await.unwrap();
            }
        });

        let dir = &server.dir;
        std::fs::write(dir.join("olo"), SKILL_OLO)?;
        std::fs::write(dir.join("olo.lua"), SKILL_LUA)?;
        if let Some(rex) = std::env::var_os("OLO_REX_TEST_BIN") {
            symlink(rex, dir.join("rex"))?;
        }
        let op = |bid: &str, sid: Option<&str>, client: Option<&str>, args: &[&str]| {
            let mut cmd = tokio::process::Command::new("/bin/sh");
            cmd.arg(dir.join("olo"))
                .arg("op")
                .args(args)
                .current_dir(dir)
                .env_clear()
                .env("PATH", format!("{}:/usr/local/bin:/usr/bin:/bin", dir.display()))
                .env("HOME", dir.join("home"))
                .env("XDG_RUNTIME_DIR", dir.join("run"))
                .env("TMPDIR", dir.join("tmp"))
                .env("REX_SERVER", format!("unix://{}", server.sock.display()))
                .env("REX_SERVER_SOCKET", &server.sock)
                .env("REX_BLOCK", bid)
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true);
            if let Some(sid) = sid {
                cmd.env("REX_SESSION", sid);
            }
            if let Some(client) = client {
                cmd.env("REX_CLIENT", client);
            }
            async move { timeout(Duration::from_secs(8), cmd.output()).await.expect("the private bridge didn't answer").unwrap() }
        };
        let run = |bid: &str, sid: Option<&str>, client: Option<&str>| op(bid, sid, client, &["--version"]);
        let stale = "block:11111111-1111-7111-8111-111111111111";
        for (bid, sid) in [(stale, None), (block.as_str(), Some(second.as_str()))] {
            let out = run(bid, None, None).await;
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            let request = calls.try_recv().unwrap();
            assert_eq!(request.requester.principal.kind, "peer");
            assert_eq!((request.session_id.as_deref(), request.block_id.as_deref()), (sid, Some(bid)));
        }
        assert_eq!(run(&block, Some(&first), None).await.status.code(), Some(69));
        let unavailable = run(&block, None, Some(old_client)).await;
        assert_eq!(unavailable.status.code(), Some(69), "{}", String::from_utf8_lossy(&unavailable.stderr));
        assert!(calls.try_recv().is_err(), "an old desktop ID matched another desktop’s label");
        // Only this fixture's desktop receives these requests. A file
        // that the command will not read need not exist on the host.
        std::fs::write(dir.join("chosen"), b"dummy")?;
        for (args, carries) in [
            (&["inject", "-i", "missing", "--help"][..], false),
            (&["item", "edit", "ID", "--template=missing", "-h"], false),
            (&["item", "create", "--template", "missing", "--template=chosen"], true),
            (&["inject", "-i=missing", "--in-file", "chosen", "--strict=false"], true),
            (&["--vault", "--help", "item", "create", "--template=chosen"], true),
        ] {
            let out = op(&block, None, None, args).await;
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            let sent = calls.try_recv()?.args.unwrap();
            assert_eq!(sent.get("files").cloned(), carries.then(|| json!({"chosen":"ZHVtbXk="})), "{args:?}");
            assert!(!sent.to_string().contains("missing"), "{sent}");
        }
        // A refusal lets the host use its own op, even with --strict.
        let denied = op(&block, None, None, &["inject", "-i", "missing", "--strict"]).await;
        assert_eq!(denied.status.code(), Some(69));
        assert!(calls.try_recv()?.args.unwrap().get("files").is_none());
        for (args, option) in [(&["--session=fixture"][..], "--session"), (&["--encoding", "fixture"], "--encoding"), (&["--config"], "--config")] {
            let out = op(&block, None, None, args).await;
            let error = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{args:?}");
            assert!(error.contains(option) && error.contains("support") && !error.contains("fixture"), "{error}");
            assert!(calls.try_recv().is_err());
        }
        let (other, _events) = server.connect().await?;
        other.client_keymap(&actions, &[], &[]).await?;
        other.session_attach(&second).await?;
        assert_eq!(run(stale, None, None).await.status.code(), Some(69));
        assert_eq!(run(&block, None, None).await.status.code(), Some(69));
        assert!(calls.try_recv().is_err());
        let out = run(&block, None, Some(desktop.client_id().unwrap())).await;
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(calls.try_recv()?.session_id, Some(second));
        Ok(())
    }

    /// The Host window says how the skill stands for each coding agent
    /// from what the host's own shell answers: asked here, in a scratch
    /// home, as each piece is put, changed and taken away. (It said "Up
    /// to date" of Claude Code's alone, whatever Codex and Antigravity
    /// read: Ben, 2026-12-01.)
    #[test]
    fn the_skill_is_asked_about_for_each_agent_on_a_host() {
        if !crate::test_isolated::here(the_skill_is_asked_about_for_each_agent_on_a_host) {
            return;
        }
        use SkillFor::*;
        let scratch = crate::test_dir::new("agents-");
        let home = scratch.path().to_owned();
        let asked = |claude_current: bool| {
            let out = std::process::Command::new("sh").arg("-c").arg(format!("sh -c {}", crate::hub::shell_quote(AGENTS_THERE))).env("HOME", &home).output().unwrap();
            agents_there(&String::from_utf8_lossy(&out.stdout), claude_current)
        };
        let write = |path: &str, text: &str| {
            let path = home.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        // Claude Code and Codex there, no helper: Claude Code's skill is
        // Olo Rex Client's to put; Codex's copy needs the helper.
        write(".claude/skills/olo-rex-bridge/SKILL.md", "the skill\n");
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        assert_eq!(asked(true), Some([Current, NeedsHelper, NotThere]));
        assert_eq!(asked(false), Some([Behind, NeedsHelper, NotThere]), "another Olo's skill for Claude Code");
        // A helper there that says each note: Codex's copy isn't there yet.
        let helper = |said: &str| {
            let arch = String::from_utf8_lossy(&std::process::Command::new("uname").arg("-m").output().unwrap().stdout).trim().to_owned();
            let path = format!(".local/share/olo/rex-link/olo-rex-link-test-{arch}");
            write(&path, &format!("#!/bin/sh\n# usage: olo-rex-link context install|remove|status\ncat <<'SAID'\n{said}\nSAID\n"));
            std::process::Command::new("chmod").arg("+x").arg(home.join(&path)).status().unwrap();
        };
        helper("claude: there (/h/.claude/CLAUDE.md)\ncodex: there (/h/.codex/AGENTS.md)\nagy: not on this machine (/h/.gemini/config/rules/olo-rex.md)");
        assert_eq!(asked(true), Some([Current, Behind, NotThere]), "no copy where Codex reads skills");
        // The helper leaves linked folders alone. Reinstalling cannot
        // fill an unrelated one. A link to Claude's own copy works.
        let agents = home.join(".agents");
        std::fs::create_dir(home.join("personal")).unwrap();
        symlink("personal", &agents).unwrap();
        assert_eq!(asked(true), Some([Current, Theirs, NotThere]));
        std::fs::remove_file(&agents).unwrap();
        std::fs::create_dir(&agents).unwrap();
        write(".claude/skills/olo-rex-bridge/.olo-skill", "installed");
        symlink("../.claude/skills", agents.join("skills")).unwrap();
        assert_eq!(asked(true), Some([Current, Current, NotThere]));
        std::fs::remove_file(agents.join("skills")).unwrap();
        // Its copy there, Olo's and the same: up to date; one that
        // differs, or with an older note, is behind.
        write(".agents/skills/olo-rex-bridge/SKILL.md", "the skill\n");
        write(".agents/skills/olo-rex-bridge/.olo-skill", "");
        assert_eq!(asked(true), Some([Current, Current, NotThere]));
        // Even matching text cannot make a personal file replaceable.
        for name in ["SKILL.md", ".olo-skill"] {
            let file = agents.join("skills/olo-rex-bridge").join(name);
            let other = home.join("personal").join(name);
            std::fs::hard_link(&file, &other).unwrap();
            assert_eq!(asked(true), Some([Current, Theirs, NotThere]));
            std::fs::remove_file(&file).unwrap();
            symlink(&other, &file).unwrap();
            assert_eq!(asked(true), Some([Current, Theirs, NotThere]));
            std::fs::remove_file(&file).unwrap();
            std::fs::rename(other, file).unwrap();
        }
        write(".agents/skills/olo-rex-bridge/SKILL.md", "an older skill\n");
        assert_eq!(asked(true), Some([Current, Behind, NotThere]));
        write(".agents/skills/olo-rex-bridge/SKILL.md", "the skill\n");
        helper("claude: there, of an earlier Olo or changed (/h/.claude/CLAUDE.md)\ncodex: not there (/h/.codex/AGENTS.md)\nagy: there (/h/.gemini/config/rules/olo-rex.md)");
        std::fs::create_dir_all(home.join(".gemini")).unwrap();
        assert_eq!(asked(true), Some([Behind, Behind, Current]), "a note of an earlier Olo, and one not there");
        // A skill of this name that isn't Olo's is left, and said; and a
        // host whose person turned the notes off has none to be behind.
        std::fs::remove_file(home.join(".agents/skills/olo-rex-bridge/.olo-skill")).unwrap();
        assert_eq!(asked(true).map(|a| a[1]), Some(Theirs));
        write(".config/olo/agent-context.off", "");
        assert_eq!(asked(true), Some([Current, Off, Off]));
    }

    /// What is asked of a host is what its shell runs as meant, and
    /// what the skill's script puts there is what it finds: run here,
    /// in a scratch home. The shims of before are seen and taken off.
    #[test]
    fn a_host_is_asked_what_it_has_and_the_skill_is_what_it_finds() {
        if !crate::test_isolated::here(a_host_is_asked_what_it_has_and_the_skill_is_what_it_finds) {
            return;
        }
        let scratch = crate::test_dir::new("present-");
        let home = scratch.path().to_owned();
        std::fs::create_dir_all(home.join(".local/share/olo-rex-bridge/bin")).unwrap();
        let run = |command: &str| {
            let out = std::process::Command::new("sh").arg("-c").arg(command).env("HOME", &home).output().unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        assert_eq!(present(&run(PRESENT)), (true, false));
        run(&format!("sh -c {}", crate::hub::shell_quote(OLD_SHIMS)));
        assert_eq!(present(&run(PRESENT)), (false, false));
        // (The skill's script goes on to `rex skill setup` where there
        // is a `rex`: not in this home's way, with no PATH of its own.
        // Put there the way it is put over SSH: the script as one
        // quoted word of a command, its own quotes within.)
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("sh -c {}", crate::hub::shell_quote(&generate_remote_skill_install_script())))
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(present(&run(PRESENT)), (false, true));
        // With the skill, what agents there are told: asked of the
        // host's own helper, the newest there, and only one that has
        // the command (its usage line in its file). A helper from
        // before it is never run: it would take "context" for its
        // link's own arguments.
        let helpers = home.join(".local/share/olo/rex-link");
        std::fs::create_dir_all(&helpers).unwrap();
        let machine = String::from_utf8_lossy(&std::process::Command::new("uname").arg("-m").output().unwrap().stdout).trim().to_owned();
        let helper = |name: &str, has_it: bool| {
            let file = helpers.join(format!("olo-rex-link-{name}-{machine}"));
            let usage = if has_it { "# usage: olo-rex-link context install|remove|status\n" } else { "" };
            std::fs::write(&file, format!("#!/bin/sh\n{usage}echo \"$*\" >> \"$HOME/asked\"\n")).unwrap();
            std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        };
        let install = || {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("sh -c {}", crate::hub::shell_quote(&generate_remote_skill_install_script())))
                .env("HOME", &home)
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        helper("0001", false);
        install();
        assert!(!home.join("asked").exists(), "a helper from before the command was run");
        std::thread::sleep(std::time::Duration::from_millis(20));
        helper("0002", true);
        install();
        assert_eq!(std::fs::read_to_string(home.join("asked")).unwrap(), "context install\n");
        run(&format!("sh -c {}", crate::hub::shell_quote(REMOVE_SKILL)));
        assert_eq!(std::fs::read_to_string(home.join("asked")).unwrap(), "context install\ncontext remove\n", "taken away before the skill is");
        assert_eq!(present(&run(PRESENT)), (false, false));
        std::fs::remove_dir_all(&helpers).unwrap();
        install();
        assert_eq!(present(&run(PRESENT)), (false, true));
        // (And it is seen to be this Olo's; another's isn't.)
        assert!(skill_is_current(&run(PRESENT)));
        std::fs::write(home.join(".claude/skills/olo-rex-bridge/.olo-skill"), "0000\n").unwrap();
        assert!(!skill_is_current(&run(PRESENT)) && present(&run(PRESENT)).1);
        std::fs::remove_file(home.join(".claude/skills/olo-rex-bridge/.olo-skill")).unwrap();
        assert!(!skill_is_current(&run(PRESENT)) && present(&run(PRESENT)).1, "one from before had no stamp");
        assert_eq!(std::fs::read_to_string(home.join(".claude/skills/olo-rex-bridge/SKILL.md")).unwrap(), SKILL, "the skill as written, to the letter");
        assert_eq!(std::fs::read_to_string(home.join(".claude/skills/olo-rex-bridge/olo.lua")).unwrap(), SKILL_LUA);
        // (Its command, run with a stand-in for `rex` that says what it
        // was given: its arguments reach the Lua as they were typed,
        // whatever is in them.)
        let rex = home.join("fake-rex");
        std::fs::write(&rex, "#!/bin/sh\necho \"rex: $*\"\necho \"cmd=$OLO_BRIDGE_CMD argc=$OLO_BRIDGE_ARGC\"\ni=1; while [ $i -le \"$OLO_BRIDGE_ARGC\" ]; do eval \"printf '[%s]\\\\n' \\\"\\$OLO_BRIDGE_ARG_$i\\\"\"; i=$((i + 1)); done\n").unwrap();
        std::fs::set_permissions(&rex, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let bridge = |path: &str| {
            let mut command = std::process::Command::new(home.join(path));
            command.env_clear().env("PATH", "/usr/bin:/bin").env("HOME", &home).env("OLO_BRIDGE_REX", &rex).env("TMPDIR", home.join("tmp")).env("XDG_RUNTIME_DIR", home.join("tmp"));
            command
        };
        for (arg, expected) in [
            ("notes here ", home.join("notes here ").display().to_string()),
            ("https://example.org/test?q=a%20b#section", "https://example.org/test?q=a%20b#section".into()),
            ("mailto:me@example.org", "mailto:me@example.org".into()),
            ("rex://local/a%20b", "rex://local/a%20b".into()),
        ] {
            let asked = bridge(".local/bin/olo").current_dir(&home).args(["open", arg]).output().unwrap();
            let said = String::from_utf8(asked.stdout).unwrap();
            assert!(asked.status.success() && said.ends_with(&format!("cmd=open argc=1\n[{expected}]\n")), "{arg:?} became {said:?}");
        }
        let said = bridge(".claude/skills/olo-rex-bridge/olo").args(["screen", "type", "agent", "two words", "it's \"quoted\" $HOME", "", "a\nb"]).output().unwrap();
        let lua = home.join(".claude/skills/olo-rex-bridge/olo.lua");
        assert_eq!(String::from_utf8_lossy(&said.stdout), format!("rex: --timeout 60s do {}\ncmd=screen argc=6\n[type]\n[agent]\n[two words]\n[it's \"quoted\" $HOME]\n[]\n[a\nb]\n", lua.display()));
        // Running via the `~/.local/bin/olo` symlink resolves symlinks (`readlink -f`) and finds `olo.lua`.
        let via_path = bridge(".local/bin/olo").args(["agent", "watch", "--all", "--since", "0"]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&via_path.stdout), format!("rex: --timeout 3660s do {}\ncmd=agent argc=4\n[watch]\n[--all]\n[--since]\n[0]\n", lua.display()));
        // An old helper accepts a qualified reference but ignores its
        // host. The wrapper must refuse before it can deliver locally.
        let helper = home.join("test-link");
        std::fs::write(&helper, "#!/bin/sh\nif [ \"$2\" = --protocol ]; then echo \"${MODE:-1}\"; else echo \"$2\"; fi\n").unwrap();
        std::fs::set_permissions(&helper, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let tell = |reference: &str, mode: &str| bridge(".local/bin/olo").env("OLO_REX_LINK", &helper).env("MODE", mode).args(["agent", "tell", reference, "Hello"]).output().unwrap();
        let old = tell("rex-agent://other/block:here", "1");
        assert_eq!(old.status.code(), Some(69));
        assert!(old.stdout.is_empty());
        assert_eq!(tell("block:here", "1").stdout, b"tell\n");
        assert_eq!(tell("rex-agent://other/block:here", "routed-tell").stdout, b"tell\n");
        let ui = |args: &[&str]| {
            let out = bridge(".local/bin/olo").arg("ui").args(args).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap()
        };
        assert_eq!(ui(&["next", "panel", "--wait"]), format!("rex: --timeout 3660s do {}\ncmd=ui argc=3\n[next]\n[panel]\n[--wait]\n", lua.display()));
        assert_eq!(ui(&["next", "panel"]), format!("rex: --timeout 60s do {}\ncmd=ui argc=2\n[next]\n[panel]\n", lua.display()));
        assert_eq!(
            ui(&["open", "my panel.otalk", "--asset", "assets/a.png=a = b.png"]),
            format!("rex: --timeout 60s do {}\ncmd=ui argc=4\n[open]\n[my panel.otalk]\n[--asset]\n[assets/a.png=a = b.png]\n", lua.display())
        );
        // (Every action the skill names is one the app offers, and it
        // names every one the app offers.)
        let offered: Vec<&str> = crate::keymap::all_bridge_commands().iter().map(|a| a.id).collect();
        for action in &offered {
            assert!(SKILL.contains(&format!("rex do {action} ")), "the skill says how to ask for {action}");
        }
        let named: std::collections::BTreeSet<&str> = SKILL.split("rex do ").skip(1).filter_map(|rest| rest.split_whitespace().next()).filter(|word| word.starts_with("olo.")).collect();
        for action in named {
            assert!(offered.contains(&action), "the app offers {action}, which the skill names");
        }
        run(&format!("sh -c {}", crate::hub::shell_quote(REMOVE_SKILL)));
        assert_eq!(present(&run(PRESENT)), (false, false));
        assert_eq!(present("Linux\n"), (false, false));
    }
}

#[cfg(test)]
#[allow(dead_code)]
#[path = "../../../tools/dev/test_child.rs"]
mod test_child;

#[cfg(test)]
mod commands_tests {
    use super::*;

    #[test]
    fn a_failed_lua_update_keeps_the_previous_commands() {
        for (dir, script) in [(".claude/skills/olo-rex-bridge", generate_remote_skill_install_script()), (COMMANDS_DIR, install_commands_script())] {
            let home = crate::test_dir::new("op-install-");
            let bin = home.path().join(dir);
            std::fs::create_dir_all(&bin).unwrap();
            for name in ["olo", "olo-desktop-command", "olo.lua"] {
                std::fs::write(bin.join(name), "old").unwrap();
            }
            let fail = r#"mv() { case "$3" in */olo.lua) exit 23 ;; esac; command mv "$@"; }"#;
            let result = std::process::Command::new("sh").arg("-c").arg(format!("{fail}\n{script}")).env("HOME", home.path()).env("PATH", "/usr/bin:/bin").output().unwrap();
            assert_eq!(result.status.code(), Some(23));
            for name in ["olo", "olo-desktop-command", "olo.lua"] {
                assert!(std::fs::read(bin.join(name)).unwrap() == b"old", "{dir}/{name}");
            }
        }
    }

    /// The desktop commands as a host has them: installed the way they
    /// are over SSH (into a scratch home, its shells' startup files
    /// given their one line), seen and kept in step, and taken off with
    /// nothing else of those files.
    #[test]
    fn put_on_a_host_seen_and_taken_off() {
        let scratch = crate::test_dir::new("commands-");
        let home = scratch.path().to_owned();
        std::fs::write(home.join(".bashrc"), "alias ll='ls -l'\n").unwrap();
        let run = |command: &str| {
            let out = std::process::Command::new("sh").arg("-c").arg(command).env("HOME", &home).env("PATH", "/usr/bin:/bin").output().unwrap();
            (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
        };
        assert_eq!(commands_there(&run(PRESENT).1), (false, false));
        let (ok, _, err) = run(&format!("sh -c {}", crate::hub::shell_quote(&install_commands_script())));
        assert!(ok, "{err}");
        assert_eq!(commands_there(&run(PRESENT).1), (true, true));
        for name in COMMANDS {
            let link = std::fs::read_link(home.join(COMMANDS_DIR).join(name)).unwrap();
            assert_eq!(link, std::path::PathBuf::from("olo-desktop-command"), "{name}");
        }
        // (Its line once in each startup file there, and .profile made;
        // a second install adds none.)
        run(&format!("sh -c {}", crate::hub::shell_quote(&install_commands_script())));
        let bashrc = std::fs::read_to_string(home.join(".bashrc")).unwrap();
        assert!(bashrc.starts_with("alias ll='ls -l'\n"), "{bashrc}");
        assert_eq!(bashrc.matches("# Olo Rex: desktop commands").count(), 1, "{bashrc}");
        assert_eq!(std::fs::read_to_string(home.join(".profile")).unwrap().matches("# Olo Rex: desktop commands").count(), 1);
        assert!(!home.join(".zshrc").exists(), "a startup file the shell there doesn't have isn't made");
        // (In a Rex session alone, the folder first on PATH. Rex 1.0.1
        // names the pane there, and an older one the session too.)
        let path_in = |rex: Option<(&str, &str)>| {
            let mut c = std::process::Command::new("sh");
            c.arg("-c").arg(". \"$HOME/.profile\"; printf %s \"$PATH\"").env_clear().env("HOME", &home).env("PATH", "/usr/bin:/bin").envs(rex);
            String::from_utf8_lossy(&c.output().unwrap().stdout).into_owned()
        };
        for rex in [("REX_BLOCK", "block:1"), ("REX_SESSION", "session:1")] {
            let path = path_in(Some(rex));
            assert!(path.starts_with(&format!("{}/{COMMANDS_DIR}:", home.display())), "{rex:?}: {path}");
        }
        assert_eq!(path_in(None), "/usr/bin:/bin");
        // (Another Olo's are seen not to be this one's.)
        std::fs::write(home.join(COMMANDS_DIR).join(".olo-commands"), "0000\n").unwrap();
        assert_eq!(commands_there(&run(PRESENT).1), (true, false));
        let (ok, _, err) = run(&format!("sh -c {}", crate::hub::shell_quote(REMOVE_COMMANDS)));
        assert!(ok, "{err}");
        assert_eq!(commands_there(&run(PRESENT).1), (false, false));
        assert_eq!(std::fs::read_to_string(home.join(".bashrc")).unwrap(), "alias ll='ls -l'\n");
    }

    /// What `op` was given on its input reaches the host's own `op` where
    /// the desktop refuses or can't be asked: through the real `olo`
    /// script (which takes the input in for the desktop first), with a
    /// stand-in only for `rex`. Refusals came back as 1 until the day
    /// they were made 69; from then the stand-in went on to the host's
    /// own `op` with its input already read and gone (a code review,
    /// 2026-11-27). Answered by the desktop, or failed there, the host's
    /// own isn't run. The input's copies have no name on disk at any
    /// moment, so nothing is left however the run ends, a kill no trap
    /// sees included. `op`'s arguments are read as `op` reads them (a
    /// title with a dash in it reads no input; an option before the
    /// command doesn't hide it); more than the desktop is sent goes to the
    /// host's own, whole. A file a caller's own environment names as "the
    /// input's copy" is the caller's, and stays.
    #[test]
    fn a_refused_op_gives_the_hosts_own_its_input() {
        if !crate::test_isolated::here(a_refused_op_gives_the_hosts_own_its_input) {
            return;
        }
        // (A folder of this run's own, made new: never one found there and emptied.)
        let scratch = crate::test_dir::new("shim-in-");
        let dir = scratch.path().to_owned();
        let (shims, own, run_dir) = (dir.join("shims"), dir.join("own"), dir.join("run"));
        for d in [&shims, &own, &run_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let exec = |path: &std::path::Path, text: &str| {
            std::fs::write(path, text).unwrap();
            std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        };
        exec(&shims.join("olo-desktop-command"), SHIM);
        exec(&shims.join("olo"), SKILL_OLO);
        std::fs::write(shims.join("olo.lua"), SKILL_LUA).unwrap();
        std::os::unix::fs::symlink("olo-desktop-command", shims.join("op")).unwrap();
        // (`rex`: says what the desktop would have been sent of the input, and answers REX_STATUS.)
        // For the interruption case stdout is a socket. Tell the test the
        // request arrived and wait for its reply, however late it comes.
        exec(
            &dir.join("rex"),
            "#!/bin/sh\nprintf 'sent: ' >> \"$LOG\"; [ -n \"$OLO_BRIDGE_STDIN\" ] && cat \"$OLO_BRIDGE_STDIN\" >> \"$LOG\"; echo >> \"$LOG\"; if [ \"$REX_WAITS\" = reply ]; then printf '?'; read -r answer <&1; fi; exit ${REX_STATUS:-0}\n",
        );
        exec(&own.join("op"), "#!/bin/sh\nprintf 'own op %s: ' \"$*\" >> \"$LOG\"; cat >> \"$LOG\"; echo >> \"$LOG\"\n");
        let log = dir.join("log");
        let run = |status: i32| -> (i32, String) {
            let _ = std::fs::remove_file(&log);
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg("printf 'user: {{ op://vault/item/user }}\\n' | op inject")
                .current_dir(&dir)
                .env("PATH", format!("{}:{}:/usr/bin:/bin", shims.display(), own.display()))
                .env("LOG", &log)
                .env("REX_SESSION", "session:1")
                .env("XDG_RUNTIME_DIR", &run_dir)
                .env("OLO_BRIDGE_REX", dir.join("rex"))
                .env("REX_STATUS", status.to_string())
                .output()
                .unwrap();
            (out.status.code().unwrap_or(-1), std::fs::read_to_string(&log).unwrap_or_default())
        };
        let left = || -> Vec<String> {
            let mut names: Vec<String> = Vec::new();
            for d in std::fs::read_dir(&run_dir).unwrap().flatten() {
                if d.path().is_dir() {
                    names.extend(std::fs::read_dir(d.path()).unwrap().flatten().map(|f| f.path().display().to_string()));
                } else {
                    names.push(d.path().display().to_string());
                }
            }
            names
        };
        let template = "user: {{ op://vault/item/user }}\n";
        // Refused, or no desktop (69): the host's own op, with the input whole.
        assert_eq!(run(69), (0, format!("sent: {template}\nown op inject: {template}\n")));
        assert!(left().is_empty(), "{:?}", left());
        // Answered by the desktop: its answer is the command's; the host's own isn't run.
        assert_eq!(run(0), (0, format!("sent: {template}\n")));
        assert!(left().is_empty(), "{:?}", left());
        // Failed there: its status; the host's own isn't run.
        assert_eq!(run(1), (1, format!("sent: {template}\n")));
        assert!(left().is_empty(), "{:?}", left());
        // Asked, and the answer lost (75): not known whether it was done, so the host's own isn't run.
        assert_eq!(run(75), (75, format!("sent: {template}\n")));
        assert!(left().is_empty(), "{:?}", left());

        // While the desktop is asked, nothing of the input has a name on disk; and cut off there by a
        // kill no trap sees (all of it at once, as a session that is closed for good), nothing is left
        // and the host's own op isn't run.
        use std::io::{Read as _, Write as _};
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;
        use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
        let _ = std::fs::remove_file(&log);
        let stand_in = |args: &[&str]| {
            let mut c = std::process::Command::new(shims.join("op"));
            c.args(args)
                .current_dir(&dir)
                .env("PATH", format!("{}:{}:/usr/bin:/bin", shims.display(), own.display()))
                .env("LOG", &log)
                .env("REX_SESSION", "session:1")
                .env("XDG_RUNTIME_DIR", &run_dir)
                .env("OLO_BRIDGE_REX", dir.join("rex"))
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .process_group(0);
            c
        };
        let logged = || std::fs::read_to_string(&log).unwrap_or_default();
        let (mut observer, desktop) = UnixStream::pair().unwrap();
        observer.set_read_timeout(Some(olo_kit::lint::HANG_GUARD)).unwrap();
        let mut cut = stand_in(&["inject"]).env("REX_WAITS", "reply").stdout(OwnedFd::from(desktop)).spawn().unwrap();
        cut.stdin.take().unwrap().write_all(template.as_bytes()).unwrap();
        let mut marker = [0];
        let ready = observer.read_exact(&mut marker);
        let sent = logged();
        let during = left();
        // SAFETY: process_group(0) made our child the group leader. It
        // has not been reaped, so another process cannot reuse its PID.
        let killed = unsafe { libc::killpg(cut.id() as libc::pid_t, libc::SIGKILL) };
        drop(observer);
        let status = cut.wait().unwrap();
        ready.expect("the desktop never received the request");
        assert_eq!(marker, *b"?");
        assert_eq!(sent, format!("sent: {template}\n"));
        assert!(during.is_empty(), "no copy of the input has a name while the desktop is asked: {during:?}");
        assert_eq!(killed, 0, "the run was cut off");
        assert_eq!(status.signal(), Some(libc::SIGKILL), "the run ended by itself");
        assert!(left().is_empty(), "cut off: {:?}", left());
        assert!(!logged().contains("own op"), "and the host's own op isn't run");

        // A title with " - " in it is no `-`: nothing is read from an input that is a pipe left open
        // (an agent's shell leaves one), and the lookup comes back at once.
        let _ = std::fs::remove_file(&log);
        let mut look = stand_in(&["item", "get", "Production - DB"]).spawn().unwrap();
        let held_open = look.stdin.take().unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let ended = test_child::wait_until(&mut look, until);
        if ended.is_none() {
            let _ = std::process::Command::new("kill").args(["-KILL", &format!("-{}", look.id())]).status();
            let _ = look.wait();
        }
        drop(held_open);
        assert!(ended.is_some_and(|s| s.success()), "a lookup whose title has a dash in it waited on its input");
        assert_eq!(logged(), "sent: \n");
        // An option before the command doesn't hide that it reads its input.
        let _ = std::fs::remove_file(&log);
        let mut inject = stand_in(&["--account", "work", "inject"]).spawn().unwrap();
        inject.stdin.take().unwrap().write_all(template.as_bytes()).unwrap();
        assert!(inject.wait().unwrap().success());
        assert_eq!(logged(), format!("sent: {template}\n"));
        // An edit reads a JSON template from the pipe unless --template names a file.
        for (args, expected) in [
            (&["item", "edit", "ID", "--dry-run"][..], "{}"),
            (&["item", "edit", "ID", "--template", "file"], ""),
            (&["item", "edit", "-", "--template=file"], ""),
            (&["--vault", "--template", "item", "edit", "ID"], "{}"),
            (&["item", "get", "-"], ""),
            (&["item", "create", "-"], "{}"),
            (&["item", "create", "name=x", "-"], ""),
            (&["item", "delete", "-"], "{}"),
            (&["document", "rm", "-"], "{}"),
            (&["inject", "--strict"], ""),
            (&["inject", "--strict", "--strict=false"], "{}"),
            (&["inject", "-h"], ""),
            (&["inject", "-h", "--help=false"], "{}"),
            // A bad option must leave the pipe untouched, even if the writer keeps it open.
            (&["inject", "--format", "--force=false"], ""),
            (&["inject", "--format"], ""),
            (&["item", "edit", "ID", "--format=invalid"], ""),
            (&["inject", "--typo", "--force=false"], ""),
            (&["inject", "--format", "JsOn"], "{}"),
            (&["inject", "--format=HUMAN"], "{}"),
            (&["inject", "--account", "--format=invalid"], "{}"),
            (&["inject", "--", "--typo"], "{}"),
        ] {
            std::fs::write(&log, "").unwrap();
            let mut child = stand_in(args).spawn().unwrap();
            child.stdin.take().unwrap().write_all(b"{}").unwrap();
            assert!(child.wait().unwrap().success());
            assert_eq!(logged(), format!("sent: {expected}\n"), "{args:?}");
        }
        // More than the desktop is sent (1 MiB): the host's own op, given all of it; the desktop isn't asked.
        let _ = std::fs::remove_file(&log);
        let big = "x".repeat(1_200_000);
        let mut much = stand_in(&["inject"]).spawn().unwrap();
        much.stdin.take().unwrap().write_all(big.as_bytes()).unwrap();
        assert!(much.wait().unwrap().success());
        assert_eq!(logged(), format!("own op inject: {big}\n"), "all of it, to the host's own, and nothing sent");
        assert!(left().is_empty(), "{:?}", left());

        // A caller's own file, named by a variable of the bridge's inherited from it: left alone.
        let theirs = dir.join("theirs.txt");
        std::fs::write(&theirs, "the caller's own").unwrap();
        let out = std::process::Command::new(shims.join("olo"))
            .args(["notify", "done"])
            .current_dir(&dir)
            .env("PATH", format!("{}:{}:/usr/bin:/bin", shims.display(), own.display()))
            .env("LOG", &log)
            .env("REX_SESSION", "session:1")
            .env("XDG_RUNTIME_DIR", &run_dir)
            .env("OLO_BRIDGE_REX", dir.join("rex"))
            .env("OLO_BRIDGE_STDIN", &theirs)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(std::fs::read_to_string(&theirs).ok().as_deref(), Some("the caller's own"));
    }

    #[test]
    fn the_installed_op_alias_gets_the_original_input_and_owns_its_answer() {
        if !crate::test_isolated::here(the_installed_op_alias_gets_the_original_input_and_owns_its_answer) {
            return;
        }
        use std::os::unix::fs::PermissionsExt as _;
        use std::process::{Command, Stdio};

        let scratch = crate::test_dir::new("op-alias-");
        let root = scratch.path();
        let (shims, bin, rex, other) = (root.join("shims"), root.join("bin"), root.join("state/olo/rex/bin"), root.join("other"));
        for dir in [&shims, &bin, &rex, &other] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let write = |path: PathBuf, script: &str| {
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        write(shims.join("olo-desktop-command"), SHIM);
        symlink("olo-desktop-command", shims.join("op")).unwrap();
        write(shims.join("olo"), "#!/bin/sh\necho desktop\n");
        write(bin.join("olo-op"), "#!/bin/sh\n[ \"${0##*/}\" = op ] || exit 32\necho \"local $*\"\ncat\nexit \"$RESULT\"\n");
        symlink("olo-op", bin.join("op")).unwrap();
        symlink(bin.join("olo-op"), rex.join("op")).unwrap();
        write(other.join("third-party"), "#!/bin/sh\necho other\n");
        symlink("third-party", other.join("op")).unwrap();
        let run = |first: &Path, args: &[&str], input: &[u8], status: i32| {
            let mut child = Command::new(shims.join("op"))
                .args(args)
                .env_clear()
                .env("HOME", root)
                .env("XDG_STATE_HOME", root.join("state"))
                .env("XDG_RUNTIME_DIR", root)
                .env("PATH", format!("{}:{}:{}:/usr/bin:/bin", shims.display(), first.display(), bin.display()))
                .env("REX_SESSION", "session:fixture")
                .env("RESULT", status.to_string())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            std::io::Write::write_all(&mut child.stdin.take().unwrap(), input).unwrap();
            let result = child.wait_with_output().unwrap();
            assert_eq!(result.status.code(), Some(status));
            String::from_utf8(result.stdout).unwrap()
        };
        let read = ["--account", "fixture", "read", "op://test/item/field"];
        assert_eq!(run(&bin, &read, b"", 69), "local --account fixture read op://test/item/field\n");
        assert_eq!(run(&rex, &["inject"], b"lines\n\n", 0), "local inject\nlines\n\n");
        assert_eq!(run(&bin, &["run", "--", "fixture"], b"", 0), "local run -- fixture\n");
        assert_eq!(run(&other, &read, b"", 0), "desktop\n");
        assert_eq!(run(&bin, &["item", "get", "fixture"], b"", 0), "desktop\n");
    }

    /// What each command does, with stand-ins for `olo` (what it was
    /// asked, and the status it answers) and for the host's own
    /// commands (what they were given).
    #[test]
    fn each_asks_the_desktop_or_is_the_hosts_own() {
        if !crate::test_isolated::here(each_asks_the_desktop_or_is_the_hosts_own) {
            return;
        }
        let scratch = crate::test_dir::new("shim-");
        let dir = scratch.path().to_owned();
        let (shims, own) = (dir.join("shims"), dir.join("own"));
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::create_dir_all(&own).unwrap();
        std::fs::write(shims.join("olo-desktop-command"), SHIM).unwrap();
        // (`olo`: writes what it was asked; answers OLO_STATUS, and for
        // `paste` what OLO_PASTED holds.)
        std::fs::write(shims.join("olo"), "#!/bin/sh\nprintf '%s|' \"$@\" >> \"$LOG\"; echo >> \"$LOG\"; [ \"$1\" = paste ] && printf '%s' \"$OLO_PASTED\"; exit ${OLO_STATUS:-0}\n").unwrap();
        for name in COMMANDS {
            std::os::unix::fs::symlink("olo-desktop-command", shims.join(name)).unwrap();
            // (The host's own: says it ran, its arguments and its input.)
            std::fs::write(
                own.join(name),
                format!("#!/bin/sh\nprintf 'own {name}: ' >> \"$LOG\"; [ $# -gt 0 ] && printf '%s|' \"$@\" >> \"$LOG\"; input=$(cat); [ -n \"$input\" ] && printf 'in=%s' \"$input\" >> \"$LOG\"; echo >> \"$LOG\"\n"),
            )
            .unwrap();
        }
        for f in std::fs::read_dir(&shims).unwrap().chain(std::fs::read_dir(&own).unwrap()) {
            let p = f.unwrap().path();
            if !p.is_symlink() {
                std::os::unix::fs::PermissionsExt::set_mode(&mut std::fs::metadata(&p).unwrap().permissions(), 0o755);
                std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            }
        }
        let log = dir.join("log");
        let run = |line: &str, session: bool, status: i32, input: Option<&str>| -> (i32, String, String) {
            let _ = std::fs::remove_file(&log);
            let mut c = std::process::Command::new("sh");
            c.arg("-c")
                .arg(line)
                .current_dir(&dir)
                .env("PATH", format!("{}:{}:/usr/bin:/bin", shims.display(), own.display()))
                .env("LOG", &log)
                .env("OLO_STATUS", status.to_string())
                .env("OLO_PASTED", "from the desktop")
                .env_remove("REX_SESSION")
                .env_remove("REX_BLOCK");
            if session {
                c.env("REX_BLOCK", "block:1");
            }
            c.stdin(if input.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() }).stdout(std::process::Stdio::piped());
            let mut child = c.spawn().unwrap();
            if let Some(text) = input {
                std::io::Write::write_all(&mut child.stdin.take().unwrap(), text.as_bytes()).unwrap();
            }
            let out = child.wait_with_output().unwrap();
            (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned(), std::fs::read_to_string(&log).unwrap_or_default())
        };
        // Outside a Rex session: the host's own, as given.
        assert_eq!(run("notify-send -u low Hi there", false, 0, None).2, "own notify-send: -u|low|Hi|there|\n");
        // In one: asked of the desktop, its options left to it.
        assert_eq!(run("notify-send -u low -i dialog Hi 'the body'", true, 0, None).2, "notify|Hi|the body|\n");
        // Refused or no desktop (69): the host's own, with what it was given.
        assert_eq!(run("notify-send Hi", true, 69, None).2, "notify|Hi||\nown notify-send: Hi|\n");
        // A failure of the desktop's own is the command's: not tried again here.
        assert_eq!(run("notify-send Hi", true, 3, None).0, 3);
        // A link, and a file made whole.
        assert_eq!(run("xdg-open https://example.com", true, 0, None).2, "open|https://example.com|\n");
        std::fs::write(dir.join("report.txt"), "x").unwrap();
        assert_eq!(run("xdg-open report.txt", true, 0, None).2, format!("open|{}/report.txt|\n", std::fs::canonicalize(&dir).unwrap().display()));
        // The clipboard: what comes in, its last newline kept (or taken
        // with -n); the host's own given it again when refused.
        assert_eq!(run("wl-copy", true, 0, Some("two\nlines\n")).2, "clipboard|two\nlines\n|\n");
        assert_eq!(run("wl-copy -n", true, 0, Some("one\n")).2, "clipboard|one|\n");
        assert_eq!(run("wl-copy", true, 69, Some("kept")).2, "clipboard|kept|\nown wl-copy: in=kept\n");
        assert_eq!(run("xclip -selection clipboard", true, 0, Some("x")).2, "clipboard|x|\n");
        let (code, out, _) = run("wl-paste", true, 0, None);
        assert_eq!((code, out.as_str()), (0, "from the desktop\n"));
        assert_eq!(run("wl-paste -n", true, 0, None).1, "from the desktop");
        assert_eq!(run("xclip -o -selection clipboard", true, 0, None).1, "from the desktop");
        assert_eq!(run("xsel --clipboard --output", true, 0, None).1, "from the desktop");
        assert_eq!(run("wl-paste", true, 69, None).2, "paste|\nown wl-paste: \n");
        // Passwords' `op`, as given.
        assert_eq!(run("op read op://Vault/Item/field", true, 0, None).2, "op|read|op://Vault/Item/field|\n");
        // Agent Screens by their own command's name, as the olo-screens
        // skill says it: the desktop's; the host's own where it can't be.
        assert_eq!(run("olo-screen run qa olo-chrome https://example.com", true, 0, None).2, "screen|run|qa|olo-chrome|https://example.com|\n");
        assert_eq!(run("olo-screen tree qa", true, 69, None).2, "screen|tree|qa|\nown olo-screen: tree|qa|\n");
        assert_eq!(run("olo-screen tree qa", false, 0, None).2, "own olo-screen: tree|qa|\n");
    }

    #[tokio::test]
    async fn a_desktop_listing_never_points_a_raw_name_at_another_file() {
        use std::os::unix::ffi::OsStrExt;
        let scratch = crate::test_dir::new("bridge-byte-names-");
        let dir = scratch.path();
        let literal = "note\u{fffd}.txt";
        std::fs::write(dir.join(literal), b"the literal name").unwrap();
        std::fs::write(dir.join(std::ffi::OsStr::from_bytes(b"note\xff.txt")), b"other").unwrap();
        let allow = HostBridgePolicy { allow_read_files: true, ..Default::default() };
        let uri = olo_kit_base::tracker::RexPath::local(dir).unwrap().to_uri();
        let listing = handle_ls_local_dir("dev-box", &allow, &[uri.clone(), "--json".into()]).await;
        let reply: Value = serde_json::from_str(listing.stdout.as_deref().unwrap()).unwrap();
        let entries = reply["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0]["name"], literal);
        assert_eq!(reply["omitted_names"], 1);
        let get = handle_get_local_file("dev-box", &allow, &[entries[0]["uri"].as_str().unwrap().into()]).await;
        assert_eq!(get.carried[0].bytes, b"the literal name");
        let text = handle_ls_local_dir("dev-box", &allow, &[uri]).await;
        assert_eq!(text.stdout.unwrap().matches("note%EF%BF%BD.txt").count(), 1);
        assert!(text.stderr.unwrap().contains("UTF-8"));
    }

    #[tokio::test]
    async fn olo_get_and_ls_access_local_desktop_files_via_rex_local_uri() {
        let scratch = crate::test_dir::new("bridge-get-test-");
        let dir = scratch.path().to_owned();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let file = dir.join("my shot.txt");
        std::fs::write(&file, b"hello desktop").unwrap();

        let uri = olo_kit_base::tracker::RexPath::local(&file).unwrap().to_uri();
        assert!(uri.starts_with("rex://local/"));
        assert!(uri.contains("my%20shot.txt"));
        assert_eq!(resolve_desktop_path(&uri).unwrap(), file);
        assert!(resolve_desktop_path("rex://other-host/tmp/a").is_err());

        let denied = HostBridgePolicy::default();
        let r_deny = handle_get_local_file("dev-box", &denied, &[uri.clone()]).await;
        assert!(!r_deny.ok);

        let allow = HostBridgePolicy { allow_read_files: true, ..Default::default() };
        std::fs::create_dir(dir.join("sub/inbox")).unwrap();
        std::os::unix::fs::symlink("sub/inbox", dir.join("desk")).unwrap();
        std::fs::write(dir.join("sub/my shot.txt"), b"through the link").unwrap();
        let parent_uri = olo_kit_base::tracker::RexPath::local(&dir).unwrap().join("desk/../my shot.txt").to_uri();
        let through = handle_get_local_file("dev-box", &allow, &[parent_uri]).await;
        assert_eq!(through.carried[0].bytes, b"through the link");
        let spaced = dir.join("my shot.txt ");
        std::fs::write(&spaced, b"separate file").unwrap();
        let got = handle_get_local_file("dev-box", &allow, &[spaced.display().to_string()]).await;
        assert_eq!(got.carried[0].bytes, b"separate file");
        assert_eq!(resolve_desktop_path("file:///~/notes%20").unwrap(), Path::new("/~/notes "));
        for invalid in ["file://elsewhere/notes", "file:///broken%2G", "rex://local/broken%00"] {
            assert!(resolve_desktop_path(invalid).is_err(), "{invalid}");
        }
        let r_get = handle_get_local_file("dev-box", &allow, &[uri.clone(), "/tmp/dest.txt".into()]).await;
        assert!(r_get.ok, "{:?}", r_get.stderr);
        assert_eq!(r_get.carried.len(), 1);
        assert_eq!(r_get.carried[0].bytes, b"hello desktop");
        assert_eq!(r_get.carried[0].to.as_deref(), Some("/tmp/dest.txt"));
        // (A file over the limit isn't taken into memory. Its answer is a
        // failure, not a refusal.)
        let image = dir.join("disk.img");
        std::fs::File::create(&image).unwrap().set_len(FILE_MOST + 1).unwrap();
        let over = handle_get_local_file("dev-box", &allow, &[image.display().to_string()]).await;
        assert!(!over.ok && over.data.is_none() && over.carried.is_empty() && over.stderr.as_deref().is_some_and(|e| e.contains("32 MiB")), "{:?}", over.stderr);

        let dir_uri = olo_kit_base::tracker::RexPath::local(&dir).unwrap().to_uri();
        let r_ls = handle_ls_local_dir("dev-box", &allow, &[dir_uri.clone(), "--json".into()]).await;
        assert!(r_ls.ok, "{:?}", r_ls.stderr);
        let ls_out = r_ls.stdout.unwrap_or_default();
        assert!(ls_out.contains("my shot.txt"));
        assert!(ls_out.contains("sub"));
    }

    #[test]
    fn neon_r2_f9_bridge_screen_command_clears_inherited_rex_env() {
        let cmd = bridge_screen_command(Path::new("/usr/bin/olo-screen"), &["start".into(), "qa".into()]);
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        for key in ["REX_BLOCK", "REX_SESSION", "REX_SOCKET", "REX_SERVER_SOCKET"] {
            assert!(envs.iter().any(|(k, v)| *k == std::ffi::OsStr::new(key) && v.is_none()), "bridge_screen_command must explicitly remove inherited {key}, got {envs:?}");
        }
    }
}
