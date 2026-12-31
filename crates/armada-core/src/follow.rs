//! The conversation an agent is in, followed as its harness changes it under the agent
//! (ARMADA-HOST-20). Ben's request 71, after 2026-12-08's outage: the lead had `/clear`ed,
//! Claude Code began a new conversation under a new id, its hook said so, and the daemon,
//! which took a hook's word only of the conversation already recorded, kept the old one;
//! the fleet restarted and the lead came back in the conversation it had left, "verified".
//!
//! The record follows its harness where that is proven, and only there:
//!
//! - **Whose report.** A hook's report is the agent's own harness's where the process that
//!   sent it reaches the run's harness (its own `claude`, below the run's init) through
//!   nothing but shells: Claude Code runs a hook by `sh -c`, which runs a simple command in
//!   its own place (seen, 2.1.339: the hook's parent is `claude` itself). A nested `claude`
//!   the agent ran, a subagent's (its report carries `agent_id`), anything else: never the
//!   agent's conversation, and nothing is said of it.
//! - **What moves it.** Only a `SessionStart` of its own harness: `clear` (Claude Code's
//!   `/clear`: a new id, its record `derived-from` the one before `via: clear`), a
//!   `resume` of a conversation of its folder's that no other agent is in now, or a `fork`
//!   that is Claude Code's `/branch` by both halves of its harness's word ([`Branch`]). A
//!   turn's hook naming another conversation moves it only on that conversation's own
//!   record: `derived-from` back to the recorded one through `/clear`s alone (a
//!   `SessionStart` missed, or an agent taken up from a build before this with `/clear`s
//!   behind it).
//! - **`/branch`.** Claude Code 2.1.339's (`armada-live`'s run 1208-190541) says
//!   `SessionEnd` of the one it was in, then `SessionStart` `source: fork` under the
//!   branch's id, both from its one `claude`, 37 ms apart, and the branch's record carries
//!   `forkedFrom` the one before on each line; the agent is in the branch. Followed
//!   (`via: fork`, nothing asked) where all three hold: the fork's `SessionStart` is its own
//!   harness's; the branch's record says it is a copy of the conversation recorded; and the
//!   same harness said `SessionEnd` of that one just before or just after, nothing else of
//!   it heard between, within [`BRANCH_WITHIN`] of each other by when their hooks asked. The
//!   half heard first is held for the other ([`crate::engine`]'s `RunMarks::branch`), and
//!   what is held settles at any other report of its harness's, at the run's end, or at
//!   [`BRANCH_WITHIN`] by a one-shot timer armed only while a fork is held: a fork's start
//!   alone is asked of a person, whatever is heard once that is decided.
//! - **In turn.** What a run's hooks say of its conversation waits in the order they asked
//!   (`RunMarks::heard`, [`Heard`]), each given its place before who sent it is looked for
//!   ([`Place`]), and each is dealt with against the record as the one before left it: after
//!   its start has saved that record, one at a time, and kept where a record can't be read or
//!   written, for the next report, a timer, the run's end or the next start. One whose sender
//!   is never known parts those around it. A person's choice passes over all of them.
//! - **Unsure.** Where its harness says it is in another conversation that can't be proven
//!   its (a `fork` without both halves: an agent started before the daemon gave Claude Code
//!   the `SessionEnd` hook, Claude Code's `/fork` (which keeps the agent where it was, and
//!   which 2.1.339 refused to a session started with launch flags) or `--fork-session`; a
//!   fork's `SessionStart` from another program just after its harness's `SessionEnd`, as
//!   Claude Code's `/background` would make in its own background service), the record
//!   stays, is marked unsure, and its next start asks a person which (`oa session use`):
//!   never resumed by a guess.
//! - **History.** The one left is kept in the record (`SessionLineage::left`) and in its
//!   events (`conversation_changed`), and replies to it still find the agent.
//!
//! What it doesn't stop: the agent's own shell, sending a made-up report through
//! `oa hook claude`, is a process of its run reaching its harness through a shell. It can
//! move its own record to a conversation of its own folder's project, never to another
//! agent's present one nor out of its folder, and the move is told as any is
//! (HACKING, "The conversation it is in").

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use olo_armada_proto::{
    AgentManifest, AgentState, Asker, CallerContext, CliKind, ConversationChange, ConversationInfo, ConversationUnsure, EventKind, LeftConversation, Principal, ResponseData, ServerPush,
    SessionLineage, now_ms,
};
use serde_json::{Value, json};

use super::{ArmadaEngine, RunWork, process_below};
use crate::conversations::{HeldConversation, MANAGED_UNVERIFIED, Owner, RecordFile, Store, claude_derived_from, claude_forked_from, head_objects_of, managed_record, path_kept};
use crate::db::{DbError, StoredAgent};
use crate::harness::claude_project_key;

/// A refusal: its code, and why in words.
type Refusal = (String, String);

/// The programs a hook may be run by between it and its harness, by their names.
const SHELLS: &[&str] = &["sh", "bash", "dash", "zsh", "ksh", "mksh", "ash", "busybox", "brush", "fish"];

/// The most shells between a hook and its harness: `sh -c` running a command of several
/// (the daemon's own after a tool, `deliver::post_tool_use_command`), and one more.
const SHELLS_BETWEEN: usize = 2;

/// The most steps followed back through Claude Code's records (`derived-from`).
pub(super) const STEPS_FOLLOWED: usize = 16;

/// The most of a folder's conversations looked at for one begun from another (a start's
/// check, `oa session list`): the newest.
const LOOKED_AT: usize = 500;

/// How long before a time a file may say it was made and still be taken as made since then:
/// a file's times are the kernel's coarse clock, a tick behind the one the daemon reads (a
/// record made just after its agent's record took the conversation it was begun from said it
/// was made 1 ms before, 2026-12-08). At worst a start asks once more than it had to.
const MADE_SLACK_MS: i64 = 2000;

/// How far apart the two halves of a `/branch` may be heard: Claude Code 2.1.339 said them
/// 37 ms apart (run 1208-190541), each from a hook process of its own, and 2 s is what a
/// loaded host may take to start one such process after the other. Past it, the half heard
/// alone is asked of a person: never a wrong follow, at worst a person's choice.
pub(super) const BRANCH_WITHIN: Duration = Duration::from_secs(2);

/// Why a fork that isn't proven its `/branch` is asked of a person.
const FORK_UNSAID: &str = "its harness forked or branched the conversation, and which of the two it is in isn't said";

/// What became of the reports that wait of a run ([`ArmadaEngine::heard_taken`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Taken {
    /// None waits any more.
    All,
    /// Some do: its start hasn't saved its record, or the first one's sender is looked for.
    Waiting,
}

/// Half a `/branch` heard, waiting for the other (`RunMarks::branch`; see the module).
#[derive(Clone, Debug)]
pub(super) enum Branch {
    /// Its harness, `claude` process `harness`, said `SessionEnd` of `left`, the conversation
    /// recorded.
    Ended { left: String, harness: i32, at: Instant, agent_id: String, cli: CliKind, pty_id: String, conversation_since_ms: Option<i64> },
    /// Its harness said `SessionStart` `source: fork` under `to`, `from` the conversation
    /// recorded. `why`: why it can't be followed, in words, whatever else is heard; None
    /// where `to`'s record says it is a copy of `from`.
    /// `since`: the run that said so ([`ReportRun`]), whatever run its marks are by then.
    /// `paired`: its other half was heard too, and the record is to be moved to it.
    /// Held until the record says what became of it: a save that failed loses nothing.
    Forked {
        from: Option<String>,
        to: String,
        harness: i32,
        at: Instant,
        agent_id: String,
        cli: CliKind,
        pty_id: String,
        since: Instant,
        conversation_since_ms: Option<i64>,
        why: Option<String>,
        paired: bool,
    },
}

impl Branch {
    /// Whether what becomes of it is known, and only the record doesn't say it yet: a fork to
    /// be followed, or asked about.
    fn decided(&self) -> bool {
        matches!(self, Self::Forked { paired: true, .. } | Self::Forked { why: Some(_), .. })
    }
}

/// A report of a run's conversation, waiting its turn with the others of its run
/// (`RunMarks::heard`): each is dealt with in the order they were heard, and kept until the
/// record says what became of it ([`ArmadaEngine::heard_taken`]).
#[derive(Clone, Debug)]
pub(super) struct Heard {
    /// Which of its run's it is.
    serial: u64,
    said: Said,
    /// When its hook asked, by the engine's clock, as it was given its place.
    at: Instant,
    pub(super) run: ReportRun,
    agent_id: String,
    cli: CliKind,
    /// Whose it is. None while that is looked for: what was heard after it waits for it.
    own: Option<Own>,
}

/// What a report says of its run's conversation.
#[derive(Clone, Debug)]
enum Said {
    /// A `SessionStart`: the `first` of its run, or a later one, known as it is dealt with.
    Began { report: Value, first: Option<bool> },
    /// `SessionEnd` of this conversation.
    Ended(String),
    /// Nothing, which says that what came before it and what comes after are no two halves
    /// of a `/branch`.
    Between,
}

impl Heard {
    /// Whether it settles what is `held` of a `/branch` (`own`: whose it is): its harness's
    /// next word, or one that may be, its sender not known; a fork into another conversation
    /// than the one held; or one into the conversation just left, which is no fork of it. Its
    /// `SessionEnd` of the one a fork was made from is that fork's other half, which is
    /// `paired` with it.
    fn settles(&self, own: &Own, held: &mut Branch) -> bool {
        match (&self.said, held) {
            (Said::Began { report, .. }, _) if report.get("source").and_then(Value::as_str) != Some("fork") => *own != Own::Not,
            (Said::Began { report, .. }, Branch::Forked { to, .. }) => *own != Own::Not && session_of(report) != Some(to),
            (Said::Began { report, .. }, Branch::Ended { left, .. }) => *own != Own::Not && session_of(report) == Some(left),
            (Said::Ended(left), Branch::Forked { from, harness, at, agent_id, cli, pty_id, paired, .. }) => {
                *paired =
                    from.as_deref() == Some(left) && *own == Own::Its(*harness) && apart(*at, self.at) <= BRANCH_WITHIN && *agent_id == self.agent_id && *cli == self.cli && *pty_id == self.run.pty_id;
                true
            }
            (Said::Ended(_), Branch::Ended { .. }) => false,
            (Said::Between, _) => true,
        }
    }

    /// Nothing more is known of it: it says that what is before it and after are no two halves.
    fn stands_between(&mut self) {
        self.said = Said::Between;
        self.own = Some(Own::Unknown("whose it is was never known".into()));
    }
}

/// The report [`ArmadaEngine::heard_till_stuck`] stopped at, and why. It still waits, as do
/// those heard after it.
struct Stuck {
    run: ReportRun,
    serial: u64,
    why: Refusal,
}

/// A hook's place among what its run's hooks said, given it as it asked, before anything was
/// looked up ([`ArmadaEngine::place_heard`]): those after it wait till its sender is known.
/// Let go before that, it stands between them.
pub(super) struct Place<'a> {
    engine: &'a ArmadaEngine,
    key: (String, String),
    /// The run its hook asked from.
    pub(super) run: ReportRun,
    /// Which report it is, till its sender is known. None of one that need not wait.
    serial: Option<u64>,
}

impl Place<'_> {
    /// It is no report of its agent's harness, and says nothing: those after it go on.
    pub(super) fn passed_over(mut self) {
        self.known(None);
        self.engine.heard_now(&self.key);
    }

    /// Whose it is: `own`, or None of one that says nothing. From another program only a
    /// `SessionStart` says something; any other whose sender couldn't be told stands between
    /// those around it.
    fn known(&mut self, own: Option<Own>) {
        let Some(serial) = self.serial.take() else { return };
        self.engine.with_report_run(&self.key, &self.run, |m| {
            // (Its run may have been settled for the next start since.)
            let Some(at) = m.heard.iter().position(|one| one.serial == serial && one.own.is_none()) else { return };
            let began = matches!(m.heard[at].said, Said::Began { .. });
            match own {
                None => drop(m.heard.remove(at)),
                Some(Own::Not) if !began => drop(m.heard.remove(at)),
                Some(Own::Unknown(_)) if !began => m.heard[at].stands_between(),
                own => m.heard[at].own = own,
            }
        });
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        let Some(serial) = self.serial.take() else { return };
        self.engine.with_report_run(&self.key, &self.run, |m| m.heard.iter_mut().filter(|one| one.serial == serial && one.own.is_none()).for_each(Heard::stands_between));
        self.engine.heard_now(&self.key);
    }
}

/// What became of a report as its record was to be written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Written {
    /// Followed, or marked unsure, at this time.
    At(i64),
    /// Nothing was to be written of it, or no longer.
    Nothing,
    /// Nothing yet: the conversation recorded was changed after the record was read.
    Moved,
}

/// How far apart `a` and `b` are, whichever was first.
fn apart(a: Instant, b: Instant) -> Duration {
    a.max(b).duration_since(a.min(b))
}

/// Whose a hook's report is ([`ArmadaEngine::report_is_own`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Own {
    /// The agent's harness's own, which is this process (0 for Codex's: not looked for).
    Its(i32),
    /// Another program's in its run: a nested harness, a tool's.
    Not,
    /// It couldn't be told, and why.
    Unknown(String),
}

/// A conversation id as the daemon takes one into a path: letters, digits and `-`.
pub(super) fn plain_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The process a pidfd is of, by the kernel's word for it (`/proc/self/fdinfo`): None where
/// it has ended.
pub(super) fn asker_pid(asker: &Asker) -> Option<i32> {
    use std::os::fd::AsRawFd;
    let fd = asker.0.as_raw_fd();
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).ok()?;
    let pid = info.lines().find_map(|l| l.strip_prefix("Pid:"))?.trim().parse::<i32>().ok()?;
    // fdinfo can still give a PID after exit, until the parent reaps it.
    let mut watched = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    // SAFETY: the caller holds this pidfd, and poll sees one entry.
    (pid > 0 && unsafe { libc::poll(&mut watched, 1, 0) } == 0).then_some(pid)
}

/// The process a hook's report came from: its pidfd's, or, only where the kernel gave none
/// (before Linux 6.5: `SO_PEERPIDFD`), its pid as the listener read it (`SO_PEERCRED`),
/// never a number a client sent. A pidfd whose process has ended is none.
pub(super) fn sender_of(caller: &CallerContext) -> Option<i32> {
    match &caller.asker {
        Some(asker) => asker_pid(asker),
        None => caller.peer_pid.filter(|_| caller.verified_from_socket).and_then(|p| i32::try_from(p).ok()),
    }
}

/// The name of the program process `pid` runs (its `exe`'s), None where it can't be read.
fn program_of(pid: i32) -> Option<String> {
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    Some(exe.file_name()?.to_string_lossy().trim_end_matches(" (deleted)").to_owned())
}

/// The program a harness runs as, by its first argument's name: what [`process_below`] finds.
fn harness_program(cli: CliKind) -> Option<&'static str> {
    match cli {
        CliKind::Claude => Some("claude"),
        CliKind::Codex => Some("codex"),
        CliKind::Antigravity | CliKind::Pi | CliKind::Command => None,
    }
}

pub(super) fn key_of(stored: &StoredAgent) -> (String, String) {
    (stored.manifest.tree_id.clone(), stored.manifest.handle.clone())
}

/// Why Codex's conversation `id` can't be taken for one of folder `cwd`'s.
pub(super) fn codex_unverified(id: &str, cwd: &str) -> (String, String) {
    ("not_its_conversation".into(), format!("Codex has no single verified record of conversation {id} in {cwd}. Choose its full conversation ID."))
}

/// Why conversation `id` can't be taken from `other`, whose it is now.
fn another_agents(id: &str, other: &str) -> (String, String) {
    ("not_its_conversation".into(), format!("{id} is {other}'s conversation now: two harnesses in one conversation write over each other"))
}

fn handover_first() -> Refusal {
    ("handover_waiting".into(), "Start the agent and let it receive its handover before choosing a conversation.".into())
}

/// Whether the conversation `stored` names never began: the daemon named it as it started the
/// agent last, and its harness has no record of it in `store`. A start begins afresh instead.
pub(super) fn never_began(stored: &StoredAgent, store: &Store) -> bool {
    let recorded = stored.lineage.conversation_id.as_deref().filter(|_| stored.lineage.fresh_unconfirmed);
    recorded.is_some_and(|id| !crate::harness::probe_conversation(stored.manifest.cli, store, &stored.manifest.cwd, id).found)
}

fn session_of(report: &Value) -> Option<&str> {
    report.get("session_id").and_then(Value::as_str).filter(|id| plain_id(id))
}

/// The chain of conversations from one recorded (`from`) to `to` by their records' own
/// `derived-from`, each in `project`, at most [`STEPS_FOLLOWED`] steps, each by `via`
/// (`None`: any): the ids after `from`, oldest first, `to` last. None where it doesn't
/// lead back to `from` so.
fn chain_back(project: &Path, from: Option<&str>, to: &str, via: Option<&str>) -> Option<Vec<String>> {
    let from = from?;
    let mut chain = vec![to.to_owned()];
    let mut at = to.to_owned();
    for _ in 0..STEPS_FOLLOWED {
        let (before, how) = claude_derived_from(&project.join(format!("{at}.jsonl")))?;
        if via.is_some_and(|v| v != how) || !plain_id(&before) {
            return None;
        }
        if before == from {
            chain.reverse();
            return Some(chain);
        }
        if chain.contains(&before) || !project.join(format!("{before}.jsonl")).is_file() {
            return None;
        }
        chain.push(before.clone());
        at = before;
    }
    None
}

/// The conversations of Claude Code's folder project `project` whose records say they were
/// begun from one of `from`, made at `since` or after (where the file system says when a
/// file was made; else written since): (its id, the one it was begun from, how). The newest
/// [`LOOKED_AT`] alone are read, each at its head.
fn begun_from(project: &Path, from: &[String], since_ms: Option<i64>) -> Vec<(String, String, String)> {
    let Ok(entries) = std::fs::read_dir(project) else { return Vec::new() };
    let ms = |t: std::io::Result<std::time::SystemTime>| t.ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as i64);
    let mut files: Vec<(i64, i64, PathBuf)> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            let written = ms(meta.modified()).unwrap_or(0);
            Some((crate::temp::made_at(&e.path()).and_then(|t| ms(Ok(t))).unwrap_or(written), written, e.path()))
        })
        .filter(|(made, _, _)| since_ms.is_none_or(|since| *made + MADE_SLACK_MS >= since))
        .collect();
    files.sort_by_key(|(_, written, _)| std::cmp::Reverse(*written));
    files
        .into_iter()
        .take(LOOKED_AT)
        .filter_map(|(_, _, path)| {
            let id = path.file_stem()?.to_str()?.to_owned();
            let (before, how) = claude_derived_from(&path)?;
            (from.contains(&before) && !from.contains(&id) && plain_id(&id)).then_some((id, before, how))
        })
        .collect()
}

/// Remember only an immediate /clear in this store, as it stood when the
/// person chose its parent. A new or replaced file must still raise a question.
fn clear_record(project: &Path, parent: &str, id: &str) -> Option<String> {
    use sha2::Digest as _;
    use std::os::unix::fs::MetadataExt as _;
    let path = project.join(format!("{id}.jsonl"));
    let file = std::fs::symlink_metadata(&path).ok()?;
    if !file.is_file() {
        return None;
    }
    let mut hash = sha2::Sha256::new();
    hash.update(parent.as_bytes());
    hash.update([0]);
    hash.update(path.as_os_str().as_encoded_bytes());
    hash.update(file.dev().to_le_bytes());
    hash.update(file.ino().to_le_bytes());
    hash.update(file.ctime().to_le_bytes());
    hash.update(file.ctime_nsec().to_le_bytes());
    Some(olo_armada_proto::files::digest_hex(&hash.finalize()))
}

/// Of `held`, those whose files were written last: one, unless another was at the same moment.
/// All of them where when one was isn't known.
fn written_last<'a>(held: &[&'a HeldConversation]) -> Vec<&'a HeldConversation> {
    let last = held.iter().map(|one| one.written).max().flatten();
    let known = held.iter().all(|one| one.written.is_some());
    held.iter().filter(|one| !known || one.written == last).copied().collect()
}

/// Conversation `id`'s record as a run that holds `held` open says it, Codex's: the rollout of
/// it that the run wrote last, where that file is at its path still. None where it holds none
/// of it, and its record is to be looked for. `Ok(None)` where the one it holds is at no path
/// now: whatever is found under its name is another. An error where that path couldn't be
/// looked at.
pub(super) fn held_record(cli: CliKind, held: &[HeldConversation], id: &str) -> Option<std::io::Result<Option<RecordFile>>> {
    let its: Vec<_> = held.iter().filter(|one| cli == CliKind::Codex && one.id == id).collect();
    // (One of those not kept open says nothing of its path: what is named stays.)
    let only = |[one]: [&HeldConversation; 1]| one.record.clone().ok_or_else(|| std::io::Error::other("its rollout wasn’t kept open"))?.there();
    (!its.is_empty()).then(|| <[_; 1]>::try_from(written_last(&its)).map_or(Ok(None), only))
}

/// The conversations `held` are, each once.
fn ids_of<'a>(held: &[&'a HeldConversation]) -> Vec<&'a str> {
    let mut ids: Vec<&str> = held.iter().map(|one| one.id.as_str()).collect();
    ids.dedup();
    ids
}

/// The first words a person gave in a conversation, by its harness's record, one line, cut
/// short: read at its head alone.
fn first_words(cli: CliKind, record: std::fs::File) -> Option<String> {
    let skipped = |t: &str| {
        let t = t.trim_start();
        t.is_empty() || t.starts_with('<') || t.starts_with("Caveat:") || t.starts_with("# AGENTS.md")
    };
    let text = head_objects_of(Some(record), 64, 256 << 10).find_map(|v| {
        let text = match cli {
            CliKind::Claude => {
                if v.get("type").and_then(Value::as_str) != Some("user") || v.get("isMeta").and_then(Value::as_bool) == Some(true) {
                    return None;
                }
                match v.pointer("/message/content")? {
                    Value::String(s) => s.clone(),
                    Value::Array(parts) => {
                        parts.iter().filter(|p| p.get("type").and_then(Value::as_str) == Some("text")).filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join(" ")
                    }
                    _ => return None,
                }
            }
            CliKind::Codex => {
                if v.get("type").and_then(Value::as_str) != Some("response_item") || v.pointer("/payload/role").and_then(Value::as_str) != Some("user") {
                    return None;
                }
                v.pointer("/payload/content")?.as_array()?.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join(" ")
            }
            _ => return None,
        };
        (!skipped(&text)).then_some(text)
    })?;
    Some(super::hooks::one_line(&text, 120))
}

/// The run a report of an agent's conversation came from (a hook's, or the watch's at a
/// turn's end), as it stood before anything was asked of its processes. Once another start
/// is admitted, the report says nothing of the conversation the new run is in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ReportRun {
    pub(super) pty_id: String,
    pub(super) since: Instant,
}

/// What the run held open at its first turn's end. The watcher saves
/// a proof with the turn and reports missing proof only after the save.
pub(super) struct TurnResume {
    pub(super) run: ReportRun,
    pub(super) asked: String,
    pub(super) since: Option<i64>,
    pub(super) proven: bool,
}

/// A turn observed by the terminal watcher belongs to the PTY that produced it.
#[derive(Clone, Copy)]
struct FollowOrigin<'a> {
    agent: &'a StoredAgent,
    pty_id: Option<&'a str>,
    ending: bool,
    run_since: Option<Instant>,
    /// The report it is, waiting still ([`Heard::serial`]).
    heard: Option<u64>,
}

impl<'a> From<&'a StoredAgent> for FollowOrigin<'a> {
    fn from(agent: &'a StoredAgent) -> Self {
        Self { agent, pty_id: None, ending: false, run_since: None, heard: None }
    }
}

impl<'a> FollowOrigin<'a> {
    /// A report of `run`, taken after that run ends too, until another start is admitted.
    fn reported(agent: &'a StoredAgent, run: &'a ReportRun) -> Self {
        Self { agent, pty_id: Some(&run.pty_id), ending: true, run_since: Some(run.since), heard: None }
    }

    /// The record says what became of its report: that waits no more, and nothing that comes
    /// while it is told (a Stop) takes it up again.
    fn dealt_with(&self, engine: &ArmadaEngine) {
        if let (Some(serial), Some(since)) = (self.heard, self.run_since) {
            engine.with_marks(&key_of(self.agent), |m| {
                if m.since == since {
                    m.heard.retain(|one| one.serial != serial);
                }
            });
        }
    }

    /// [`Self::reported`], until `heard` has been dealt with.
    fn heard(agent: &'a StoredAgent, heard: &'a Heard) -> Self {
        Self { heard: Some(heard.serial), ..Self::reported(agent, &heard.run) }
    }

    /// What the watch saw of `run`, taken while its terminal is the agent's.
    fn watched(agent: &'a StoredAgent, run: &'a ReportRun) -> Self {
        Self { ending: false, ..Self::reported(agent, run) }
    }
}

impl FollowOrigin<'_> {
    fn matches(self, engine: &ArmadaEngine, now: &StoredAgent) -> bool {
        now.agent_id == self.agent.agent_id
            && now.manifest.cli == self.agent.manifest.cli
            && self.pty_id.is_none_or(|id| match engine.ptys.get(&now.manifest.tree_id, &now.manifest.handle) {
                Some(session) => session.pty_id == id,
                None => self.ending,
            })
            // (A run that ended by itself keeps its terminal here while the next start is admitted.)
            && self.run_since.is_none_or(|since| engine.runs.lock().unwrap_or_else(|e| e.into_inner()).get(&key_of(now)).is_some_and(|marks| marks.since == since && self.heard.is_none_or(|serial| marks.heard.iter().any(|one| one.serial == serial))))
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static AFTER_FOLLOW_PROBE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(super) static AFTER_BRANCH_TAKEN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(super) static BEFORE_FOLLOW_COMMIT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(super) static AFTER_UNSURE_MARKED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(super) static BEFORE_UNSURE_TOLD: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(super) static AFTER_REPORT_PROBE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(super) static BEFORE_IMPORT_COPY: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(super) static AFTER_LAST_RUN_HEARD: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(super) static BEFORE_EARLY_TAKEN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(super) static STARTS_CONTENDED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(super) static BEFORE_MISMATCH_SAVED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(super) static BEFORE_MISMATCH_TOLD: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(super) static BEFORE_UNPROVEN_TOLD: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(super) static AFTER_FORK_JUDGED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(super) static BEFORE_CALLER_KNOWN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(super) static BEFORE_STOP_SAVED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// What a test leaves to be run at a place in this file.
#[cfg(test)]
type Hook = std::cell::RefCell<Option<Box<dyn FnOnce()>>>;

/// Runs what a test left at `hook` on this thread, once.
#[cfg(test)]
pub(super) fn reached(hook: &'static std::thread::LocalKey<Hook>) {
    if let Some(hook) = hook.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
}

impl ArmadaEngine {
    /// `me`'s run whose sockets are numbered `spawn`, where it is going here.
    pub(super) fn report_run(&self, me: &StoredAgent, spawn: u64) -> Option<ReportRun> {
        let key = key_of(me);
        self.with_run(&key, |m| {
            let session = self.ptys.get(&key.0, &key.1).filter(|s| olo_armada_pty::pty::same_run(s.run, spawn) && s.is_alive())?;
            Some(ReportRun { pty_id: session.pty_id.clone(), since: m.since })
        })
    }

    /// Whether `now` is the record of `run` still, its terminal the agent's, and of the choice
    /// of conversation `seen` was read with. Asked with [`Self::lock_conversation_starts`]
    /// held, which a start and a person's choice take, it stays so till that is let go.
    pub(super) fn of_this_run(&self, seen: &StoredAgent, run: &ReportRun, now: &StoredAgent) -> bool {
        FollowOrigin::watched(seen, run).matches(self, now) && now.lineage.conversation_since_ms == seen.lineage.conversation_since_ms
    }

    /// `f` of `run`'s marks. None once another start of its agent is admitted.
    pub(super) fn with_report_run<T>(&self, key: &(String, String), run: &ReportRun, f: impl FnOnce(&mut super::RunMarks) -> T) -> Option<T> {
        self.with_run(key, |m| (m.since == run.since).then(|| f(m)))
    }

    /// The terminal of `run`, where it is still going.
    pub(super) fn reporting(&self, me: &StoredAgent, run: &ReportRun) -> Option<std::sync::Arc<olo_armada_pty::PtySession>> {
        self.ptys.get(&me.manifest.tree_id, &me.manifest.handle).filter(|s| s.pty_id == run.pty_id && s.is_alive())
    }

    /// Whether a hook's report came from the harness of `run`, `me`'s, itself ([`Own`]):
    /// `sender`, the process that sent it ([`sender_of`]), reaches that harness through
    /// nothing but shells.
    fn report_is_own(&self, me: &StoredAgent, run: &ReportRun, sender: Option<i32>) -> Own {
        let Some(sess) = self.reporting(me, run) else {
            return Own::Unknown("its run isn't running here".into());
        };
        let Some(program) = harness_program(me.manifest.cli) else {
            return Own::Unknown(format!("{} reports nothing of its conversation", me.manifest.cli.as_str()));
        };
        let Some(harness) = process_below(sess.pid, program).and_then(|p| i32::try_from(p).ok()) else {
            return Own::Unknown(format!("its harness's own process ({program}) wasn't found in its run"));
        };
        let Some(pid) = sender else {
            return Own::Unknown("the process that reported couldn't be known".into());
        };
        if pid == harness {
            return Own::Its(harness);
        }
        let mut at = pid;
        for _ in 0..=SHELLS_BETWEEN {
            let Some(up) = olo_armada_pty::tree::parent_of(at) else {
                return Own::Unknown("the process that reported ended as it was read".into());
            };
            if up == harness {
                return Own::Its(harness);
            }
            match program_of(up) {
                Some(name) if SHELLS.contains(&name.as_str()) => at = up,
                Some(_) => return Own::Not,
                None => return Own::Unknown("a process between the report and its harness couldn't be read".into()),
            }
        }
        Own::Not
    }

    /// What a hook of `run`, `me`'s (Claude Code's `Stop`, `StopFailure`,
    /// `UserPromptSubmit`), says of the conversation its turn is in, `sender` the process that
    /// sent it: see the module.
    pub(super) fn conversation_reported(&self, me: &StoredAgent, report: &Value, sender: Option<i32>, run: &ReportRun) {
        let Some(said) = session_of(report) else { return };
        // (A subagent's or a teammate's, inside its harness: never the agent's conversation.)
        if report.get("agent_id").is_some_and(|v| !v.is_null()) {
            return;
        }
        let key = key_of(me);
        // (In the conversation recorded, nothing to follow, but the proof a resume under a new
        // id waits for; in another, followed on its record's own word.)
        if me.lineage.conversation_id.as_deref() == Some(said) {
            let due = self.with_report_run(&key, run, |m| m.proof_due.take()).flatten();
            if let Some((asked, since)) = due {
                self.prove_resume(FollowOrigin::reported(me, run), &asked, said, since);
            }
            return;
        }
        if self.with_report_run(&key, run, |m| m.settled()) != Some(true) {
            return;
        }
        let own = self.report_is_own(me, run, sender);
        let _ = self.follow_report(me, report, own, run, None);
    }

    /// The place of `report`, a hook's of `harness` that `caller` sends, among what its run's
    /// hooks said of its conversation: given it before anything is looked up, by its own
    /// socket alone, in the order the reports come. None where that run isn't going here.
    /// Any `SessionStart` or `SessionEnd` that names its conversation takes one, and any other
    /// report of Claude Code's where something waits: it parts what came before it from what
    /// comes after. A subagent's says nothing of it.
    pub(super) fn place_heard(&self, caller: &CallerContext, harness: CliKind, report: &Value) -> Option<Place<'_>> {
        let Principal::Agent { agent_id, spawn } = &caller.principal else { return None };
        let codex = harness == CliKind::Codex;
        if !codex && harness != CliKind::Claude {
            return None;
        }
        let run_of = self.endpoints.of_principal(agent_id, *spawn)?;
        let key = (run_of.tree_id.clone(), run_of.handle.clone());
        let subagent = !codex && report.get("agent_id").is_some_and(|id| !id.is_null());
        let (run, serial) = self.with_run(&key, |m| {
            let session = self.ptys.get(&key.0, &key.1).filter(|s| olo_armada_pty::pty::same_run(s.run, *spawn) && s.is_alive())?;
            let run = ReportRun { pty_id: session.pty_id.clone(), since: m.since };
            let said = match (report.get("hook_event_name").and_then(Value::as_str).unwrap_or_default(), session_of(report)) {
                _ if subagent => None,
                ("SessionStart", Some(_)) => Some(Said::Began { report: report.clone(), first: None }),
                _ if codex => None,
                ("SessionEnd", Some(left)) => Some(Said::Ended(left.to_owned())),
                // (Of any other, a start or an end that names no conversation among them, one
                // says it for those that follow it.)
                _ if m.branch.is_none() && m.heard.is_empty() || matches!(m.heard.last(), Some(Heard { said: Said::Between, own: Some(_), .. })) => None,
                _ => Some(Said::Between),
            };
            let serial = said.map(|said| {
                m.heard_count += 1;
                m.heard.push(Heard { serial: m.heard_count, said, at: self.clock_at(), run: run.clone(), agent_id: agent_id.clone(), cli: harness, own: None });
                m.heard_count
            });
            Some((run, serial))
        })?;
        Some(Place { engine: self, key, run, serial })
    }

    /// Whose the report at `place` is, one of `me`'s from `sender`, is looked for, and what
    /// was heard is dealt with in turn ([`Self::heard_taken`]): what couldn't be read or
    /// written before is tried again at any report.
    pub(super) fn conversation_heard(&self, me: &StoredAgent, sender: Option<i32>, mut place: Place<'_>) {
        if place.serial.is_some() {
            let own = if me.manifest.cli == CliKind::Codex { Own::Its(0) } else { self.report_is_own(me, &place.run, sender) };
            #[cfg(test)]
            reached(&AFTER_REPORT_PROBE);
            place.known(Some(own));
        }
        self.heard_now(&place.key);
    }

    /// Its start has saved its record: what its hooks said before is dealt with now, and the
    /// watch looks at its run again. (A run that ended before its record was saved, a harness
    /// that ends as it starts, was looked at with the record not yet of it and left, and with
    /// nothing else running the watch slept until another terminal joined: its end was never
    /// told, and the agent stood "Starting", 1 suite in 36 at a load of 90.)
    pub(super) fn start_saved(&self, tree_id: &str, handle: &str) {
        let key = (tree_id.to_owned(), handle.to_owned());
        self.with_run(&key, |m| m.saved = true);
        self.heard_now(&key);
        self.with_run(&key, |m| m.launching = None);
        self.ptys.wake_watchers();
    }

    /// [`Self::heard_taken`], again once a timer is out where the record can't be read or
    /// written now.
    fn heard_now(&self, key: &(String, String)) {
        if self.heard_taken(key).is_err() && self.with_marks(key, |m| std::mem::replace(&mut m.heard_again, true)) == Some(false) {
            self.settled_late(key, None);
        }
    }

    /// What run `key`'s hooks said of its conversation, dealt with one by one in the order
    /// they were heard, each against the record as those before it left it, up to one whose
    /// sender is still looked for ([`Taken`]). Nothing is before its start has saved that
    /// record: judged against the run's before it, a `SessionStart` moved it wrongly. An
    /// error is a record that couldn't be read or written: that report and those after it
    /// wait, for the next report, a timer ([`Self::heard_now`]), the run's end or the next
    /// start. Several may take them at once: each is dealt with once, by the first to write
    /// what became of it ([`FollowOrigin::heard`]).
    pub(super) fn heard_taken(&self, key: &(String, String)) -> Result<Taken, Refusal> {
        self.heard_till_stuck(key).map_err(|stuck| stuck.why)
    }

    /// [`Self::heard_taken`], an error with the report it is of.
    fn heard_till_stuck(&self, key: &(String, String)) -> Result<Taken, Stuck> {
        loop {
            let (next, own) = match self.next_heard(key) {
                Ok(next) => next,
                Err(taken) => return Ok(taken),
            };
            #[cfg(test)]
            reached(&BEFORE_EARLY_TAKEN);
            self.heard_dealt(key, &next, &own).map_err(|why| Stuck { run: next.run.clone(), serial: next.serial, why })?;
        }
    }

    /// Deals with `next`, heard of run `key` from sender `own`: writes what it says of the
    /// conversation, and lets it go unless the record was changed after it was read.
    fn heard_dealt(&self, key: &(String, String), next: &Heard, own: &Own) -> Result<(), Refusal> {
        // (What is held of a `/branch` first: decided, only the record doesn't say so yet,
        // and this one is of the conversation that leaves its agent in. Else where this
        // one settles it. Of its own run alone: the next counts what it hears from 1 again.)
        let waits = |one: &Heard| one.serial == next.serial && one.run == next.run;
        let settled = self.settle_branch(key, |heard, held| heard.iter().any(waits) && (held.decided() || next.settles(own, held)));
        // (Nothing else is said by it: the fork is asked about from here on, saved or not.)
        if !matches!(next.said, Said::Between) {
            settled?;
        }
        let me = match self.db.get_agent(&key.0, &key.1) {
            Ok(me) if me.agent_id == next.agent_id && me.manifest.cli == next.cli => Some(me),
            Ok(_) | Err(DbError::NotFound(_)) => None,
            Err(error) => return Err(error.refusal()),
        };
        let written = match (&next.said, own, me) {
            (Said::Began { report, .. }, _, Some(me)) if next.cli == CliKind::Codex => {
                self.codex_began(&me, report, next)?;
                Written::Nothing
            }
            (Said::Began { report, .. }, _, Some(me)) => self.follow_report(&me, report, own.clone(), &next.run, Some(next))?,
            (Said::Ended(left), Own::Its(harness), Some(me)) => {
                self.conversation_ended(&me, left, *harness, next);
                Written::Nothing
            }
            _ => Written::Nothing,
        };
        if written != Written::Moved {
            self.with_report_run(key, &next.run, |m| m.heard.retain(|one| one.serial != next.serial));
        }
        Ok(())
    }

    /// Whether the report `stuck` names still waits, and its run is still the agent's last.
    fn stuck_still(&self, key: &(String, String), stuck: &Stuck) -> bool {
        self.with_marks(key, |m| m.since == stuck.run.since && m.heard.iter().any(|one| one.serial == stuck.serial)) == Some(true)
    }

    /// The first of what run `key`'s hooks said that waits, and whose it is; or what is to be
    /// said of those that wait where none can be dealt with now. A fork settled already is
    /// passed over where it is said again: it says nothing, of one held since either.
    fn next_heard(&self, key: &(String, String)) -> Result<(Heard, Own), Taken> {
        let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        let marks = runs.get_mut(key).ok_or(Taken::All)?;
        let settled = |report: &Value| report["source"] == "fork" && session_of(report).is_some_and(|id| marks.forks_settled.contains(id));
        marks.heard.retain(|one| !matches!(&one.said, Said::Began { report, .. } if settled(report)));
        let next = marks.heard.first_mut().ok_or(Taken::All)?;
        let own = next.own.clone().filter(|_| marks.saved).ok_or(Taken::Waiting)?;
        if let Said::Began { first: first @ None, .. } = &mut next.said {
            *first = Some(!std::mem::replace(&mut marks.began_seen, true));
        }
        Ok((next.clone(), own))
    }

    /// What was heard of run `key` last, settled before its next start. One whose sender is
    /// still looked for stands between those around it, no one's any more; and nothing is of
    /// a start that never saved its record.
    pub(super) fn last_run_settled(&self, key: &(String, String)) -> Result<(), Refusal> {
        self.with_marks(key, |m| {
            if !m.saved {
                m.heard.clear();
            }
            m.heard.iter_mut().filter(|one| one.own.is_none()).for_each(Heard::stands_between);
        });
        // (Where another has taken its place since, its start asks this again.)
        if self.heard_taken(key)? == Taken::All {
            self.branch_settled(key, None, None)?;
        }
        Ok(())
    }

    /// What run `key`'s hooks said of the conversation before is passed over: a person has
    /// chosen another. With [`Self::lock_conversation_starts`] held, once that is saved.
    pub(super) fn heard_over(&self, key: &(String, String)) {
        self.with_marks(key, |m| m.heard.clear());
    }

    /// `f` of the marks of run `key`, where it has any.
    fn with_marks<T>(&self, key: &(String, String), f: impl FnOnce(&mut super::RunMarks) -> T) -> Option<T> {
        self.runs.lock().unwrap_or_else(|e| e.into_inner()).get_mut(key).map(f)
    }

    /// Whether `heard`, of `me`, waits still, and `now` is its run's record.
    pub(super) fn heard_stands(&self, me: &StoredAgent, heard: &Heard, now: &StoredAgent) -> bool {
        FollowOrigin::heard(me, heard).matches(self, now)
    }

    /// A report of the harness of `run`, `me`'s (`own`: whose), taken: see the module.
    /// `heard`: the `SessionStart` it is, None for a turn's.
    fn follow_report(&self, me: &StoredAgent, report: &Value, own: Own, run: &ReportRun, heard: Option<&Heard>) -> Result<Written, Refusal> {
        let Some(said) = session_of(report) else { return Ok(Written::Nothing) };
        let key = key_of(me);
        let origin = heard.map_or_else(|| FollowOrigin::reported(me, run), |heard| FollowOrigin::heard(me, heard));
        let source = report.get("source").and_then(Value::as_str).unwrap_or_default();
        let first = matches!(heard, Some(Heard { said: Said::Began { first: Some(true), .. }, .. }));
        let Some(asked) = self.with_report_run(&key, run, |m| m.asked.clone()) else { return Ok(Written::Nothing) };
        let recorded = me.lineage.conversation_id.clone();
        if recorded.as_deref() == Some(said) {
            // (Its harness's word, as its run began, that it resumed the one asked for.)
            if first && matches!(own, Own::Its(_)) && source == "resume" && asked.as_deref() == Some(said) {
                self.resume_proven(origin, said, me.lineage.conversation_since_ms)?;
            }
            return Ok(Written::Nothing);
        }
        if let Some(heard) = heard
            && source == "fork"
        {
            self.forked(me, recorded.as_deref(), said, &own, heard);
            return Ok(Written::Nothing);
        }
        match own {
            Own::Not => return Ok(Written::Nothing),
            Own::Unknown(why) => return self.unsure_from(origin, Some(said), &why),
            Own::Its(_) => {}
        }
        if let Some(other) = self.in_it_now(me, said) {
            return self.unsure_from(origin, Some(said), &format!("it is {other}'s conversation now"));
        }
        let project = self.store_of(&me.manifest).claude_projects().join(claude_project_key(&me.manifest.cwd));
        let transcript = project.join(format!("{said}.jsonl"));
        match (heard.is_some(), source) {
            // (Claude Code's `/clear`: its new record is written at its first turn.)
            (true, "clear") => self.follow_to_from(origin, recorded.as_deref(), &[said.to_owned()], ConversationChange::Clear, Some(RecordFile::named(transcript)), false),
            // (Its start's resume, gone on with under a new id: the one asked for where its
            // record says it was begun from it, proven at once or at its turn's end.)
            (true, "resume") if first && asked.is_some() && asked == recorded => {
                let proven = transcript.is_file().then(|| chain_back(&project, recorded.as_deref(), said, None).is_some());
                let written = self.follow_to_from(origin, recorded.as_deref(), &[said.to_owned()], ConversationChange::Resume, Some(RecordFile::named(transcript)), proven == Some(true))?;
                // (What is said of it later is of this change alone, not of the same
                // conversation chosen again.)
                if let Written::At(since) = written {
                    match proven {
                        Some(true) => {}
                        Some(false) => self.resume_mismatch(FollowOrigin::reported(me, run), recorded.as_deref().unwrap_or_default(), said, Some(since)),
                        None => {
                            self.with_report_run(&key, run, |m| m.proof_due = recorded.clone().map(|asked| (asked, since)));
                        }
                    }
                }
                Ok(written)
            }
            // (A `/resume` within the run: of its folder's, its record there.)
            (true, "resume") if transcript.is_file() => self.follow_to_from(origin, recorded.as_deref(), &[said.to_owned()], ConversationChange::Resume, Some(RecordFile::named(transcript)), false),
            (true, "resume") => self.unsure_from(origin, Some(said), "it resumed a conversation whose record isn't in its folder's project"),
            (true, other) => self.unsure_from(origin, Some(said), &format!("its harness began another conversation ({})", if other.is_empty() { "no reason given" } else { other })),
            // (A turn's, its `SessionStart` not heard: its record's word alone, written by now
            // or at its turn's end.)
            (false, _) if !transcript.is_file() => Ok(Written::Nothing),
            (false, _) => match chain_back(&project, recorded.as_deref(), said, Some("clear")) {
                Some(chain) => self.follow_to_from(origin, recorded.as_deref(), &chain, ConversationChange::Clear, Some(RecordFile::named(transcript)), false),
                None => self.unsure_from(origin, Some(said), "its record doesn't lead back to the one recorded through /clear alone"),
            },
        }
    }

    /// Its harness's `SessionStart` `source: fork` under `to` (`heard`; `own`: whose), the
    /// record naming `from`: Claude Code's `/branch`, followed where its harness said
    /// `SessionEnd` of `from` just before (or says it just after: held till then) and `to`'s
    /// record says it is a copy of `from`; anything else asked of a person (see the module).
    /// It is held until the record says either ([`Self::branch_settled`]). Said again, it
    /// says nothing, held still or settled.
    fn forked(&self, me: &StoredAgent, from: Option<&str>, to: &str, own: &Own, heard: &Heard) {
        let (key, run) = (key_of(me), &heard.run);
        let again = self.with_report_run(&key, run, |m| m.forks_settled.contains(to) || matches!(&m.branch, Some(Branch::Forked { to: held, .. }) if held == to));
        if again == Some(true) {
            return;
        }
        // (Judged before it is held: its other half, heard meanwhile, waits its turn.)
        let (harness, why) = match own {
            Own::Its(harness) => (Some(*harness), self.fork_unproven(me, from, to)),
            Own::Unknown(why) => (None, Some(why.clone())),
            Own::Not => (None, Some("its harness left the conversation, and a fork of it began in another program (as Claude Code's /background makes one)".to_owned())),
        };
        #[cfg(test)]
        reached(&AFTER_FORK_JUDGED);
        let held = self.with_report_run(&key, run, |m| {
            // (Another may have dealt with it meanwhile.)
            let waiting = m.heard.len();
            m.heard.retain(|one| one.serial != heard.serial);
            if m.heard.len() == waiting {
                return None;
            }
            let (left_just_now, its) = match &m.branch {
                Some(Branch::Ended { left, harness: h, at, agent_id, cli, pty_id, conversation_since_ms }) => (
                    Some(left.as_str()) == from && apart(*at, heard.at) <= BRANCH_WITHIN,
                    Some(*h) == harness && *agent_id == me.agent_id && *cli == me.manifest.cli && *pty_id == run.pty_id && *conversation_since_ms == me.lineage.conversation_since_ms,
                ),
                _ => (false, false),
            };
            // (Another program's: a nested `claude`'s fork is never the agent's, and nothing is
            // said of it. Just after its own harness said it left the conversation recorded,
            // though, it is that conversation's fork going on elsewhere, as Claude Code's
            // `/background` makes one in its own background service: asked, never followed.)
            if *own == Own::Not && !left_just_now {
                return None;
            }
            let paired = left_just_now && its && why.is_none();
            let decided = paired || why.is_some();
            m.branch = Some(Branch::Forked {
                from: from.map(str::to_owned),
                to: to.to_owned(),
                harness: harness.unwrap_or_default(),
                at: heard.at,
                agent_id: me.agent_id.clone(),
                cli: me.manifest.cli,
                pty_id: run.pty_id.clone(),
                since: run.since,
                conversation_since_ms: me.lineage.conversation_since_ms,
                why,
                paired,
            });
            Some(decided)
        });
        // (Settled now where that is known, or once its timer is out where it can't be saved.)
        if let Some(Some(decided)) = held
            && !(decided && self.branch_settled(&key, Some(heard.at), None).is_ok())
        {
            self.settled_late(&key, Some(heard.at));
        }
    }

    /// Why the fork `to` can't be followed from `from`, in words: another agent is in it, or
    /// its own record doesn't say it is a copy of `from`.
    fn fork_unproven(&self, me: &StoredAgent, from: Option<&str>, to: &str) -> Option<String> {
        if let Some(other) = self.in_it_now(me, to) {
            return Some(format!("it is {other}'s conversation now"));
        }
        match from.and_then(|_| claude_forked_from(&self.claude_record_of(me, to))) {
            Some(copied) if Some(copied.as_str()) == from => None,
            Some(copied) => Some(format!("its harness branched {copied}, not the conversation recorded")),
            None => Some(FORK_UNSAID.to_owned()),
        }
    }

    /// Where Claude Code keeps conversation `id` of `me`'s folder.
    fn claude_record_of(&self, me: &StoredAgent, id: &str) -> PathBuf {
        self.store_of(&me.manifest).claude_projects().join(claude_project_key(&me.manifest.cwd)).join(format!("{id}.jsonl"))
    }

    /// What run `key`'s hooks said, and the fork held as heard `at` where one is given,
    /// settled by a one-shot timer, where nothing has till then.
    fn settled_late(&self, key: &(String, String), at: Option<Instant>) {
        let engine = self.self_weak.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let key = key.clone();
        let mut until = self.clock_at() + BRANCH_WITHIN;
        let _ = std::thread::Builder::new().name("armada-branch".into()).spawn(move || {
            // (By the clock the two halves are timed by.)
            while let Some(eng) = Self::when_clock_at(&engine, until) {
                if at.is_none() {
                    eng.with_marks(&key, |m| m.heard_again = false);
                }
                let (Ok(taken), Some(at)) = (eng.heard_taken(&key), at) else { return };
                // (Its other half may be among those that wait.)
                let held = || eng.with_marks(&key, |m| matches!(m.branch, Some(Branch::Forked { at: held, .. }) if held == at));
                if taken == Taken::All || held() != Some(true) {
                    let _ = eng.branch_settled(&key, Some(at), None);
                    return;
                }
                until = eng.clock_at() + BRANCH_WITHIN;
            }
        });
    }

    /// Claude Code's `SessionEnd` of `left` (`/clear`, `/resume`, `/branch`, its exit), said by
    /// `me`'s own harness, process `harness` (`heard`): nothing by itself. Of the conversation
    /// recorded, half a `/branch`, held for the fork's `SessionStart`. (Where that was heard
    /// first, it has settled it: [`Heard::settles`].)
    fn conversation_ended(&self, me: &StoredAgent, left: &str, harness: i32, heard: &Heard) {
        let ended = (me.lineage.conversation_id.as_deref() == Some(left)).then(|| Branch::Ended {
            left: left.to_owned(),
            harness,
            at: heard.at,
            agent_id: me.agent_id.clone(),
            cli: me.manifest.cli,
            pty_id: heard.run.pty_id.clone(),
            conversation_since_ms: me.lineage.conversation_since_ms,
        });
        self.with_report_run(&key_of(me), &heard.run, |m| {
            // (Another may have dealt with it meanwhile.)
            let waiting = m.heard.len();
            m.heard.retain(|one| one.serial != heard.serial);
            if m.heard.len() < waiting {
                m.branch = ended;
            }
        });
    }

    /// What is held of a `/branch` for run `key`, settled: a fork whose two halves were heard
    /// followed, where its record still says it is a copy of the one before; any other fork
    /// (the one held at `at`, where it is given: its timer's) asked of a person, whatever is
    /// heard from then on; a `SessionEnd` let go.
    /// An error is a record that couldn't be read or saved: the fork is still held, for its
    /// timer, the run's end or the next start to settle ([`ArmadaEngine::admit_start`]).
    pub(super) fn branch_settled(&self, key: &(String, String), at: Option<Instant>, ending_pty: Option<&str>) -> Result<(), Refusal> {
        self.settle_branch(key, |_, held| match (held, at) {
            // (A timer settles only the fork it was armed for.)
            (Branch::Forked { at: held_at, .. }, Some(at)) => *held_at == at,
            (Branch::Ended { .. }, Some(_)) => false,
            (Branch::Forked { pty_id, .. } | Branch::Ended { pty_id, .. }, None) => ending_pty.is_none_or(|ending| ending == pty_id),
        })
    }

    /// [`Self::branch_settled`], of what is held where `settles` says so of it and of what of
    /// its run's waits.
    fn settle_branch(&self, key: &(String, String), settles: impl FnOnce(&[Heard], &mut Branch) -> bool) -> Result<(), Refusal> {
        let held = self.with_marks(key, |marks| {
            if !marks.branch.as_mut().is_some_and(|held| settles(&marks.heard, held)) {
                return None;
            }
            // Stop must also be able to settle a fork while its timer is writing.
            match &mut marks.branch {
                Some(Branch::Forked { why, paired, .. }) => {
                    if !*paired {
                        why.get_or_insert_with(|| FORK_UNSAID.to_owned());
                    }
                    marks.branch.clone()
                }
                _ => marks.branch.take(),
            }
        });
        #[cfg(test)]
        AFTER_BRANCH_TAKEN.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });
        let Some(Branch::Forked { from, to, agent_id, cli, pty_id, since, conversation_since_ms, why, at: branch_at, .. }) = held.flatten() else { return Ok(()) };
        let me = self.db.get_agent(&key.0, &key.1).map_err(|e| e.refusal())?;
        let same_branch = |branch: &Branch| matches!(branch, Branch::Forked { at, pty_id: pending, .. } if *at == branch_at && *pending == pty_id);
        // Stop may already have settled the cloned report, and a person may
        // have chosen a conversation since. A timer cannot reopen that choice.
        if self.with_marks(key, |m| m.branch.as_ref().is_some_and(same_branch)) != Some(true) {
            return Ok(());
        }
        if me.agent_id == agent_id && me.manifest.cli == cli && me.lineage.conversation_id == from && me.lineage.conversation_since_ms == conversation_since_ms {
            // The timer may run after Stop removes the PTY but before the run
            // has ended. Its report still belongs to this agent and harness.
            let origin = FollowOrigin { agent: &me, pty_id: Some(&pty_id), ending: true, run_since: Some(since), heard: None };
            // (Asked again where both its halves were heard: a save that failed may be long ago.)
            match why.or_else(|| self.fork_unproven(&me, from.as_deref(), &to)) {
                None => self.follow_to_from(origin, from.as_deref(), std::slice::from_ref(&to), ConversationChange::Fork, Some(RecordFile::named(self.claude_record_of(&me, &to))), false)?,
                Some(why) => self.unsure_from(origin, Some(&to), &why)?,
            };
        }
        let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(marks) = runs.get_mut(key)
            && marks.branch.as_ref().is_some_and(same_branch)
        {
            marks.branch = None;
            marks.forks_settled.insert(to);
        }
        Ok(())
    }

    /// The agent other than `me` whose conversation `id` is now, by its handle.
    fn in_it_now(&self, me: &StoredAgent, id: &str) -> Option<String> {
        self.conversation_owner(Some(me), me.manifest.cli, id, &self.lock_conversation_starts()).ok().flatten()
    }

    /// The agent other than `me` (None: one not made yet) whose conversation `id` of `cli`'s
    /// is: one that can write to it now, else one whose record names it, whoever was in it
    /// before. A read-only fork's record names its parent's without owning it.
    pub(super) fn conversation_owner(&self, me: Option<&StoredAgent>, cli: CliKind, id: &str, starts: &super::ConversationStarts) -> Result<Option<String>, (String, String)> {
        if let Some(active) = self.conversation_owner_with_starts(me, cli, id, starts)? {
            return Ok(Some(active));
        }
        let recorded = self.db.list_stored_agents(None).map_err(|e| e.refusal())?.into_iter().find(|a| {
            let inherited = a.lineage.is_fork && a.lineage.read_only_fork && a.lineage.fork_of_session_id.as_deref() == Some(id);
            me.is_none_or(|me| a.agent_id != me.agent_id) && a.manifest.cli == cli && a.lineage.conversation_id.as_deref() == Some(id) && !inherited
        });
        Ok(recorded.map(|a| format!("{}/{}", a.manifest.tree_id, a.manifest.handle)))
    }

    /// What the next start of `manifest`'s agent makes of conversation `id`, the one it is in
    /// now, as that start judges it. Codex's, which its run holds open, may be one that start
    /// refuses, forgets for another folder's, or has no record of ([`Self::resume_owned`]).
    pub(super) fn next_start_says(&self, manifest: &AgentManifest, id: &str) -> String {
        let cwd = &manifest.cwd;
        let owner = if manifest.cli == CliKind::Codex { crate::conversations::owner(manifest.cli, &self.store_of(manifest), cwd, id) } else { Owner::Its };
        match owner {
            Owner::Its => "Its next start resumes it.".into(),
            _ if self.managed_launch(manifest.cli) => format!("Its next start would be refused: {MANAGED_UNVERIFIED}"),
            Owner::Another { folders, .. } => format!("Its next start forgets it and starts afresh: its record says it is of {}, not of {cwd}.", self.folders_named(&folders)),
            Owner::Unknown { refused: true, .. } => format!("Its next start would be refused: {}", codex_unverified(id, cwd).1),
            Owner::Unknown { .. } => "Its next start can’t resume it: Codex’s record of it is gone.".into(),
        }
    }

    /// The record of `origin`'s agent moved from `from` through `chain` (oldest first) to its
    /// last, by `via`, that one's record `transcript` where it is still there
    /// ([`Self::record_stands`]); `verified` where its harness's own word proves it is the
    /// conversation its start asked for. Nothing where the record moved meanwhile. Told as an
    /// event (`conversation_changed`) and to the desktops. An error where the record couldn't be
    /// written, or whose the conversation is couldn't be read: neither that nor that a person is
    /// asked is recorded.
    fn follow_to_from(&self, origin: FollowOrigin<'_>, from: Option<&str>, chain: &[String], via: ConversationChange, transcript: Option<RecordFile>, verified: bool) -> Result<Written, Refusal> {
        let me = origin.agent;
        let Some(to) = chain.last() else { return Ok(Written::Nothing) };
        // (After the one before, which was chosen in this same millisecond.)
        let at = now_ms().max(me.lineage.conversation_since_ms.unwrap_or_default().saturating_add(1));
        let mut next = self.next_start_says(&me.manifest, to);
        #[cfg(test)]
        BEFORE_FOLLOW_COMMIT.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });
        // (Looked at before any lock is taken, and what was made of its next start judged again
        // where its record has gone since.)
        let there = transcript.as_ref().is_some_and(RecordFile::stands);
        let path = transcript.as_ref().filter(|_| there).and_then(|record| path_kept(&record.path));
        if transcript.is_some() && !there {
            next = self.next_start_says(&me.manifest, to);
        }
        // The probe may have taken long enough for another run to reserve this ID.
        // Check again at the commit, under the same lock used to admit starts.
        let starts = self.lock_conversation_starts();
        if let Some(other) = self.conversation_owner(Some(me), me.manifest.cli, to, &starts)? {
            drop(starts);
            let asked = self.unsure_from(origin, Some(to), &format!("it is {other}'s conversation now"))?;
            return Ok(if asked == Written::Moved { asked } else { Written::Nothing });
        }
        let (mut stands, mut moved) = (true, false);
        let written = self.db.update_agent_if(&me.manifest.tree_id, &me.manifest.handle, |now| {
            stands = now.lineage.conversation_id.as_deref() == from && now.lineage.conversation_since_ms == me.lineage.conversation_since_ms;
            if !origin.matches(self, now) || !stands {
                return false;
            }
            for between in &chain[..chain.len() - 1] {
                now.lineage.moved_to(between, None, via, at, me.manifest.cli);
            }
            moved = now.lineage.moved_to(to, path, via, at, me.manifest.cli);
            if moved && now.manifest.conversation_id.as_deref().is_some_and(|id| id != to) {
                now.manifest.conversation_id = None;
            }
            // (Begun by its harness and not written yet: a stop before its first turn has
            // nothing to resume, and starts afresh, as `/clear` meant.)
            now.lineage.fresh_unconfirmed = !there && via == ConversationChange::Clear;
            now.lineage.unsure = None;
            now.lineage.conversation_since_ms = Some(at);
            // (Its rules' mark is the conversation's that was begun with them.)
            now.lineage.begun_with_rules = None;
            if verified {
                now.lineage.resume_verified = true;
                now.lineage.last_verified_at = Some(at);
            }
            true
        });
        let (now, changed) = written.map_err(|e| e.refusal())?;
        if changed {
            origin.dealt_with(self);
        }
        if !stands {
            return Ok(Written::Moved);
        }
        if !changed || !moved {
            return Ok(if changed { Written::At(at) } else { Written::Nothing });
        }
        let handle = &me.manifest.handle;
        let between = chain.len() - 1;
        let before = from.map(|f| format!(" The one before, {f}, is kept in its history{}.", if between > 0 { format!(" with the {between} between") } else { String::new() })).unwrap_or_default();
        let how = match via {
            ConversationChange::Clear if between > 0 => format!("its harness began {} new conversations with /clear, unheard until now", between + 1),
            ConversationChange::Clear => "its harness began a new conversation with /clear".to_owned(),
            ConversationChange::Resume if verified => "its harness went on with the conversation asked for under a new id, its record begun from it".to_owned(),
            ConversationChange::Resume => "its harness resumed another of its folder's conversations".to_owned(),
            ConversationChange::New => "its harness began a new conversation".to_owned(),
            ConversationChange::Fork => "its harness went on in a branch of it (/branch), its record a copy of the one before".to_owned(),
            other => other.said().to_owned(),
        };
        let _ = self.emit(
            &me.manifest.tree_id,
            Some(&me.agent_id),
            Some(handle),
            EventKind::DaemonNotice,
            format!("{handle}'s conversation is {to} now: {how}. {next}{before}"),
            json!({ "conversation_changed": true, "from": from, "to": to, "via": via, "between": &chain[..between], "verified": verified }),
            None,
        );
        self.broadcast(ServerPush::AgentUpdated(self.view_of(&now)));
        drop(starts);
        self.record_stands(now, transcript.as_ref(), origin.pty_id);
        Ok(Written::At(at))
    }

    /// Its harness's word that its start resumed `id`, the conversation recorded at `since`:
    /// nothing of the same one chosen again after. An error where that couldn't be saved.
    fn resume_proven(&self, origin: FollowOrigin<'_>, id: &str, since: Option<i64>) -> Result<(), Refusal> {
        let me = origin.agent;
        let _starts = self.lock_conversation_starts();
        let written = self.db.update_agent_if(&me.manifest.tree_id, &me.manifest.handle, |now| {
            if !origin.matches(self, now) || now.lineage.conversation_id.as_deref() != Some(id) || now.lineage.conversation_since_ms != since {
                return false;
            }
            now.lineage.resume_verified = true;
            now.lineage.last_verified_at = Some(now_ms());
            true
        });
        if let (now, true) = written.map_err(|e| e.refusal())? {
            self.broadcast(ServerPush::AgentUpdated(self.view_of(&now)));
        }
        Ok(())
    }

    /// A resume under a new id (`said`, followed at `since`), its record written now: proven
    /// the one asked for where it was begun from it, else a mismatch.
    fn prove_resume(&self, origin: FollowOrigin<'_>, asked: &str, said: &str, since: i64) {
        let me = origin.agent;
        let project = self.store_of(&me.manifest).claude_projects().join(claude_project_key(&me.manifest.cwd));
        if chain_back(&project, Some(asked), said, None).is_some() {
            let _ = self.resume_proven(origin, said, Some(since));
        } else {
            self.resume_mismatch(origin, asked, said, Some(since));
        }
    }

    /// Its start asked for `expected` and its harness went on in `actual`, not begun from
    /// it: said as a mismatch, as the screen's was. Its record has followed `actual`, at
    /// `since`; the one asked for is in its history, for a person to choose again. Nothing is
    /// said once a person has chosen, `actual` itself too.
    fn resume_mismatch(&self, origin: FollowOrigin<'_>, expected: &str, actual: &str, since: Option<i64>) {
        let me = origin.agent;
        let state = AgentState::ResumeMismatch { expected: expected.to_owned(), actual: actual.to_owned() };
        #[cfg(test)]
        reached(&BEFORE_MISMATCH_SAVED);
        let _starts = self.lock_conversation_starts();
        let Ok((_, true)) = self.db.update_agent_if(&me.manifest.tree_id, &me.manifest.handle, |now| {
            if !origin.matches(self, now) || now.lineage.conversation_id.as_deref() != Some(actual) || now.lineage.conversation_since_ms != since {
                return false;
            }
            now.state = state.clone();
            true
        }) else {
            return;
        };
        #[cfg(test)]
        reached(&BEFORE_MISMATCH_TOLD);
        let _ = self.emit(
            &me.manifest.tree_id,
            Some(&me.agent_id),
            Some(&me.manifest.handle),
            EventKind::ResumeMismatch,
            format!("{}'s start asked for {expected}; its harness went on in {actual}, not begun from it. Its record follows {actual}; `oa session use` chooses {expected} again", me.manifest.handle),
            json!({ "expected": expected, "actual": actual }),
            None,
        );
    }

    /// Its harness said it is in `reported` (where it named one), which couldn't be proven
    /// its own (`why`): the record stays, marked unsure, and its next start asks. Told once
    /// for each conversation reported, to its events and its tree's people. An error where the
    /// record couldn't be marked, or its event kept: neither is then, and asked again both are.
    fn unsure_from(&self, origin: FollowOrigin<'_>, reported: Option<&str>, why: &str) -> Result<Written, Refusal> {
        let me = origin.agent;
        let at_ms = now_ms();
        let (tree, handle) = (&me.manifest.tree_id, &me.manifest.handle);
        // (Held till it is told: another report's marking, a start and a person's choice,
        // which settles this one, wait for the notice. A Stop leaves it standing.)
        let starts = self.lock_conversation_starts();
        let mut stands = true;
        let written = self.db.update_agent_telling(
            tree,
            handle,
            |now| {
                stands = now.lineage.conversation_since_ms == me.lineage.conversation_since_ms;
                if !origin.matches(self, now)
                    || !stands
                    || now.lineage.unsure.as_ref().is_some_and(|u| u.reported.as_deref() == reported)
                    || (reported.is_some() && now.lineage.conversation_id.as_deref() == reported)
                {
                    return false;
                }
                now.lineage.unsure = Some(ConversationUnsure { reported: reported.map(str::to_owned), at_ms, why: why.to_owned(), passed_over: false });
                true
            },
            |now| {
                let recorded = now.lineage.conversation_id.as_deref().unwrap_or("none");
                let named = reported.map(|r| format!(", {r},")).unwrap_or_default();
                let summary = format!(
                    "{handle}'s harness says it is in another conversation{named} that couldn't be proven its own: {why}. Its record still names {recorded}; its next start asks which to resume (`oa session use {tree} {handle} ID`, or `--fresh`)."
                );
                // (`at_ms`, its marking's: Activity's item stands while that marking does.)
                (EventKind::DaemonNotice, summary, json!({ "conversation_to_choose": true, "conversation_id": recorded, "reported": reported, "why": why, "at_ms": at_ms }))
            },
        );
        let (now, event) = written.map_err(|e| e.refusal())?;
        let Some(event) = event else { return Ok(if stands { Written::Nothing } else { Written::Moved }) };
        origin.dealt_with(self);
        #[cfg(test)]
        BEFORE_UNSURE_TOLD.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });
        let summary = event.summary.clone();
        self.broadcast(ServerPush::Event(event));
        self.notify_users(tree, Some(handle), &format!("{handle}'s conversation may have changed"), &summary, false);
        self.broadcast(ServerPush::AgentUpdated(self.view_of(&now)));
        drop(starts);
        #[cfg(test)]
        AFTER_UNSURE_MARKED.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });
        Ok(Written::At(at_ms))
    }

    /// Each digest is 64 hex digits. At most LOOKED_AT records, the 20-digit
    /// selection time and their separators fit in 32,520 bytes.
    fn chosen_over(&self, stored: &StoredAgent) -> std::collections::HashSet<String> {
        let Some(since) = stored.lineage.conversation_since_ms else { return Default::default() };
        let Ok(Some(saved)) = self.db.get_meta(&crate::db::clear_choice_key(&stored.agent_id)) else { return Default::default() };
        if saved.len() > 20 + 65 * LOOKED_AT {
            return Default::default();
        }
        let Some(records) = saved.strip_prefix(&format!("{since}:")) else { return Default::default() };
        records.split(':').take(LOOKED_AT).filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())).map(str::to_owned).collect()
    }

    /// Look for a missed Claude /clear without changing the agent's record.
    pub(super) fn missed_clear(&self, stored: &StoredAgent) -> Option<String> {
        if stored.lineage.unsure.is_some() || stored.manifest.cli != CliKind::Claude {
            return None;
        }
        let recorded = stored.lineage.conversation_id.as_ref()?;
        let project = self.store_of(&stored.manifest).claude_projects().join(claude_project_key(&stored.manifest.cwd));
        let since = stored
            .lineage
            .conversation_since_ms
            .or_else(|| crate::temp::made_at(&project.join(format!("{recorded}.jsonl"))).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as i64));
        let mut children = begun_from(&project, std::slice::from_ref(recorded), since).into_iter().filter_map(|(id, _, how)| (how == "clear").then_some(id)).peekable();
        children.peek()?;
        let passed = self.chosen_over(stored);
        children.find(|id| passed.is_empty() || clear_record(&project, recorded, id).is_none_or(|hash| !passed.contains(&hash)))
    }

    /// Why `stored` may not start as it is, where its conversation is unsure: marked so by
    /// its hooks, or found so now (asked all the same where that couldn't be recorded, never
    /// resumed by a guess). The refusal names both and the person's verb.
    pub(super) fn start_asks(&self, stored: &mut StoredAgent) -> Option<(String, String)> {
        if let Some(id) = self.missed_clear(stored) {
            let why = format!("its harness's record says {id} was begun from it by /clear, unheard by the daemon");
            let marked = self.unsure_from((&*stored).into(), Some(&id), &why).and_then(|_| self.db.get_agent(&stored.manifest.tree_id, &stored.manifest.handle).map_err(|e| e.refusal()));
            stored.lineage.unsure = match marked {
                Ok(now) => now.lineage.unsure,
                Err((_, error)) => {
                    tracing::warn!(agent = %stored.manifest.handle, %error, "its conversation, found unsure as it starts, could not be marked so");
                    Some(ConversationUnsure { reported: Some(id), at_ms: now_ms(), why, passed_over: false })
                }
            };
        }
        let unsure = stored.lineage.unsure.as_ref()?;
        let (tree, handle) = (&stored.manifest.tree_id, &stored.manifest.handle);
        let recorded = stored.lineage.conversation_id.as_deref().unwrap_or("none");
        let reported = unsure.reported.as_deref().map(|r| format!(" or `oa session use {tree} {handle} {r}` (the one its harness named)")).unwrap_or_default();
        Some((
            "conversation_to_choose".into(),
            format!(
                "the conversation of `{handle}` is unsure ({}), and it isn’t resumed by a guess: choose, then start it: `oa session use {tree} {handle} {recorded}` (its record’s){reported}, or `oa session use {tree} {handle} --fresh`. `oa session list {tree} {handle}` shows them",
                unsure.why
            ),
        ))
    }

    /// A tree's start or a restart passing over `stored`, unsure (`what` it wasn't): said once
    /// for its being unsure, not at each.
    pub(super) fn passed_over(&self, stored: &StoredAgent, why: &str, what: &str) {
        let mut first = false;
        let _ = self.db.update_agent(&stored.manifest.tree_id, &stored.manifest.handle, |now| {
            if let Some(u) = now.lineage.unsure.as_mut()
                && !u.passed_over
            {
                u.passed_over = true;
                first = true;
            }
        });
        if first {
            let handle = &stored.manifest.handle;
            let _ = self.emit(
                &stored.manifest.tree_id,
                Some(&stored.agent_id),
                Some(handle),
                EventKind::DaemonNotice,
                format!("{handle} wasn't {what}: {why}"),
                json!({ "conversation_to_choose": true, "passed_over": true }),
                None,
            );
        }
    }

    /// `oa session use`: a person's word that `handle` resumes `chosen` (None: begins
    /// afresh) at its next start. See `Request::SessionUse`.
    ///
    /// While a handover waits, a choice is refused: the next start gives the handover first.
    /// Where that start would itself refuse until a conversation is chosen, the choice is
    /// taken and the handover stays queued for the start. With both refused, a stopped agent
    /// had no way on.
    pub(super) fn session_use(&self, caller: &CallerContext, tree_id: &str, handle: &str, chosen: Option<String>, chosen_cli: Option<CliKind>) -> Result<ResponseData, (String, String)> {
        let dbe = |e: crate::db::DbError| e.refusal();
        let held = self.hold_run_queued(tree_id, handle, RunWork::Choose);
        let mut stored = self.db.get_agent(tree_id, handle).map_err(dbe)?;
        let cli = stored.manifest.cli;
        if let Some(id) = chosen.as_deref() {
            let foreign = stored.lineage.left.iter().find(|left| left.id == id && left.cli.is_some_and(|owner| owner != cli)).and_then(|left| left.cli);
            if let Some(owner) = chosen_cli.filter(|owner| *owner != cli).or(foreign.filter(|_| chosen_cli.is_none())) {
                return Err(("foreign_conversation".into(), format!("Conversation {id} belongs to {}. {handle} uses {}, which can open only its own conversations. The old transcript stays in Conversation.", owner.display_name(), cli.display_name())));
            }
        }
        if let Some(sess) = self.ptys.get(tree_id, handle).filter(|s| s.is_alive()) {
            return Err(("running".into(), format!("`{handle}` is running (pid {}): stop it first to choose its conversation", sess.pid)));
        }
        let handover_waits = self.db.handover_pending(tree_id, handle).map_err(dbe)?;
        let stands_in = |agent: &StoredAgent| (agent.lineage.conversation_id.clone(), agent.lineage.conversation_since_ms);
        // A start can require a choice before the record is marked
        // unsure. Save which conversation blocked it, then check the
        // same one still stands when saving the choice.
        let (mut unread, mut blocked, mut clear) = (None, None, None);
        if handover_waits {
            let before = stands_in(&stored);
            // (What can be settled now is, as a start settles it. A report whose sender is
            // still looked for waits on: only a start, or a choice once saved, drops it.)
            match self.heard_till_stuck(&held.key) {
                Ok(Taken::All) => self.branch_settled(&held.key, None, None)?,
                Ok(Taken::Waiting) => {}
                Err(stuck) if stuck.why.0 == "conversation_unread" => unread = Some((stuck, before)),
                Err(stuck) => return Err(stuck.why),
            }
            #[cfg(test)]
            reached(&AFTER_LAST_RUN_HEARD);
            stored = self.db.get_agent(tree_id, handle).map_err(dbe)?;
        }
        let store = self.store_of(&stored.manifest);
        // Claude's managed folder still needs a verified record when Account Pool
        // is offline or has put new starts on hold.
        let managed = || store.managed_claude() || self.managed_launch(cli);
        // An unread report can settle while we wait. A refusal to
        // verify the conversation it just saved is a new decision.
        if handover_waits && unread.is_none() && !never_began(&stored, &store) {
            let cwd = &stored.manifest.cwd;
            let recorded = stored.lineage.conversation_id.as_deref().or(stored.manifest.conversation_id.as_deref());
            let refused = recorded.is_some_and(|id| {
                if managed() {
                    !managed_record(cli, &store, cwd, id)
                } else {
                    match cli {
                        CliKind::Claude => store.claude_transcript(cwd, id).symlink_metadata().is_ok_and(|meta| !meta.is_file()),
                        CliKind::Codex | CliKind::Antigravity => matches!(crate::conversations::owner(cli, &store, cwd, id), Owner::Unknown { refused: true, .. }),
                        _ => false,
                    }
                }
            });
            clear = self.missed_clear(&stored);
            if refused || clear.is_some() {
                blocked = Some(stands_in(&stored));
            }
        }
        let would_ask = |now: &StoredAgent| {
            let stands = stands_in(now);
            now.lineage.unsure.is_some() || blocked.as_ref() == Some(&stands) || unread.as_ref().is_some_and(|(stuck, before)| *before == stands && self.stuck_still(&held.key, stuck))
        };
        if handover_waits && !would_ask(&stored) {
            return Err(handover_first());
        }
        let transcript = match &chosen {
            None => None,
            Some(id) => {
                // Until the managed folder is verified, there is no transcript
                // path to suggest. The Codex lookup checks its record itself.
                if cli != CliKind::Codex && managed() && !managed_record(cli, &store, &stored.manifest.cwd, id) {
                    return Err(("not_its_conversation".into(), MANAGED_UNVERIFIED.into()));
                }
                Some(self.read_only_conversation(&stored, &store, id)?)
            }
        };
        // Check before taking the starts lock. A child written after this
        // scan still counts, even within the file clock's two-second allowance.
        let mut clears = Vec::new();
        if cli == CliKind::Claude && let Some(parent) = &chosen {
            let recorded = stored.lineage.conversation_id.as_ref();
            let (reported, passed) = if Some(parent) == recorded {
                (stored.lineage.unsure.as_ref().and_then(|u| u.reported.as_ref()).or(clear.as_ref()), self.chosen_over(&stored))
            } else {
                // A /clear already followed by its hook, immediately undone.
                let left = stored.lineage.left.last();
                let cleared = left.is_some_and(|old| old.id == *parent && old.via == ConversationChange::Clear && old.cli == Some(cli));
                (recorded.filter(|_| cleared), Default::default())
            };
            if reported.is_some() || !passed.is_empty() {
                let project = store.claude_projects().join(claude_project_key(&stored.manifest.cwd));
                for (id, _, how) in begun_from(&project, std::slice::from_ref(parent), Some(now_ms())) {
                    if how == "clear"
                        && let Some(hash) = clear_record(&project, parent, &id)
                        && (reported == Some(&id) || passed.contains(&hash))
                    {
                        clears.push(hash);
                    }
                }
            }
        }
        let clears = clears.join(":");
        // (A person's alone, as `access` says: who, and how the host knew them.)
        let by = self.acting(caller)?;
        let starts = self.lock_conversation_starts();
        if let Some(id) = chosen.as_deref()
            && let Some(other) = self.conversation_owner(Some(&stored), cli, id, &starts)?
        {
            return Err(another_agents(id, &other));
        }
        let waited = self.state_before_wait(&held);
        let mut from = None;
        let (now, taken) = self
            .db
            .update_agent_choice(tree_id, handle, Some(&clears), |now| {
                // (A late report of its last run can have settled its conversation since.)
                if handover_waits && !would_ask(now) {
                    return false;
                }
                from = now.lineage.conversation_id.clone();
                let at = now_ms().max(now.lineage.conversation_since_ms.unwrap_or_default().saturating_add(1));
                match &chosen {
                    Some(id) => {
                        // (The one recorded already, chosen again: its record may be elsewhere by
                        // now, and what is counted of the conversation goes on.)
                        let record = transcript.as_deref().and_then(path_kept);
                        if !now.lineage.moved_to(id, record.clone(), ConversationChange::Person, at, cli) {
                            now.lineage.transcript_path = record;
                        }
                        now.manifest.conversation_id = Some(id.clone());
                    }
                    None => {
                        now.lineage.begin_afresh(ConversationChange::Person, at, cli);
                        now.manifest.conversation_id = None;
                    }
                }
                if from != chosen {
                    now.lineage.begun_with_rules = None;
                }
                now.lineage.unsure = None;
                now.lineage.fresh_unconfirmed = false;
                now.lineage.conversation_since_ms = Some(at);
                // (A start waiting is of the conversation before, and ends with this save.)
                if let Some(was) = waited
                    && now.state == AgentState::Starting
                {
                    now.state = was;
                }
                true
            })
            .map_err(dbe)?;
        if !taken {
            return Err(handover_first());
        }
        self.wait_over(&held);
        self.heard_over(&held.key);
        let _ = self.db.record_audit(caller.user.as_ref(), "session_use", &format!("{tree_id}/{handle}"), json!({ "from": from, "to": chosen }));
        self.clear_codex_filter_episode(tree_id, handle);
        let said = match &chosen {
            Some(id) if from.as_deref() == Some(id) => format!("{handle} resumes {id} at its next start, as recorded: a person chose it"),
            Some(id) => format!(
                "{handle}'s conversation is {id} now: a person chose it. Its next start resumes it.{}",
                from.as_deref().map(|f| format!(" The one before, {f}, is kept in its history.")).unwrap_or_default()
            ),
            None => format!(
                "{handle} begins a new conversation at its next start: a person chose it.{}",
                from.as_deref().map(|f| format!(" The one before, {f}, is kept in its history.")).unwrap_or_default()
            ),
        };
        let _ = self.emit(
            tree_id,
            Some(&now.agent_id),
            Some(handle),
            EventKind::DaemonNotice,
            said,
            by.said_in(json!({ "conversation_changed": true, "from": from, "to": chosen, "via": ConversationChange::Person })),
            None,
        );
        let view = self.view_of(&now);
        self.broadcast(ServerPush::AgentUpdated(view.clone()));
        drop(starts);
        Ok(ResponseData::Agent(view))
    }

    /// Conversation `id` as one `stored` may be in, checked by its harness's record: its
    /// record where the agent's harness finds it; refused where it isn't of its folder's,
    /// or is another agent's now.
    pub(super) fn its_conversation(&self, stored: &StoredAgent, store: &Store, id: &str) -> Result<PathBuf, (String, String)> {
        let path = self.read_only_conversation(stored, store, id)?;
        match self.conversation_owner(Some(stored), stored.manifest.cli, id, &self.lock_conversation_starts())? {
            Some(other) => Err(another_agents(id, &other)),
            None => Ok(path),
        }
    }

    /// Locate a conversation that belongs to the working folder. Reading it for a
    /// handover does not claim it for a second harness.
    pub(super) fn read_only_conversation(&self, stored: &StoredAgent, store: &Store, id: &str) -> Result<PathBuf, (String, String)> {
        let refused = |why: String| Err(("not_its_conversation".to_owned(), why));
        if !plain_id(id) {
            return refused(format!("`{id}` isn't a conversation's id"));
        }
        let cwd = &stored.manifest.cwd;
        match stored.manifest.cli {
            CliKind::Claude => {
                let record = store.claude_transcript(cwd, id);
                if record.is_symlink() {
                    return refused(format!("Claude Code’s transcript for conversation {id} is a symbolic link."));
                }
                if !record.is_file() {
                    return refused(format!("Claude Code has no conversation {id} of {cwd}: its record would be {}", record.display()));
                }
            }
            CliKind::Codex => {
                return crate::conversations::exact_codex_record(store, cwd, id).ok_or_else(|| codex_unverified(id, cwd));
            }
            CliKind::Antigravity | CliKind::Pi => match crate::conversations::owner(stored.manifest.cli, store, cwd, id) {
                Owner::Its => {}
                Owner::Another { folders, .. } => {
                    return refused(format!("{id} is of {} by its record, not of {cwd}", self.folders_named(&folders)));
                }
                Owner::Unknown { why, .. } => return refused(format!("{id} couldn't be checked as {cwd}'s: {why}")),
            },
            CliKind::Command => return refused("a terminal has no conversation".into()),
        }
        let probe = crate::harness::probe_conversation(stored.manifest.cli, store, cwd, id);
        probe.transcript_path.ok_or_else(|| ("not_its_conversation".to_owned(), format!("{id}'s record wasn't found")))
    }

    pub(super) fn read_only_conversations<'a>(&self, stored: &StoredAgent, store: &Store, ids: impl IntoIterator<Item = &'a str>) -> std::collections::HashMap<String, PathBuf> {
        let ids: Vec<_> = ids.into_iter().filter(|id| plain_id(id)).collect();
        if stored.manifest.cli == CliKind::Codex {
            return crate::conversations::exact_codex_records(store, &stored.manifest.cwd, ids);
        }
        ids.into_iter().filter_map(|id| self.read_only_conversation(stored, store, id).ok().map(|path| (id.to_owned(), path))).collect()
    }

    /// `oa session list`: `handle`'s conversations, the one it resumes first, then the one its
    /// harness said it is in where its conversation is unsure, then those it left (the newest
    /// first), then those its harness's record says were begun from either.
    pub(super) fn session_list(&self, tree_id: &str, handle: &str) -> Result<ResponseData, (String, String)> {
        let stored = self.db.get_agent(tree_id, handle).map_err(|e| e.refusal())?;
        let store = self.store_of(&stored.manifest);
        let cli = stored.manifest.cli;
        let cwd = &stored.manifest.cwd;
        let recorded = stored.lineage.conversation_id.as_deref();
        let reported = stored.lineage.unsure.as_ref().and_then(|u| u.reported.as_deref());
        let exact = if cli == CliKind::Codex { self.read_only_conversations(&stored, &store, recorded.into_iter().chain(reported)) } else { Default::default() };
        let info = |id: &str, current: bool, reported: bool, left: Option<&LeftConversation>| {
            let owner = left.and_then(|left| left.cli).unwrap_or(cli);
            let path = if cli == CliKind::Codex && (current || reported) {
                exact.get(id).cloned()
            } else {
                left.and_then(|left| left.transcript_path.as_deref())
                    .map(PathBuf::from)
                    .or_else(|| (owner == cli).then(|| crate::harness::probe_conversation(owner, &store, cwd, id).transcript_path).flatten())
            };
            // A previous session may have worked elsewhere. Its saved
            // path can now name another session, so verify the ID on
            // the file whose first words we are about to show.
            let opened = path.as_deref().and_then(|p| crate::conversations::open_record(p).ok().flatten());
            let (path, opened) = if owner == CliKind::Codex {
                use std::io::Seek as _;
                let checked = opened.and_then(|mut file| {
                    let folder = crate::conversations::codex_file_says(&file, id).ok()?.ok()?;
                    if (current || reported) && !crate::conversations::same_folder(&folder, Path::new(cwd)) {
                        return None;
                    }
                    file.rewind().ok()?;
                    Some(file)
                });
                (path.filter(|_| checked.is_some()), checked)
            } else {
                (path, opened)
            };
            let meta = opened.as_ref().and_then(|file| file.metadata().ok());
            let derived = path.as_deref().filter(|_| owner == cli && cli == CliKind::Claude && meta.is_some()).and_then(claude_derived_from);
            ConversationInfo {
                id: id.to_owned(),
                cli: Some(owner),
                // (None of one that text can't say: its nearest names another file.)
                transcript_path: path.as_deref().and_then(path_kept),
                plain_copy: left.and_then(|l| l.plain_copy.clone()),
                current,
                left_by: left.map(|l| l.via),
                left_at_ms: left.map(|l| l.at_ms),
                derived_from: derived.as_ref().map(|d| d.0.clone()),
                derived_via: derived.map(|d| d.1),
                first_words: opened.and_then(|file| first_words(owner, file)),
                last_written_ms: meta.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as i64),
                bytes: meta.as_ref().map_or(0, std::fs::Metadata::len),
                there: meta.is_some(),
                reported,
            }
        };
        let mut out = Vec::new();
        if let Some(id) = &stored.lineage.conversation_id {
            out.push(info(id, true, false, None));
        }
        if let Some(reported) = stored.lineage.unsure.as_ref().and_then(|u| u.reported.as_deref())
            && !out.iter().any(|i| i.id == reported)
        {
            out.push(info(reported, false, true, stored.lineage.left.iter().find(|l| l.id == reported && l.cli.unwrap_or(cli) == cli)));
        }
        for left in stored.lineage.left.iter().rev() {
            if !out.iter().any(|i| i.id == left.id && i.cli == Some(left.cli.unwrap_or(cli))) {
                out.push(info(&left.id, false, false, Some(left)));
            }
        }
        if cli == CliKind::Claude {
            let known: Vec<String> = out.iter().filter(|i| i.cli == Some(cli)).map(|i| i.id.clone()).collect();
            let project = store.claude_projects().join(claude_project_key(cwd));
            for (id, _, _) in begun_from(&project, &known, None) {
                if !out.iter().any(|i| i.id == id && i.cli == Some(cli)) {
                    out.push(info(&id, false, false, None));
                }
            }
        }
        Ok(ResponseData::Conversations(out))
    }

    /// `oa session import`: see `Request::SessionImport` and [`crate::harness::import_session`].
    /// Refused while the agent runs, and where the conversation is another agent's; its
    /// record's conversation is the one imported, the one before kept in its history, the
    /// rest of its record as it was.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn session_import(
        &self,
        caller: &CallerContext,
        tree_id: &str,
        handle: &str,
        cli: CliKind,
        source_home: &str,
        conversation_id: &str,
        source_cwd: &str,
        target_cwd: Option<String>,
    ) -> Result<ResponseData, (String, String)> {
        let dbe = |e: crate::db::DbError| e.refusal();
        if !plain_id(conversation_id) {
            return Err(("import_failed".into(), format!("`{conversation_id}` isn't a conversation's id")));
        }
        // (Named one way wherever it is: Claude Code's folder for it is by its name, and a
        // later import from here looks for it by this one.)
        let target_cwd = target_cwd.unwrap_or_else(|| source_cwd.to_owned());
        let target_cwd = crate::harness::folder_named(&target_cwd).to_owned();
        let held = self.hold_run_queued(tree_id, handle, RunWork::Choose);
        if let Some(sess) = self.ptys.get(tree_id, handle).filter(|s| s.is_alive()) {
            return Err(("running".into(), format!("`{handle}` is running (pid {}): stop it first to import its conversation", sess.pid)));
        }
        // (None there makes one. One that couldn't be read is there, with settings of its own.)
        let existing = match self.db.get_agent(tree_id, handle) {
            Ok(agent) => Some(agent),
            Err(DbError::NotFound(_)) => {
                // An older release may already have saved this name.
                // Only a new entry has to meet today's handle rules.
                super::check_handle(handle)?;
                None
            }
            Err(error) => return Err(dbe(error)),
        };
        if let Some(ag) = &existing
            && ag.manifest.cli != cli
        {
            return Err(("import_failed".into(), format!("`{handle}` is a {} agent: a {} conversation isn't its", ag.manifest.cli.as_str(), cli.as_str())));
        }
        if existing.is_some() && self.db.handover_pending(tree_id, handle).map_err(dbe)? {
            return Err(handover_first());
        }
        let mut target_manifest = existing.as_ref().map(|a| a.manifest.clone()).unwrap_or_else(|| AgentManifest::minimal(tree_id, handle, cli, &target_cwd));
        target_manifest.cwd.clone_from(&target_cwd);
        let target = self.store_of(&target_manifest);
        // Claimed until the record names it: no other agent takes it while it is copied.
        let _claim = {
            let mut starts = self.lock_conversation_starts();
            if let Some(other) = self.conversation_owner(existing.as_ref(), cli, conversation_id, &starts)? {
                return Err(another_agents(conversation_id, &other));
            }
            self.claim_conversation(&mut starts, cli, conversation_id, (tree_id.to_owned(), handle.to_owned()))
        };
        #[cfg(test)]
        BEFORE_IMPORT_COPY.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });
        use super::handover_copy::TranscriptStamp;
        let mut copies = Vec::new();
        let imported = crate::harness::import_tracked(cli, Path::new(source_home), &target, conversation_id, source_cwd, &target_cwd, |path, file| {
            copies.push((path.to_owned(), TranscriptStamp::of(&file)));
        })
        .map_err(|e| ("import_failed".into(), e))?;
        let chosen = |manifest: &mut AgentManifest, lineage: &mut SessionLineage| {
            let at = now_ms().max(lineage.conversation_since_ms.unwrap_or_default().saturating_add(1));
            manifest.conversation_id = Some(conversation_id.to_owned());
            manifest.cwd = target_cwd.clone();
            let transcript = path_kept(&imported.transcript_path);
            if !lineage.moved_to(conversation_id, transcript.clone(), ConversationChange::Import, at, cli) {
                lineage.transcript_path = transcript;
            }
            // (Begun elsewhere, its rules unmarked: none of this agent's starts gave it them.)
            lineage.begun_with_rules = None;
            lineage.unsure = None;
            lineage.fresh_unconfirmed = false;
            lineage.conversation_since_ms = Some(at);
        };
        // (Under the lock its last run's reports and their notices take: none settles over it.)
        let starts = self.lock_conversation_starts();
        let waited = self.state_before_wait(&held);
        let mut from = None;
        let now = if existing.is_some() {
            self.db.update_agent(tree_id, handle, |ag| {
                from = ag.lineage.conversation_id.clone();
                chosen(&mut ag.manifest, &mut ag.lineage);
                // (A start waiting is of the conversation before, and ends with this save.)
                if let Some(was) = waited
                    && ag.state == AgentState::Starting
                {
                    ag.state = was;
                }
            })
        } else {
            // (Made whole, and only where none of its name was made while this was copied.)
            let mut lineage = SessionLineage::default();
            chosen(&mut target_manifest, &mut lineage);
            self.db.insert_agent_as(&target_manifest, lineage)
        };
        let now = match now {
            Ok(agent) => agent,
            Err(e) => {
                // Keep the claim on this conversation while removing
                // untouched copies. Other conversations can start.
                drop(starts);
                for (path, stamp) in copies {
                    if std::fs::symlink_metadata(&path).is_ok_and(|file| file.is_file() && TranscriptStamp::of(&file) == stamp) {
                        let _ = std::fs::remove_file(path);
                    }
                }
                return Err(match e {
                    DbError::Exists(_) => ("exists".to_owned(), format!("`{handle}` was made while the conversation was being copied, so nothing was imported into it")),
                    e => dbe(e),
                });
            }
        };
        self.wait_over(&held);
        self.heard_over(&held.key);
        let _ = self.db.record_audit(
            caller.user.as_ref(),
            "session_import",
            &format!("{tree_id}/{handle}"),
            json!({ "conversation_id": conversation_id, "same_file": imported.same_file, "record": imported.transcript_path.to_string_lossy() }),
        );
        self.clear_codex_filter_episode(tree_id, handle);
        let how = if imported.same_file { "imported where it already was: its record is pointed at it, the file left as it is" } else { "imported" };
        let before = from.as_deref().filter(|f| *f != conversation_id).map(|f| format!(" The one before, {f}, is kept in its history.")).unwrap_or_default();
        let _ = self.emit(
            tree_id,
            Some(&now.agent_id),
            Some(handle),
            EventKind::DaemonNotice,
            format!("{handle}'s conversation is {conversation_id} now: {how}. Its next start resumes it.{before}"),
            json!({ "conversation_changed": true, "from": from, "to": conversation_id, "via": ConversationChange::Import, "same_file": imported.same_file }),
            None,
        );
        let view = self.view_of(&now);
        self.broadcast(ServerPush::AgentUpdated(view.clone()));
        drop(starts);
        Ok(ResponseData::Agent(view))
    }

    pub(super) fn tell_unproven(&self, stored: &StoredAgent, resume: &TurnResume) {
        #[cfg(test)]
        reached(&BEFORE_UNPROVEN_TOLD);
        let _starts = self.lock_conversation_starts();
        let Ok(now) = self.db.get_agent(&stored.manifest.tree_id, &stored.manifest.handle) else { return };
        if !self.of_this_run(stored, &resume.run, &now) || self.reporting(stored, &resume.run).is_none() {
            return;
        }
        let asked = &resume.asked;
        let _ = self.emit(
            &stored.manifest.tree_id,
            Some(&stored.agent_id),
            Some(&stored.manifest.handle),
            EventKind::DaemonNotice,
            format!("{}'s resume of {asked} couldn't be proven: none of its folder's conversations is held open by its run at its first turn's end", stored.manifest.handle),
            json!({ "resume_unproven": true, "conversation_id": asked }),
            None,
        );
    }

    /// At a turn's end of a Codex or Antigravity agent whose conversation is recorded: the
    /// one its run's processes hold open now (`held`, [`crate::conversations::held_now`]).
    /// Codex keeps the one it left open beside the one its `/new` began (on its mock,
    /// `new-follows`, 2026-12-08): of several, the turn just ended went into the one written
    /// last, where none other was written at that moment. Its harness began another where
    /// the one held isn't the recorded: followed (by `/new` where it was made after the
    /// recorded, as another change where before), where no other agent is in it. A resume
    /// (`check`, its start's) is proven where the one asked for is the one held, and a
    /// mismatch where another is. None held changes nothing; several told apart by nothing,
    /// unsure. `run`: the one they were held by, taken before they were looked for. What it
    /// found, for the watch's own copy.
    pub(super) fn held_at_turn_end(&self, stored: &StoredAgent, held: &[HeldConversation], check: Option<(&str, &mut super::LookRead)>, run: &ReportRun) -> Option<crate::db::StoredAgent> {
        let codex = stored.manifest.cli == CliKind::Codex;
        let recorded = stored.lineage.conversation_id.as_deref()?;
        let since = stored.lineage.conversation_since_ms;
        let origin = FollowOrigin::watched(stored, run);
        let current = || self.db.get_agent(&stored.manifest.tree_id, &stored.manifest.handle).ok().filter(|now| origin.matches(self, now));
        let as_seen = || current().is_some_and(|now| now.lineage.conversation_since_ms == since);
        if !as_seen() {
            return None;
        }
        let record = |id: &str| {
            let cli = stored.manifest.cli;
            held_record(cli, held, id).unwrap_or_else(|| crate::harness::record_of(cli, &self.store_of(&stored.manifest), &stored.manifest.cwd, id)).ok().flatten()
        };
        let held_all: Vec<&HeldConversation> = held.iter().collect();
        let mut ids = ids_of(&if codex { written_last(&held_all) } else { held_all.clone() });
        if ids.len() > 1 {
            ids = ids_of(&held_all);
        }
        match *ids {
            [] => {
                if let Some((asked, read)) = check {
                    read.resume = Some(TurnResume { run: run.clone(), asked: asked.to_owned(), since, proven: false });
                }
                None
            }
            [only] if only == recorded => {
                if let Some((asked, read)) = check
                    && asked == recorded
                {
                    read.resume = Some(TurnResume { run: run.clone(), asked: asked.to_owned(), since, proven: true });
                }
                current()
            }
            [only] => {
                let asked = check.map(|(asked, _)| asked);
                if let Some(other) = self.in_it_now(stored, only) {
                    let _ = self.unsure_from(origin, Some(only), &format!("it is {other}'s conversation now"));
                } else {
                    let (it, left) = (record(only), record(recorded));
                    #[cfg(test)]
                    AFTER_FOLLOW_PROBE.with(|hook| {
                        if let Some(hook) = hook.borrow_mut().take() {
                            hook();
                        }
                    });
                    let born = |record: &Option<RecordFile>| record.as_ref().filter(|record| record.is_there().unwrap_or(false)).and_then(|record| crate::temp::made_at(&record.path));
                    let via = if asked.is_some() {
                        ConversationChange::Resume
                    } else if matches!((born(&it), born(&left)), (Some(it), Some(left)) if it > left) {
                        ConversationChange::New
                    } else {
                        ConversationChange::Other
                    };
                    let followed = self.follow_to_from(origin, Some(recorded), &[only.to_owned()], via, it, false);
                    if let (Some(asked), Ok(Written::At(at))) = (asked, followed) {
                        self.resume_mismatch(origin, asked, only, Some(at));
                    }
                }
                current()
            }
            _ => {
                let _ = self.unsure_from(origin, None, &format!("its run holds {} of its folder's conversations open ({})", ids.len(), ids.join(", ")));
                current()
            }
        }
    }
}
