//! What the agents service reads of the agents on this host
//! (`agentd`), and `olo-rex-link agent <trust|inspect>`, the same asked
//! by hand.
//!
//! - `agent trust PATH...`: atomically marks directories as trusted in Claude
//!   Code's `~/.claude.json` (`projects[path].hasTrustDialogAccepted = true`)
//!   under an advisory `flock` lock so concurrent launches never corrupt it.
//!   One that can't be read, isn't text or JSON, or isn't of the shape it
//!   should be is left as it is, and nothing is trusted
//!   (`claude_json_as_it_is`).
//! - `agent inspect`: reads a JSON batch `{ "items": [...] }` on stdin and
//!   returns per-child CLI PID, real CLI session ID, transcript path, full
//!   final assistant message, pending tool call arguments (unfolded),
//!   transcript state/API error, and live descendant background shells in a
//!   single `/proc` pass (fast even at 40+ concurrent children).

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::panes::{Places, agent_of, argv_session, base, claude_record, codex_rollouts, project_name, uuid};
use crate::procs::{Proc, all_procs_stat, subtree_procs};

const USAGE: &str = "usage: olo-rex-link agent <trust PATH...|inspect>";

pub fn run(args: Vec<String>) -> i32 {
    let mut it = args.into_iter();
    let Some(sub) = it.next() else {
        eprintln!("{USAGE}");
        return 2;
    };
    let rest: Vec<String> = it.collect();
    match sub.as_str() {
        "trust" => run_trust(&rest),
        "inspect" => run_inspect(),
        other => {
            eprintln!("olo-rex-link agent: unknown subcommand `{other}`\n{USAGE}");
            2
        }
    }
}

// ---------------------------------------------------------------------------
// `agent trust PATH...`: atomic pre-trust in ~/.claude.json
// ---------------------------------------------------------------------------

fn trust_claude_paths(claude_json: &Path, paths: &[String]) -> io::Result<Vec<String>> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    // Follow existing symlink so we never clobber a symlinked `~/.claude.json` with a plain file.
    let target_path = if std::fs::symlink_metadata(claude_json).is_ok_and(|m| m.file_type().is_symlink()) {
        std::fs::canonicalize(claude_json).unwrap_or_else(|_| claude_json.to_path_buf())
    } else {
        claude_json.to_path_buf()
    };
    if let Some(parent) = target_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock_path = target_path.with_file_name(".claude.json.olo-trust.lock");
    let lock_file = OpenOptions::new().create(true).write(true).truncate(false).mode(0o600).open(&lock_path)?;
    // SAFETY: `lock_file` holds a valid file descriptor; exclusive flock serializes concurrent trust edits.
    unsafe {
        libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX);
    }

    let mut trusted = Vec::new();
    let res = (|| -> io::Result<Vec<String>> {
        // Retry merge up to 3 times if an independent Claude process modified the file while we read it.
        for attempt in 0..3 {
            let meta_before = std::fs::metadata(&target_path).ok();
            let orig_mode = meta_before.as_ref().map(|m| m.permissions().mode() & 0o777).unwrap_or(0o600);
            let mtime_before = meta_before.as_ref().and_then(|m| m.modified().ok());

            let mut root = claude_json_as_it_is(&target_path)?;
            let projects = root.as_object_mut().expect("object").entry("projects").or_insert_with(|| json!({}));
            let Some(proj_map) = projects.as_object_mut() else {
                return Err(left_as_it_is(&target_path, "its “projects” isn’t an object".into()));
            };

            trusted.clear();
            for raw in paths {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let expanded = expand_tilde(trimmed);
                let canonical = std::fs::canonicalize(&expanded).unwrap_or_else(|_| expanded.clone());
                for candidate in [expanded.display().to_string(), canonical.display().to_string()] {
                    if candidate.is_empty() {
                        continue;
                    }
                    let entry = proj_map.entry(candidate.clone()).or_insert_with(|| json!({}));
                    let Some(entry) = entry.as_object_mut() else {
                        return Err(left_as_it_is(&target_path, format!("its project {candidate} isn’t an object")));
                    };
                    entry.insert("hasTrustDialogAccepted".into(), Value::Bool(true));
                    if !trusted.contains(&candidate) {
                        trusted.push(candidate);
                    }
                }
            }

            let mtime_after = std::fs::metadata(&target_path).ok().and_then(|m| m.modified().ok());
            if attempt < 2 && mtime_before.is_some() && mtime_after != mtime_before {
                continue;
            }

            let encoded = serde_json::to_string_pretty(&root).map_err(|e| io::Error::other(e.to_string()))?;
            let tmp = target_path.with_file_name(format!(".claude.json.olo-tmp.{}.{}", std::process::id(), attempt));
            {
                let mut f = OpenOptions::new().create(true).write(true).truncate(true).mode(orig_mode).open(&tmp)?;
                f.write_all(encoded.as_bytes())?;
                f.write_all(b"\n")?;
                let _ = f.sync_all();
            }
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(orig_mode));
            std::fs::rename(&tmp, &target_path)?;
            break;
        }
        Ok(trusted)
    })();

    // SAFETY: releases exclusive flock on valid fd before drop.
    unsafe {
        libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN);
    }
    res
}

/// Claude Code's `.claude.json` at `path` as it is: none there, or nothing
/// but blanks, is `{}`; one that can't be read, isn't text, is cut off,
/// isn't JSON or isn't an object is left as it is, said by where its fault
/// is (never what it holds). Until 2026-12-09 every one of those was
/// written over with Olo's projects alone (found-8).
fn claude_json_as_it_is(path: &Path) -> io::Result<Value> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(json!({})),
        Err(e) => return Err(left_as_it_is(path, format!("it can’t be read ({e})"))),
    };
    if let Err(e) = std::str::from_utf8(&bytes) {
        let (line, column) = line_and_column(&bytes, e.valid_up_to());
        return Err(left_as_it_is(path, format!("it isn’t text (line {line}, column {column})")));
    }
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    let root: Value = serde_json::from_slice(&bytes).map_err(|e| {
        let (line, column) = (e.line(), e.column());
        left_as_it_is(path, if e.is_eof() { format!("it’s cut off (line {line}, column {column})") } else { format!("it isn’t JSON (line {line}, column {column})") })
    })?;
    if !root.is_object() {
        return Err(left_as_it_is(path, "it isn’t a JSON object".into()));
    }
    Ok(root)
}

/// Why `path` was left as it is, and that nothing was trusted.
fn left_as_it_is(path: &Path, why: String) -> io::Error {
    io::Error::other(format!("{}: {why}: left as it is, nothing trusted", path.display()))
}

/// The line and column (from 1) of byte `at` of `bytes`.
fn line_and_column(bytes: &[u8], at: usize) -> (usize, usize) {
    let before = &bytes[..at.min(bytes.len())];
    let line = before.iter().filter(|&&b| b == b'\n').count() + 1;
    let column = before.len() - before.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1) + 1;
    (line, column)
}

fn expand_tilde(raw: &str) -> PathBuf {
    let home = crate::procs::home();
    if raw == "~" {
        home
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(raw)
    }
}

fn run_trust(args: &[String]) -> i32 {
    let mut home_override: Option<PathBuf> = None;
    let mut config_dir_override: Option<PathBuf> = None;
    let mut paths: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--home" {
            i += 1;
            if let Some(h) = args.get(i) {
                home_override = Some(PathBuf::from(h));
            }
        } else if let Some(h) = args[i].strip_prefix("--home=") {
            home_override = Some(PathBuf::from(h));
        } else if args[i] == "--claude-config-dir" {
            i += 1;
            if let Some(d) = args.get(i) {
                config_dir_override = Some(PathBuf::from(d));
            }
        } else if let Some(d) = args[i].strip_prefix("--claude-config-dir=") {
            config_dir_override = Some(PathBuf::from(d));
        } else {
            paths.push(args[i].clone());
        }
        i += 1;
    }
    let claude_json = if let Some(cfg_dir) = config_dir_override.or_else(|| std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).filter(|p| !p.as_os_str().is_empty())) {
        cfg_dir.join(".claude.json")
    } else {
        let home = home_override.unwrap_or_else(|| Places::here().home);
        home.join(".claude.json")
    };
    match trust_claude_paths(&claude_json, &paths) {
        Ok(trusted) => {
            println!("{}", json!({ "ok": true, "trusted": trusted }));
            0
        }
        Err(e) => {
            println!("{}", json!({ "ok": false, "error": e.to_string() }));
            1
        }
    }
}

// ---------------------------------------------------------------------------
// `agent inspect`: single-pass batch inspection for up to 40+ child tabs
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct InspectBatchRequest {
    #[serde(default)]
    items: Vec<InspectItemRequest>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct InspectItemRequest {
    pub id: String,
    pub cli: String,
    #[serde(default)]
    pub shell_pid: i32,
    /// An exited record has no live process or daemon session to discover.
    #[serde(default)]
    pub exited: bool,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub known_session_id: Option<String>,
    #[serde(default)]
    pub known_transcript: Option<String>,
    /// (Taken from whoever still sends it, and not used: a conversation
    /// was once guessed by when it was written.)
    #[serde(default)]
    #[allow(dead_code)]
    pub started_at: i64,
}

#[derive(Debug, Clone, Serialize)]
struct PendingToolInfo {
    /// The call's own id in its conversation (Claude Code's `tool_use`
    /// id, Codex's `call_id`, Antigravity's where it gives one): two
    /// calls that ask the very same thing in one turn are two calls, and
    /// a question asked twice is two questions (a code review's 12,
    /// 2026-11-28).
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    tool: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    arguments: Option<Value>,
}

#[derive(Debug, Serialize)]
struct BackgroundShellInfo {
    pid: i32,
    /// Its command, whole: its tail is what tells a test run from a
    /// server (it was cut at 240 characters; the ShiftUp lead's item
    /// 41, 2026-11-27). Past [`CMD_MOST`] characters it is cut all the
    /// same, and `cmd_cut` says so.
    cmd: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    cmd_cut: bool,
    cwd: String,
    kind: &'static str,
    /// The file its output goes to, where it goes to one (a shell of
    /// Claude Code's own: `…/tasks/ID.output`), and when it was last
    /// written (Unix milliseconds): how long a run has said nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_wrote_ms: Option<u64>,
}

/// The command an agent's own shell runs, from the script its agent
/// gave the shell: Claude Code runs each of its commands as `bash -c
/// "source SNAPSHOT … && eval 'COMMAND' < /dev/null && pwd -P >| …"`
/// (2.1.332, read from one running). The word after the script's own
/// ` eval ` (the first that is followed by a whole quoted word and then
/// the rest of the script: one inside the command is inside its
/// quotes), as a shell reads it (quoted pieces set side by side:
/// `'it'"'"'s'`). None where the script has no such word.
fn own_shell_command(script: &str) -> Option<String> {
    let mut from = 0;
    while let Some(at) = script[from..].find(" eval ") {
        let start = from + at + " eval ".len();
        if let Some((word, after)) = shell_word(&script[start..])
            && (after.is_empty() || after.starts_with(' '))
            && !word.trim().is_empty()
        {
            return Some(word);
        }
        from = start;
    }
    None
}

/// One quoted word at the start of `s` (`'…'` and `"…"` pieces side by
/// side) and what follows it; None if it doesn't begin with a quote or
/// a quote isn't closed.
fn shell_word(s: &str) -> Option<(String, &str)> {
    let mut out = String::new();
    let mut chars = s.char_indices().peekable();
    let mut end = 0;
    loop {
        match chars.peek().copied() {
            Some((_, '\'')) => {
                chars.next();
                loop {
                    match chars.next()? {
                        (i, '\'') => {
                            end = i + 1;
                            break;
                        }
                        (_, c) => out.push(c),
                    }
                }
            }
            Some((_, '"')) => {
                chars.next();
                loop {
                    match chars.next()? {
                        (i, '"') => {
                            end = i + 1;
                            break;
                        }
                        (_, '\\') => out.push(chars.next()?.1),
                        (_, c) => out.push(c),
                    }
                }
            }
            _ => break,
        }
    }
    (end > 0).then(|| (out, &s[end..]))
}

/// Where a process's output goes, if to a file, and when that file was
/// last written.
fn output_of(pid: i32) -> (Option<String>, Option<u64>) {
    let Ok(target) = std::fs::read_link(format!("/proc/{pid}/fd/1")) else { return (None, None) };
    let Ok(meta) = std::fs::metadata(&target) else { return (None, None) };
    if !meta.is_file() {
        return (None, None);
    }
    let wrote = meta.modified().ok().and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64);
    (Some(target.display().to_string()), wrote)
}

#[derive(Debug, Serialize)]
pub(crate) struct InspectItemResult {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pid: Option<i32>,
    alive: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    cli_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_confidence: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transcript_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_message: Option<String>,
    transcript_state: &'static str,
    /// When the last turn in its conversation's file began ([`TranscriptInspection`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_started_ms: Option<u64>,
    /// Only the host's event log uses the turn identity.
    #[serde(skip)]
    pub(crate) codex_turn: Option<String>,
    /// Claude's text before a tool call can appear before its answer.
    #[serde(skip)]
    pub(crate) awaiting_claude_answer: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    transcript_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending_tool: Option<PendingToolInfo>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pending_tools: Vec<PendingToolInfo>,
    background_shells: Vec<BackgroundShellInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    waiting_on: Option<&'static str>,
}

fn read_argv(pid: i32) -> Vec<String> {
    std::fs::read(format!("/proc/{pid}/cmdline")).map(|c| c.split(|&b| b == 0).filter(|w| !w.is_empty()).map(|w| String::from_utf8_lossy(w).into_owned()).collect()).unwrap_or_default()
}

fn read_cwd(pid: i32) -> String {
    std::fs::read_link(format!("/proc/{pid}/cwd")).map(|p| p.display().to_string()).unwrap_or_default()
}

fn read_exe(pid: i32) -> String {
    std::fs::read_link(format!("/proc/{pid}/exe")).map(|p| p.display().to_string()).unwrap_or_default()
}

/// Resolves `Places` (`HOME`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`) from `/proc/<pid>/environ`
/// when available so subagents launched with custom `HOME` / config dirs still resolve their
/// real transcripts and session IDs.
fn places_for_pid(pid: Option<i32>, fallback: &Places) -> Places {
    let Some(p) = pid else {
        return Places { home: fallback.home.clone(), claude: fallback.claude.clone(), codex: fallback.codex.clone() };
    };
    let Ok(raw) = std::fs::read(format!("/proc/{p}/environ")) else {
        return Places { home: fallback.home.clone(), claude: fallback.claude.clone(), codex: fallback.codex.clone() };
    };
    let mut env_home: Option<PathBuf> = None;
    let mut env_claude: Option<PathBuf> = None;
    let mut env_codex: Option<PathBuf> = None;
    for entry in raw.split(|&b| b == 0) {
        if let Some(eq) = entry.iter().position(|&b| b == b'=') {
            let k = &entry[..eq];
            let v = String::from_utf8_lossy(&entry[eq + 1..]);
            if v.is_empty() {
                continue;
            }
            match k {
                b"HOME" => env_home = Some(PathBuf::from(v.as_ref())),
                b"CLAUDE_CONFIG_DIR" => env_claude = Some(PathBuf::from(v.as_ref())),
                b"CODEX_HOME" => env_codex = Some(PathBuf::from(v.as_ref())),
                _ => {}
            }
        }
    }
    let home = env_home.unwrap_or_else(|| fallback.home.clone());
    let claude = env_claude.unwrap_or_else(|| home.join(".claude"));
    let codex = env_codex.unwrap_or_else(|| home.join(".codex"));
    Places { home, claude, codex }
}

fn read_tail_text(path: &Path, max_bytes: u64) -> String {
    let Ok(mut f) = File::open(path) else { return String::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let from = len.saturating_sub(max_bytes);
    if f.seek(SeekFrom::Start(from)).is_err() {
        return String::new();
    }
    let mut raw = Vec::new();
    let _ = f.read_to_end(&mut raw);
    let slice = if from > 0 {
        match raw.iter().position(|&b| b == b'\n') {
            Some(nl) => &raw[nl + 1..],
            None => &raw[..],
        }
    } else {
        &raw[..]
    };
    String::from_utf8_lossy(slice).into_owned()
}

fn collect_descendants<'a>(root_pid: i32, by_ppid: &HashMap<i32, Vec<&'a Proc>>) -> Vec<&'a Proc> {
    let mut out = Vec::new();
    let mut stack = vec![root_pid];
    let mut seen = HashSet::new();
    seen.insert(root_pid);
    while let Some(p) = stack.pop() {
        if let Some(kids) = by_ppid.get(&p) {
            for &kid in kids {
                if seen.insert(kid.pid) {
                    out.push(kid);
                    stack.push(kid.pid);
                }
            }
        }
    }
    out
}

/// The most of a background shell's command that is told: a heredoc of
/// a megabyte isn't sent with every `status`.
const CMD_MOST: usize = 32_000;

/// A command as it is told: whole, or its first [`CMD_MOST`]
/// characters and that it was cut.
fn whole_cmd(cmd: &str) -> (String, bool) {
    match cmd.char_indices().nth(CMD_MOST) {
        Some((at, _)) => (cmd[..at].to_owned(), true),
        None => (cmd.to_owned(), false),
    }
}

fn classify_bg_process(cmd: &str) -> &'static str {
    let low = cmd.to_ascii_lowercase();
    let base = low.split_whitespace().next().unwrap_or("").rsplit('/').next().unwrap_or("");
    if matches!(base, "sh" | "bash" | "zsh" | "fish" | "dash") && !low.contains(" -c ") {
        return "shell";
    }
    if low.contains("vite")
        || low.contains("next dev")
        || low.contains("webpack")
        || low.contains("uvicorn")
        || low.contains("gunicorn")
        || low.contains("flask run")
        || low.contains("rails server")
        || low.contains("manage.py runserver")
        || low.contains("cargo watch")
        || low.contains("trunk serve")
        || low.contains("http.server")
        || low.contains("dev-server")
        || low.contains("tail -f")
        || low.contains("nodemon")
        || low.contains("postgres")
        || low.contains("redis-server")
        || low.contains("serve ")
    {
        return "dev_server";
    }
    "task"
}

/// A Node launcher and the CLI it starts can share an executable. Options
/// precede the script, and some options take a filename of their own.
fn js_script(argv: &[String]) -> Option<&str> {
    if !matches!(base(argv.first()?), "node" | "nodejs" | "bun" | "deno") {
        return None;
    }
    let mut words = argv.iter().skip(1);
    while let Some(word) = words.next() {
        match word.as_str() {
            "--" => return words.next().map(String::as_str),
            "-e" | "--eval" | "-p" | "--print" | "-" => return None,
            "-r" | "--require" | "--import" | "--loader" | "--experimental-loader" | "--conditions" | "--env-file" => {
                words.next()?;
            }
            option if option.starts_with('-') => {}
            script => return Some(script),
        }
    }
    None
}

/// A long-lived helper counted as a task keeps an idle agent waiting on
/// its own run. Match the program or its script, since real commands can
/// mention these same helpers in filenames or arguments.
fn clis_own_process(argv: &[String], exe: &str, comm: &str, packages: Option<&Path>) -> bool {
    let program = argv[0].as_str();
    let helper = |name: &str| {
        matches!(
            name,
            "olo-rex-link" | "ripgrep" | "app-server" | "mcp-server" | "language-server" | "rust-analyzer" | "pyright" | "pyright-langserver" | "gopls" | "clangd" | "tsserver" | "playwright-mcp"
        ) || name
            .strip_prefix("olo-rex-link-")
            .and_then(|s| s.rsplit_once('-'))
            .is_some_and(|(id, arch)| !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit()) && matches!(arch, "x86_64" | "aarch64"))
    };
    let exe = exe.strip_suffix(" (deleted)").unwrap_or(exe);
    if [base(program), base(exe), comm].into_iter().any(helper) || (comm == "sleep" && argv.len() == 2) {
        return true;
    }
    if base(program) == "codex" && matches!(argv.get(1).map(String::as_str), Some("app-server" | "mcp-server")) {
        return true;
    }
    let script = js_script(argv);
    if script.is_some_and(|s| {
        let path = Path::new(s);
        path.file_stem().and_then(|name| name.to_str()).is_some_and(helper)
            || path.iter().any(|part| matches!(part.to_str(), Some("@modelcontextprotocol" | "mcp-server" | "language-server" | "playwright-mcp" | "tsserver")))
    }) {
        return true;
    }
    packages.is_some_and(|root| {
        [program, exe].into_iter().chain(script).any(|name| {
            let path = Path::new(name);
            base(name) == "codex-code-mode-host" || (path.starts_with(root) && !path.components().any(|c| c == std::path::Component::ParentDir))
        })
    })
}

fn find_background_shells(cli: &str, agent_pid: i32, codex_home: &Path, by_ppid: &HashMap<i32, Vec<&Proc>>) -> Vec<BackgroundShellInfo> {
    let mut out = Vec::new();
    // The agent's own shells first, each one whole: a shell the agent
    // started for a command of its own is what it waits on, whatever
    // runs in it at this moment. Read leaf by leaf (below), a shell
    // whose command was `sleep 45`, or a loop that sleeps between its
    // looks, had nothing to show: a bare `sleep` is skipped there, and
    // the shell above it as a wrapper (the ShiftUp lead's item 26,
    // 2026-11-26: a Claude Code agent with "1 shell" in its footer had
    // `background_shells: []` and `waiting_on: someone`).
    let mut own: HashSet<i32> = HashSet::new();
    for shell in by_ppid.get(&agent_pid).into_iter().flatten() {
        if !matches!(shell.comm.as_str(), "sh" | "bash" | "zsh" | "dash") {
            continue;
        }
        let argv = read_argv(shell.pid);
        let Some(cmd) = argv.iter().position(|a| a == "-c").and_then(|i| argv.get(i + 1..)).and_then(|rest| rest.iter().find(|a| !a.starts_with('-'))).and_then(|script| own_shell_command(script))
        else {
            continue;
        };
        let (output, last_wrote_ms) = output_of(shell.pid);
        own.insert(shell.pid);
        own.extend(collect_descendants(shell.pid, by_ppid).iter().map(|p| p.pid));
        let (told, cmd_cut) = whole_cmd(&cmd);
        out.push(BackgroundShellInfo { pid: shell.pid, kind: classify_bg_process(&cmd), cmd: told, cmd_cut, cwd: read_cwd(shell.pid), output, last_wrote_ms });
    }
    // Claude Code's shells of the agent's own are those, and all of
    // them: what else runs under it is Claude Code's own doing (as it
    // starts: `ps aux | grep -E code|cursor|…` to see which editor it is
    // in; later its searches, its servers), which read leaf by leaf was
    // said to be the agent's run, and the agent to be waiting on it.
    if cli == "claude" {
        return out;
    }
    let desc = collect_descendants(agent_pid, by_ppid);
    let packages = (cli == "codex" && !desc.is_empty()).then(|| {
        let path = codex_home.join("packages");
        path.canonicalize().unwrap_or(path)
    });
    for p in desc {
        if own.contains(&p.pid) {
            continue;
        }
        let argv = read_argv(p.pid);
        if argv.is_empty() {
            continue;
        }
        if clis_own_process(&argv, &read_exe(p.pid), &p.comm, packages.as_deref()) {
            continue;
        }
        let cmd = argv.join(" ");
        // Skip wrapper shells whose direct child is already in the list (keep the leaf command).
        let is_wrapper = matches!(p.comm.as_str(), "sh" | "bash" | "zsh" | "dash") && by_ppid.get(&p.pid).is_some_and(|k| !k.is_empty());
        if is_wrapper {
            continue;
        }
        let kind = classify_bg_process(&cmd);
        let cwd = read_cwd(p.pid);
        let (output, last_wrote_ms) = output_of(p.pid);
        let (cmd, cmd_cut) = whole_cmd(&cmd);
        out.push(BackgroundShellInfo { pid: p.pid, cmd, cmd_cut, cwd, kind, output, last_wrote_ms });
    }
    out
}

type AgentProcess<'a> = (&'a Proc, Vec<String>, Vec<(i32, u64)>);

/// Follow the pane's agent through its launchers. A nested invocation of
/// the same agent can hold a newer session lock of its own.
fn find_agent_proc<'a>(item: &InspectItemRequest, by_pid: &HashMap<i32, &'a Proc>, by_ppid: &HashMap<i32, Vec<&'a Proc>>) -> Option<AgentProcess<'a>> {
    if item.shell_pid > 0 {
        let root = *by_pid.get(&item.shell_pid)?;
        let mut selected = None;
        let mut chain = Vec::new();
        for p in std::iter::once(root).chain(collect_descendants(root.pid, by_ppid)) {
            if chain.last().is_some_and(|&(pid, _)| p.ppid != pid) {
                continue;
            }
            let argv = read_argv(p.pid);
            let exe = read_exe(p.pid);
            let Some((kind, args)) = agent_of(&argv, &p.comm, &exe) else { continue };
            if kind != item.cli {
                continue;
            }
            let script = js_script(&argv).map(str::to_owned);
            if let Some((_, _, previous_exe, previous_script)) = &selected {
                let another_script = script.is_some() && previous_script != &script;
                if exe.is_empty() || (*previous_exe == exe && !another_script) {
                    continue;
                }
                // A fork can still show the parent's argument list just
                // before exec. Verify the complete child before following it.
                if read_argv(p.pid) != argv
                    || read_exe(p.pid) != exe
                    || !crate::procs::proc_stat_of(p.pid).is_some_and(|now| now.start_ticks == p.start_ticks && now.ppid == p.ppid && now.comm == p.comm)
                {
                    continue;
                }
            }
            chain.push((p.pid, p.start_ticks));
            selected = Some((p, args, exe, script));
        }
        let (p, args, _, _) = selected?;
        chain.reverse();
        return Some((p, args, chain));
    }
    // With no pane PID, only an explicit resume argument identifies the
    // session. A command or prompt can quote somebody else's session ID.
    let sid = item.known_session_id.as_deref().filter(|sid| !sid.is_empty())?;
    for &p in by_pid.values() {
        let argv = read_argv(p.pid);
        if argv.iter().any(|arg| arg.contains(sid))
            && let Some((kind, args)) = agent_of(&argv, &p.comm, &read_exe(p.pid))
            && kind == item.cli
            && argv_session(kind, &args).as_deref() == Some(sid)
        {
            return Some((p, args, vec![(p.pid, p.start_ticks)]));
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn resolve_session_and_transcript(
    places: &Places,
    cli: &str,
    agent_pids: &[(i32, u64)],
    cwd: &str,
    args: &[String],
    known_sid: Option<&str>,
    known_transcript: Option<&str>,
    rollouts: &mut Option<HashMap<String, PathBuf>>,
) -> (Option<String>, Option<PathBuf>, &'static str) {
    let mut sid: Option<String> = None;
    let mut confidence: &'static str = "none";

    // 1. Surest evidence first: Claude's own per-PID session record, then its launchers'.
    if cli == "claude" {
        for &(p, st) in agent_pids {
            if let Some(rec) = claude_record(places, p, st) {
                sid = Some(rec);
                confidence = "record";
                break;
            }
        }
    }

    // 2. What its own process holds open: for `agy`, the lock on the
    //    conversation that is its own (`presence/<UUID>.lock`,
    //    `Places::agy_presence`) and nothing else. Its databases and its
    //    logs are no evidence: an agy that has just started, with no
    //    conversation yet, opens the others' `conversations/<UUID>.db`,
    //    and was said to be in one of theirs. For `codex`, its rollout
    //    (`sessions/...-<UUID>.jsonl`). Only the CLI and its launchers.
    if sid.is_none() && cli == "agy" {
        let presence_dir = places.agy_presence();
        // (Two locks held, as between one conversation and the next: the one locked last.)
        let mut held: Option<(SystemTime, String)> = None;
        for &(p, _) in agent_pids {
            let Ok(rd) = std::fs::read_dir(format!("/proc/{p}/fd")) else { continue };
            for entry in rd.flatten() {
                let Ok(target) = std::fs::read_link(entry.path()) else { continue };
                if target.starts_with(&presence_dir)
                    && let Some(stem) = target.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".lock"))
                    && uuid(stem)
                {
                    let at = std::fs::metadata(&target).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
                    if held.as_ref().is_none_or(|(was, _)| at >= *was) {
                        held = Some((at, stem.to_owned()));
                    }
                }
            }
        }
        if let Some((_, id)) = held {
            sid = Some(id);
            confidence = "lock";
        }
    }

    if sid.is_none() && cli == "codex" {
        let codex_sessions = places.codex.join("sessions");
        for &(p, _) in agent_pids {
            let Ok(rd) = std::fs::read_dir(format!("/proc/{p}/fd")) else { continue };
            for entry in rd.flatten() {
                let Ok(t) = std::fs::read_link(entry.path()) else { continue };
                if t.extension().is_some_and(|ex| ex == "jsonl")
                    && t.starts_with(&codex_sessions)
                    && let Some(stem) = t.file_stem().and_then(|s| s.to_str())
                    && stem.len() >= 36
                {
                    let maybe = &stem[stem.len() - 36..];
                    if uuid(maybe) {
                        sid = Some(maybe.to_owned());
                        confidence = "open";
                        break;
                    }
                }
            }
            if sid.is_some() {
                break;
            }
        }
    }

    // 3. Explicit CLI argv session id (`--resume`, `--session-id`, `--conversation`), skipping if forked!
    let is_fork_argv = args.iter().any(|a| a == "--fork-session" || a == "fork");
    if sid.is_none()
        && !is_fork_argv
        && let Some(a_sid) = argv_session(cli, args)
    {
        sid = Some(a_sid);
        confidence = "argv";
    }

    // 4. Caller-known session ID (when not superseded by surer record/open evidence).
    if sid.is_none()
        && let Some(ks) = known_sid.filter(|s| !s.is_empty())
    {
        sid = Some(ks.to_owned());
        confidence = "known";
    }

    if let Some(tp) = known_transcript.filter(|s| !s.is_empty()) {
        let p = PathBuf::from(tp);
        // A folder name or a launch timestamp can contain the ID, too.
        // A Codex rollout ends with its own conversation ID.
        let matches_sid = sid.as_deref().is_none_or(|s| {
            if cli == "codex" {
                p.file_stem().and_then(|stem| stem.to_str()).is_some_and(|stem| stem == s || stem.strip_suffix(s).is_some_and(|prefix| prefix.ends_with('-')))
            } else {
                tp.contains(s)
            }
        });
        if p.exists() && matches_sid {
            return (sid, Some(p), confidence);
        }
    }

    let transcript = match cli {
        "claude" => {
            let proj = places.claude.join("projects").join(project_name(cwd));
            // (Its own, by its record or its command line, or none: the
            // newest written in its folder since it started may be any
            // other session's there. A child with no conversation yet
            // was shown the lead's own last message as its own,
            // 2026-11-26.)
            sid.as_ref().map(|id| proj.join(format!("{id}.jsonl"))).filter(|p| p.exists())
        }
        // A shared Codex server lists open threads by folder. Even a
        // single result can belong to another pane in this checkout.
        // Look up a file only for a conversation this child identified.
        "codex" => sid.as_ref().and_then(|id| rollouts.get_or_insert_with(|| codex_rollouts(places)).get(id)).filter(|p| p.exists()).cloned(),
        "agy" => {
            // (Its own, by the lock it holds or its command line, or
            // none until it has one: the newest written since it
            // started is, as often as not, another agy's.)
            sid.as_ref().map(|id| places.agy_brain().join(id).join(".system_generated/logs/transcript.jsonl")).filter(|p| p.exists())
        }
        _ => None,
    };

    (sid, transcript, confidence)
}

struct TranscriptInspection {
    state: &'static str,
    last_message: Option<String>,
    error: Option<String>,
    pending_tool: Option<PendingToolInfo>,
    pending_tools: Vec<PendingToolInfo>,
    /// When the last turn in the file began, by the file's own word
    /// (Claude Code: the time on the person's last message; Codex: on
    /// its last `task_started`): what tells this turn from the one
    /// before it in a conversation taken up again. None where the file
    /// doesn't say, or the turn's beginning is further back than what
    /// is read of the file.
    turn_started_ms: Option<u64>,
    codex_turn: Option<String>,
    awaiting_claude_answer: bool,
}

/// A time as the agents write it in their files ("2026-11-27T13:04:34.832Z",
/// in UTC), in milliseconds since 1970.
fn iso_ms(s: &str) -> Option<u64> {
    // (In UTC and said so, as both write it. A time with an offset of
    // its own, "13:00:00+01:00", read as UTC would be hours out, and a
    // turn of before would pass for one since: not read at all. A code
    // review, 2026-11-27.)
    let (date, time) = s.trim().strip_suffix('Z')?.split_once('T')?;
    let mut d = date.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let (hms, frac) = time.split_once('.').unwrap_or((time, "0"));
    let mut t = hms.split(':').map(|p| p.parse::<i64>().ok());
    let (h, min, sec) = (t.next()??, t.next()??, t.next()??);
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) || !(0..24).contains(&h) || !(0..60).contains(&min) || !(0..61).contains(&sec) || y < 1970 {
        return None;
    }
    let ms: i64 = format!("{:0<3}", frac.chars().take(3).collect::<String>()).parse().ok()?;
    // (Days from 1970 to a date: the civil-from-days rule, the other way.)
    let (y, m) = if m <= 2 { (y - 1, m + 12) } else { (y, m) };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * (m - 3) + 2) / 5 + day - 719_469;
    u64::try_from(((days * 24 + h) * 60 + min) * 60_000 + sec * 1000 + ms).ok()
}

/// One cursor per live worker. Keep only a location and file identity,
/// never a prompt or an answer. Only the file reader locks this.
pub(crate) type TranscriptReader = std::sync::Arc<std::sync::Mutex<TranscriptCursor>>;

#[derive(Default)]
pub(crate) struct TranscriptCursor {
    previous: Option<TranscriptPosition>,
    #[cfg(test)]
    bytes_read: usize,
}

struct TranscriptPosition {
    identity: (u64, u64),
    length: u64,
    unfinished: usize,
    changed: (i64, i64),
    edges: u64,
    // None also records useful evidence. An older Codex rollout can
    // contain completions but no task_started records at all.
    marker: Option<(u64, usize)>,
}

impl TranscriptCursor {
    fn read_at(&mut self, file: &File, bytes: &mut [u8], offset: u64) -> io::Result<()> {
        use std::os::unix::fs::FileExt as _;
        file.read_exact_at(bytes, offset)?;
        #[cfg(test)]
        {
            self.bytes_read += bytes.len();
        }
        Ok(())
    }

    // Check both ends of the previous contents before trusting an append.
    fn edges(&mut self, file: &File, length: u64) -> Option<u64> {
        use std::hash::Hasher as _;
        let mut bytes = [0; 256];
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        self.read_at(file, &mut bytes, 0).ok()?;
        hash.write(&bytes);
        let from = length.checked_sub(bytes.len() as u64)?;
        self.read_at(file, &mut bytes, from).ok()?;
        hash.write(&bytes);
        Some(hash.finish())
    }
}

/// Keep the last 512 KiB for messages and tools. If a large tool
/// result displaced the start of the turn, look back for that one
/// record. Carry a split line between pages only while it can fit.
fn transcript_rows(path: &Path, starts_turn: fn(&Value) -> bool, cursor: &mut TranscriptCursor) -> Vec<Value> {
    const PAGE: usize = 512 * 1024;
    let Ok(file) = File::open(path) else { return Vec::new() };
    let Ok(meta) = file.metadata() else { return Vec::new() };
    use std::os::unix::fs::MetadataExt as _;
    let identity = (meta.dev(), meta.ino());
    let changed = (meta.ctime(), meta.ctime_nsec());
    let length = meta.len();
    let previous = cursor
        .previous
        .take()
        .filter(|old| old.identity == identity && (length > old.length || (length == old.length && old.changed == changed)) && cursor.edges(&file, old.length) == Some(old.edges));
    // A write can split a task_started row. Include its prefix in the
    // next search. If a whole page held no newline, the first bytes of
    // that page belong to an oversized row and cannot start a record.
    let floor = previous.as_ref().map_or(0, |old| old.length - old.unfinished as u64);
    let boundary = previous.as_ref().is_some_and(|old| old.unfinished < PAGE);
    let mut unfinished = 0;
    let mut marker = None;
    let mut end = length;
    let mut page = Vec::new();
    let mut rows = Vec::new();
    while end > 0 {
        // Always read the current tail. A later page need only reach
        // the last newline seen by this worker.
        let tail = end == length;
        let start = end.saturating_sub(PAGE as u64).max(if tail { 0 } else { floor });
        let n = (end - start) as usize;
        let prefix = page.iter().take(PAGE).position(|&ch| ch == b'\n').unwrap_or(page.len().min(PAGE));
        page.resize(n + prefix, 0);
        page.copy_within(..prefix, n);
        if cursor.read_at(&file, &mut page[..n], start).is_err() {
            return rows;
        }
        if tail {
            unfinished = page.iter().rev().take_while(|&&byte| byte != b'\n').count();
        }
        let whole = start == 0 || (start == floor && boundary);
        let mut at = start;
        let mut earlier = None;
        for line in page.split(|&ch| ch == b'\n') {
            let offset = at;
            at += line.len() as u64 + 1;
            if (offset == start && !whole) || line.is_empty() || line.len() > PAGE {
                continue;
            }
            let Ok(row) = serde_json::from_slice::<Value>(line) else { continue };
            if starts_turn(&row) {
                marker = Some((offset, line.len()));
                if !tail {
                    earlier = Some(row);
                    continue;
                }
            }
            if tail {
                rows.push(row);
            }
        }
        if let Some(row) = earlier {
            rows.insert(0, row);
        }
        if marker.is_some() {
            break;
        }
        if start <= floor {
            if let Some((offset, size)) = previous.as_ref().and_then(|old| old.marker) {
                let mut bytes = vec![0; size];
                if cursor.read_at(&file, &mut bytes, offset).is_ok()
                    && let Ok(row) = serde_json::from_slice::<Value>(&bytes)
                    && starts_turn(&row)
                {
                    rows.insert(0, row);
                    marker = Some((offset, size));
                } else {
                    // The file was rewritten underneath an apparent append.
                    // With the old position discarded, locate the turn again.
                    return transcript_rows(path, starts_turn, cursor);
                }
            }
            break;
        }
        end = start;
    }
    if length > PAGE as u64
        && let Some(edges) = cursor.edges(&file, length)
        && let Ok(now) = file.metadata()
        && now.len() == length
        && (now.ctime(), now.ctime_nsec()) == changed
    {
        cursor.previous = Some(TranscriptPosition { identity, length, unfinished, changed, edges, marker });
    } else {
        // Another write raced this read. A later pass will revalidate
        // the last stable position against the file before using it.
        cursor.previous = previous;
    }
    rows
}

fn claude_turn_start(v: &Value) -> bool {
    v["type"].as_str() == Some("user")
        && !v["isMeta"].as_bool().unwrap_or(false)
        && !v.pointer("/message/content").and_then(Value::as_array).is_some_and(|parts| !parts.is_empty() && parts.iter().all(|p| p["type"].as_str() == Some("tool_result")))
        // (What Claude Code writes in their name *begins* so. A
        // person's own message that speaks of such a tag,
        // "Explain <command-name> in this transcript", is theirs.)
        && !extract_claude_text(v).is_some_and(|t| t.trim_start().starts_with("<local-command-") || t.trim_start().starts_with("<command-name>"))
}

fn inspect_claude_transcript(path: &Path) -> TranscriptInspection {
    inspect_claude_with_cursor(path, &mut TranscriptCursor::default())
}

fn inspect_claude_with_cursor(path: &Path, cursor: &mut TranscriptCursor) -> TranscriptInspection {
    let parsed = transcript_rows(path, claude_turn_start, cursor);
    let mut state: &'static str = "unknown";
    let mut error: Option<String> = None;
    let mut pending_tools: Vec<PendingToolInfo> = Vec::new();
    let mut completed_tool_ids: HashSet<String> = HashSet::new();

    // Track completed tool_use_ids from user tool_result entries.
    for v in &parsed {
        if v["type"].as_str() == Some("user")
            && let Some(arr) = v.pointer("/message/content").and_then(Value::as_array)
        {
            for item in arr {
                if item["type"].as_str() == Some("tool_result")
                    && let Some(tid) = item["tool_use_id"].as_str()
                {
                    completed_tool_ids.insert(tid.to_owned());
                }
            }
        }
    }

    // When the last turn began: the time on the person's last message
    // (not on what a tool gave back, which is written as theirs too, nor
    // on what Claude Code writes of itself in their name).
    let turn_start = parsed.iter().rposition(claude_turn_start);
    let turn_started_ms = turn_start.and_then(|at| parsed[at]["timestamp"].as_str()).and_then(iso_ms);

    // Determine tail state, error, and any uncompleted pending tool_use by scanning backwards.
    // (What tools gave back, a line of its own, is passed over to the calls
    // that asked for it: one call's result beside a question still asked is
    // no end of the waiting, and every line of a message, by its id, has its
    // calls in it. Astra, round 1: a sibling's result was read as at work,
    // the question beside it never seen.)
    let mut results_since = false;
    for (at, v) in parsed.iter().enumerate().rev() {
        let ty = v["type"].as_str().unwrap_or("");
        match ty {
            "api-request-blob"
            | "api-request-shape"
            | "attachment"
            | "data-flow-records"
            | "data-flow-incomplete"
            | "progress"
            | "last-prompt"
            | "custom-title"
            | "agent-name"
            | "mode"
            | "permission-mode"
            | "session-owner"
            | "atis-latch"
            | "file-history-snapshot"
            | "file-history-delta"
            | "tools-used"
            | "derived-from"
            | "cost-state"
            | "queue-operation" => continue,
            "api-request" => {
                if state == "unknown" {
                    state = "working";
                }
                break;
            }
            "system" => {
                let sub = v["subtype"].as_str().unwrap_or("");
                if sub == "api_error" || v.get("error").is_some_and(|e| !e.is_null()) {
                    state = "error";
                    error =
                        v["error"].as_str().or_else(|| v.pointer("/error/message").and_then(Value::as_str)).or_else(|| v["content"].as_str()).map(str::to_owned).or_else(|| Some("API Error".into()));
                    break;
                }
            }
            "user" => {
                if v.pointer("/message/content").and_then(Value::as_array).is_some_and(|parts| !parts.is_empty() && parts.iter().all(|p| p["type"].as_str() == Some("tool_result"))) {
                    results_since = true;
                    continue;
                }
                let raw_txt = extract_claude_text(v).unwrap_or_default();
                let is_meta = v["isMeta"].as_bool().unwrap_or(false) || raw_txt.contains("<local-command-") || raw_txt.contains("<command-name>");
                if raw_txt.contains("[Request interrupted by user") {
                    state = "aborted";
                } else if is_meta {
                    state = "idle";
                } else {
                    state = "working";
                }
                break;
            }
            "assistant" => {
                if v["isApiErrorMessage"].as_bool().unwrap_or(false) {
                    state = "error";
                    error = extract_claude_text(v).or_else(|| Some("API Error".into()));
                    break;
                }
                if pending_tools.is_empty() {
                    let mid = v.pointer("/message/id").and_then(Value::as_str);
                    let lines: Vec<&Value> = match mid {
                        Some(m) => parsed[..=at].iter().filter(|c| c["type"].as_str() == Some("assistant") && c.pointer("/message/id").and_then(Value::as_str) == Some(m)).collect(),
                        None => vec![v],
                    };
                    for b in lines.iter().filter_map(|l| l.pointer("/message/content").and_then(Value::as_array)).flatten() {
                        if b["type"].as_str() == Some("tool_use") {
                            let tid = b["id"].as_str().unwrap_or("");
                            let seen = !tid.is_empty() && pending_tools.iter().any(|t| t.id.as_deref() == Some(tid));
                            if !seen && (tid.is_empty() || !completed_tool_ids.contains(tid)) {
                                let tool = b["name"].as_str().unwrap_or("tool").to_owned();
                                let input = b.get("input").cloned();
                                let command = input.as_ref().and_then(|i| i["command"].as_str().or_else(|| i["file_path"].as_str()).or_else(|| i["path"].as_str())).map(str::to_owned);
                                pending_tools.push(PendingToolInfo { id: (!tid.is_empty()).then(|| tid.to_owned()), tool, command, arguments: input });
                            }
                        }
                    }
                }
                let asks_user = pending_tools.iter().any(|t| olo_rex_link::agents::state::is_question_tool(&t.tool));
                match v.pointer("/message/stop_reason").and_then(Value::as_str) {
                    Some("end_turn" | "stop_sequence" | "max_tokens") if !results_since => {
                        state = "done";
                        break;
                    }
                    // (Its calls made, what came back of them passed over: a
                    // question still asked waits, the rest is at work.)
                    Some("tool_use") => {
                        state = if asks_user { "waiting" } else { "working" };
                        break;
                    }
                    _ if results_since => {
                        state = if asks_user { "waiting" } else { "working" };
                        break;
                    }
                    _ => {
                        state = "working";
                        break;
                    }
                }
            }
            _ => continue,
        }
    }
    // (Results with no call of theirs in what was read: at work on them.)
    if state == "unknown" && results_since {
        state = "working";
    }

    // Extract complete last assistant text message (combining chunks that share the final message.id).
    let mut last_msg_id: Option<String> = None;
    let mut parts: Vec<String> = Vec::new();
    for v in parsed.iter().rev() {
        if v["type"].as_str() != Some("assistant") || v["isApiErrorMessage"].as_bool().unwrap_or(false) {
            if !parts.is_empty() {
                break;
            }
            continue;
        }
        let mid = v.pointer("/message/id").and_then(Value::as_str).map(str::to_owned);
        if let Some(ref want) = last_msg_id
            && mid.as_deref() != Some(want.as_str())
        {
            break;
        }
        if let Some(txt) = extract_claude_text(v) {
            if last_msg_id.is_none() {
                last_msg_id = mid;
            }
            parts.push(txt);
            if last_msg_id.is_none() {
                break;
            }
        }
    }
    parts.reverse();
    let last_message = (!parts.is_empty()).then(|| parts.join("\n"));

    // An API request or a partial response can follow the tool result
    // before the final record. Only look back through the current turn.
    let awaiting_claude_answer =
        state == "working" && parsed[turn_start.unwrap_or(0)..].iter().rev().any(|v| v["type"] == "assistant" && v.pointer("/message/stop_reason").and_then(Value::as_str) == Some("tool_use"));
    let pending_tool = pending_tools.first().cloned();
    TranscriptInspection { state, last_message, error, pending_tool, pending_tools, turn_started_ms, codex_turn: None, awaiting_claude_answer }
}

fn extract_claude_text(v: &Value) -> Option<String> {
    if let Some(s) = v.pointer("/message/content").and_then(Value::as_str) {
        let t = s.trim();
        return (!t.is_empty()).then(|| t.to_owned());
    }
    let arr = v.pointer("/message/content").and_then(Value::as_array)?;
    let mut chunks = Vec::new();
    for b in arr {
        if b["type"].as_str() == Some("text")
            && let Some(s) = b["text"].as_str()
            && !s.trim().is_empty()
        {
            chunks.push(s.trim().to_owned());
        }
    }
    (!chunks.is_empty()).then(|| chunks.join("\n"))
}

fn inspect_agy_transcript(path: &Path) -> TranscriptInspection {
    inspect_agy_watching(path, |_| {})
}

/// Antigravity can append a long answer while its compact transcript
/// stays unchanged. Use the same file for the watch and both length
/// checks around a send.
pub(crate) fn agy_full_transcript(path: &Path) -> Option<(PathBuf, std::fs::Metadata)> {
    let full = path.with_file_name("transcript_full.jsonl");
    let meta = std::fs::metadata(&full).ok()?;
    meta.is_file().then_some((full, meta))
}

fn inspect_agy_watching(path: &Path, before_read: impl FnOnce(&Path)) -> TranscriptInspection {
    let full = agy_full_transcript(path);
    let read_path = full.as_ref().map_or(path, |(p, _)| p.as_path());
    before_read(read_path);
    let tail = read_tail_text(read_path, 512 * 1024);

    let mut state: &'static str = "unknown";
    let mut last_message: Option<String> = None;
    let mut error: Option<String> = None;
    let mut pending_tools: Vec<PendingToolInfo> = Vec::new();
    let mut pending_count = 0usize;

    for line in tail.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else { continue };
        let ty = v["type"].as_str().unwrap_or("");
        if matches!(ty, "" | "SYSTEM_MESSAGE" | "CHECKPOINT") {
            continue;
        }
        let st = v["status"].as_str().unwrap_or("").to_ascii_uppercase();
        match ty {
            "USER_INPUT" => {
                state = "working";
                pending_count = 0;
                pending_tools.clear();
                error = None;
            }
            "PLANNER_RESPONSE" => {
                if let Some(txt) = v["modified_response"].as_str().or_else(|| v["response"].as_str()).or_else(|| v["content"].as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                    last_message = Some(txt.to_owned());
                }
                if let Some(calls) = v["tool_calls"].as_array()
                    && !calls.is_empty()
                {
                    pending_count = calls.len();
                    let asking = calls.iter().any(|c| c["name"].as_str().is_some_and(olo_rex_link::agents::state::is_question_tool));
                    pending_tools.clear();
                    for call in calls {
                        let id = ["id", "toolCallId", "tool_call_id", "call_id"].iter().find_map(|k| call[*k].as_str()).filter(|s| !s.is_empty()).map(str::to_owned);
                        let tool = call["name"].as_str().unwrap_or("tool").to_owned();
                        let args = call.get("arguments").cloned().or_else(|| call.get("args").cloned());
                        let command = args.as_ref().and_then(|a| {
                            a.as_str()
                                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                .unwrap_or_else(|| a.clone())
                                .get("CommandLine")
                                .or_else(|| a.get("command"))
                                .or_else(|| a.get("Path"))
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        });
                        pending_tools.push(PendingToolInfo { id, tool, command, arguments: args });
                    }
                    state = if asking { "waiting" } else { "working" };
                } else if st == "ERROR" || st == "FAILED" {
                    state = "error";
                    error = v["error"].as_str().map(str::to_owned).or_else(|| Some("Antigravity turn failed".into()));
                } else {
                    pending_count = 0;
                    pending_tools.clear();
                    state = "done";
                }
            }
            "GENERIC" | "TOOL_RESPONSE" => {
                if st != "RUNNING" {
                    // (The call it answers: by the call's own id where it names
                    // one (never a record's id of its own), else by its tool's
                    // name, else, said nothing of, the next in their order, the
                    // CLI running them one after another. One that names a call
                    // no longer waiting, or none that ever was, answers nothing:
                    // Astra, round 2, such a one took the question's place.)
                    let call = ["toolCallId", "tool_call_id", "call_id"]
                        .iter()
                        .find_map(|k| v[*k].as_str())
                        .or_else(|| ["id", "toolCallId", "tool_call_id", "call_id"].iter().find_map(|k| v["tool_call"][*k].as_str()))
                        .filter(|s| !s.is_empty());
                    let name = ["name", "tool_name", "toolName"].iter().find_map(|k| v[*k].as_str()).filter(|s| !s.is_empty());
                    let answered = match (call, name) {
                        (Some(id), _) => pending_tools.iter().position(|t| t.id.as_deref() == Some(id)),
                        (None, Some(n)) => pending_tools.iter().position(|t| t.tool == n),
                        (None, None) => (!pending_tools.is_empty()).then_some(0),
                    };
                    if let Some(at) = answered {
                        pending_tools.remove(at);
                        pending_count = pending_count.saturating_sub(1);
                    }
                    if pending_count == 0 {
                        pending_tools.clear();
                    }
                }
                // (At work, or waiting while a question it asked is still
                // open, a call beside it running or done: round 2.)
                state = if pending_tools.iter().any(|t| olo_rex_link::agents::state::is_question_tool(&t.tool)) { "waiting" } else { "working" };
            }
            "ERROR" | "API_ERROR" => {
                state = "error";
                error = v["message"].as_str().or_else(|| v["error"].as_str()).map(str::to_owned).or_else(|| Some("API Error".into()));
            }
            _ => {}
        }
    }

    let pending_tool = pending_tools.first().cloned();
    TranscriptInspection { state, last_message, error, pending_tool, pending_tools, turn_started_ms: None, codex_turn: None, awaiting_claude_answer: false }
}

/// A queued prompt can begin before Rex sees the preceding turn rest.
/// Follow the first start after the request independently of the latest
/// turn shown by `status`. Each read resumes at the last complete row.
#[derive(Default)]
pub(crate) struct CodexQueue {
    file: PathBuf,
    offset: u64,
    first: Option<String>,
    completed: Option<CodexAnswer>,
}

#[derive(Clone)]
pub(crate) struct CodexAnswer {
    pub id: String,
    pub message: Option<String>,
    pub error: Option<String>,
}

impl CodexQueue {
    pub(crate) fn before_next(&mut self, path: &Path, from_ms: u64, initial_len: Option<u64>) -> io::Result<Option<CodexAnswer>> {
        use std::io::{BufRead as _, BufReader};
        const PAGE: u64 = 512 * 1024;
        let mut file = BufReader::new(File::open(path)?);
        let length = file.get_ref().metadata()?.len();
        let mut row = Vec::new();
        if self.file != path || self.offset > length {
            let mut offset = initial_len.filter(|&n| n <= length).unwrap_or(0);
            // Resuming a conversation can mean years of history. Search
            // backwards to a row before the request, then read forward.
            if offset == 0 {
                let mut span = PAGE;
                while span < length {
                    file.seek(SeekFrom::Start(length - span))?;
                    file.skip_until(b'\n')?;
                    let at = file.stream_position()?;
                    row.clear();
                    (&mut file).take(PAGE).read_until(b'\n', &mut row)?;
                    if serde_json::from_slice::<Value>(&row).ok().and_then(|r| r["timestamp"].as_str().and_then(iso_ms)).is_some_and(|ms| ms < from_ms) {
                        offset = at;
                        break;
                    }
                    span = span.saturating_mul(2);
                }
            }
            *self = Self { file: path.to_owned(), offset, ..Self::default() };
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut input = file.take(length - self.offset);
        while input.limit() != 0 {
            row.clear();
            let n = (&mut input).take(PAGE).read_until(b'\n', &mut row)?;
            if n == 0 {
                break;
            }
            if !row.ends_with(b"\n") {
                if input.limit() == 0 {
                    break;
                }
                // Skip an oversized tool result without buffering it.
                input.skip_until(b'\n')?;
                self.offset = length - input.limit();
                continue;
            }
            self.offset = length - input.limit();
            let Ok(r) = serde_json::from_slice::<Value>(&row) else { continue };
            if r["type"] != "event_msg" {
                continue;
            }
            let p = &r["payload"];
            let Some(id) = p["turn_id"].as_str().filter(|s| !s.is_empty()) else { continue };
            match p["type"].as_str() {
                Some("task_started") if r["timestamp"].as_str().and_then(iso_ms).is_some_and(|ms| ms >= from_ms) => {
                    if let Some(first) = &self.first {
                        if first != id && self.completed.is_some() {
                            return Ok(self.completed.clone());
                        }
                    } else {
                        self.first = Some(id.to_owned());
                    }
                }
                Some("task_complete" | "task_failed") if self.first.as_deref() == Some(id) && self.completed.is_none() => {
                    let failed = p["type"] == "task_failed" || !p["error"].is_null();
                    self.completed = Some(CodexAnswer {
                        id: id.to_owned(),
                        message: p["last_agent_message"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned),
                        error: failed.then(|| p["error"]["message"].as_str().or_else(|| p["error"].as_str()).or_else(|| p["message"].as_str()).unwrap_or("the turn failed").to_owned()),
                    });
                }
                _ => {}
            }
        }
        Ok(None)
    }
}

fn inspect_codex_transcript(path: &Path) -> TranscriptInspection {
    inspect_codex_with_cursor(path, &mut TranscriptCursor::default())
}

fn inspect_codex_with_cursor(path: &Path, cursor: &mut TranscriptCursor) -> TranscriptInspection {
    let parsed = transcript_rows(path, |v| v["type"] == "event_msg" && v["payload"]["type"] == "task_started", cursor);
    let mut state: &'static str = "unknown";
    let mut last_message: Option<String> = None;
    let mut error: Option<String> = None;
    let mut pending_tools: Vec<PendingToolInfo> = Vec::new();
    let mut completed_calls: HashSet<String> = HashSet::new();

    for v in &parsed {
        if v["type"].as_str() == Some("response_item") {
            let p = &v["payload"];
            if matches!(p["type"].as_str(), Some("function_call_output" | "custom_tool_call_output"))
                && let Some(cid) = p["call_id"].as_str()
            {
                completed_calls.insert(cid.to_owned());
            }
            if p["type"].as_str() == Some("message")
                && p["role"].as_str() == Some("assistant")
                && let Some(arr) = p["content"].as_array()
            {
                let texts: Vec<&str> = arr.iter().filter_map(|c| c["text"].as_str()).collect();
                if !texts.is_empty() {
                    last_message = Some(texts.join("\n"));
                }
            }
        } else if v["type"].as_str() == Some("event_msg") {
            let p = &v["payload"];
            if p["type"].as_str() == Some("agent_message")
                && let Some(m) = p["message"].as_str().filter(|s| !s.trim().is_empty())
            {
                last_message = Some(m.trim().to_owned());
            } else if p["type"].as_str() == Some("task_complete")
                && let Some(m) = p["last_agent_message"].as_str().filter(|s| !s.trim().is_empty())
            {
                // (A turn's end names its last words itself.)
                last_message = Some(m.trim().to_owned());
            } else if p["type"].as_str() == Some("task_started") {
                // (A turn's words are its own: one that ends with none,
                // or is cut short, has none, not the turn before's. A
                // code review, 2026-11-27: "a silent turn can succeed
                // with a previous turn's text".)
                last_message = None;
            }
        }
    }

    // When the last turn began: the time on its last `task_started`.
    let start = parsed.iter().rev().find(|v| v["type"].as_str() == Some("event_msg") && v["payload"]["type"].as_str() == Some("task_started"));
    let turn_started_ms = start.and_then(|v| v["timestamp"].as_str()).and_then(iso_ms);
    let mut codex_turn = start.and_then(|v| v["payload"]["turn_id"].as_str());

    // Collect all uncompleted function calls in order for H14 screen-matching.
    for v in &parsed {
        if v["type"].as_str() == Some("response_item") {
            let p = &v["payload"];
            if matches!(p["type"].as_str(), Some("function_call" | "custom_tool_call")) {
                let cid = p["call_id"].as_str().unwrap_or("");
                if cid.is_empty() || !completed_calls.contains(cid) {
                    let tool = p["name"].as_str().unwrap_or("tool").to_owned();
                    let args_val = p["arguments"].as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()).or_else(|| p.get("arguments").cloned());
                    let command = args_val.as_ref().and_then(|a| a["cmd"].as_str().or_else(|| a["command"].as_str())).map(str::to_owned);
                    pending_tools.push(PendingToolInfo { id: (!cid.is_empty()).then(|| cid.to_owned()), tool, command, arguments: args_val });
                }
            }
        }
    }

    for v in parsed.iter().rev() {
        match v["type"].as_str().unwrap_or("") {
            "event_msg" => {
                let p = &v["payload"];
                match p["type"].as_str().unwrap_or("") {
                    "task_failed" | "error" => {
                        state = "error";
                        error = p["message"].as_str().or_else(|| p["error"].as_str()).map(str::to_owned);
                        break;
                    }
                    "exec_approval_request" | "apply_patch_approval_request" | "request_user_input" => {
                        state = "waiting";
                        break;
                    }
                    "task_complete" => {
                        // A long tool result can push the start out of the tail.
                        codex_turn = p["turn_id"].as_str().or(codex_turn);
                        // (Codex 0.172 ends a turn that failed, a refused
                        // request or a stream cut short past its retries,
                        // with `task_complete` too, the error in it: read
                        // as done, with no error. A second investigator,
                        // with the real Codex, 2026-11-27.)
                        if let Some(failed) = p.get("error").filter(|e| !e.is_null()) {
                            state = "error";
                            error = failed["message"].as_str().or_else(|| failed.as_str()).map(str::to_owned).or_else(|| Some("the turn failed".into()));
                        } else {
                            state = "done";
                        }
                        break;
                    }
                    "turn_aborted" => {
                        state = "aborted";
                        break;
                    }
                    "task_started" => {
                        state = "working";
                        break;
                    }
                    _ => {}
                }
            }
            "response_item" => {
                let p = &v["payload"];
                match p["type"].as_str().unwrap_or("") {
                    "function_call" | "custom_tool_call" => {
                        let cid = p["call_id"].as_str().unwrap_or("");
                        if cid.is_empty() || !completed_calls.contains(cid) {
                            state = "working";
                            break;
                        }
                    }
                    "message" if p["role"].as_str() == Some("user") => {
                        state = "working";
                        break;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    let pending_tool = pending_tools.first().cloned();
    let codex_turn = codex_turn.filter(|id| !id.is_empty() && id.len() <= 256).map(str::to_owned);
    TranscriptInspection { state, last_message, error, pending_tool, pending_tools, turn_started_ms, codex_turn, awaiting_claude_answer: false }
}

fn run_inspect() -> i32 {
    let mut input = String::new();
    if io::stdin().read_to_string(&mut input).is_err() {
        println!("{}", json!({ "ok": false, "error": "failed to read stdin" }));
        return 1;
    }
    let req: InspectBatchRequest = match serde_json::from_str(input.trim()) {
        Ok(r) => r,
        Err(e) => {
            println!("{}", json!({ "ok": false, "error": format!("invalid json: {e}") }));
            return 2;
        }
    };
    println!("{}", json!({ "ok": true, "items": inspect_items(&req.items) }));
    0
}

/// Each child's agent as this host has it now: its process, the
/// conversation it is in and where that is written, its last message
/// whole, the tool call it waits on, the programs it runs. One pass over
/// `/proc` for all of them.
pub(crate) fn inspect_items(items: &[InspectItemRequest]) -> Vec<InspectItemResult> {
    inspect_watching(items, false, |_| None)
}

/// The service can first learn the file's name during this inspection.
/// Give it the actual path before the read so a later write wakes it.
pub(crate) fn inspect_watching(items: &[InspectItemRequest], verify_own_run: bool, mut before_read: impl FnMut(Option<&Path>) -> Option<TranscriptReader>) -> Vec<InspectItemResult> {
    inspect_processes(items, Places::here(), |cli, path| read_for_worker(cli, path, &mut before_read), subtree_procs, all_procs_stat, verify_own_run)
}

/// A mock service has a private rollout directory and no host daemon.
/// Its explicitly named transcripts must be in the same fixture.
#[cfg(test)]
pub(crate) fn inspect_fixture(mut items: Vec<InspectItemRequest>, dir: &Path, mut before_read: impl FnMut(Option<&Path>) -> Option<TranscriptReader>) -> Vec<InspectItemResult> {
    let places = Places { home: dir.to_owned(), claude: dir.join("claude"), codex: dir.join("codex") };
    for item in &mut items {
        // A mock pane has no live process. Use the same transcript-only
        // lookup as a closed pane, even if its pid happens to exist.
        item.exited = true;
        item.known_transcript = item.known_transcript.take().filter(|p| Path::new(p).starts_with(dir));
    }
    inspect_items_with(&items, places, |cli, path| {
        let path = path.filter(|p| p.starts_with(dir));
        read_for_worker(cli, path, &mut before_read)
    })
}

fn read_for_worker(cli: &str, path: Option<&Path>, before_read: impl FnOnce(Option<&Path>) -> Option<TranscriptReader>) -> TranscriptInspection {
    if let ("agy", Some(path)) = (cli, path) {
        return inspect_agy_watching(path, |file| {
            before_read(Some(file));
        });
    }
    if let (Some(path), Some(reader)) = (path, before_read(path)) {
        let mut cursor = reader.lock().unwrap_or_else(|e| e.into_inner());
        match cli {
            "claude" => return inspect_claude_with_cursor(path, &mut cursor),
            "codex" => return inspect_codex_with_cursor(path, &mut cursor),
            _ => {}
        }
    }
    read_transcript(cli, path)
}

fn read_transcript(cli: &str, path: Option<&Path>) -> TranscriptInspection {
    match (cli, path) {
        ("claude", Some(p)) => inspect_claude_transcript(p),
        ("agy", Some(p)) => inspect_agy_transcript(p),
        ("codex", Some(p)) => inspect_codex_transcript(p),
        _ => TranscriptInspection {
            state: "unknown",
            last_message: None,
            error: None,
            pending_tool: None,
            pending_tools: Vec::new(),
            turn_started_ms: None,
            codex_turn: None,
            awaiting_claude_answer: false,
        },
    }
}

#[cfg(test)]
fn inspect_items_with(items: &[InspectItemRequest], places: Places, read: impl FnMut(&str, Option<&Path>) -> TranscriptInspection) -> Vec<InspectItemResult> {
    inspect_processes(items, places, read, subtree_procs, all_procs_stat, false)
}

fn inspect_processes(
    items: &[InspectItemRequest],
    places: Places,
    mut read: impl FnMut(&str, Option<&Path>) -> TranscriptInspection,
    subtree_procs: impl Fn(i32) -> Option<Vec<Proc>>,
    all_procs_stat: impl Fn() -> Vec<Proc>,
    verify_own_run: bool,
) -> Vec<InspectItemResult> {
    use std::cell::LazyCell;

    fn build_index(procs: &[Proc]) -> (HashMap<i32, &Proc>, HashMap<i32, Vec<&Proc>>) {
        let by_pid: HashMap<i32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
        let mut by_ppid: HashMap<i32, Vec<&Proc>> = HashMap::new();
        for p in procs {
            by_ppid.entry(p.ppid).or_default().push(p);
        }
        (by_pid, by_ppid)
    }

    // On a kernel without task/*/children, share one index per phase
    // across the batch. Most calls only need the pane's own subtree.
    let global_procs = LazyCell::new(&all_procs_stat);
    let global_index = LazyCell::new(|| build_index(&global_procs));
    let mut rollouts = None;

    // Phase 1: locate each agent process (walking only `shell_pid`'s subtree
    // when known), resolve its session/transcript, and read its transcript.
    struct Pending<'a> {
        item: &'a InspectItemRequest,
        process: Option<(i32, u64)>,
        codex_home: PathBuf,
        cli_session_id: Option<String>,
        session_confidence: &'static str,
        transcript_path: Option<PathBuf>,
        inspected: TranscriptInspection,
    }
    let mut pending = Vec::with_capacity(items.len());
    for item in items {
        let (process, proc_cwd, args, agent_pids) = if item.exited {
            (None, String::new(), Vec::new(), Vec::new())
        } else {
            let local = if item.shell_pid > 0 { subtree_procs(item.shell_pid) } else { None };
            let index = local.as_deref().map(build_index);
            let (by_pid, by_ppid) = index.as_ref().unwrap_or_else(|| &global_index);
            match find_agent_proc(item, by_pid, by_ppid) {
                Some((p, args, pids)) => (Some((p.pid, p.start_ticks)), read_cwd(p.pid), args, pids),
                None => (None, String::new(), Vec::new(), Vec::new()),
            }
        };
        let pid = process.map(|(pid, _)| pid);
        let cwd = if !proc_cwd.is_empty() { proc_cwd } else { item.cwd.clone() };
        let item_places = places_for_pid(pid, &places);
        let mut item_rollouts = None;
        let active_rollouts = if item_places.codex != places.codex { &mut item_rollouts } else { &mut rollouts };

        let (cli_session_id, transcript_path, session_confidence) = resolve_session_and_transcript(
            &item_places,
            &item.cli,
            &agent_pids,
            &cwd,
            &args,
            item.known_session_id.as_deref(),
            item.known_transcript.as_deref(),
            active_rollouts,
        );

        let inspected = read(&item.cli, transcript_path.as_deref());
        pending.push(Pending { item, process, codex_home: item_places.codex, cli_session_id, session_confidence, transcript_path, inspected });
    }

    // Phase 2: read each agent's live child processes STRICTLY AFTER reading
    // its transcript so any background shell started before the turn ended is
    // never missed due to a stale pre-transcript `/proc` snapshot.
    let fresh_global = LazyCell::new(&all_procs_stat);
    let fresh_index = LazyCell::new(|| build_index(&fresh_global));
    let mut results = Vec::with_capacity(pending.len());
    for p_item in pending {
        let mut pid = None;
        let mut background_shells = Vec::new();
        let resting = matches!(p_item.inspected.state, "done" | "waiting" | "aborted" | "idle");
        if let Some((p, started)) = p_item.process {
            let local = subtree_procs(p);
            let index = local.as_deref().map(build_index);
            let (by_pid, by_ppid) = index.as_ref().unwrap_or_else(|| &fresh_index);
            let same = |now: &Proc| now.start_ticks == started && !matches!(now.state, 'Z' | 'X');
            if by_pid.get(&p).copied().is_some_and(same) {
                pid = Some(p);
                background_shells = find_background_shells(&p_item.item.cli, p, &p_item.codex_home, by_ppid);
                // A different sibling can exit during each read of Linux's
                // children files. Only an explicit status about to say
                // "someone" needs to check the parent IDs independently.
                if verify_own_run && resting && index.is_some() && !background_shells.iter().any(|s| s.kind == "task") {
                    let (parents, children) = &*fresh_index;
                    if parents.get(&p).copied().is_some_and(same) && crate::procs::proc_stat_of(p).as_ref().is_some_and(same) {
                        background_shells = find_background_shells(&p_item.item.cli, p, &p_item.codex_home, children);
                    } else {
                        pid = None;
                        background_shells.clear();
                    }
                }
            }
        }
        let has_active_task = background_shells.iter().any(|s| s.kind == "task");
        let waiting_on = if pid.is_none() {
            None
        } else if has_active_task {
            Some("own_run")
        } else if resting {
            Some("someone")
        } else {
            None
        };

        results.push(InspectItemResult {
            id: p_item.item.id.clone(),
            pid,
            alive: pid.is_some(),
            cli_session_id: p_item.cli_session_id,
            session_confidence: (p_item.session_confidence != "none").then_some(p_item.session_confidence),
            transcript_path: p_item.transcript_path.map(|p| p.display().to_string()),
            last_message: p_item.inspected.last_message,
            transcript_state: p_item.inspected.state,
            turn_started_ms: p_item.inspected.turn_started_ms,
            codex_turn: p_item.inspected.codex_turn,
            awaiting_claude_answer: p_item.inspected.awaiting_claude_answer,
            transcript_error: p_item.inspected.error,
            pending_tool: p_item.inspected.pending_tool,
            pending_tools: p_item.inspected.pending_tools,
            background_shells,
            waiting_on,
        });
    }
    results
}

/// Marks folders trusted in Claude Code's own file, for the account
/// (or the home and configuration folder a child was given).
pub(crate) fn trust(home_override: Option<&str>, config_dir_override: Option<&str>, paths: &[String]) -> io::Result<Vec<String>> {
    let claude_json = match config_dir_override.map(PathBuf::from).or_else(|| std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).filter(|p| !p.as_os_str().is_empty())) {
        Some(cfg_dir) => cfg_dir.join(".claude.json"),
        None => home_override.map(PathBuf::from).unwrap_or_else(|| Places::here().home).join(".claude.json"),
    };
    trust_claude_paths(&claude_json, paths)
}

#[cfg(test)]
mod inspect_tests;

#[cfg(test)]
mod tests {
    /// A call that waits is told with its own id (Claude Code's
    /// `tool_use` id, Codex's `call_id`), so the same question asked twice
    /// in one turn is two questions; and what an `AskUserQuestion` asks is
    /// what a question told from the file alone says (a code review's 12
    /// and 26, 2026-11-28).
    #[test]
    fn a_waiting_call_is_told_by_its_own_id_and_its_question() {
        let (_fixture, dir) = crate::scratch::new("call-ids");
        let ask = |id: &str| json!({ "type": "assistant", "timestamp": "2026-11-28T10:00:01.000Z", "message": { "id": format!("m-{id}"), "role": "assistant", "content": [{ "type": "tool_use", "id": id, "name": "AskUserQuestion", "input": { "questions": [{ "question": "Which   port should the dev server use?", "header": "Port", "options": [{ "label": "3000" }, { "label": "8080" }], "multiSelect": false }, { "question": "And its host?", "header": "Host", "options": [] }] } }], "stop_reason": "tool_use" } });
        let user = json!({ "type": "user", "timestamp": "2026-11-28T10:00:00.000Z", "message": { "role": "user", "content": "Set up the dev server." } });
        let claude = dir.join("c.jsonl");
        let read_with = |id: &str| {
            std::fs::write(&claude, format!("{user}\n{}\n", ask(id))).unwrap();
            let read = inspect_claude_transcript(&claude);
            assert_eq!(read.state, "waiting");
            serde_json::to_value(&read.pending_tools).unwrap()
        };
        let first = read_with("toolu_01");
        let again = read_with("toolu_02");
        assert_eq!(first[0]["id"], "toolu_01", "{first}");
        assert_ne!(first, again, "the same question asked again is another call");
        assert_eq!(olo_rex_link::agents::question_of_tools(first.as_array().unwrap()).as_deref(), Some("Which port should the dev server use? (and 1 more)"));
        // Codex: its `call_id`.
        let codex = dir.join("x.jsonl");
        let lines = [
            json!({ "timestamp": "2026-11-28T10:00:00.000Z", "type": "event_msg", "payload": { "type": "task_started" } }),
            json!({ "timestamp": "2026-11-28T10:00:01.000Z", "type": "response_item", "payload": { "type": "function_call", "name": "exec_command", "call_id": "call_9", "arguments": "{\"cmd\":\"cargo test\"}" } }),
        ];
        std::fs::write(&codex, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        let read = inspect_codex_transcript(&codex);
        let pending = serde_json::to_value(&read.pending_tools).unwrap();
        assert_eq!((&pending[0]["id"], &pending[0]["command"]), (&json!("call_9"), &json!("cargo test")), "{pending}");
        // A plan to approve, and nothing where no call asks.
        assert_eq!(olo_rex_link::agents::question_of_tools(&[json!({ "tool": "ExitPlanMode", "arguments": { "plan": "…" } })]).as_deref(), Some("asks to approve its plan"));
        assert_eq!(
            olo_rex_link::agents::question_of_tools(&[json!({ "tool": "ask_question", "arguments": "{\"question\":\"Proceed with the migration?\"}" })]).as_deref(),
            Some("Proceed with the migration?")
        );
        assert_eq!(olo_rex_link::agents::question_of_tools(&[json!({ "tool": "Bash", "command": "ls" })]), None);
    }

    #[test]
    fn a_codex_rollout_missing_from_disk_is_not_a_siblings_in_the_same_folder() {
        let (_fixture, dir) = crate::scratch::new("codex-sibling");
        let places = Places { home: dir.clone(), codex: dir.join("codex"), claude: dir.join("claude") };
        let sibling = dir.join("rollout-mine-sibling.jsonl");
        std::fs::write(&sibling, "{}\n").unwrap();
        let mut rollouts = Some(HashMap::from([("sibling".to_owned(), sibling.clone())]));
        for (known, cached) in [(Some("mine"), None), (None, None), (Some("mine"), sibling.to_str())] {
            let (sid, file, _) = resolve_session_and_transcript(&places, "codex", &[], "/work", &[], known, cached, &mut rollouts);
            assert_eq!(sid.as_deref(), known);
            assert!(file.is_none(), "{file:?}");
        }
    }

    #[test]
    fn a_long_rollout_is_read_once_until_its_file_or_turn_changes() {
        use std::io::Write as _;
        use std::os::unix::fs::MetadataExt as _;
        let (_fixture, dir) = crate::scratch::new("turn-pages");
        let path = dir.join("rollout.jsonl");
        let result = json!({"type":"response_item","payload":{"type":"function_call_output","output":"t".repeat(2 * 1024 * 1024)}});
        let started = |id: &str| json!({"type":"event_msg","timestamp":"2026-01-01T00:00:00Z","payload":{"type":"task_started","turn_id":id}});
        let done = json!({"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"All done."}});
        let active = |id: &str| format!("{}\n{result}\n", started(id));
        let mut cursor = TranscriptCursor::default();
        let mut read = || {
            cursor.bytes_read = 0;
            let current = inspect_codex_with_cursor(&path, &mut cursor);
            (current, cursor.bytes_read)
        };
        // A legacy file has no task_started at all. A second status
        // request should read the tail and at most two small checks.
        std::fs::write(&path, format!("{result}\n{done}\n")).unwrap();
        assert_eq!(read().0.state, "done");
        let (again, quiet_cost) = read();
        assert_eq!(again.last_message.as_deref(), Some("All done."));
        let original = std::fs::metadata(&path).unwrap().ino();
        std::fs::write(&path, active("one")).unwrap();
        assert_eq!(read().0.codex_turn.as_deref(), Some("one"));
        let mut append = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        // The file watch can wake between two writes of a single row.
        let completion = done.to_string();
        let (first, rest) = completion.split_at(completion.len() / 2);
        append.write_all(first.as_bytes()).unwrap();
        let (partial, partial_cost) = read();
        assert_eq!((partial.state, partial.codex_turn.as_deref()), ("working", Some("one")));
        writeln!(append, "{rest}").unwrap();
        let (completed, append_cost) = read();
        assert_eq!((completed.state, completed.codex_turn.as_deref()), ("done", Some("one")));
        // An in-place rewrite can replace only the first record.
        std::fs::write(&path, format!("{}{done}\n", active("two"))).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), original);
        assert_eq!(read().0.codex_turn.as_deref(), Some("two"));
        let next = dir.join("next");
        std::fs::write(&next, active("new")).unwrap();
        std::fs::rename(next, &path).unwrap();
        assert_ne!(std::fs::metadata(&path).unwrap().ino(), original);
        assert_eq!(read().0.codex_turn.as_deref(), Some("new"));
        assert!(quiet_cost < 600 * 1024 && partial_cost < 600 * 1024 && append_cost < 600 * 1024, "reread {quiet_cost} bytes at rest, {partial_cost} mid-row, {append_cost} on append");
    }

    /// When the last turn in a conversation's file began, by the file's own word.
    #[test]
    fn a_files_last_turn_says_when_it_began() {
        assert_eq!(iso_ms("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(iso_ms("2026-11-27T13:04:34.832Z"), Some(1_795_784_674_832));
        assert_eq!(iso_ms("2024-02-29T23:59:59Z"), Some(1_709_251_199_000));
        assert_eq!(iso_ms("2026-11-27 13:04"), None);
        // (With an offset of its own, or none said: not read, rather than read as UTC.)
        assert_eq!(iso_ms("2026-11-27T13:00:00.250+01:00"), None);
        assert_eq!(iso_ms("2026-11-27T13:00:00"), None);
        // (A folder of this run's own, on disk: never one left by another run, never in /tmp.)
        let (_fixture, dir) = crate::scratch::new("turn-began");
        // Claude Code: the person's last message; not what a tool gave back, nor what Claude Code writes in
        // their name, though both are later.
        let claude = dir.join("c.jsonl");
        let lines = [
            json!({ "type": "user", "timestamp": "2026-11-27T10:00:00.000Z", "message": { "role": "user", "content": "The first thing." } }),
            json!({ "type": "assistant", "timestamp": "2026-11-27T10:00:05.000Z", "message": { "id": "m1", "role": "assistant", "content": [{ "type": "text", "text": "Done." }], "stop_reason": "end_turn" } }),
            json!({ "type": "user", "timestamp": "2026-11-27T11:00:00.250Z", "message": { "role": "user", "content": [{ "type": "text", "text": "The second thing." }] } }),
            json!({ "type": "assistant", "timestamp": "2026-11-27T11:00:01.000Z", "message": { "id": "m2", "role": "assistant", "content": [{ "type": "tool_use", "id": "t1", "name": "Bash", "input": { "command": "true" } }], "stop_reason": "tool_use" } }),
            json!({ "type": "user", "timestamp": "2026-11-27T11:00:02.000Z", "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": "" }] } }),
            json!({ "type": "user", "isMeta": true, "timestamp": "2026-11-27T11:00:03.000Z", "message": { "role": "user", "content": "Caveat: what follows was written by Claude Code." } }),
            json!({ "type": "assistant", "timestamp": "2026-11-27T11:00:04.000Z", "message": { "id": "m3", "role": "assistant", "content": [{ "type": "text", "text": "Second done." }], "stop_reason": "end_turn" } }),
        ];
        std::fs::write(&claude, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        let read = inspect_claude_transcript(&claude);
        assert_eq!((read.state, read.turn_started_ms), ("done", iso_ms("2026-11-27T11:00:00.250Z")));
        // A person's own message that speaks of one of Claude Code's tags is theirs; what begins with the tag is not.
        let more = [
            json!({ "type": "user", "timestamp": "2026-11-27T12:00:00.000Z", "message": { "role": "user", "content": "Explain <command-name> in this transcript" } }),
            json!({ "type": "user", "timestamp": "2026-11-27T12:00:09.000Z", "message": { "role": "user", "content": "<command-name>/effort</command-name>" } }),
        ];
        std::fs::write(&claude, lines.iter().chain(more.iter()).map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        assert_eq!(inspect_claude_transcript(&claude).turn_started_ms, iso_ms("2026-11-27T12:00:00.000Z"));
        // Codex: its last `task_started`.
        let codex = dir.join("x.jsonl");
        let lines = [
            json!({ "timestamp": "2026-11-27T10:00:00.000Z", "type": "event_msg", "payload": { "type": "task_started" } }),
            json!({ "timestamp": "2026-11-27T10:00:09.000Z", "type": "event_msg", "payload": { "type": "task_complete", "last_agent_message": "One." } }),
            json!({ "timestamp": "2026-11-27T12:30:00.500Z", "type": "event_msg", "payload": { "type": "task_started" } }),
            json!({ "timestamp": "2026-11-27T12:30:01.000Z", "type": "response_item", "payload": { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "Two." }] } }),
        ];
        std::fs::write(&codex, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        let read = inspect_codex_transcript(&codex);
        assert_eq!((read.state, read.turn_started_ms), ("working", iso_ms("2026-11-27T12:30:00.500Z")));
        // A turn that failed ends with `task_complete` and its error: an error, not done.
        std::fs::write(&codex, format!("{}\n{}\n", lines[2], json!({ "timestamp": "2026-11-27T12:30:02.000Z", "type": "event_msg", "payload": { "type": "task_complete", "last_agent_message": null, "error": { "message": "stream disconnected" } } }))).unwrap();
        let read = inspect_codex_transcript(&codex);
        assert_eq!((read.state, read.error.as_deref()), ("error", Some("stream disconnected")));
        // A turn that ends with no words has none: not the words of the turn before it.
        std::fs::write(
            &codex,
            format!(
                "{}\n{}\n{}\n{}\n",
                lines[0],
                lines[1],
                lines[2],
                json!({ "timestamp": "2026-11-27T12:30:02.000Z", "type": "event_msg", "payload": { "type": "task_complete", "last_agent_message": null } })
            ),
        )
        .unwrap();
        let read = inspect_codex_transcript(&codex);
        assert_eq!((read.state, read.last_message), ("done", None));
    }

    /// A background shell's command is told whole, up to a cap that says so.
    #[test]
    fn a_shells_command_is_told_whole() {
        let long = format!("cd /a/long/worktree && jato test -p some-package -- {} --exact the_last_word", "x".repeat(600));
        assert_eq!(super::whole_cmd(&long), (long.clone(), false));
        let (told, cut) = super::whole_cmd(&"é".repeat(super::CMD_MOST + 5));
        assert!(cut && told.chars().count() == super::CMD_MOST);
        let shell = super::BackgroundShellInfo { pid: 1, cmd: long.clone(), cmd_cut: false, cwd: String::new(), kind: "task", output: None, last_wrote_ms: None };
        let told = serde_json::to_value(&shell).unwrap();
        assert!(told["cmd"] == long.as_str() && told.get("cmd_cut").is_none(), "{told}");
    }

    use super::*;

    /// The command of an agent's own shell, from the script Claude Code
    /// gives it (2.1.332, copied from two that ran): the word after
    /// `eval`, its quoted pieces put together.
    #[test]
    fn an_own_shells_command_is_read_from_its_script() {
        let wrap = |eval: &str| {
            format!(
                "source /home/f/.claude/shell-snapshots/snapshot-bash-1795681562352-golggv.sh 2>/dev/null || true && \\builtin shopt -u extglob 2>/dev/null || true && {{ \\builtin unalias -- 'which'; \\builtin unset -f -- 'which'; }} >/dev/null 2>&1 || true && eval {eval} < /dev/null && pwd -P >| /var/tmp/claude-319e-cwd"
            )
        };
        assert_eq!(own_shell_command(&wrap("'sleep 100'")).as_deref(), Some("sleep 100"));
        // (A quote inside it, as a shell writes one: closed, quoted, opened again.)
        assert_eq!(own_shell_command(&wrap(r#"'awk '"'"'{print $4}'"'"' /proc/1/stat; echo "done"'"#)).as_deref(), Some(r#"awk '{print $4}' /proc/1/stat; echo "done""#));
        // (A command with an eval of its own: the script's is the last, the one that runs it.)
        assert_eq!(own_shell_command(&wrap(r#"'while true; do eval "$next"; sleep 5; done'"#)).as_deref(), Some(r#"while true; do eval "$next"; sleep 5; done"#));
        for none in ["sleep 100", "bash -lc tail -f log", "x && eval ", "x && eval 'unclosed"] {
            assert_eq!(own_shell_command(none), None, "{none}");
        }
    }

    /// A `.claude.json` that can't be read is left as it is, and said by
    /// where its fault is, never by what it holds: until 2026-12-09 each of
    /// these was written over with Olo's projects alone, the rest of Claude
    /// Code's record of the person gone (found-8).
    #[test]
    fn trust_leaves_a_claude_json_it_cant_read_as_it_is() {
        let (_fixture, dir) = crate::scratch::new("trust-unread-test");
        std::fs::create_dir_all(dir.join("repo")).unwrap();
        let repo = dir.join("repo").display().to_string();
        let cases: [(&str, &[u8], &str); 6] = [
            ("not-text", b"{\"numStartups\": 3,\n \"x\": \"\xff\"}", "it isn’t text (line 2, column 8)"),
            ("cut", b"{\"oauthAccount\": {\"emailAddress\": \"dana@example.com\"", "it’s cut off (line 1, column 52)"),
            ("not-json", b"{\"numStartups\": 3,\n  dana@example.com }", "it isn’t JSON (line 2, column 3)"),
            ("not-an-object", b"[\"dana@example.com\"]", "it isn’t a JSON object"),
            ("projects", b"{\"projects\": \"dana@example.com\"}", "its “projects” isn’t an object"),
            ("folder", b"", "it can’t be read"),
        ];
        for (name, bytes, why) in cases {
            let cfg = dir.join(name).join(".claude.json");
            if name == "folder" {
                std::fs::create_dir_all(&cfg).unwrap();
            } else {
                std::fs::create_dir_all(dir.join(name)).unwrap();
                std::fs::write(&cfg, bytes).unwrap();
            }
            let said = trust_claude_paths(&cfg, std::slice::from_ref(&repo)).unwrap_err().to_string();
            assert!(said.contains(why) && said.ends_with("left as it is, nothing trusted"), "{name}: {said}");
            assert!(!said.contains("dana@"), "{name}: what the file holds is never said: {said}");
            if name == "folder" {
                assert!(cfg.is_dir());
            } else {
                assert_eq!(std::fs::read(&cfg).unwrap(), bytes, "{name}: left as it is");
            }
        }
        // (One the account may not read, a mode of 000: the same.)
        // SAFETY: `geteuid` has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt;
            let cfg = dir.join("denied.claude.json");
            std::fs::write(&cfg, b"{\"numStartups\": 3}").unwrap();
            std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o000)).unwrap();
            let said = trust_claude_paths(&cfg, std::slice::from_ref(&repo)).unwrap_err().to_string();
            std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert!(said.contains("it can’t be read"), "{said}");
            assert_eq!(std::fs::read(&cfg).unwrap(), b"{\"numStartups\": 3}");
        }
        // (Nothing but blanks, or none there: Olo's projects alone.)
        for (name, bytes) in [("blank", Some(&b" \n"[..])), ("none", None)] {
            let cfg = dir.join(name).join(".claude.json");
            std::fs::create_dir_all(dir.join(name)).unwrap();
            if let Some(b) = bytes {
                std::fs::write(&cfg, b).unwrap();
            }
            assert_eq!(trust_claude_paths(&cfg, std::slice::from_ref(&repo)).unwrap(), vec![repo.clone()], "{name}");
            let parsed: Value = serde_json::from_slice(&std::fs::read(&cfg).unwrap()).unwrap();
            assert_eq!(parsed["projects"][&repo]["hasTrustDialogAccepted"], true, "{name}");
        }
    }

    #[test]
    fn trust_claude_paths_is_atomic_and_preserves_existing_keys() {
        let (_fixture, dir) = crate::scratch::new("trust-test");
        std::fs::create_dir_all(dir.join("repo")).unwrap();
        let cfg = dir.join(".claude.json");
        std::fs::write(&cfg, r#"{"numStartups":42,"projects":{"/existing":{"hasTrustDialogAccepted":true,"allowedTools":["Read"]}}}"#).unwrap();
        let repo = dir.join("repo").display().to_string();
        let trusted = trust_claude_paths(&cfg, std::slice::from_ref(&repo)).unwrap();
        assert!(trusted.contains(&repo));
        let parsed: Value = serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(parsed["numStartups"], 42);
        assert_eq!(parsed["projects"]["/existing"]["allowedTools"][0], "Read");
        assert_eq!(parsed["projects"][&repo]["hasTrustDialogAccepted"], true);
    }

    #[test]
    fn inspects_claude_and_agy_transcripts_for_full_message_pending_tool_and_api_error() {
        let (_fixture, dir) = crate::scratch::new("inspect-test");

        // 1. Claude multi-chunk end_turn message
        let claude = dir.join("c1.jsonl");
        std::fs::write(
            &claude,
            concat!(
                "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"Fix it\"}}\n",
                "{\"type\":\"assistant\",\"message\":{\"id\":\"m1\",\"stop_reason\":null,\"content\":[{\"type\":\"text\",\"text\":\"Line 1\"}]}}\n",
                "{\"type\":\"assistant\",\"message\":{\"id\":\"m1\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"DONE: fixed all 4 tests\"}]}}\n",
            ),
        )
        .unwrap();
        let r = inspect_claude_transcript(&claude);
        assert_eq!(r.state, "done");
        assert_eq!(r.last_message.as_deref(), Some("Line 1\nDONE: fixed all 4 tests"));

        // 2. Claude API error mid-response
        let claude_err = dir.join("c2.jsonl");
        std::fs::write(&claude_err, "{\"type\":\"assistant\",\"isApiErrorMessage\":true,\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"API Error: Connection lost mid-response\"}]}}\n")
            .unwrap();
        let r_err = inspect_claude_transcript(&claude_err);
        assert_eq!(r_err.state, "error");
        assert!(r_err.error.as_deref().unwrap_or("").contains("Connection lost mid-response"));

        // 3. Claude pending tool_use carries full untruncated command
        let claude_tool = dir.join("c3.jsonl");
        std::fs::write(
            &claude_tool,
            "{\"type\":\"assistant\",\"message\":{\"id\":\"m2\",\"stop_reason\":\"tool_use\",\"content\":[{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"Bash\",\"input\":{\"command\":\"cargo test --workspace -- --nocapture\"}}]}}\n",
        )
        .unwrap();
        let r_tool = inspect_claude_transcript(&claude_tool);
        assert_eq!(r_tool.state, "working");
        assert_eq!(r_tool.pending_tool.as_ref().unwrap().tool, "Bash");
        assert_eq!(r_tool.pending_tool.as_ref().unwrap().command.as_deref(), Some("cargo test --workspace -- --nocapture"));

        // 4. Agy prefers transcript_full.jsonl when present and reads `content` (agy 1.5.17 schema)
        let agy_compact = dir.join("transcript.jsonl");
        let agy_full = dir.join("transcript_full.jsonl");
        std::fs::write(&agy_compact, "{\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"short...\"}\n").unwrap();
        std::fs::write(&agy_full, "{\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"DONE: full untruncated antigravity reply\\nwith multiple lines\"}\n").unwrap();
        let r_agy = inspect_agy_transcript(&agy_compact);
        assert_eq!(r_agy.state, "done");
        assert_eq!(r_agy.last_message.as_deref(), Some("DONE: full untruncated antigravity reply\nwith multiple lines"));

    }

    /// A question asked beside another call still waits once the other's
    /// answer is in, in the order the CLI writes them (Astra, round 1: the
    /// sibling's result was read as at work, the question never seen):
    /// Claude Code's call, the sibling's result, then the question's own;
    /// its message's calls on lines of their own too; and Antigravity's.
    #[test]
    fn a_question_beside_an_answered_call_still_waits() {
        let (_fixture, dir) = crate::scratch::new("inspect-sibling");
        let mut wrong = Vec::new();
        let ask = r#"{"type":"tool_use","id":"tu_q","name":"AskUserQuestion","input":{"questions":[{"question":"Ship it?","header":"Ship"}]}}"#;
        let ls = r#"{"type":"tool_use","id":"tu_ls","name":"Bash","input":{"command":"ls"}}"#;
        let result = |id: &str| format!(r#"{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"{id}","content":"ok"}}]}}}}"#);
        let asked = format!(r#"{{"type":"assistant","message":{{"id":"m1","stop_reason":"tool_use","content":[{ls},{ask}]}}}}"#);
        let chunked = [
            format!(r#"{{"type":"assistant","message":{{"id":"m2","stop_reason":null,"content":[{ask}]}}}}"#),
            format!(r#"{{"type":"assistant","message":{{"id":"m2","stop_reason":"tool_use","content":[{ls}]}}}}"#),
        ];
        let claude = |name: &str, lines: &[String]| {
            let path = dir.join(name);
            std::fs::write(&path, std::iter::once(r#"{"type":"user","message":{"role":"user","content":"Go"}}"#.to_owned()).chain(lines.iter().cloned()).map(|l| l + "\n").collect::<String>())
                .unwrap();
            let read = inspect_claude_transcript(&path);
            (read.state, read.pending_tools.iter().map(|t| t.tool.clone()).collect::<Vec<_>>())
        };
        for (what, lines, want) in [
            ("its sibling answered", vec![asked.clone(), result("tu_ls")], ("waiting", vec!["AskUserQuestion".to_owned()])),
            ("its lines its own, its sibling answered", vec![chunked[0].clone(), chunked[1].clone(), result("tu_ls")], ("waiting", vec!["AskUserQuestion".to_owned()])),
            ("both answered", vec![asked.clone(), result("tu_ls"), result("tu_q")], ("working", vec![])),
        ] {
            let got = claude(&format!("{}.jsonl", what.replace(' ', "-")), &lines);
            if got != want {
                wrong.push(format!("Claude, {what}: {got:?}"));
            }
        }
        let agy = |lines: &[&str]| {
            let path = dir.join("transcript.jsonl");
            std::fs::write(&path, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
            let read = inspect_agy_transcript(&path);
            (read.state, read.pending_tools.iter().map(|t| t.tool.clone()).collect::<Vec<_>>())
        };
        // (Its answers that name their calls: by the call's own id, and one that
        // names a call no longer waiting answers nothing; a call beside the
        // question running leaves it waiting: round 2.)
        let named = r#"{"type":"PLANNER_RESPONSE","status":"DONE","content":"","tool_calls":[{"id":"w1","name":"run_command","args":{"CommandLine":"ls"}},{"id":"q1","name":"ask_question","args":{"question":"Ship it?"}}]}"#;
        let w_done = r#"{"type":"GENERIC","status":"DONE","id":"step-9","toolCallId":"w1","content":"OK"}"#;
        let w_again = r#"{"type":"GENERIC","status":"DONE","toolCallId":"w1","content":"OK"}"#;
        let w_running = r#"{"type":"GENERIC","status":"RUNNING","toolCallId":"w1","content":""}"#;
        for (what, lines) in [
            ("its sibling answered by its own id", vec![r#"{"type":"USER_INPUT","content":"Go"}"#, named, w_done]),
            ("its sibling answered twice", vec![r#"{"type":"USER_INPUT","content":"Go"}"#, named, w_done, w_again]),
            ("its sibling running", vec![r#"{"type":"USER_INPUT","content":"Go"}"#, named, w_running]),
        ] {
            let got = agy(&lines);
            if got.0 != "waiting" || !got.1.contains(&"ask_question".to_owned()) {
                wrong.push(format!("Antigravity, {what}: {got:?}"));
            }
        }
        // Codex's own question, a call beside it done: told by what it asks, keyed by its own call.
        let codex = dir.join("rollout-codex-question.jsonl");
        let call = |id: &str, name: &str, args: &str| {
            format!(r#"{{"type":"response_item","payload":{{"type":"function_call","call_id":"{id}","name":"{name}","arguments":{}}}}}"#, serde_json::to_string(args).unwrap())
        };
        let done = |id: &str| format!(r#"{{"type":"response_item","payload":{{"type":"function_call_output","call_id":"{id}","output":"ok"}}}}"#);
        let asked = r#"{"type":"event_msg","payload":{"type":"request_user_input"}}"#;
        let lines = [
            r#"{"type":"event_msg","payload":{"type":"task_started"}}"#.to_owned(),
            call("c1", "shell", r#"{"command":["ls"]}"#),
            call("c2", "request_user_input", r#"{"questions":[{"question":"Ship it to staging first?"}]}"#),
            done("c1"),
            asked.to_owned(),
        ];
        std::fs::write(&codex, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        let read = inspect_codex_transcript(&codex);
        let tools: Vec<Value> = read.pending_tools.iter().map(|t| serde_json::json!({ "id": t.id, "tool": t.tool, "arguments": t.arguments })).collect();
        if read.state != "waiting" || olo_rex_link::agents::question_of_tools(&tools).as_deref() != Some("Ship it to staging first?") {
            wrong.push(format!("Codex's question, its words: {} {tools:?}", read.state));
        }
        let begun = r#"{"type":"USER_INPUT","content":"Go"}"#;
        let calls =
            r#"{"type":"PLANNER_RESPONSE","status":"DONE","content":"","tool_calls":[{"name":"run_command","args":{"CommandLine":"ls"}},{"name":"ask_question","args":{"question":"Ship it?"}}]}"#;
        let done = r#"{"type":"GENERIC","status":"DONE","content":"OK"}"#;
        if agy(&[begun, calls, done]) != ("waiting", vec!["ask_question".to_owned()]) {
            wrong.push(format!("Antigravity, its sibling answered: {:?}", agy(&[begun, calls, done])));
        }
        if agy(&[begun, calls, done, done]).0 != "working" {
            wrong.push(format!("Antigravity, both answered: {:?}", agy(&[begun, calls, done, done])));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}
