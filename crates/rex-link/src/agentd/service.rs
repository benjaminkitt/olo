//! The agents service of a host (`olo-rex-link agent serve`): one
//! program for the account's Rex server, started by the first `olo
//! agent` command (or by an Olo desktop as it connects) and ended when
//! nothing is left for it to do.
//!
//! It owns the children of the server's tabs. It starts each as a tab
//! of the server's (`session.new_window`), writes down whose child it
//! is (the registry, a file of the account's), reads what it shows from
//! the server itself, types into it, and closes it; and it keeps the
//! numbered log of what happens to each (`watch --since`). Nothing of
//! it is the Olo desktop's: with no desktop connected every command
//! works as with one, and a desktop that connects is told everything
//! (`follow`) and shows it.
//!
//! **At rest it does nothing.** It waits on its socket, on the server's
//! connection and on each live child's stream, and on no clock. A
//! child's output is read as a sign only (that something was written,
//! and how much): after a pause in it ([`QUIET`]; [`AT_MOST`] where it
//! never pauses) the child's screen is asked of the server once and
//! read (`olo_agent_screen`), and what changed of its state is written
//! down once it has held a quarter of a second ([`CONFIRM`]).
//!
//! **It can be killed at any moment.** The registry and the log are
//! files, each written whole or line by line; a new service reads them,
//! asks the server which tabs are still there, and goes on: a child
//! whose tab is gone has exited, one that is there is watched again. A
//! command whose service went away starts another and asks again.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// When, for the service's log: UTC, to the second ("2026-11-27
/// 01:45:06Z"), from seconds since 1970 (the days made a date by the
/// calendar's own arithmetic: no time library is here for one line).
pub(super) fn stamp_of(secs: u64) -> String {
    let (days, rest) = ((secs / 86_400) as i64, secs % 86_400);
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}Z", rest / 3600, rest % 3600 / 60, rest % 60)
}

/// A line of the service's log (its standard error, which whoever
/// started it gave a file), begun with when: at a handover of four
/// askings in eighteen seconds (2026-11-27) the log said what had
/// happened, in order, and not when, and nobody could say how long
/// nothing had answered between two of them.
macro_rules! logged {
    ($($arg:tt)*) => {
        eprintln!("{} {}", stamp_of(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())), format_args!($($arg)*))
    };
}

use olo_rex_link::agents::state;
use olo_rex_link::agents::wire::{AgentView, Frame, PROTO, Paths, Request, Response};
use olo_rex_link::agents::{Activity, NativeSubagent, ScreenClassification, SubagentEvent, SubagentEventLog, SubagentLiveState, SubagentRegistry, classify_screen_rich, now_unix_ms, to_unix_ms};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, broadcast, mpsc};

use super::maker::Maker;
use super::rex::{Event, Rex, RexErr, Said};

/// The registry's name for this host: the service knows one.
pub const HOST: &str = "";
/// How long a child's output must pause before its screen is read.
pub const QUIET: Duration = Duration::from_millis(120);
/// And the longest that is waited for such a pause while it goes on
/// writing (a spinner beside a question never pauses).
pub const AT_MOST: Duration = Duration::from_millis(1000);
/// Debounce cadence for a child already confirmed [`SubagentLiveState::Working`]
/// with no pending handoff, box, trust prompt, survey, or prompt-in-flight:
/// avoids firing `terminal.format` twice a second on every spinner tick across
/// dozens of active child agents while still catching turn completion within a
/// second and live questions behind a spinner within 2.5 s (`REX-POLL`).
pub const WORKING_QUIET: Duration = Duration::from_millis(750);
pub const WORKING_AT_MOST: Duration = Duration::from_millis(2500);
/// How long a state must hold before it is an event.
pub const CONFIRM: Duration = Duration::from_millis(250);
/// With no child alive and nobody asking, the service ends after this.
const IDLE_EXIT: Duration = Duration::from_secs(600);
/// The longest request taken (a prompt or a file sent whole).
const REQUEST_MOST: usize = 8 << 20;
/// How long a pane a known program made and a tab the server made are
/// kept for one another (`place_made`): the two are said within
/// milliseconds; what hasn't met by then never will.
const MAKER_KEPT: Duration = Duration::from_secs(20);
/// The most connected programs whose makers are kept (`State::makers`).
const MAKERS_MOST: usize = 4096;

#[derive(Default, Clone)]
struct SessionReads {
    // Shared only while a session.view call is in flight. Dropping
    // this token also invalidates the first read of an empty cache.
    generation: Option<Arc<()>>,
    issued: u64,
    accepted: u64,
    revision: Option<u64>,
}

#[derive(Default, Clone)]
struct WindowStarts {
    /// Includes abandoned and unanswered starts. A late creation
    /// event for either could otherwise identify the wrong tab.
    unconfirmed: usize,
    batch: Option<Arc<()>>,
    creation: Option<WindowCreation>,
    attached_owner: bool,
}

/// Rex names the client when it creates a block. A later
/// owner change or a matching label cannot stand in for that event.
#[derive(Clone)]
struct WindowCreation {
    revision: u64,
    block: Option<String>,
    window: Option<String>,
    changed: bool,
}

impl WindowCreation {
    fn confirmed(&self, session: &str, owner: &str, view: &Value) -> Option<Value> {
        let window = self.window.as_deref()?;
        let block = self.block.as_deref()?;
        let inventory = olo_rex_link::agents::inventory::session(view, session).ok()?;
        if inventory.revision != Some(self.revision) || inventory.blocks.get(block)?.as_str() != window {
            return None;
        }
        let tab = view["windows"].as_array()?.iter().find(|w| w["window_id"] == window)?;
        let [layer] = tab["layers"].as_array()?.as_slice() else { return None };
        let [pane] = layer["blocks"].as_array()?.as_slice() else { return None };
        if pane["block_id"] != block || pane["owner"] != owner || pane["flavor"] != "com.superlogical.terminal.shell" {
            return None;
        }
        Some(json!({ "window_id": window, "block_ids": [block], "revision": self.revision }))
    }
}

/// A session of the server, as last seen.
#[derive(Default, Clone)]
pub struct Sess {
    pub windows: HashSet<String>,
    /// Each block's window.
    pub blocks: HashMap<String, String>,
    pub active: Option<String>,
    /// Whether nothing has been said to change since it was read.
    pub(super) fresh: bool,
    reads: SessionReads,
    starts: WindowStarts,
    /// Whether this connection follows it (its blocks' events, their
    /// streams).
    attached: bool,
}

impl Sess {
    pub(super) fn invalidate(&mut self) {
        self.fresh = false;
        self.reads.generation = None;
    }

    fn observe_creation(&mut self, owner: &str, kind: &str, payload: &Value) {
        if kind == "client_disconnected" && payload["client_id"] == owner {
            self.attached = false;
            self.starts.attached_owner = false;
            self.starts.creation = None;
        }
        let Some(creation) = self.starts.creation.as_mut() else { return };
        match kind {
            "block_owner_changed" if payload["reason"] == "create" => {
                if let Some(block) = payload["block_id"].as_str()
                    && !self.blocks.contains_key(block)
                    && creation.block.is_none()
                    && payload["owner"] == owner
                {
                    creation.block = Some(block.to_owned());
                } else {
                    self.starts.creation = None;
                }
            }
            "window_created" => {
                if let Some(window) = payload["window_id"].as_str()
                    && !self.windows.contains(window)
                    && creation.block.is_some()
                    && creation.window.is_none()
                {
                    creation.window = Some(window.to_owned());
                } else {
                    self.starts.creation = None;
                }
            }
            "session_view_changed" if payload["revision"].as_u64() == Some(creation.revision) && creation.window.is_some() => creation.changed = true,
            "session_view_changed" => self.starts.creation = None,
            "block_owner_changed" if payload["block_id"].as_str() == creation.block.as_deref() => self.starts.creation = None,
            "window_closed" | "block_closed" => self.starts.creation = None,
            _ => {}
        }
    }

    fn has_anchor(&self, entry: &NativeSubagent) -> bool {
        self.windows.contains(&entry.window_id) && self.blocks.get(&entry.block_id) == Some(&entry.window_id)
    }
}

fn session_missing(error: &RexErr) -> bool {
    matches!(error, RexErr::Api { code, .. } if code == "session_not_found")
}

fn incomplete_reply(message: String) -> RexErr {
    RexErr::Api { code: "incomplete_reply".into(), message }
}

/// A reading of a child's screen: what it showed, and what that means.
#[derive(Clone)]
pub struct Reading {
    out_seq: u64,
    activity: Activity,
    status_msg: Option<String>,
    pub cls: ScreenClassification,
    pub screen: String,
    /// What the child had been given and not yet been seen at when this
    /// reading *began* (`Expected::cursor`): a reading takes up only
    /// that ([`Looked::expected`]).
    expected: Option<u64>,
    /// Whether a feedback survey covered this reading (preserved on cached reads).
    survey: bool,
    feedback_draft: Option<String>,
    /// Monotonic sequence number of the live screen RPC that produced this reading.
    seq: u64,
}

/// A child started with `--trust`: its own folders' trust questions in
/// the fifteen seconds of its start are the service's to answer, and
/// nobody's to be told of meanwhile. Held from the moment its record is
/// made, before its screen is first read (the answering task comes to a
/// question a moment after the reading that first shows it: on a busy
/// host that reading had told it as a question, and `run --trust` came
/// back "question" for one answered a moment later. 2026-11-27).
pub(super) struct TrustAtStart {
    /// Its primary launch folder (`entry.cwd`), trimmed of trailing `/`.
    primary: Option<String>,
    /// Its launch `--add-dir` folders, trimmed of trailing `/`.
    add_dirs: Vec<String>,
    /// The questions whose Return was submitted or whose attempt ended
    /// ([`TrustAtStart::which`]): one still standing after that is a person's.
    answered: HashSet<Option<String>>,
    /// Keys are on their way just now.
    answering: bool,
    until: Instant,
}

/// Normalizes a directory path for startup `--trust` matching while preserving
/// the root directory `"/"` (never collapsing `"/"` to `""`).
pub(super) fn norm_dir(d: &str) -> Option<String> {
    if d.is_empty() {
        return None;
    }
    let trimmed = d.trim_end_matches('/');
    Some(if trimmed.is_empty() { "/".to_owned() } else { trimmed.to_owned() })
}

/// Whether a question asks to trust a repository whose root another account owns or can write
/// to, or more than could be read. A person answers it in its tab. (On 2026-12-07 an empty
/// `/var/tmp/.git`, not this account's, made every folder under `/var/tmp` part of one
/// repository.) Armada's `trust_is_its_own` asks the same of a root.
pub(super) fn persons_trust(asked: &olo_agent_screen::FolderTrustPrompt) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    let closed = |root: &str| std::fs::metadata(root).is_ok_and(|m| m.is_dir() && m.uid() == me && m.mode() & 0o1022 == 0);
    asked.repository.as_deref().is_some_and(|root| !closed(root))
}

impl TrustAtStart {
    fn of(entry: &NativeSubagent, until: Instant) -> Self {
        let primary = entry.cwd.as_deref().and_then(norm_dir);
        let add_dirs = entry.add_dirs.iter().filter_map(|d| norm_dir(d)).collect();
        Self { primary, add_dirs, answered: HashSet::new(), answering: false, until }
    }

    /// Which question a reading shows: the one at the child's start
    /// (None: one of them, whether or not its folder's path is drawn
    /// yet. Read with no path and then with one, it was two questions
    /// and answered twice), or an added folder's (its path).
    pub(super) fn which(asked: &olo_agent_screen::FolderTrustPrompt) -> Option<String> {
        asked.is_add_dir.then(|| asked.folder.as_deref().and_then(norm_dir).unwrap_or_default())
    }

    /// The question is about one of the child's own launch folders.
    /// - An `--add-dir` prompt (`is_add_dir`) MUST show a drawn path matching
    ///   one of the child's launch folders (`add_dirs` or `primary`); a
    ///   pathless partial add-dir frame is never claimed.
    /// - A primary prompt (`!is_add_dir`) with a drawn path MUST match the
    ///   launch `primary` directory (never a foreign folder). A pathless
    ///   primary prompt requires `primary.is_some()` (and the trust worker
    ///   additionally verifies process-cwd binding before confirming).
    /// - The root of a repository is looked at by the worker ([`persons_trust`]).
    pub(super) fn owns_parts(primary: Option<&str>, add_dirs: &[String], asked: &olo_agent_screen::FolderTrustPrompt) -> bool {
        // (A yes to more than a folder and its repository is a person's.)
        if asked.repository.as_deref() == Some("") {
            return false;
        }
        let p_norm = primary.and_then(norm_dir);
        // (Claude Code 2.1.358 names a repository by its root alone in a folder further down.)
        if let Some(root) = asked.repository_alone() {
            return p_norm.is_some_and(|own| std::path::Path::new(&own).starts_with(root));
        }
        if asked.is_add_dir {
            asked.folder.as_deref().and_then(norm_dir).is_some_and(|f| add_dirs.iter().filter_map(|a| norm_dir(a)).any(|a| a == f) || p_norm.as_deref() == Some(f.as_str()))
        } else {
            match asked.folder.as_deref().and_then(norm_dir) {
                Some(f) => p_norm.as_deref() == Some(f.as_str()),
                None => p_norm.is_some(),
            }
        }
    }

    pub(super) fn owns(&self, asked: &olo_agent_screen::FolderTrustPrompt) -> bool {
        Self::owns_parts(self.primary.as_deref(), &self.add_dirs, asked)
    }

    /// Partial `--add-dir` frame whose path has not drawn yet while this child
    /// has launch `--add-dir` directories and startup trust is still within its
    /// deadline: hold back delivery until the path draws or the deadline expires,
    /// without claiming or pressing Return on the pathless frame.
    fn pending_path(&self, asked: &olo_agent_screen::FolderTrustPrompt) -> bool {
        asked.is_add_dir && asked.folder.is_none() && !self.add_dirs.is_empty() && Instant::now() < self.until
    }

    /// This question is still the service's to answer, or its keys are
    /// on their way: not to be told. Always bounded by `self.until`.
    pub(super) fn on_its_way(&self, asked: &olo_agent_screen::FolderTrustPrompt) -> bool {
        if Instant::now() >= self.until {
            return false;
        }
        (self.owns(asked) && (self.answering || !self.answered.contains(&Self::which(asked)))) || self.pending_path(asked)
    }
}

/// Explicit state machine for feedback-survey dismissal on a child's screen.
/// Replaces loose `survey_pressed`/`survey_stays` flags so:
/// - Only the matching pre-submission owner token releases a `Claimed` slot.
/// - Transitioning to `Submitted` BEFORE `rex.write().await` ensures timeout or
///   cancellation never double-presses `0`.
/// - Partial survey frames (question without choices) NEVER clear an active state.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SurveyState {
    Idle,
    Claimed { token: u64 },
    Submitted { token: u64, since: Instant, submitted_at_seq: u64 },
    Stays,
}

struct CodexPrompt {
    given: state::Expected,
    scan: Arc<Mutex<crate::agent::CodexQueue>>,
    looked_up: bool,
}

impl CodexPrompt {
    fn new(given: state::Expected) -> Self {
        Self { given, scan: Arc::default(), looked_up: false }
    }
}

/// What is kept of a child while it lives (nothing of it is written
/// down: a new service finds it out again).
pub struct Live {
    /// Siblings may start together. Closing a tab needs exclusive
    /// access until Rex confirms the close or reports an error.
    pub(super) branch: Arc<tokio::sync::RwLock<()>>,
    empty_timer: Option<tokio::task::AbortHandle>,
    /// Counts what its program wrote: a reading is of one count.
    pub(super) out_seq: u64,
    pub last_output_at: u64,
    pub last_state_change_at: u64,
    read: Option<Reading>,
    /// What its program says of itself (OSC 7501), by the record's name.
    statuses: Vec<(String, Activity, Option<String>)>,
    /// It has said what it is doing itself at some time (an OSC 7501
    /// record come, or gone): a program that speaks so says "idle" by
    /// taking its record away, and then has none. Whether it *ever*
    /// spoke is what tells a Codex whose own word is to be believed
    /// from one that gives none (`state::turn_on`): by the records it
    /// has now, a Codex at rest after it was killed and started again
    /// "gave none", and its rollout, left saying a task was started,
    /// made it "at work" for ten seconds more (the live suite under
    /// load, 2026-11-27: "resumed-after-kill Codex at rest must NEVER
    /// be stuck working").
    reported: bool,
    /// Counts what it has said of itself, each word as it came: a
    /// snapshot of its records asked for meanwhile is older than a word
    /// that came while it was asked (`learn`).
    status_seq: u64,
    /// Counts what it has been given ([`state::Expected::seq`]).
    pub(super) given: u64,
    /// A rest of its is kept back and will be looked at again (one
    /// timer, not one for each look: `transition`'s confirmation).
    relook: bool,
    pub exit_code: Option<i32>,
    /// The terminal's own process (the shell the server started).
    pub pid: Option<i32>,
    rows: u16,
    pub last_state: Option<SubagentLiveState>,
    pub(super) last_key: Option<String>,
    /// A complete turn typed in a tab can fit between two idle reads.
    turn_screen: Option<u64>,
    rollout_watch: Option<RolloutWatch>,
    transcript_reader: crate::agent::TranscriptReader,
    check_gen: u64,
    /// Monotonic generation advanced whenever an answer is committed (`approve`
    /// or `send`): tags `latest_event` outside the 2,000-event log ring so
    /// pre-submission confirmations can never masquerade as post-answer events
    /// and ring eviction never duplicates a confirmed post-answer event.
    pub(super) event_gen: u64,
    /// Seen at work since it started (or since it was last typed to):
    /// really at work, not the word for an empty tab.
    seen_working: bool,
    /// A real prompt or turn distinguishes this program from its
    /// startup shell. Sending another message does not reset this.
    saw_agent: bool,
    /// What it was given and has not yet been seen at work on
    /// (`state::Expected`): a rest meanwhile is the rest before that
    /// turn.
    expects: Option<olo_rex_link::agents::state::Expected>,
    /// The cursor of what the turn it is in, or last ended, answers.
    pub answers: Option<u64>,
    codex_prompt: Option<CodexPrompt>,
    /// A bulk retry waiting for Rex to confirm the write.
    pub(super) retrying: Option<u64>,
    /// Its rest is kept back until then (`state::Rest::Kept`): read
    /// again at whatever it shows meanwhile, and when that time comes.
    held_until: Option<u64>,
    /// Asks its watcher to read the screen now.
    poke: Arc<Notify>,
    /// Notified immediately by the stream reader on any PTY output, resize,
    /// stream connect, or exit for THIS child (zero stationary polling).
    output_notify: Arc<Notify>,
    /// Notified on per-child authority/box/trust/list/exit state changes so
    /// in-flight writers wake immediately without polling.
    state_notify: Arc<Notify>,
    /// Notified when an active survey dismissal (`Claimed`/`Submitted`) finishes
    /// or transitions to `Stays`, waking waiting `send` callers.
    survey_notify: Arc<Notify>,
    /// True while the child's Rex terminal stream is connected and delivering
    /// `output_notify` wakeups.
    stream_connected: bool,
    /// Monotonic counter incremented whenever `stream_connected` changes so
    /// wait loops immediately wake on mid-wait disconnect and arm fallback reads.
    stream_gen: u64,
    /// True once durable registration has succeeded (suppresses public follower
    /// `Frame::Agent` broadcasts, event recording, and premature `exit()` during
    /// pre-commit `begin_attached` persistence so a rolled-back child never leaks).
    pub(super) committed: bool,
    /// Deferred process exit code observed while `!committed` (replayed once
    /// `begin_attached` commits, discarded on rollback).
    pending_exit_code: Option<i32>,
    /// Deferred tab closure observed while `!committed` (replayed once
    /// `begin_attached` commits, discarded on rollback).
    pending_tab_closed: bool,
    /// True while a non-Working state transition awaits confirmation and has not
    /// yet recorded a confirmed event (prevents transient RPC failure or
    /// superseded confirmation reads from stranding a standing question).
    pub(super) unconfirmed: bool,
    /// `check_gen` of the currently sleeping confirmation task, if one is active,
    /// so blinking screens don't cancel a healthy in-flight confirmation while
    /// failed or superseded confirmations clear this to `None` and re-arm.
    confirm_in_flight: Option<u64>,
    /// Background tasks for this child (stream consumer + transition runner).
    tasks: Vec<tokio::task::AbortHandle>,
    /// Last state, summary and open Codex turn reported to the desktop.
    told: Option<(SubagentLiveState, Option<String>, bool)>,
    /// Explicit feedback-survey dismissal state machine.
    survey: SurveyState,
    /// Monotonic owner token generator for `SurveyState::Claimed`.
    survey_seq: u64,
    /// The model and effort its lead was last told it runs, where that
    /// isn't what it was started with (`Service::model_seen`).
    model_told: Option<(String, String)>,
    /// A different model or effort must stay visible for
    /// [`MODEL_STANDS_MS`] before we tell the lead.
    model_check: Option<((String, String), tokio::task::AbortHandle)>,
    /// The approval box that stands (`state::box_hash`), its number among
    /// this child's boxes, and whether an answer has already been written
    /// for this showing (`BoxNow::answered`); none while none stands or
    /// once it was finished here. Said by the readings, in `look`.
    box_now: Option<BoxNow>,
    boxes: u64,
    /// Highest answered box number retired by a positive ordered `elsewhere`
    /// reading (so an `approve` dismissal wait always observes `BoxEnd::Gone`
    /// even if a concurrent reader saw `Working` and a blank frame followed).
    last_elsewhere_box: u64,
    /// The list leaves a question to the caller after another writer
    /// intervenes, a handover or a Return with no clear dismissal.
    /// A new question or a positive reading elsewhere clears the pause.
    list_skip: Option<ListSkip>,
    list_menu: ListMenu,
    /// True for a child reconciled or adopted from a previous service until
    /// resolved on an ordered, conclusive live frame (standing box placed in
    /// `list_skip`, standing survey marked `Stays`, or positive `elsewhere`).
    /// Never derived from wall-clock `started_at < began_ms`.
    adopted_pending: bool,
    /// The readings of its screen, in the order their RPCs were begun, and
    /// the last of them accepted: which box stands is what the latest
    /// accepted reading says, never an out-of-order or failed read.
    pub(super) read_seq: u64,
    pub(super) accepted_seq: u64,
    /// Explicit handoff flag kept true after `box_finish`, trust release, or
    /// relinquished survey claim until a live ordered reread publishes the
    /// standing prompt or proves it gone (with bounded retry on failed reads).
    pending_handoff: bool,
    handoff_failures: u8,
    handoff_retry_armed: bool,
    /// One writer of answers into it ([`Service::answer_lock`]).
    answer_lock: Arc<tokio::sync::Mutex<()>>,
    /// An automatic key waits for explicit writes on this pane to
    /// finish. A screen read or an idle connection takes no part.
    input: Arc<tokio::sync::RwLock<()>>,
    /// Its own folders' trust is the service's to answer (`--trust`, the
    /// fifteen seconds of its start): [`TrustAtStart`].
    trust: Option<TrustAtStart>,
    /// Latest confirmed state event recorded for this live child, kept
    /// independently of the 2,000-event log ring so a standing question
    /// is never lost when other host events evict the ring.
    pub latest_event: Option<SubagentEvent>,
    /// The `event_gen` at which `latest_event` was confirmed and recorded.
    pub(super) latest_event_gen: u64,
    /// Adopted pre-handover approval box ([`AdoptedBox`]) restored in
    /// `reconcile()` (from the registry's own record of the child's boxes,
    /// `SubagentRegistry::boxes`, or else the event log) so a standing box
    /// #2+ keeps its original content dedupe key (`box:b{n}-{hash}`), its
    /// opening time and its deadline across handover while minting a fresh
    /// generation-specific `--box` key (Astra R2 #5).
    adopted_box: Option<AdoptedBox>,
    /// Consecutive standing-probe RPC failures and earliest backoff retry instant
    /// so a persistently unreadable pane never turns `watch` into a 250 ms spin
    /// loop or starves healthy siblings (Astra R2 #6 & #21).
    pub(super) standing_fails: u8,
    pub(super) standing_retry_after: Option<tokio::time::Instant>,
}

/// Generates a fresh non-zero per-process random 32-bit incarnation token
/// from `/dev/urandom` (falling back to PID + timestamp hash) so box keys can
/// never collide across two service processes even if an older helper drops
/// `service_gen` from `registry.json`.
fn new_service_incarnation() -> u32 {
    use std::io::Read as _;
    static FALLBACK: AtomicUsize = AtomicUsize::new(1);
    let mut buf = [0u8; 4];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom")
        && f.read_exact(&mut buf).is_ok()
    {
        let v = u32::from_le_bytes(buf);
        if v != 0 {
            return v;
        }
    }
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    let n = FALLBACK.fetch_add(1, std::sync::atomic::Ordering::Relaxed) as u64;
    let mixed = (std::process::id() as u64).wrapping_mul(0x9e37_79b9) ^ nanos ^ (nanos >> 32) ^ n.wrapping_mul(0x85eb_ca6b);
    (mixed as u32).max(1)
}

/// The approval box currently standing on a child's screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BoxNow {
    hash: u64,
    prompt_hash: u64,
    choice_count: usize,
    /// The last visible mark and the furthest choice the arrows sent
    /// by this approval can account for, even if several draw together.
    selected: Option<(usize, olo_agent_screen::ChoiceKind)>,
    arrow_to: Option<usize>,
    number: u64,
    /// The first box number for this uninterrupted question. Adding
    /// or removing choices can change the box key during an input RPC.
    first_number: u64,
    service_gen: u64,
    incarnation: u32,
    answered: bool,
    /// When the service first saw it (unix ms): when it opened, as far
    /// as anyone here can know (the ShiftUp lead's item 28).
    opened_ms: u64,
    /// When its CLI says it will refuse it by itself (unix ms), as the
    /// latest reading of it says (Claude Code's "will automatically
    /// block this request in 1:50": `ApprovalPrompt::auto_block_secs`
    /// from the reading that first said what it says now). None where it
    /// says nothing of it.
    blocks_at_ms: Option<u64>,
    /// The seconds that reading said: read again unchanged, its deadline
    /// is the same one (round 1: a still frame read twice moved it on).
    blocks_secs: Option<u32>,
    /// The hash its events are keyed by (`box:b{n}-{hash}`): its own, or
    /// the build before's where it was taken up by that build's key, so
    /// what that build told of it is the same box still (round 2).
    dedupe_hash: u32,
}

/// What a service before this one recorded of a box it told as open:
/// its question, the command its box showed and its answers' labels.
/// A box taken up by the build before's key must be this very box, that
/// key setting every digit of its question aside (round 2: an edit of
/// `main2.rs` took up the number of one of `main1.rs`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RecordedBox {
    question: String,
    command: Option<String>,
    labels: Vec<String>,
}

impl RecordedBox {
    fn of(approval: &Value) -> Option<Self> {
        Some(Self {
            question: approval["question"].as_str()?.to_owned(),
            command: approval["screen_command"].as_str().map(str::to_owned),
            labels: approval["choices"].as_array().map(|c| c.iter().filter_map(|c| c["label"].as_str().map(str::to_owned)).collect()).unwrap_or_default(),
        })
    }

    fn is(&self, ap: &olo_agent_screen::ApprovalPrompt) -> bool {
        self.question == ap.question
            && self.command.as_deref().is_none_or(|c| Some(c) == ap.command.as_deref())
            && (self.labels.is_empty() || self.labels.iter().map(String::as_str).eq(ap.choices.iter().map(|c| c.label.as_str())))
    }
}

/// A box a service before this one left standing open, taken up when it
/// is seen again ([`Live::restore_boxes`], [`Live::box_after`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AdoptedBox {
    number: u64,
    /// Its hash as its key says it, low 32 bits: this build's
    /// (`state::box_hash`) or the build before's (`state::legacy_box_hash`).
    hash: u32,
    opened_ms: u64,
    /// Its deadline as last told (unix ms).
    blocks_at_ms: Option<u64>,
    /// The hash its events are keyed by, where that isn't `hash`.
    key_hash: Option<u32>,
    /// What its event recorded of it, where there is one.
    recorded: Option<RecordedBox>,
}

impl AdoptedBox {
    /// One as an event of this build's logged it: its number, hash and opening.
    #[cfg(test)]
    fn logged(number: u64, hash: u32, opened_ms: u64) -> Self {
        Self { number, hash, opened_ms, blocks_at_ms: None, key_hash: None, recorded: None }
    }

    fn of_open(open: olo_rex_link::agents::OpenBox) -> Self {
        Self { number: open.number, hash: open.hash, opened_ms: open.opened_ms, blocks_at_ms: open.blocks_at_ms, key_hash: open.key_hash, recorded: None }
    }

    /// Whether `ap` is this box (its hash `what`): by this build's identity,
    /// or by the build before's with what was recorded of it.
    fn is(&self, ap: &olo_agent_screen::ApprovalPrompt, what: u64) -> bool {
        self.hash == what as u32 || (ap.subject.is_none() && self.hash == state::legacy_box_hash(ap) as u32 && self.recorded.as_ref().is_some_and(|r| r.is(ap)))
    }
}

impl BoxNow {
    fn key(self) -> String {
        match (self.service_gen, self.incarnation) {
            (0, 0) => format!("b{}-{:08x}", self.number, self.hash as u32),
            (g, 0) => format!("b{}-g{}-{:08x}", self.number, g, self.hash as u32),
            (g, inc) => format!("b{}-g{}-{:08x}-{:08x}", self.number, g, inc, self.hash as u32),
        }
    }

    fn as_looked(self) -> LookedBox {
        LookedBox { key: self.key(), number: self.number, hash: self.hash, answered: self.answered, opened_ms: self.opened_ms, blocks_at_ms: self.blocks_at_ms, dedupe_hash: self.dedupe_hash }
    }
}

/// Exact approval-box instance reported by [`Looked::boxed`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LookedBox {
    pub key: String,
    pub number: u64,
    pub hash: u64,
    pub answered: bool,
    /// When it was first seen (unix ms).
    pub opened_ms: u64,
    /// When its CLI will refuse it by itself (unix ms), where it says.
    pub blocks_at_ms: Option<u64>,
    /// The hash its events are keyed by ([`BoxNow::dedupe_hash`]).
    pub dedupe_hash: u32,
}

impl LookedBox {
    // A bare row can start below a blank line without changing any
    // parsed label. Confirm the completed list afresh in that case.
    fn transition_key(&self, ap: &olo_agent_screen::ApprovalPrompt) -> String {
        let prefix = if ap.drawing_choice { "drawing" } else { "box" };
        format!("{prefix}:{}", self.key)
    }

    /// What its events are deduplicated by: `box:b{n}-{hash}`, with the
    /// hash they were told with (the build before's, for a box taken up
    /// by its key: a refresh of its event, its standing check and its
    /// first event here are the same box's, not another's).
    pub fn dedupe_key(&self) -> String {
        format!("box:b{}-{:08x}", self.number, self.dedupe_hash)
    }
}

/// A command can explicitly answer the current box by its list.
/// Only the service's own answer needs an unchanged menu.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ListReply {
    Requested,
    Automatic,
}

#[derive(Default)]
struct ListMenu {
    first: Option<(u64, u64)>,
    changed: bool,
    drawing: bool,
}

impl ListMenu {
    fn observe(&mut self, agent: olo_agent_screen::Agent, ap: &olo_agent_screen::ApprovalPrompt) {
        self.drawing = ap.drawing_choice || !ap.command_whole;
        if self.drawing {
            return;
        }
        let request = ap.request_key(agent);
        let choices = ap.choices_key();
        if let Some((previous, first)) = self.first
            && previous == request
        {
            // Keep the pause even if the old labels come back.
            self.changed |= first != choices;
        } else {
            self.first = Some((request, choices));
            self.changed = false;
        }
    }

    fn paused(&self) -> bool {
        self.changed || self.drawing
    }
}

/// A showing-scoped list suppression entry with no wall-clock expiry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ListSkip {
    hash: u64,
    prompt_hash: u64,
}

/// An explicit input request that reached an open question. The
/// server's reply determines whether this showing belongs to the user.
pub(super) struct PendingKey {
    first_number: u64,
    _held: tokio::sync::OwnedRwLockReadGuard<()>,
}

impl ListSkip {
    fn from_box(b: BoxNow) -> Self {
        Self { hash: b.hash, prompt_hash: b.prompt_hash }
    }

    fn matches(self, ap: &olo_agent_screen::ApprovalPrompt) -> bool {
        let h = state::box_hash(ap);
        let ph = state::prompt_hash(ap);
        // Suppress the same submitted request across choice-count changes in
        // EITHER direction (e.g., 2->3 or 3->2 redraw) until positive dismissal
        // or a genuinely different prompt.
        h == self.hash || ph == self.prompt_hash
    }
}

/// How an answered box was seen to end ([`Service::box_finish`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoxEnd {
    /// Another box in its place, its agent at work in its turn or at
    /// its own prompt, its tab gone, or the refusal reason field shown.
    Gone,
    /// No box on the screen for a moment and nothing to say where its
    /// agent is: gone, or a repaint that is slow (a busy host). The
    /// screen can't say which, so the very same box seen next, with
    /// nothing else seen first, is a person's and not the list's.
    Blank,
    /// It still stands, its two seconds up; or its Return wasn't seen
    /// to be written.
    Stays,
}

/// True when `cls` positively proves the agent is outside any approval,
/// folder-trust, approval fragment, or interactive question dialog — genuinely
/// running a turn or standing at its own chat prompt (never an empty/blank
/// frame, partial dialog repaint, or bare `esc to interrupt` footer).
pub(super) fn is_positively_elsewhere(cls: &ScreenClassification) -> bool {
    cls.approval.is_none()
        && cls.folder_trust.is_none()
        && !cls.approval_fragment
        && cls.state != SubagentLiveState::WaitingQuestion
        && (cls.in_turn || cls.summary.as_deref() == Some(state::AT_PROMPT))
}

/// What an approval as it is told (`approval_to_json`) says of the box
/// it is: its key (`box`), when the service first saw it (`opened_at`,
/// unix ms) and when its CLI says it will refuse it by itself
/// (`auto_block_at`, unix ms: Claude Code's "will automatically block
/// this request in M:SS", as last read; null where it says nothing of
/// it). The ShiftUp lead's item 28: "when the box opened, and when its
/// CLI will refuse it by itself … so nobody counts it from a
/// transcript".
pub(super) fn stamp_box(told: &mut Value, boxed: Option<&LookedBox>) {
    told["box"] = json!(boxed.map(|b| &b.key));
    told["opened_at"] = json!(boxed.map(|b| b.opened_ms).filter(|ms| *ms > 0));
    told["auto_block_at"] = json!(boxed.and_then(|b| b.blocks_at_ms));
}

/// The box `ap` is, where it is the one held as standing: its key, number,
/// hash and whether its answer has been written. Read-only.
fn peek_box(live: &Live, ap: Option<&olo_agent_screen::ApprovalPrompt>) -> Option<LookedBox> {
    let what = state::box_hash(ap?);
    live.box_now.filter(|b| b.hash == what).map(BoxNow::as_looked)
}

impl Live {
    /// Which box stands after a reading taken in its order (`ap`: the
    /// box it shows, or none), and that box's exact [`LookedBox`].
    /// Returns `(looked_box, retired_answered_elsewhere)`.
    ///
    /// - The same box keeps its number; a repaint of the same answered prompt
    ///   (`prompt_hash` match, regardless of whether choice count shrank or
    ///   grew 2->3 / 3->2 / 3->3) keeps the answered box intact until positive
    ///   dismissal (`elsewhere == true`) or a genuinely different prompt.
    /// - A genuinely different box gets the next number and clears `list_skip`.
    /// - On an ordered, positively `elsewhere` reading (`ap == None, elsewhere == true`),
    ///   `box_now` is ALWAYS retired (even during navigation, since positive
    ///   dismissal is proven!), recording `last_elsewhere_box` and clearing
    ///   `list_skip` so a genuine identical successor box gets a fresh number.
    /// - `adopted_pending` is resolved strictly here on ordered, conclusive
    ///   frames (never on blank/ambiguous repaints or wall-clock comparisons).
    fn box_after(&mut self, ap: Option<&olo_agent_screen::ApprovalPrompt>, elsewhere: bool, service_gen: u64, incarnation: u32) -> (Option<LookedBox>, bool) {
        let Some(ap) = ap else {
            let mut retired_answered = false;
            if elsewhere {
                if let Some(cur) = self.box_now.take()
                    && cur.answered
                {
                    self.last_elsewhere_box = self.last_elsewhere_box.max(cur.number);
                    retired_answered = true;
                }
                self.list_skip = None;
                self.list_menu = ListMenu::default();
                self.adopted_box = None;
                if self.adopted_pending && self.survey == SurveyState::Idle {
                    self.adopted_pending = false;
                }
            }
            // (A reading with no box on it and nothing to say where its
            // agent is, a repaint between two seconds of a countdown, is
            // nobody's word that the box went: none to answer now, and the
            // box that stood keeps its number and opening for the reading
            // that shows it again. Only the agent seen elsewhere, or
            // another box in its place, ends it. Astra, round 1: it was
            // numbered again, its key gone from under its supervisor.)
            return (None, retired_answered);
        };
        let what = state::box_hash(ap);
        let ph = state::prompt_hash(ap);
        let choices = ap.choices.len();
        let adopted = self.adopted_pending;
        if self.list_skip.is_some_and(|skip| !skip.matches(ap)) {
            self.list_skip = None;
        }
        // (What its countdown says, anchored to the reading that first
        // said it: the same clock read again is the same deadline, never a
        // later one; a clock that says another second is read from now;
        // and a whole reading of the box with no countdown on it says none.
        // Astra, round 1: a still frame read twice moved it on, and one
        // gone from the box stayed.)
        let now = now_unix_ms();
        let blocks = |cur: Option<BoxNow>| -> Option<u64> {
            let secs = ap.auto_block_secs?;
            match cur {
                Some(c) if c.blocks_secs == Some(secs) && c.blocks_at_ms.is_some() => c.blocks_at_ms,
                _ => Some(now + u64::from(secs) * 1000),
            }
        };
        // The same question can gain or lose an answer during a redraw.
        // Compare the marked answer across layouts, since its row can
        // change without a selection change. Remember a move even when
        // the mark goes back before the next automatic key.
        let selected = ap.selected_index.and_then(|i| ap.choices.get(i).map(|c| (i, c.kind)));
        if let Some(prev) = self.box_now.filter(|prev| prev.prompt_hash == ph)
            && let (Some((was, before)), Some((now, after))) = (prev.selected, selected)
            && (before != after || prev.hash == what && was != now)
            && !prev.arrow_to.is_some_and(|to| was != now && (was.min(to)..=was.max(to)).contains(&now))
        {
            self.list_skip = Some(ListSkip::from_box(prev));
        }
        let cur = match self.box_now {
            Some(mut cur) if cur.hash == what => {
                if selected.is_some() && selected != cur.selected {
                    cur.selected = selected;
                    self.box_now = Some(cur);
                }
                cur
            }
            Some(cur) if cur.answered && cur.prompt_hash == ph => cur,
            _ => {
                // (A box a service before this one logged as open is taken up
                // by this build's identity, or by the build before's with what
                // its event recorded of it: `AdoptedBox::is`. Taken up, it
                // keeps its number, its opening, the hash its events are keyed
                // by and its deadline, where its box still says one: round 2.)
                let (number, opened_ms, dedupe_hash, told_deadline) = match self.adopted_box.take() {
                    Some(ad) if ad.is(ap, what) => {
                        self.boxes = self.boxes.max(ad.number);
                        let key_hash = ad.key_hash.unwrap_or(ad.hash);
                        (ad.number, if ad.opened_ms > 0 { ad.opened_ms } else { now }, key_hash, ad.blocks_at_ms)
                    }
                    Some(ad) => {
                        self.boxes = self.boxes.max(ad.number) + 1;
                        (self.boxes, now, what as u32, None)
                    }
                    None => {
                        self.boxes += 1;
                        (self.boxes, now, what as u32, None)
                    }
                };
                let cur = BoxNow {
                    hash: what,
                    prompt_hash: ph,
                    choice_count: choices,
                    selected,
                    arrow_to: None,
                    number,
                    first_number: self.box_now.filter(|prev| prev.prompt_hash == ph).map_or(number, |prev| prev.first_number),
                    service_gen,
                    incarnation,
                    answered: false,
                    opened_ms,
                    blocks_at_ms: if ap.auto_block_secs.is_some() { told_deadline.or_else(|| blocks(None)) } else { None },
                    blocks_secs: ap.auto_block_secs,
                    dedupe_hash,
                };
                self.box_now = Some(cur);
                if adopted {
                    self.list_skip = Some(ListSkip::from_box(cur));
                }
                cur
            }
        };
        let at = blocks(Some(cur));
        let cur = if at != cur.blocks_at_ms || ap.auto_block_secs != cur.blocks_secs {
            let moved = BoxNow { blocks_at_ms: at, blocks_secs: ap.auto_block_secs, ..cur };
            self.box_now = Some(moved);
            moved
        } else {
            cur
        };
        if adopted {
            self.adopted_pending = false;
        }
        (Some(cur.as_looked()), false)
    }

    /// A child taken over (`reconcile`) goes on with its boxes where the
    /// service before left them: `logged`, the box its last recorded
    /// event says stood (`box:b{n}-{hash}`, where that event is still in
    /// the log's ring); `kept`, the registry's own record of them
    /// (`SubagentRegistry::boxes`), which no number of later events puts
    /// out of it (#23: numbers went back to 1 once the ring had moved
    /// on, and an open box lost its number and its time). Numbers go on
    /// from the highest given; the box that stood open keeps its number
    /// and when it opened, should it still stand. The record is written
    /// as each box comes and goes, and the log as each is told: where the
    /// log has told of a later box than the record's last (a write that
    /// hadn't landed when the service before was killed), the log's is
    /// the box that stood; otherwise the record's (none, where its last
    /// box had gone).
    fn restore_boxes(&mut self, logged: Option<AdoptedBox>, kept: Option<olo_rex_link::agents::BoxSeq>) {
        let kept_last = kept.map_or(0, |k| k.last);
        self.boxes = self.boxes.max(kept_last);
        let from_record = kept.and_then(|k| k.open).map(AdoptedBox::of_open);
        self.adopted_box = match (logged, from_record) {
            // (With when it opened, as its event says: Astra, round 1.)
            (Some(logged), _) if logged.number > kept_last => {
                self.boxes = self.boxes.max(logged.number);
                Some(logged)
            }
            // (The record's, with what its event recorded of it where they
            // are one box: the proof a box taken up by the build before's key
            // needs, across a restart before it was seen again. Round 2.)
            (Some(logged), Some(rec)) if logged.number == rec.number && logged.hash == rec.hash => {
                Some(AdoptedBox { recorded: logged.recorded, blocks_at_ms: rec.blocks_at_ms.or(logged.blocks_at_ms), ..rec })
            }
            (_, rec) => rec,
        };
    }

    /// What it has numbered of its boxes, as the registry keeps it
    /// (`SubagentRegistry::boxes`).
    /// The box adopted and not yet seen again stands open in it too:
    /// written without it, a restart on the frame before it was seen lost
    /// it (Astra, round 1).
    fn box_seq(&self) -> olo_rex_link::agents::BoxSeq {
        let open = self
            .box_now
            .map(|b| olo_rex_link::agents::OpenBox {
                number: b.number,
                hash: b.hash as u32,
                opened_ms: b.opened_ms,
                blocks_at_ms: b.blocks_at_ms,
                key_hash: (b.dedupe_hash != b.hash as u32).then_some(b.dedupe_hash),
            })
            .or_else(|| {
                self.adopted_box.as_ref().map(|ad| olo_rex_link::agents::OpenBox { number: ad.number, hash: ad.hash, opened_ms: ad.opened_ms, blocks_at_ms: ad.blocks_at_ms, key_hash: ad.key_hash })
            });
        olo_rex_link::agents::BoxSeq { last: self.boxes, open }
    }

    fn new() -> Self {
        let now = now_unix_ms();
        Self {
            branch: Arc::new(tokio::sync::RwLock::new(())),
            empty_timer: None,
            out_seq: 0,
            last_output_at: now,
            last_state_change_at: now,
            read: None,
            statuses: Vec::new(),
            reported: false,
            status_seq: 0,
            given: 0,
            relook: false,
            exit_code: None,
            pid: None,
            rows: 0,
            last_state: None,
            last_key: None,
            turn_screen: None,
            rollout_watch: None,
            transcript_reader: Default::default(),
            check_gen: 0,
            event_gen: 0,
            seen_working: false,
            saw_agent: false,
            expects: None,
            answers: None,
            codex_prompt: None,
            retrying: None,
            held_until: None,
            poke: Arc::new(Notify::new()),
            output_notify: Arc::new(Notify::new()),
            state_notify: Arc::new(Notify::new()),
            survey_notify: Arc::new(Notify::new()),
            stream_connected: false,
            stream_gen: 0,
            committed: true,
            pending_exit_code: None,
            pending_tab_closed: false,
            unconfirmed: false,
            confirm_in_flight: None,
            tasks: Vec::new(),
            told: None,
            survey: SurveyState::Idle,
            survey_seq: 0,
            model_told: None,
            model_check: None,
            box_now: None,
            boxes: 0,
            last_elsewhere_box: 0,
            list_skip: None,
            list_menu: ListMenu::default(),
            adopted_pending: false,
            read_seq: 0,
            accepted_seq: 0,
            pending_handoff: false,
            handoff_failures: 0,
            handoff_retry_armed: false,
            answer_lock: Arc::new(tokio::sync::Mutex::new(())),
            input: Arc::default(),
            trust: None,
            latest_event: None,
            latest_event_gen: 0,
            adopted_box: None,
            standing_fails: 0,
            standing_retry_after: None,
        }
    }

    pub(super) fn survey_active_locked(&self) -> bool {
        self.survey != SurveyState::Idle
    }

    /// Codex may run under another program which reports its own
    /// activity. Only the agent's records can establish that it speaks
    /// OSC 7501. Older versions sent an anonymous record.
    fn program_status(cli: olo_rex_link::agents::AgentCli, id: &str, record: &Value) -> Option<(String, Activity, Option<String>)> {
        if cli == olo_rex_link::agents::AgentCli::Codex {
            let app = record["app"].as_str().filter(|s| !s.is_empty()).or_else(|| record["effective_app"].as_str().filter(|s| !s.is_empty()));
            let codex = app.map_or_else(|| matches!(id, "" | "default" | "codex") || record["owner"]["name"] == "codex", |app| app.eq_ignore_ascii_case("codex"));
            if !codex {
                return None;
            }
        }
        Some((id.to_owned(), Activity::of(record["state"].as_str().unwrap_or_default()), record["msg"].as_str().or_else(|| record["title"].as_str()).map(str::to_owned)))
    }

    /// Only a prompt at launch has no transcript length. A later send
    /// records the length, even when the file is missing (zero).
    fn blank_start_deadline(&self, expected: Option<u64>, out_seq: u64) -> Option<u64> {
        let start = self.expects?;
        (start.transcript_len.is_none() && Some(start.seq) == expected && !self.seen_working && self.out_seq == out_seq && matches!(self.activity().0, Activity::Idle | Activity::Blocked))
            .then_some(start.until_ms)
    }

    fn activity(&self) -> (Activity, Option<String>) {
        self.statuses.iter().max_by_key(|(_, a, _)| a.rank()).map(|(_, a, msg)| (*a, msg.clone())).unwrap_or_default()
    }
}

/// What a minder was last told of an agent's standing question or
/// approval: the exact box instance key (`b{n}-g{gen}-{inc:08x}-{hash:08x}`)
/// for approvals, or question key (`q:...` / `tx:waiting`) for non-approval
/// questions, bound to the agent's `rules_gen` and reading sequence `read_seq`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToldGrant {
    pub token: String,
    pub is_approval: bool,
    pub rules_gen: u64,
    pub read_seq: u64,
}

pub struct State {
    pub reg: SubagentRegistry,
    pub log: SubagentEventLog,
    /// The last complete batch of events in the journal. The ring
    /// contains the pending suffix, even when a write fails.
    journal_seq: u64,
    /// A partial append must be replaced before appending again.
    repair_journal: bool,
    pub live: HashMap<String, Live>,
    pub sessions: HashMap<String, Sess>,
    /// Connections being answered now.
    clients: usize,
    /// Of them, those asking something that is done once and isn't a
    /// wait (not a `watch`, not a `follow`): what the service finishes
    /// before it ends.
    doing: usize,
    /// In-flight `watch` / `wait` requests currently executing so handover
    /// shutdown cancels and drains them before the final durable save.
    active_watches: usize,
    /// Set atomically when retirement/handover begins: checked under
    /// `self.lock()` right alongside `doing += 1` / `active_watches += 1`
    /// BEFORE writing `TAKEN` (`\n`) so late connections get `NotTaken`
    /// and retry cleanly on the successor.
    pub retiring: bool,
    /// A shutdown, as opposed to a handover that may resume service.
    pub(super) ending: bool,
    /// Tabs Rex has created for a start that has yet to finish.
    /// Only the final save after the drain may recover these records.
    pub(super) opening_starts: HashMap<String, NativeSubagent>,
    /// Set atomically after active requests drain and background tasks are
    /// aborted, right before `stop_writer` and `final_save`, so no detached
    /// background task can mutate state or write to disk/PTY across the final
    /// durable handover snapshot.
    pub frozen: bool,
    /// Since when nothing has been asked, no child lives and the server
    /// has no session.
    idle_since: Option<Instant>,
    /// The server's sessions, as it said them (`session_created`,
    /// `session_destroyed`, and each session something was said of).
    /// While there is one, an agent in it may make a tab, and whose it is
    /// can only be read as it is made: the service stays to read it.
    server_sessions: HashSet<String>,
    /// The programs of this host connected to a session (a `rex`
    /// command each, there for a few milliseconds; a client that stays),
    /// by session and client: who each is (`maker`), until it
    /// disconnects.
    makers: HashMap<(String, String), (Instant, Arc<Maker>)>,
    /// The panes such a one made (`block_owner_changed`, `create`), by
    /// session and block, until the tab they are in is placed.
    made: HashMap<(String, String), (Instant, Arc<Maker>)>,
    /// The tabs the server said it made a moment ago, by session and
    /// window, with their labels: a pane made in one of these is a new
    /// tab's (in an older one, a split of somebody's tab: no tab's).
    new_windows: HashMap<(String, String), (Instant, String)>,
    /// Minders stopped by the one who may stop them (its agent's parent,
    /// or the service once its agent has ended), scoped strictly to the
    /// active `stop_target_list` call and removed when it finishes:
    /// `None` suppresses notices for all workers (empty/detached teardown);
    /// `Some(workers)` suppresses notices only for workers being stopped
    /// alongside this minder, never for unexpected survivors.
    pub let_go: HashMap<String, Option<HashSet<String>>>,
    /// Shared minders atomically marked as closing (empty-timer expiry,
    /// failed-start cleanup, or ancestor `--tree` stop): excluded from
    /// minder selection and assignment commit.
    pub closing_minders: HashSet<String>,
    /// Shared minders that hit a confirmed `Error` state (screen or
    /// transcript): excluded from reuse until confirmed recovery.
    pub unhealthy_minders: HashSet<String>,
    /// Empty-period generation per shared minder: bumped whenever a
    /// minder gains an assignment/reservation or becomes empty, so an
    /// earlier empty timer never shortens a later grace period.
    pub empty_gen: HashMap<String, u64>,
    /// Pre-allocated child IDs currently mid-start (before registration).
    pub reserved_ids: HashSet<String>,
    /// Provisional entries staged in `reg.entries` while awaiting durable
    /// commit (`begin_attached` or `adopt`): excluded from unrelated registry
    /// snapshots and follower snapshots so another writer cannot publish an
    /// entry that later rolls back.
    provisional_ids: HashSet<String>,
    /// Live recovery entries retained in memory after a failed close (`!tab_closed`)
    /// whose initial save failed: addressable in memory by ID, yet still tracked
    /// as unsaved until a subsequent `write_with_commit` persists them so a
    /// duplicate `adopt` cannot skip persistence while `registry.json` is unwritable.
    unsaved_recovery_ids: HashSet<String>,
    /// Reserved live names `(session_id, asker_win, lowercase_name)`
    /// while a `start` is in flight so concurrent starts and auto-named
    /// minders never collide.
    pub pending_names: HashSet<(String, String, String)>,
    /// A shared minder can ask to watch before Rex replies to
    /// `session.new_window`. Keep the panes that were already open so
    /// their watches never wait for a new minder.
    pub(super) opening_minder: Option<(String, HashSet<String>)>,
    /// By `(minder_id, agent_id)`: the exact box instance or question of
    /// that agent this minder was last told of (a watch's answer, a
    /// status), bound to `rules_gen`. A minder answers that question and
    /// no other, and never under stale rules.
    pub told: HashMap<(String, String), ToldGrant>,
    /// By `agent_id`: monotonically bumped on every rules update or
    /// ownership change so decisions made under earlier rules are
    /// invalidated immediately (including in-flight approvals).
    pub rules_gen: HashMap<String, u64>,
    /// By `(minder_id, agent_id)`: required `(rules_gen, rules_path)` whose
    /// `minding` (`rules`) revision has not yet been delivered to the minder.
    /// Neither `status` nor an approval-only `watch` may clear this or mint a
    /// `ToldGrant` until the minder actually receives the `minding` revision
    /// (synthesised if the 2,000-event log ring evicted the original event).
    pub pending_rules_rev: HashMap<(String, String), (u64, String)>,
    /// By `(minder_id, agent_id)`: the last state event of `agent_id`
    /// that this minder has been told (its number in the log). What
    /// stands and is later than that, it is told; nothing twice.
    pub seen: HashMap<(String, String), u64>,
    /// By `(minder_id, agent_id)`: the last `minding` roster/rules event
    /// about `agent_id` delivered to `minder_id`. Keyed per subject so a
    /// targeted watch on B never swallows an unread rules event for A.
    pub minding_seen: HashMap<(String, String), u64>,
    /// By `(watcher_key, agent_id)`: the highest `WaitingApproval` /
    /// `WaitingQuestion` event seq of `agent_id` already delivered to a
    /// non-service-minder watcher (`tab-minder` or lead) via `watch`. Used so
    /// `watch --since` immediately catches any standing unanswered prompt whose
    /// event fell at or before `since` (e.g., two back-to-back starts or a
    /// cursor bumped by `status`) without ever spin-looping on an already-seen
    /// standing prompt.
    pub watcher_seen: HashMap<(String, String), u64>,
    /// Deliveries told and not yet known to have arrived, by their token
    /// (`wire::CAP_RECEIPT`): the watermark each moved, in `watcher_seen`
    /// for the service's own use (a second watch of the same watcher isn't
    /// told it twice meanwhile) and never on disk, where the watermark
    /// before it is written instead ([`MinderStateDisk::from_state`]).
    pub pending_receipts: HashMap<u64, PendingReceipt>,
    /// The last receipt token given.
    pub receipt_seq: u64,
    /// By `minder_id`: exited agents whose exit has not yet been reported
    /// via `escalate`. Early shutdown after a report waits until all
    /// pending exits for this minder have been reported.
    pub pending_exit_reports: HashMap<String, HashSet<String>>,
    /// A worker's last confirmed answer may have left the event log
    /// before its minder sends the exit report. Only that minder can
    /// read this copy. Drop it when the report arrives or the minder ends.
    pub pending_exits: HashMap<String, HashMap<String, SubagentEvent>>,
    /// By shared `minder_id`: number of agents currently mid-launch
    /// under this minder (so concurrent `start --minder` bursts honor
    /// [`minds_most`] without races).
    pub pending_minds: HashMap<String, usize>,
    /// By child: its list of what is not allowed without asking
    /// (`leave::LeaveList`), where its parent gave one: everything else
    /// it asks leave for, the service itself allows, once. None kept
    /// for a child that has none (looked for once, in its folder).
    pub leave: HashMap<String, Option<Arc<super::leave::LeaveList>>>,
}

/// How long a minder has, once the agent it minded has ended, to tell
/// the parent what it did before it is stopped (its report ends it
/// sooner: `escalate`).
pub const MINDER_REPORTS: Duration = Duration::from_secs(180);

/// How long an agent at rest has to take up a message sent to it
/// before its rest is told all the same (thirty seconds; a test's own
/// time for it: `OLO_REX_AGENTS_TAKEN_UP_MS`).
pub fn taken_up() -> Duration {
    std::env::var("OLO_REX_AGENTS_TAKEN_UP_MS").ok().and_then(|v| v.parse().ok()).map_or(Duration::from_secs(30), Duration::from_millis)
}

/// [`MINDER_REPORTS`], or what a test of it set in its place
/// (`OLO_REX_AGENTS_MINDER_REPORTS_MS`).
pub fn minder_reports() -> Duration {
    std::env::var("OLO_REX_AGENTS_MINDER_REPORTS_MS").ok().and_then(|v| v.parse().ok()).map_or(MINDER_REPORTS, Duration::from_millis)
}

/// A worker can ask a question or finish a turn without writing to its
/// terminal. Watch its current conversation file until the tab closes
/// or the next inspection takes over.
struct RolloutWatch(tokio::task::AbortHandle);

impl Drop for RolloutWatch {
    fn drop(&mut self) {
        self.0.abort();
    }
}

type RolloutFile = tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>;

impl RolloutWatch {
    /// Arm before reading the file so a completion arriving during
    /// inspection is either in the reading or wakes the next one.
    fn arm(path: &std::path::Path) -> Option<std::os::fd::OwnedFd> {
        use std::os::fd::FromRawFd as _;
        use std::os::unix::ffi::OsStrExt as _;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: inotify returns a new descriptor or -1. The owned
        // descriptor and the path both outlive inotify_add_watch.
        unsafe {
            let raw = libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK);
            if raw < 0 {
                return None;
            }
            let fd = std::os::fd::OwnedFd::from_raw_fd(raw);
            let mask = libc::IN_ONESHOT | libc::IN_MODIFY | libc::IN_CLOSE_WRITE | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;
            (libc::inotify_add_watch(raw, path.as_ptr(), mask) >= 0).then_some(fd)
        }
    }

    fn register(fd: std::os::fd::OwnedFd) -> Option<RolloutFile> {
        // SAFETY: the reactor owns this nonblocking descriptor until
        // the one-shot watch fires or the waiting task is dropped.
        unsafe { RolloutFile::register_with_interest(fd, tokio::io::Interest::READABLE) }.ok()
    }

    fn new(service: &Arc<Service>, id: &str, file: RolloutFile, deadline: Option<u64>) -> Self {
        let service = Arc::downgrade(service);
        let id = id.to_owned();
        let task = tokio::spawn(async move {
            if let Some(at) = deadline {
                let _ = tokio::time::timeout(Duration::from_millis(at.saturating_sub(now_unix_ms())), file.readable()).await;
            } else {
                let _ = file.readable().await;
            }
            let Some(service) = service.upgrade() else { return };
            let mut st = service.lock();
            if st.frozen {
                return;
            }
            if let Some(live) = st.live.get_mut(&id)
                && live.rollout_watch.as_ref().is_some_and(|watch| watch.0.id() == tokio::task::id())
            {
                live.rollout_watch = None;
                live.last_key = None;
                live.poke.notify_one();
            }
        });
        Self(task.abort_handle())
    }
}

/// How long a conversation file's word that a turn is on is believed
/// of an agent that shows no life (`state::TURN_ON_MS`; a test's own:
/// `OLO_REX_AGENTS_TURN_ON_MS`).
fn turn_on_ms() -> u64 {
    std::env::var("OLO_REX_AGENTS_TURN_ON_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(state::TURN_ON_MS)
}

fn transcript_metadata(entry: &NativeSubagent, info: Option<&Value>) -> Option<std::fs::Metadata> {
    let path = info.and_then(|v| v["transcript_path"].as_str()).or(entry.transcript_path.as_deref())?;
    if entry.cli == olo_rex_link::agents::AgentCli::Agy
        && let Some((_, meta)) = crate::agent::agy_full_transcript(std::path::Path::new(path))
    {
        return Some(meta);
    }
    std::fs::metadata(path).ok()
}

/// When a child's conversation file was last written (0: not known).
fn transcript_written_ms(entry: &NativeSubagent, info: Option<&Value>) -> u64 {
    transcript_metadata(entry, info).and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as u64)
}

/// A cursorless watch and a confirmed event use the same evidence
/// that the turn started and finished between two screen reads.
fn written_turn(entry: &NativeSubagent, info: Option<&Value>) -> Option<state::Written> {
    let file = transcript_metadata(entry, info)?;
    Some(state::Written {
        len: file.len(),
        over: matches!(info.and_then(|v| v["transcript_state"].as_str()), Some("done" | "idle" | "waiting" | "aborted")),
        at_ms: file.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as u64),
        said: info.is_some_and(|v| v["last_message"].is_string()),
        turn_ms: info.and_then(|v| v["turn_started_ms"].as_u64()),
    })
}

/// Claude can report Done while its transcript still ends with a
/// tool call or its result. Wait for the answer to this turn. An old
/// call in a resumed conversation cannot hold the new tab open.
fn file_turn_on(entry: &NativeSubagent, info: Option<&Value>, state: SubagentLiveState, reports: bool, tx: Option<&str>, turn_ms: Option<u64>) -> bool {
    use olo_rex_link::agents::AgentCli;
    if tx != Some("working") || !matches!(state, SubagentLiveState::Idle | SubagentLiveState::Done) {
        return false;
    }
    let started = to_unix_ms(entry.started_at).max(0) as u64;
    match entry.cli {
        AgentCli::Claude => info.is_some_and(|v| v["awaiting_claude_answer"] == true) && turn_ms.unwrap_or_else(|| transcript_written_ms(entry, info)) >= started,
        AgentCli::Codex if state == SubagentLiveState::Idle && !reports => {
            let spoke = info.is_some_and(|v| v["last_message"].is_string());
            state::turn_on(entry.cli, tx, turn_ms, started, transcript_written_ms(entry, info), spoke, now_unix_ms(), turn_on_ms())
        }
        _ => false,
    }
}

/// How a child stands, by its screen (`cls`) settled with its
/// conversation's file (`info`: `effective_state`), and, where the screen
/// reads as at rest, by whether the file says a turn is on all the same
/// (`state::turn_on`: then it is at work). One rule for `list`, `status`, `watch` and the
/// events, so that none calls at rest what another calls at work.
pub(super) fn standing(
    entry: &NativeSubagent,
    cls: &ScreenClassification,
    info: Option<&Value>,
    alive: bool,
    (reports, expects): (bool, Option<state::Expected>),
) -> (SubagentLiveState, Option<String>, bool) {
    let turn_ms = info.and_then(|v| v["turn_started_ms"].as_u64());
    // (What the file says of a turn before the one it was given is not
    // of this turn: its end, an error it ended with. `of_the_turn_given`.)
    let its_turn = state::of_the_turn_given(turn_ms, expects);
    let tx = info.and_then(|v| v["transcript_state"].as_str()).filter(|_| its_turn);
    let tx_error = info.and_then(|v| v["transcript_error"].as_str()).filter(|_| its_turn);
    let (state, error, aborted) = olo_rex_link::agents::effective_state(cls, tx, tx_error, alive);
    if expects.is_some() && matches!(state, SubagentLiveState::Idle | SubagentLiveState::Done) && matches!(state::rest_now(now_unix_ms(), expects, written_turn(entry, info)), state::Rest::Kept { .. })
    {
        return (SubagentLiveState::Working, None, false);
    }
    // (The file's own times last, and only where they are asked for: a
    // file is looked up for nobody else.)
    if file_turn_on(entry, info, state, reports, tx, turn_ms) {
        return (SubagentLiveState::Working, None, false);
    }
    (state, error, aborted)
}

/// The words a child is told with, standing as `state` ([`standing`]):
/// where it asks a question its screen doesn't show (told from its
/// conversation's file alone, the screen at rest), what the call that
/// asks says (`question_of_tools`: an `AskUserQuestion`'s question);
/// otherwise what its screen says. (A code review's 26, 2026-11-28: the
/// idle screen's "at prompt" was what such a question was told as.)
pub(super) fn summary_of(state: SubagentLiveState, cls: &ScreenClassification, info: Option<&Value>) -> Option<String> {
    if state == SubagentLiveState::WaitingQuestion
        && cls.state != SubagentLiveState::WaitingQuestion
        && let Some(asked) = olo_rex_link::agents::question_of_tools(&Service::pending_tools(info))
    {
        return Some(asked);
    }
    cls.summary.clone()
}

/// Most live agents one shared minder minds before a second minder of
/// the same `CLI:MODEL:EFFORT` is started under the asking tab
/// (default 12; `OLO_REX_AGENTS_MINDS_MOST` for tests).
pub fn minds_most() -> usize {
    std::env::var("OLO_REX_AGENTS_MINDS_MOST").ok().and_then(|v| v.parse::<usize>().ok()).filter(|n| *n >= 1).unwrap_or(olo_rex_link::agents::minder::DEFAULT_MINDS_MOST)
}

/// Three-way presence of a Rex window or its anchor.
pub(super) enum TabPresence {
    Present,
    Gone,
    Unknown(String),
}

/// A child as it stands, read now or as last read.
pub struct Looked {
    pub cls: ScreenClassification,
    pub screen: String,
    /// The feedback keys this reading recognized, including a known offer
    /// whose input field is still being redrawn.
    pub feedback_draft: Option<String>,
    pub last_output_at: u64,
    pub last_state_change_at: u64,
    pub pid: Option<i32>,
    /// A feedback survey is drawn over it (still dismissing or refusing to go):
    /// what is read may be covered by it. Preserved on cached reads too.
    pub survey: bool,
    /// True while another reader owns an active survey dismissal (`Claimed` or
    /// `Submitted`) so input-producing callers (`send`) wait or refuse cleanly.
    pub survey_pending: bool,
    /// The approval box this reading shows, as the service knows it:
    /// its key (`b{n}-g{gen}-{inc:08x}-{hash:08x}`), number, hash, and whether
    /// its answer has been written. None where it shows no box or one not held
    /// as standing.
    pub boxed: Option<LookedBox>,
    /// What the child had been given and not yet been seen at when the
    /// reading began.
    pub expected: Option<u64>,
    /// Whether its program says what it is doing itself (an OSC 7501
    /// record of its own).
    pub reports: bool,
    /// What it has been given and not yet been seen at, as that stands
    /// now (`state::of_the_turn_given`).
    pub expects: Option<state::Expected>,
    /// True ONLY when a fresh Rex screen RPC succeeded during this `look()` call.
    pub live: bool,
    /// True ONLY when `live == true` AND this reading's RPC sequence was strictly
    /// newer than `accepted_seq` (not superseded by a newer reading).
    /// Key-writing paths (`approve`, `trust`, `send`, `--reason`) require `live && ordered`.
    pub ordered: bool,
    /// True when a fresh screen RPC failed transiently (never mistaken for a cache hit
    /// or a genuine `Working("starting")` transition).
    pub rpc_failed: bool,
    /// Monotonic sequence number of the reading (RPC seq on live reads, cached
    /// `Reading::seq` on cache hits, 0 on exited or uncached RPC failures).
    pub seq: u64,
    /// Child `out_seq` sampled immediately BEFORE the screen RPC began (so
    /// input dispatchers can detect output arriving mid-RPC — Astra #10).
    pub pre_read_out_seq: u64,
}

impl Looked {
    pub fn is_fresh_ordered(&self) -> bool {
        self.live && self.ordered
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Inspection {
    State,
    WatchFile,
    Status,
}

pub struct Service {
    pub rex: Arc<Rex>,
    pub paths: Paths,
    st: Mutex<State>,
    /// Something a waiter may be waiting for happened: an event written,
    /// a question come or gone, an exit.
    pub changed: Notify,
    frames: broadcast::Sender<Frame>,
    /// What followers that asked for it are told beside the frames
    /// (`wire::Told`: each escalation as it is written).
    told: broadcast::Sender<olo_rex_link::agents::wire::Told>,
    /// `watch --match` and `--regex` in progress: only then is every
    /// reading of a screen a reason to wake the watchers.
    pub text_watchers: AtomicUsize,
    /// The registry or the log has something to write.
    save: Notify,
    /// One write of the registry at a time, each of what is newest when
    /// it begins: held from before its copy is taken until its file is
    /// in its place, by the thread that writes it (a write whose asker
    /// went away is finished all the same, and nothing overtakes it).
    /// Without it a write begun earlier landed after a later one: the
    /// writer's own, slow on a busy host, over a new child's
    /// (`begin_attached`), or over the last write of a service handing
    /// over, after its successor had been let go: the successor then
    /// knew nothing of the children started in between ("subagent
    /// `sa-…` not found", once in a suite under a load of 90; found by
    /// a second investigator with the write made slow on purpose,
    /// 2026-11-27).
    write_lock: Arc<tokio::sync::Mutex<()>>,
    /// The service has become idle, or stopped being so.
    idle: Notify,
    /// Set to end the service once what it has is written.
    retire: Notify,
    /// Level-triggered shutdown watch channel set to `true` when retirement
    /// begins so running `watch`/`wait`/`follow` handlers wake with ZERO lost
    /// wakeup even if retirement fires before entering `select!`.
    retiring_tx: tokio::sync::watch::Sender<bool>,
    retiring_rx: tokio::sync::watch::Receiver<bool>,
    /// The helper whose service takes over when this one retires
    /// (`retire --to`, or the later build that asked): started by this
    /// service as it ends, with this service's lock ([`start_successor`]).
    successor: std::sync::Mutex<Option<(PathBuf, std::fs::File)>>,
    /// Said in the log once: a later build asked while the service was
    /// held.
    said_held: std::sync::atomic::AtomicBool,
    /// Serializes find-or-start of a shared minder so concurrent
    /// `start --minder` requests reuse one minder and honor
    /// [`minds_most`].
    pub minder_gate: tokio::sync::Mutex<()>,
    /// Per-worker async locks serializing `mind` mutations (`--off`,
    /// `--rules`, `--with`) so concurrent moves on one worker never
    /// interleave with stale ownership.
    worker_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Fresh per-process random incarnation token embedded in approval box
    /// keys so two service processes can never collide even if `service_gen`
    /// is reset or dropped by an older helper.
    pub(super) incarnation: u32,
    /// Serializes `adopt` migrations through durable commit so concurrent
    /// desktop migrations never observe unpersisted staged entries.
    pub(super) adopt_lock: tokio::sync::Mutex<()>,
    /// Service-level background timer tasks (empty-minder / `end_minder_in`)
    /// aborted atomically at the freeze boundary.
    timers: Mutex<Vec<tokio::task::AbortHandle>>,
    /// Per-child async locks serializing `spawn_blocking` leave-list file
    /// publication and revocation so concurrent updates never reorder (Astra #25).
    leave_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Explicit `retire` callers waiting on the handover outcome (drained +
    /// saved vs aborted) outside `st.doing` accounting (Neon #1 / Astra #22).
    retire_waiters: Mutex<Vec<tokio::sync::oneshot::Sender<Result<(), String>>>>,
    /// A retire past its hold with no successor named was asked: the
    /// hold's word for this build (`wire::SERVING_BUILD`) is taken away as
    /// the retirement is committed, and stays if it is undone (round 2).
    clear_serving_build: std::sync::atomic::AtomicBool,
}

fn exited(summary: String) -> ScreenClassification {
    ScreenClassification {
        state: SubagentLiveState::Exited,
        summary: Some(summary),
        approval: None,
        folder_trust: None,
        api_error: None,
        usage: None,
        recognized_question: false,
        approval_fragment: false,
        in_turn: false,
    }
}

fn starting() -> ScreenClassification {
    ScreenClassification {
        state: SubagentLiveState::Working,
        summary: Some("starting".into()),
        approval: None,
        folder_trust: None,
        api_error: None,
        usage: None,
        recognized_question: false,
        approval_fragment: false,
        in_turn: false,
    }
}

/// What tells two readings of one state apart: the question asked, the
/// error said.
pub fn subkey(cls: &ScreenClassification) -> String {
    if let Some(ap) = &cls.approval {
        // (The box to the letter, `state::box_hash`: by the screen's
        // own key, digits aside, a box that followed one whose command
        // differed by a digit was the same question, and told to nobody.)
        format!("ap:{}", state::box_hash(ap))
    } else if let Some(tr) = &cls.folder_trust {
        format!("trust:{}:{}", tr.folder.as_deref().unwrap_or(""), tr.selected_index)
    } else if let Some(err) = &cls.api_error {
        format!("err:{err}")
    } else if cls.state == SubagentLiveState::WaitingQuestion {
        format!("q:{}", cls.summary.as_deref().unwrap_or(""))
    } else {
        String::new()
    }
}

/// Parses a generation-independent box dedupe key (`box:b{n}-{hash32_hex}`)
/// into `(number, hash32)` so an adopted standing box #2+ keeps its original
/// box number across handover (Astra R2 #5).
pub(super) fn parse_box_dedupe_key(dedupe: &str) -> Option<(u64, u32)> {
    let rest = dedupe.strip_prefix("box:b")?;
    let (n_str, h_str) = rest.split_once('-')?;
    let n = n_str.parse::<u64>().ok()?;
    let h = u32::from_str_radix(h_str, 16).ok()?;
    Some((n, h))
}

/// What a follower is told of (`follow`): everything, for the desktop's,
/// which names no pane; a child's or a pane's own subtree, in its own
/// session, for one that does (Astra and Neon, round 2: a pane whose block
/// couldn't be found was told every lead's escalations, and every follower
/// every agent's frames, a sibling's question with them).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum FollowScope {
    Host,
    Subtree {
        session: String,
        window: String,
        /// The child that follows, where one does: its following ends with it.
        child: Option<String>,
        /// The pane that follows, where one does: its following ends once a
        /// fresh reading of its session puts it in another window, or none
        /// can be made (Astra, round 3).
        block: Option<String>,
    },
}

impl FollowScope {
    /// Whether an escalation's event is one of this scope's.
    fn sees_event(&self, ev: &SubagentEvent) -> bool {
        match self {
            FollowScope::Host => true,
            FollowScope::Subtree { session, window, .. } => ev.session_id == *session && (ev.parent_window_id == *window || ev.ancestor_windows.iter().any(|a| a == window)),
        }
    }

    /// Whether an agent is one of this scope's, by its place in `reg`.
    fn sees_agent(&self, reg: &SubagentRegistry, entry: &NativeSubagent) -> bool {
        match self {
            FollowScope::Host => true,
            FollowScope::Subtree { session, window, .. } => {
                entry.session_id == *session && (entry.parent_window_id == *window || reg.ancestor_windows(&entry.host_key, session, &entry.window_id).iter().any(|a| a == window))
            }
        }
    }
}

/// A follower's scope ([`FollowScope`]) from who asks: a child's subtree;
/// a pane's, where the pane it names is found; everything where it names
/// none; and none at all where it names a pane or a session that can't be
/// found (fails closed: asked again in a moment, it is).
pub(super) fn follow_scope(req: &Request, caller: &super::ops::Caller) -> Result<FollowScope, Box<Response>> {
    if let Some(c) = &caller.child {
        return Ok(FollowScope::Subtree { session: c.session_id.clone(), window: c.window_id.clone(), child: Some(c.id.clone()), block: None });
    }
    if req.block.trim().is_empty() && req.session.trim().is_empty() {
        return Ok(FollowScope::Host);
    }
    match (&caller.session, &caller.window, caller.window_from_block) {
        (Some(session), Some(window), true) => Ok(FollowScope::Subtree { session: session.clone(), window: window.clone(), child: None, block: caller.block.clone() }),
        _ => Err(Box::new(Response::err(
            "follow",
            "olo agent follow: the pane this asks from isn't known to the agents service yet (its block in its session): nothing is told it; follow again in a moment",
            75,
        ))),
    }
}

/// What a follower of escalations is told of `note`, and its cursor after
/// (`follow --escalations`): an escalation of its own, once; on falling
/// behind, what the log still has of its own after its cursor, in order, and
/// a word where the log has moved past some (`Told::Gap`, with the cursor to
/// watch on from). Its cursor goes past every escalation received, its own
/// or not: one left behind by others' said a gap that wasn't (round 2).
pub(super) fn told_after(
    note: Result<olo_rex_link::agents::wire::Told, broadcast::error::RecvError>,
    last_told: u64,
    sees: impl Fn(&SubagentEvent) -> bool,
    log: &SubagentEventLog,
) -> (Vec<olo_rex_link::agents::wire::Told>, u64) {
    use olo_rex_link::agents::wire::Told;
    match note {
        Ok(Told::Escalation { event }) => {
            let seq = event.seq;
            if seq > last_told && sees(&event) { (vec![Told::Escalation { event }], seq) } else { (Vec::new(), last_told.max(seq)) }
        }
        Ok(_) | Err(broadcast::error::RecvError::Closed) => (Vec::new(), last_told),
        Err(broadcast::error::RecvError::Lagged(_)) => {
            let mut out = Vec::new();
            if log.oldest_seq() > last_told + 1 {
                out.push(Told::Gap { after: last_told });
            }
            for ev in log.after_seq(last_told) {
                if ev.event == olo_rex_link::agents::minder::ESCALATION && sees(&ev) {
                    out.push(Told::Escalation { event: Box::new(ev) });
                }
            }
            (out, log.latest_seq().max(last_told))
        }
    }
}

/// The box a child's last recorded event says stood open, as the service
/// that told it keyed it (`box:b{n}-{hash}`), and when it opened as that
/// event says (0 where it says nothing: a build before `opened_at`): what
/// a service taking the child over adopts (`Live::restore_boxes`).
pub(super) fn logged_box_of(log: &SubagentEventLog, id: &str) -> Option<AdoptedBox> {
    let ev = log.last_state_of(id).filter(|ev| ev.state == SubagentLiveState::WaitingApproval)?;
    let (number, hash) = parse_box_dedupe_key(&ev.dedupe_key)?;
    let approval = ev.approval.as_ref();
    Some(AdoptedBox {
        number,
        hash,
        opened_ms: approval.and_then(|a| a["opened_at"].as_u64()).unwrap_or(0),
        blocks_at_ms: approval.and_then(|a| a["auto_block_at"].as_u64()),
        key_hash: None,
        recorded: approval.and_then(RecordedBox::of),
    })
}

/// Stable question identity for a transcript-only `WaitingQuestion` combining
/// turn start time and pending tool call identity (or last message) so a
/// second transcript question B cannot validate an earlier saved event A
/// (Astra R2 #8).
pub(super) fn transcript_question_key(info: Option<&Value>, turn_ms: Option<u64>) -> String {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let pending = Service::pending_tools(info);
    // The pending question itself where one call asks it (its own id
    // with what it asks: a code review's 12, 2026-11-28): the same
    // question asked twice in one turn is two, and a sibling call that
    // completes beside it leaves it the one question it was.
    let asking = pending.iter().find(|t| t["tool"].as_str().is_some_and(olo_rex_link::agents::state::is_question_tool));
    if let Some(q) = asking {
        "q".hash(&mut h);
        q["id"].to_string().hash(&mut h);
        q["tool"].to_string().hash(&mut h);
        q["arguments"].to_string().hash(&mut h);
    } else if !pending.is_empty() {
        for p in &pending {
            p.to_string().hash(&mut h);
        }
    } else if let Some(pt) = info.and_then(|v| v["pending_tool"].as_str()) {
        pt.hash(&mut h);
    } else if let Some(msg) = info.and_then(|v| v["last_message"].as_str()) {
        msg.hash(&mut h);
    }
    format!("tx:q:{}:{:016x}", turn_ms.unwrap_or(0), h.finish())
}

/// Extracts the owning child ID from a child-scoped watcher key
/// (`child:<id>` or `child:<id>:<label>`).
pub(super) fn watcher_owner_child(w: &str) -> Option<&str> {
    w.strip_prefix("child:").map(|rest| rest.split(':').next().unwrap_or(rest))
}

/// True when `w` is subject to [`MAX_DETACHED_WATCHER_SEEN`] eviction: all
/// non-child detached keys (`watcher:*`, `win:*`, `parent:*`) AND labelled
/// child keys (`child:<id>:<label>`), so a live child cannot grow unbounded
/// state by inventing fresh `--watcher` labels (Astra R3 #18, Neon R3 #6).
pub(super) fn is_capped_watcher_key(w: &str) -> bool {
    w.strip_prefix("child:").is_none_or(|rest| rest.contains(':'))
}

/// Cap on detached and labelled `watcher_seen` entries so supervisors or live
/// children generating fresh `--watcher ID` labels cannot grow state without
/// bound across a long-lived child (Astra R2 #20, R3 #18; Neon R3 #6).
pub(super) const MAX_DETACHED_WATCHER_SEEN: usize = 512;

/// Records `(wk, agent_id) -> seq` in `st.watcher_seen` if `seq` strictly
/// advances the stored watermark, returning `Some(previous_value)` when
/// inserted (so callers can roll back on cancellation/save error). Enforces
/// [`MAX_DETACHED_WATCHER_SEEN`] on detached and labelled watcher keys.
pub(super) fn record_watcher_seen_locked(st: &mut State, wk: String, agent_id: String, seq: u64) -> Option<Option<u64>> {
    let pair = (wk, agent_id);
    let prev = st.watcher_seen.get(&pair).copied();
    if seq <= prev.unwrap_or(0) {
        return None;
    }
    let is_capped = is_capped_watcher_key(&pair.0);
    st.watcher_seen.insert(pair.clone(), seq);
    if is_capped {
        let capped_count = st.watcher_seen.keys().filter(|(w, _)| is_capped_watcher_key(w)).count();
        if capped_count > MAX_DETACHED_WATCHER_SEEN {
            let evict = st.watcher_seen.iter().filter(|(k, _)| is_capped_watcher_key(&k.0) && *k != &pair).min_by_key(|(_, v)| **v).map(|(k, _)| k.clone());
            if let Some(old) = evict {
                st.watcher_seen.remove(&old);
            }
        }
    }
    Some(prev)
}

/// Which watermark a delivery moved ([`PendingReceipt`]): a watcher's
/// (`watcher_seen`), a minder's of an agent's roster and rules updates
/// (`minding_seen`), or a minder's of its states (`seen`). Round 2: the
/// minder's two were moved with no receipt, and a lost reply hid a worker's
/// approval or its revised rules from its minder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moved {
    Watcher,
    Minding,
    Seen,
}

/// A delivery told and not yet known to have arrived
/// (`State::pending_receipts`): the watermark it moved, and what it was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingReceipt {
    pub moved: Moved,
    pub wk: String,
    pub agent_id: String,
    pub inserted_seq: u64,
    pub prev: Option<u64>,
    /// The rules revision this delivery tells (`pending_rules_rev`, the
    /// minder's gate on the agent): let go of once its receipt comes, where
    /// it is that revision still, and never before.
    pub clears_rev: Option<u64>,
    /// The leave a minder is given by this delivery of its agent's prompt
    /// (`State::told`): given once its receipt comes, where the box, the
    /// minding and the rules are those it was told with still, and never
    /// before. Astra, round 3: given as it was told, a lost reply left the
    /// minder leave to answer a box it never saw.
    pub grant: Option<ToldGrant>,
}

/// The watermarks `moved` names.
fn watermarks(st: &mut State, moved: Moved) -> &mut HashMap<(String, String), u64> {
    match moved {
        Moved::Watcher => &mut st.watcher_seen,
        Moved::Minding => &mut st.minding_seen,
        Moved::Seen => &mut st.seen,
    }
}

/// Whether a delivery that moved `moved` of `(wk, agent_id)` waits for its
/// receipt: one at a time for each, the next told once that one's receipt
/// is in or lost (round 2: two in flight for one pair wrote one's watermark
/// for both, and a loss after the other's rolled back a confirmed one).
pub(super) fn receipt_pending_locked(st: &State, moved: Moved, wk: &str, agent_id: &str) -> bool {
    st.pending_receipts.values().any(|r| r.moved == moved && r.wk == wk && r.agent_id == agent_id)
}

/// How long a delivery is kept for its asker's receipt once its answer
/// is written (`wire::CAP_RECEIPT`); `OLO_REX_AGENTS_RECEIPT_MS` for tests.
pub(super) fn receipt_within() -> Duration {
    std::env::var("OLO_REX_AGENTS_RECEIPT_MS").ok().and_then(|v| v.parse().ok()).map_or(Duration::from_secs(5), Duration::from_millis)
}

/// Keeps the delivery that moved `(wk, agent_id)` to `inserted_seq` (from
/// `prev`) for its asker's receipt: its token. Under the same lock as
/// [`record_watcher_seen_locked`] moved it, so no save between the two
/// writes the watermark as if it had arrived (Neon, round 1).
pub(super) fn hold_for_receipt_locked(st: &mut State, moved: Moved, wk: &str, agent_id: &str, inserted_seq: u64, prev: Option<u64>, clears_rev: Option<u64>) -> u64 {
    st.receipt_seq += 1;
    let token = st.receipt_seq;
    st.pending_receipts.insert(token, PendingReceipt { moved, wk: wk.to_owned(), agent_id: agent_id.to_owned(), inserted_seq, prev, clears_rev, grant: None });
    token
}

/// A child ID can be reused after pruning. A pane can run another
/// program later. Older desktops recorded the start in seconds.
pub(super) fn same_start(a: &NativeSubagent, b: &NativeSubagent) -> bool {
    a.id == b.id
        && a.session_id == b.session_id
        && a.window_id == b.window_id
        && a.block_id == b.block_id
        && a.cli == b.cli
        && a.created_rev == b.created_rev
        && to_unix_ms(a.started_at) == to_unix_ms(b.started_at)
}

// The saved PID can change as the service learns more. If one record
// has ended and the other is live under a different PID, the same
// second on a legacy clock cannot establish that this is a retry.
fn same_import(a: &NativeSubagent, b: &NativeSubagent) -> bool {
    same_start(a, b) && !(a.exited_at.is_some() != b.exited_at.is_some() && matches!((a.last_pid, b.last_pid), (Some(x), Some(y)) if x != y))
}

impl State {
    pub(super) fn has_start(&self, entry: &NativeSubagent) -> bool {
        self.reg.entries.iter().rev().find(|e| e.id == entry.id).is_some_and(|e| same_start(e, entry))
    }

    pub(super) fn stop_watching(&mut self, id: &str) {
        if let Some(live) = self.live.remove(id) {
            for task in live.tasks {
                task.abort();
            }
        }
    }
}

impl Service {
    /// The asker read the delivery `token` whole: its watermark stands
    /// (written by the caller, `write_now`, before the accounting that
    /// holds a handover is let go). Whether it was still kept.
    pub(super) fn receipt_arrived(&self, token: u64) -> bool {
        {
            let mut st = self.lock();
            let Some(r) = st.pending_receipts.remove(&token) else { return false };
            // (A rules revision read: the minder's gate on the agent opens now,
            // where it is that revision still.)
            if let Some(rev) = r.clears_rev {
                let pair = (r.wk.clone(), r.agent_id.clone());
                if st.pending_rules_rev.get(&pair).is_some_and(|(g, _)| *g <= rev) {
                    st.pending_rules_rev.remove(&pair);
                }
            }
            // (Its prompt read by its minder: the leave it was told with, where
            // the box, the minding and the rules are those still.)
            if let Some(grant) = r.grant
                && Self::grant_stands_locked(&st, &r.wk, &r.agent_id, &grant)
            {
                st.told.insert((r.wk, r.agent_id), grant);
            }
        }
        // (Its pair free again: the next delivery for it may be told.)
        self.changed.notify_waiters();
        true
    }

    /// Whether the leave `grant`, told to minder `minder` of agent
    /// `agent_id`, may be given now: the minder still minds it, under the
    /// rules it was told with (none on their way), and what it asks is that
    /// box still unanswered, or that question still standing.
    pub(super) fn grant_stands_locked(st: &State, minder: &str, agent_id: &str, grant: &ToldGrant) -> bool {
        let Some(me) = st.reg.entries.iter().rev().find(|e| e.id == minder && e.exited_at.is_none()) else { return false };
        if !Self::minder_owns(st, me, agent_id) {
            return false;
        }
        let pair = (minder.to_owned(), agent_id.to_owned());
        if st.rules_gen.get(agent_id).copied().unwrap_or(0) != grant.rules_gen || st.pending_rules_rev.contains_key(&pair) {
            return false;
        }
        let Some(live) = st.live.get(agent_id) else { return false };
        if grant.is_approval {
            live.box_now.is_some_and(|b| !b.answered && b.key() == grant.token)
        } else {
            live.latest_event.as_ref().is_some_and(|e| e.state == SubagentLiveState::WaitingQuestion && (e.dedupe_key == grant.token || (e.dedupe_key.is_empty() && grant.token == "tx:waiting")))
        }
    }

    /// The delivery `token` never reached its asker: its watermark goes
    /// back to what it was (where nothing has moved it since), and every
    /// watch is woken to tell it again.
    pub(super) fn receipt_lost(&self, token: u64) {
        let reverted = {
            let mut st = self.lock();
            let Some(r) = st.pending_receipts.remove(&token) else { return };
            let pair = (r.wk, r.agent_id);
            let marks = watermarks(&mut st, r.moved);
            if marks.get(&pair).copied() == Some(r.inserted_seq) {
                match r.prev {
                    Some(old) => marks.insert(pair, old),
                    None => marks.remove(&pair),
                };
                true
            } else {
                false
            }
        };
        if reverted {
            self.saved();
        }
        // (Its pair free again either way: told again, or the next told.)
        self.changed.notify_waiters();
    }
}

/// How long another model or effort stands on a child's screen before its
/// lead is told of it.
#[cfg(not(test))]
const MODEL_STANDS_MS: u64 = 30_000;
#[cfg(test)]
const MODEL_STANDS_MS: u64 = 100;

/// What a Codex child was started with and what its screen says it runs
/// now, where they differ: (started, now), each a model and an effort.
/// An unversioned alias can match a whole suffix (`sol` and `gpt-6.2-sol`).
/// Compare effort only when both sides name it.
pub(super) fn model_differs(entry: &NativeSubagent, screen: &str) -> Option<((String, String), (String, String))> {
    if entry.cli != olo_rex_link::agents::AgentCli::Codex {
        return None;
    }
    let (model, effort) = olo_agent_screen::codex_model_now(screen)?;
    let same = |a: &str, b: &str| {
        let (short, full) = if a.len() < b.len() { (a, b) } else { (b, a) };
        short.is_empty() || short.eq_ignore_ascii_case(full) || (!short.bytes().any(|b| b.is_ascii_digit()) && full.match_indices('-').any(|(at, _)| full[at + 1..].eq_ignore_ascii_case(short)))
    };
    // ("default" on its foot is no effort named: Codex draws it as it
    // starts, before the one it was given shows. Read as a change, every
    // new child was told as one: ShiftUp's lead, 2026-12-01.)
    // Effort names must match in full. Codex offers both high and xhigh.
    let named = |e: &str| !e.is_empty() && !e.eq_ignore_ascii_case("none") && !e.eq_ignore_ascii_case("default");
    let changed_effort = named(&entry.effort) && named(&effort) && !entry.effort.eq_ignore_ascii_case(&effort);
    (!same(&entry.model, &model) || changed_effort).then(|| ((entry.model.clone(), entry.effort.clone()), (model, effort)))
}

/// The most rows a tail holds, where a box stands on the screen.
const BOX_TAIL: usize = 40;
/// The rows over a box's first answer that go with it: its question, what
/// it asks about (a command, a reason) and a little of what led to it.
const BOX_ABOVE: usize = 14;

/// The last rows of `screen` that aren't blank, for whoever is told of it:
/// `lines` of them, and where a chooser stands at the bottom, as many as
/// hold all of it with what it asks above it (`BOX_TAIL` at most). A
/// status's 8 and an event's 10 cut the command off a box, and its
/// question off a longer one, so a lead told of a box it had to answer by
/// hand couldn't see what it was answering (ShiftUp's lead, BUG-45).
pub fn tail_of(screen: &str, lines: usize) -> Vec<String> {
    let rows: Vec<&str> = screen.lines().filter(|l| !l.trim().is_empty()).collect();
    let take = box_rows(&rows).map_or(lines, |n| n.max(lines)).min(rows.len());
    rows[rows.len() - take..].iter().map(|l| (*l).to_owned()).collect()
}

/// How many of `rows`' last hold the chooser standing at the bottom and
/// what it asks: from `BOX_ABOVE` rows over its first answer ("1. …")
/// down. A chooser is an answer with the mark on it (`❯ 2. No`) among the
/// last dozen rows: a numbered list in an agent's reply has none.
fn box_rows(rows: &[&str]) -> Option<usize> {
    const MARKS: [char; 2] = ['❯', '›'];
    let number = |row: &str| -> Option<u32> {
        let (n, rest) = row.trim().trim_start_matches(MARKS).trim_start().split_once(". ")?;
        (!rest.trim().is_empty() && n.len() <= 2).then(|| n.parse().ok()).flatten()
    };
    let bottom = &rows[rows.len().saturating_sub(BOX_TAIL)..];
    let marked = bottom.iter().rposition(|row| row.trim().starts_with(MARKS) && number(row).is_some())?;
    if bottom.len() - marked > 12 {
        return None;
    }
    let first = bottom[..=marked].iter().rposition(|row| number(row) == Some(1))?;
    Some((bottom.len() - first + BOX_ABOVE).min(BOX_TAIL))
}

/// How many escalations a follower may fall behind by before it is caught
/// up from the event log (`OLO_REX_AGENTS_TEST_TOLD_CAP` for tests).
fn told_cap() -> usize {
    std::env::var("OLO_REX_AGENTS_TEST_TOLD_CAP").ok().filter(|_| Service::test_env_allowed()).and_then(|v| v.parse().ok()).filter(|n| *n > 0).unwrap_or(64)
}

/// `retire --expect-pid PID` (or `--expect-pid=PID`): the service the
/// asker saw, and no other (two upgrades that both saw the old service, the
/// first done: the second's retire reached the new one and handed it over
/// again: Astra's third review, its 18). The refusal, where there is one: a
/// word without a number (2), or another service by now (75, nothing done).
pub(super) fn expect_pid_refusal(args: &[String]) -> Option<Response> {
    let mut said: Option<Option<&str>> = None;
    let mut times = 0;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--expect-pid" {
            said = Some(it.next().map(String::as_str));
            times += 1;
        } else if let Some(value) = arg.strip_prefix("--expect-pid=") {
            said = Some(Some(value));
            times += 1;
        }
    }
    // (Said once, whole: a second word, the pid meant after one that isn't,
    // was the last one alone read. Astra, round 2.)
    if times > 1 {
        return Some(Response::err("retire", "--expect-pid is given once, the pid of the service meant: nothing was done", 2));
    }
    let said = said?;
    match said.and_then(|p| p.parse::<u32>().ok()) {
        None => Some(Response::err("retire", "--expect-pid needs the pid of the service meant", 2)),
        Some(pid) if pid != std::process::id() => {
            Some(Response::err("retire", format!("this host's agents service is pid {}, not the one asked to retire: it was handed over since; nothing was done", std::process::id()), 75))
        }
        Some(_) => None,
    }
}

/// The publisher uses vYYYY.MM.DD and appends .2, .3 and so on for
/// further releases on the same day. A malformed tag proves no order.
fn release_order(tag: &str) -> Option<(u32, u32, u32, u32)> {
    fn number(s: &str, width: usize) -> Option<u32> {
        if s.len() != width || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        s.parse().ok()
    }
    let mut parts = tag.strip_prefix('v')?.split('.');
    let year = number(parts.next()?, 4)?;
    let month = number(parts.next()?, 2)?;
    let day = number(parts.next()?, 2)?;
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year.is_multiple_of(400) || (year.is_multiple_of(4) && !year.is_multiple_of(100)) => 29,
        2 => 28,
        _ => return None,
    };
    let update = match parts.next() {
        None => 1,
        Some(n) if !n.starts_with('0') => number(n, n.len()).filter(|&n| n >= 2)?,
        _ => return None,
    };
    (year > 0 && (1..=days).contains(&day) && parts.next().is_none()).then_some((year, month, day, update))
}

/// Pin the actual requesting helper before it can read the handover
/// reply and exit. A release uses the helper's tag because Rex can
/// extract an old helper again and give its file a new write time.
fn later_helper(proc_root: &std::path::Path, pid: i32, release: Option<&str>, req: &Request) -> Option<(PathBuf, std::fs::File)> {
    let release = release.filter(|s| !s.is_empty());
    if req.proto <= PROTO
        && let Some(current) = release
        && (req.proto < PROTO || release_order(req.release_tag.as_deref()?)? <= release_order(current)?)
    {
        return None;
    }
    let peer = proc_root.join(format!("{pid}/exe"));
    let theirs_at = std::fs::read_link(&peer).ok()?;
    let pinned = successor_pinned(&theirs_at, &peer).ok()?;
    if req.proto > PROTO {
        return Some((theirs_at, pinned));
    }
    // Only a different helper installed alongside this one can take
    // over. A helper from a checkout or another installation cannot.
    let own = proc_root.join("self/exe");
    if std::fs::read_link(&own).ok()?.parent() != theirs_at.parent() {
        return None;
    }
    use std::os::unix::fs::MetadataExt as _;
    let mine = std::fs::metadata(own).ok()?;
    let theirs = pinned.metadata().ok()?;
    if (mine.dev(), mine.ino()) == (theirs.dev(), theirs.ino()) {
        return None;
    }
    // Development builds have no release order. Keep their existing
    // handover rule, including the first upgrade to a tagged release.
    if release.is_none() && (theirs.mtime(), theirs.mtime_nsec()) <= (mine.mtime(), mine.mtime_nsec()) {
        return None;
    }
    Some((theirs_at, pinned))
}

impl Service {
    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn worker_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.worker_locks.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(id.to_owned()).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))).clone()
    }

    fn leave_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.leave_locks.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(id.to_owned()).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))).clone()
    }

    fn notify_retire_waiters(&self, outcome: Result<(), String>) {
        // (A retirement undone: the hold's word for this build stays.)
        if outcome.is_err() {
            self.clear_serving_build.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        let waiters: Vec<_> = self.retire_waiters.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
        for tx in waiters {
            let _ = tx.send(outcome.clone());
        }
    }

    /// The lock one writer of answers into a child holds (`approve`, the
    /// trust answer at its start). The child's own, gone with its record.
    pub fn answer_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.lock().live.get(id).map(|l| l.answer_lock.clone()).unwrap_or_else(|| Arc::new(tokio::sync::Mutex::new(())))
    }

    /// Keep an explicit key off a pane while an automatic answer is
    /// going out. Queuing it could send it to a different question.
    pub(super) fn pending_key(&self, id: &str) -> Result<Option<PendingKey>, String> {
        let st = self.lock();
        let Some(live) = st.live.get(id) else { return Ok(None) };
        let Some(question) = live.box_now else { return Ok(None) };
        let held = live.input.clone().try_read_owned().map_err(|_| "an automatic approval is being sent. Check the pane before sending again".to_owned())?;
        Ok(Some(PendingKey { first_number: question.first_number, _held: held }))
    }

    pub(super) fn accepted_key(&self, id: &str, input: Option<PendingKey>) {
        if let Some(input) = input
            && let Some(live) = self.lock().live.get_mut(id)
            && let Some(current) = live.box_now.filter(|b| b.first_number == input.first_number)
        {
            live.list_skip = Some(ListSkip::from_box(current));
        }
    }

    /// Hold this only for one automatic arrow or Return. Read the
    /// screen before taking it and recheck the list under the guard.
    pub(super) async fn list_key(&self, id: &str, by_list: bool) -> Result<Option<tokio::sync::OwnedRwLockWriteGuard<()>>, String> {
        if !by_list {
            return Ok(None);
        }
        let input = self.lock().live.get(id).ok_or("the pane is gone")?.input.clone();
        tokio::time::timeout(Duration::from_secs(2), input.write_owned()).await.map(Some).map_err(|_| "the pane has input waiting for confirmation".into())
    }

    pub fn bump_empty_gen_locked(st: &mut State, minder_id: &str) -> u64 {
        if let Some(timer) = st.live.get_mut(minder_id).and_then(|live| live.empty_timer.take()) {
            timer.abort();
        }
        let g = st.empty_gen.entry(minder_id.to_owned()).or_insert(0);
        *g = g.wrapping_add(1);
        *g
    }

    /// The account's hold on this host's own pieces:
    /// `~/.local/state/olo/host-upgrade.hold`, beside the folder the
    /// services' own are in. `tools/dev/host-upgrade` keeps to it, and
    /// so does the service: the lead of the agents at work here asked
    /// to be told before the service is replaced, and a desktop that
    /// upgraded and connected replaced it unasked twenty minutes before
    /// the time it had been given (2026-11-26, 20:25 UTC: its helper,
    /// put beside this one, was "a later build" and was handed the
    /// service).
    fn hold_file(&self) -> PathBuf {
        self.paths.dir.parent().and_then(|p| p.parent()).unwrap_or(&self.paths.dir).join("host-upgrade.hold")
    }

    /// The hold's own words, while it is there: this service is then
    /// handed to no later build and retired by no one who doesn't say
    /// they know of it. (And one that has ended by itself is started
    /// again as this build, whichever build asks next: the asker starts
    /// the build `wire::SERVING_BUILD` names while the hold is there.)
    fn held(&self) -> Option<String> {
        let words = std::fs::read_to_string(self.hold_file()).ok()?;
        Some(words.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(240).collect())
    }

    // ---- The server's sessions ----

    /// Reads a session's windows and blocks from the server, validated
    /// whole, and publishes nothing: what a presence check stands on is
    /// the reply it read, never what the cache holds a moment later.
    pub(super) async fn read_inventory(&self, session: &str) -> Result<Sess, RexErr> {
        let view = self.rex.call("session.view", json!({ "session_id": session })).await?;
        let inventory = olo_rex_link::agents::inventory::session(&view, session).map_err(incomplete_reply)?;
        Ok(Sess {
            windows: inventory.windows,
            blocks: inventory.blocks,
            active: inventory.active,
            fresh: true,
            reads: SessionReads { revision: inventory.revision, ..Default::default() },
            ..Default::default()
        })
    }

    /// Reads a session again and keeps it (the reading moved in, not
    /// copied: Astra, BUG-1 6).
    pub async fn refresh(&self, session: &str) -> Result<(), RexErr> {
        self.refresh_saying(session, |_| ()).await
    }

    /// A session change invalidates every read begun before it. Within
    /// one generation the newest revision wins. On older servers without
    /// revisions, keep the reply to the most recent successful request.
    async fn refresh_saying<T>(&self, session: &str, says: impl FnOnce(&Sess) -> T) -> Result<T, RexErr> {
        for _ in 0..3 {
            let (generation, order) = {
                let mut st = self.lock();
                let sess = st.sessions.entry(session.to_owned()).or_default();
                sess.reads.issued += 1;
                (sess.reads.generation.get_or_insert_with(Default::default).clone(), sess.reads.issued)
            };
            let fetched = self.read_inventory(session).await;
            let mut st = self.lock();
            let Some(sess) = st.sessions.get_mut(session) else {
                return Err(RexErr::Protocol("the session closed while Rex was reading its windows".into()));
            };
            if sess.reads.generation.as_ref().is_none_or(|current| !Arc::ptr_eq(&generation, current)) {
                if sess.fresh {
                    return Ok(says(sess));
                }
                continue;
            }
            let inventory = match fetched {
                Ok(inventory) => inventory,
                Err(e) => {
                    if !sess.attached && sess.reads.accepted == 0 && sess.reads.issued == order && sess.windows.is_empty() {
                        st.sessions.remove(session);
                    }
                    return Err(e);
                }
            };
            if (inventory.reads.revision, order) < (sess.reads.revision, sess.reads.accepted) {
                if sess.fresh {
                    return Ok(says(sess));
                }
                continue;
            }
            sess.reads.revision = inventory.reads.revision;
            sess.reads.accepted = order;
            *sess = Sess { attached: sess.attached, reads: std::mem::take(&mut sess.reads), starts: std::mem::take(&mut sess.starts), ..inventory };
            let answer = says(sess);
            // A tab can have closed without an event. Only an accepted
            // view can remove it and move its children.
            let gone = if !st.frozen && st.reg.tabs.iter().any(|t| t.session_id == session) {
                let windows = st.sessions.get(session).map(|s| s.windows.clone()).unwrap_or_default();
                st.reg.close_tabs_gone(HOST, session, &windows, now_unix_ms() as i64)
            } else {
                Default::default()
            };
            drop(st);
            self.tabs_closed(gone);
            return Ok(answer);
        }
        Err(RexErr::Protocol("the session changed while Rex was reading its windows".into()))
    }

    /// The session as the server has it now (read again only where
    /// something was said to change).
    pub async fn seen(&self, session: &str) -> Result<(), RexErr> {
        if self.lock().sessions.get(session).is_some_and(|s| s.fresh) {
            return Ok(());
        }
        self.refresh(session).await
    }

    /// Lists live session IDs from Rex; requires the `sessions` array to be
    /// present so an incomplete reply never looks like zero live sessions (Astra #5).
    pub async fn session_ids(&self) -> Result<Vec<String>, RexErr> {
        let list = self.rex.call("session.list", Value::Null).await?;
        olo_rex_link::agents::inventory::sessions(&list).map_err(incomplete_reply)
    }

    /// The session a block is in, looked for in every session.
    pub async fn session_of_block(&self, block: &str) -> Option<String> {
        let found = |st: &State| st.sessions.iter().find(|(_, s)| s.fresh && s.blocks.contains_key(block)).map(|(id, _)| id.clone());
        if let Some(id) = found(&self.lock()) {
            return Some(id);
        }
        for id in self.session_ids().await.ok()? {
            let _ = self.seen(&id).await;
        }
        found(&self.lock())
    }

    /// Follows a session (its blocks' events, and leave to open their
    /// streams), once.
    pub(super) async fn attach(&self, session: &str) -> Result<(), RexErr> {
        if self.lock().sessions.entry(session.to_owned()).or_default().attached {
            return Ok(());
        }
        let attached = self.rex.call("session.attach", json!({ "session_id": session })).await?;
        let mut st = self.lock();
        let Some(sess) = st.sessions.get_mut(session) else { return Err(RexErr::Protocol("the session closed while Rex was attaching".into())) };
        sess.attached = true;
        sess.starts.attached_owner = self.rex.creation_owner.as_deref().is_some_and(|id| attached["client_id"] == id);
        Ok(())
    }

    /// Only one request on this connection can account for the
    /// creation events. Concurrent starts proceed normally but each
    /// needs its own reply. Recovery only reads the session.
    pub(super) async fn create_window(&self, session: &str, payload: Value) -> Result<Value, RexErr> {
        let Some(owner) = self.rex.creation_owner.as_deref() else { return self.rex.new_window(payload).await };
        let batch = {
            let mut st = self.lock();
            let Some(sess) = st.sessions.get_mut(session) else { return Err(RexErr::Protocol("the session closed before the tab opened".into())) };
            sess.starts.unconfirmed += 1;
            sess.starts.creation = if sess.starts.unconfirmed == 1 && sess.fresh && sess.starts.attached_owner {
                sess.reads.revision.and_then(|n| n.checked_add(1)).map(|revision| WindowCreation { revision, block: None, window: None, changed: false })
            } else {
                None
            };
            sess.starts.batch.get_or_insert_with(Default::default).clone()
        };
        let mut result = self.rex.new_window(payload).await;
        let mut recovered = None;
        if matches!(result, Err(RexErr::Timeout)) {
            let witness = self.lock().sessions.get(session).and_then(|s| s.starts.creation.clone());
            if let Some(witness) = witness
                && witness.changed
                && let Ok(view) = self.rex.call_within("session.view", json!({ "session_id": session }), Duration::from_secs(1)).await
            {
                recovered = witness.confirmed(session, owner, &view);
            }
        }
        let mut st = self.lock();
        let active = !st.retiring && !st.ending && !st.frozen;
        if let Some(sess) = st.sessions.get_mut(session)
            && sess.starts.batch.as_ref().is_some_and(|current| Arc::ptr_eq(current, &batch))
        {
            // The read can overlap another start, a move or a loss of
            // ownership. Each invalidates the original observation.
            if active
                && sess.attached
                && sess.starts.attached_owner
                && let Some(proof) = &sess.starts.creation
                && sess.reads.revision.is_some_and(|n| n <= proof.revision)
                && let Some(created) = recovered
            {
                result = Ok(created);
            }
            sess.starts.creation = None;
            if result.is_ok() {
                sess.invalidate();
            }
            let confirmed = match &result {
                Ok(created) => {
                    created["window_id"].as_str().is_some_and(|w| !w.trim().is_empty())
                        && created["block_ids"].as_array().is_some_and(|blocks| blocks.len() == 1 && blocks[0].as_str().is_some_and(|b| !b.trim().is_empty()))
                        && created["revision"].as_u64().is_some()
                }
                Err(e) => e.rules_out_creation(),
            };
            if confirmed {
                sess.starts.unconfirmed -= 1;
                if sess.starts.unconfirmed == 0 {
                    sess.starts.batch = None;
                }
            }
        }
        result
    }

    // ---- A child's screen ----

    /// How a child stands. `fresh`: asked of the server now, whatever
    /// was read before; otherwise the last reading where nothing was
    /// written since.
    pub async fn look(&self, entry: &NativeSubagent, fresh: bool) -> Looked {
        self.look_until(entry, fresh, None).await
    }

    /// [`Self::look`] optionally bounded by a monotonic wall-clock deadline
    /// (used by startup `--trust` so reads never outrun the 15 s budget).
    /// Fresh live `look_until` that retries briefly (up to 3×) ONLY when a
    /// concurrent reader superseded our sequence (`!res.rpc_failed && !res.ordered`),
    /// so a quiescent screen never spuriously fails `is_fresh_ordered()` due to
    /// a racing background `watch_child` read.
    pub(super) async fn look_ordered(&self, entry: &NativeSubagent, deadline: Option<tokio::time::Instant>) -> Looked {
        let mut last = self.look_until(entry, true, deadline).await;
        for _ in 0..3 {
            if last.is_fresh_ordered() || last.rpc_failed || last.cls.state == SubagentLiveState::Exited {
                break;
            }
            if deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                break;
            }
            last = self.look_until(entry, true, deadline).await;
        }
        last
    }

    // The earlier offer alone is insufficient. A command tab can have
    // returned to its shell, so require the keys to still be visible.
    pub(super) fn redrawing_feedback(&self, id: &str, screen: &str) -> Option<String> {
        if !screen.contains('0') || !self.lock().reg.feedback_drafts.contains(id) {
            return None;
        }
        olo_agent_screen::trailing_feedback_keys(screen)
    }

    pub async fn look_until(&self, entry: &NativeSubagent, fresh: bool, deadline: Option<tokio::time::Instant>) -> Looked {
        let (reading, out_seq, activity, status_msg, rows, expected, start_expired, awaiting_agent) = {
            let st = self.lock();
            let alive = entry.exited_at.is_none() && st.reg.by_window(HOST, &entry.session_id, &entry.window_id).is_some();
            let Some(live) = st.live.get(&entry.id).filter(|_| alive) else {
                // (Its program ended and its tab stays, or the tab is gone.)
                let code = st.live.get(&entry.id).and_then(|l| l.exit_code).or(entry.exit_code);
                let cls = match code {
                    Some(code) => exited(format!("exited (code {code})")),
                    None => exited("tab closed".into()),
                };
                let (out, chg) = st.live.get(&entry.id).map(|l| (l.last_output_at, l.last_state_change_at)).unwrap_or((0, 0));
                return Looked {
                    cls,
                    screen: String::new(),
                    feedback_draft: None,
                    last_output_at: out,
                    last_state_change_at: chg,
                    pid: entry.last_pid,
                    survey: false,
                    survey_pending: false,
                    boxed: None,
                    expected: None,
                    reports: false,
                    expects: None,
                    live: false,
                    ordered: false,
                    rpc_failed: false,
                    seq: 0,
                    pre_read_out_seq: 0,
                };
            };
            if let Some(code) = live.exit_code {
                return Looked {
                    cls: exited(format!("exited (code {code})")),
                    screen: String::new(),
                    feedback_draft: None,
                    last_output_at: live.last_output_at,
                    last_state_change_at: live.last_state_change_at,
                    pid: live.pid.or(entry.last_pid),
                    survey: false,
                    survey_pending: false,
                    boxed: None,
                    expected: None,
                    reports: false,
                    expects: None,
                    live: false,
                    ordered: false,
                    rpc_failed: false,
                    seq: 0,
                    pre_read_out_seq: live.out_seq,
                };
            }
            let (activity, status_msg) = live.activity();
            let start_expired = entry.cli == olo_rex_link::agents::AgentCli::Agy && live.expects.is_some_and(|x| now_unix_ms() >= x.until_ms);
            if !fresh
                && let Some(read) = live.read.as_ref().filter(|r| {
                    r.out_seq == live.out_seq
                        && r.activity == activity
                        && (activity != Activity::Error || r.status_msg == status_msg)
                        && !(r.cls.summary.as_deref() == Some(state::STARTING) && (start_expired || live.blank_start_deadline(r.expected, r.out_seq).is_some_and(|until| now_unix_ms() >= until)))
                })
            {
                let survey_pending = match live.survey {
                    SurveyState::Claimed { .. } => true,
                    SurveyState::Submitted { since, .. } => since.elapsed() < Self::SURVEY_GOES,
                    SurveyState::Idle | SurveyState::Stays => false,
                };
                let survey = read.survey || live.survey != SurveyState::Idle;
                return Looked {
                    cls: read.cls.clone(),
                    screen: read.screen.clone(),
                    feedback_draft: read.feedback_draft.clone(),
                    last_output_at: live.last_output_at,
                    last_state_change_at: live.last_state_change_at,
                    pid: live.pid.or(entry.last_pid),
                    survey,
                    survey_pending,
                    boxed: peek_box(live, read.cls.approval.as_ref()),
                    expected: read.expected,
                    reports: live.reported,
                    expects: live.expects,
                    live: false,
                    ordered: false,
                    rpc_failed: false,
                    seq: read.seq,
                    pre_read_out_seq: read.out_seq,
                };
            }
            let awaiting_agent = !live.saw_agent && live.given == 0;
            (live.read.clone(), live.out_seq, activity, status_msg, live.rows, live.expects.map(|x| x.seq), start_expired, awaiting_agent)
        };
        let mut survey = false;
        let mut live_read = false;
        let mut rpc_failed = false;
        let mut my_seq = 0u64;
        let (mut cls, screen, draft) = match self.screen_under_survey(entry, usize::from(rows), deadline, &mut survey).await {
            Ok((screen, seq)) => {
                live_read = true;
                my_seq = seq;
                // While the field redraws, the offer's keys are still in
                // front. Keep the complete screen for read and status.
                let redraw = self.redrawing_feedback(&entry.id, &screen);
                let mut cls = state::classify_live_screen(entry.cli, activity, redraw.as_deref().unwrap_or(&screen), awaiting_agent);
                if start_expired && cls.summary.as_deref() == Some(state::STARTING) && olo_agent_screen::is_agy_signing_in(&screen) {
                    cls.state = SubagentLiveState::WaitingQuestion;
                    cls.summary = Some("Antigravity is still signing in. Check its tab.".into());
                }
                if cls.state == SubagentLiveState::Error
                    && cls.api_error.is_none()
                    && let Some(why) = status_msg.as_ref().filter(|s| !s.trim().is_empty())
                {
                    cls.api_error = Some(why.clone());
                    cls.summary = Some(why.clone());
                } else if cls.summary.is_none() {
                    cls.summary = status_msg.clone();
                }
                // (`send` refuses every key there.)
                if cls.folder_trust.as_ref().is_some_and(persons_trust) {
                    cls.summary = cls.summary.map(|asks| format!("{asks} A person answers that in its tab."));
                }
                let draft = redraw.or_else(|| entry.cli.feedback_draft(&screen));
                (cls, screen, draft)
            }
            // (Its tab is gone: the event that says so is on its way.)
            Err(e) if e.gone() => (exited("tab closed".into()), String::new(), None),
            // (The server didn't say: as it last stood, or starting.)
            Err(_) => {
                rpc_failed = true;
                reading.map(|r| (r.cls, r.screen, r.feedback_draft)).unwrap_or_else(|| (starting(), String::new(), None))
            }
        };
        let mut st = self.lock();
        let (mut out, mut chg, mut pid, mut reports, mut expects) = (0, 0, entry.last_pid, false, None);
        let mut boxed = None;
        let mut ordered = false;
        let mut survey_pending = false;
        let mut notify_state = None;
        let mut box_record: Option<olo_rex_link::agents::BoxSeq> = None;
        let service_gen = st.reg.service_gen;
        if let Some(live) = st.live.get_mut(&entry.id) {
            // (Taken in the order the screen RPCs were begun: one begun before
            // the last accepted reading says nothing of what stands now.)
            ordered = live_read && my_seq > live.accepted_seq;
            if ordered {
                live.accepted_seq = my_seq;
                live.saw_agent |= cls.in_turn || matches!(cls.state, SubagentLiveState::Idle | SubagentLiveState::Done | SubagentLiveState::Error);
                // A failed read also looks like an empty tab. Only a fresh
                // screen for the same startup prompt can ask for help.
                if cls.state == SubagentLiveState::Working
                    && cls.summary.as_deref() == Some(state::STARTING)
                    && screen.trim().is_empty()
                    && live.blank_start_deadline(expected, out_seq).is_some_and(|until| now_unix_ms() >= until)
                    && live.activity().0 == activity
                {
                    cls.state = SubagentLiveState::WaitingQuestion;
                    cls.summary = Some("Check the agent's tab. It is still blank after two minutes.".into());
                }
                // Recompute the child's current `out_seq` at the time this ordered
                // reading is stored only if unchanged; keep the pre-RPC `out_seq`
                // so any output arriving during the RPC invalidates the cache.
                if cls.state != SubagentLiveState::Exited {
                    live.read = Some(Reading { out_seq, activity, status_msg, cls: cls.clone(), screen: screen.clone(), expected, survey, feedback_draft: draft.clone(), seq: my_seq });
                }
            }
            // Only an ordered live reading can take up expected work and advance
            // `box_now` / `list_skip` / `adopted_pending`.
            if ordered
                && state::takes_up(cls.in_turn, expected, live.expects)
                && let Some(given) = live.expects.take()
            {
                live.answers = Some(given.cursor);
                live.seen_working = true;
                live.held_until = None;
                live.last_state = None;
                live.last_key = None;
                live.check_gen = live.check_gen.wrapping_add(1);
            }
            let elsewhere = is_positively_elsewhere(&cls) && !survey;
            boxed = if ordered {
                if let (Some(agent), Some(ap)) = (entry.cli.screen_agent(), cls.approval.as_ref()) {
                    live.list_menu.observe(agent, ap);
                }
                let (b, retired_answered) = live.box_after(cls.approval.as_ref(), elsewhere, service_gen, self.incarnation);
                if retired_answered {
                    notify_state = Some(live.state_notify.clone());
                }
                box_record = Some(live.box_seq());
                b
            } else {
                peek_box(live, cls.approval.as_ref())
            };
            survey_pending = match live.survey {
                SurveyState::Claimed { .. } => true,
                SurveyState::Submitted { since, .. } => since.elapsed() < Self::SURVEY_GOES,
                SurveyState::Idle | SurveyState::Stays => false,
            };
            if !live_read && live.survey != SurveyState::Idle {
                survey = true;
            }
            (out, chg, pid, reports, expects) = (live.last_output_at, live.last_state_change_at, live.pid.or(entry.last_pid), live.reported, live.expects);
        }
        // (What it numbered, kept with the registry where it changed: a
        // new box, or one gone. Not its countdown, which is no box's.)
        let save = box_record.is_some_and(|rec| Self::box_recorded_locked(&mut st, &entry.id, rec));
        // A background shell can keep reporting work across a failed
        // turn and a blank redraw. Only Codex reports the turn itself.
        let new_turn = ordered
            && !st.frozen
            && cls.state == SubagentLiveState::Working
            && cls.summary.as_deref() != Some(state::STARTING)
            && (cls.in_turn || (entry.cli == olo_rex_link::agents::AgentCli::Codex && !screen.trim().is_empty()));
        if new_turn && let Some(live) = st.live.get_mut(&entry.id) {
            live.retrying = None;
        }
        let retry_cleared = new_turn && st.reg.bulk_retries.remove(&entry.id).is_some();
        // A status request can see the field clear before the watcher's
        // next read. Only accepted frames can start or end a showing.
        let opened = ordered && !st.frozen && draft.is_some() && st.reg.feedback_drafts.insert(entry.id.clone());
        // A redraw can leave only the previous answer or the report's
        // keys on screen. Wait for a prompt, a turn or a different box.
        let cleared = ordered
            && !st.frozen
            && draft.is_none()
            && st.reg.feedback_drafts.contains(&entry.id)
            && ((cls.in_turn && cls.state == SubagentLiveState::Working)
                || cls.approval.is_some()
                || cls.folder_trust.is_some()
                || cls.recognized_question
                || olo_agent_screen::at_prompt(olo_agent_screen::Agent::Claude, &screen))
            && st.reg.feedback_drafts.remove(&entry.id);
        drop(st);
        if opened && let Some(keys) = draft.as_deref() {
            self.feedback_draft_seen(entry, &screen, keys, cls.state);
        }
        if save || cleared || retry_cleared {
            self.saved();
        }
        if let Some(n) = notify_state {
            n.notify_waiters();
            self.changed.notify_waiters();
        }
        Looked {
            cls,
            screen,
            feedback_draft: draft,
            last_output_at: out,
            last_state_change_at: chg,
            pid,
            survey,
            survey_pending,
            boxed,
            expected: expected.filter(|_| ordered),
            reports,
            expects,
            live: live_read,
            ordered,
            rpc_failed,
            seq: my_seq,
            pre_read_out_seq: out_seq,
        }
    }

    /// Allocates the next monotonic reading sequence number for `id` immediately
    /// before starting a Rex `screen` RPC.
    fn next_read_seq(&self, id: &str) -> u64 {
        self.lock().live.get_mut(id).map_or(0, |l| {
            l.read_seq += 1;
            l.read_seq
        })
    }

    /// Current PTY output sequence number for `id`.
    pub(super) fn out_seq(&self, id: &str) -> u64 {
        self.lock().live.get(id).map_or(0, |l| l.out_seq)
    }

    /// Per-child notification handles `(output_notify, state_notify, survey_notify)`
    /// for event-driven waits with zero stationary polling.
    pub(super) fn child_notifies(&self, id: &str) -> Option<(Arc<Notify>, Arc<Notify>, Arc<Notify>)> {
        self.lock().live.get(id).map(|l| (l.output_notify.clone(), l.state_notify.clone(), l.survey_notify.clone()))
    }

    /// Wakes per-child state waiters (e.g. `approve` on revocation/list removal).
    pub(super) fn notify_child_state(&self, id: &str) {
        if let Some(n) = self.lock().live.get(id).map(|l| l.state_notify.clone()) {
            n.notify_waiters();
        }
    }

    /// How long a survey whose key was pressed is waited for before marking `Stays`.
    pub(super) const SURVEY_GOES: Duration = Duration::from_millis(900);

    /// True while the child's Rex terminal stream is connected and delivering
    /// `output_notify` wakeups (when false, wait loops fall back to 250 ms reads).
    pub(super) fn stream_connected(&self, id: &str) -> bool {
        self.lock().live.get(id).is_some_and(|l| l.stream_connected)
    }

    /// Monotonic counter bumped whenever the child's stream connects or
    /// disconnects so wait loops detect mid-wait disconnects immediately.
    pub(super) fn stream_gen(&self, id: &str) -> u64 {
        self.lock().live.get(id).map_or(0, |l| l.stream_gen)
    }

    /// True if an active survey dismissal (`Claimed` or unexpired `Submitted`)
    /// is currently running for `id`.
    pub(super) fn survey_pending(&self, id: &str) -> bool {
        self.lock().live.get(id).is_some_and(|l| match l.survey {
            SurveyState::Claimed { .. } => true,
            SurveyState::Submitted { since, .. } => since.elapsed() < Self::SURVEY_GOES,
            SurveyState::Idle | SurveyState::Stays => false,
        })
    }

    /// True if ANY feedback survey state (`Claimed`, `Submitted`, or `Stays`)
    /// is currently held for `id`.
    pub(super) fn survey_active(&self, id: &str) -> bool {
        self.lock().live.get(id).is_some_and(|l| l.survey != SurveyState::Idle)
    }

    /// Level-triggered retirement wait backed by `tokio::sync::watch` so
    /// `watch`/`wait`/`follow` never lose a retirement wakeup even if
    /// retirement fires before entering `select!`.
    async fn wait_retiring(&self) {
        let mut rx = self.retiring_rx.clone();
        if *rx.borrow_and_update() {
            return;
        }
        let _ = rx.changed().await;
    }

    async fn read_screen_once(&self, entry: &NativeSubagent, rows: usize, deadline: Option<tokio::time::Instant>) -> Result<(String, u64), RexErr> {
        let seq = self.next_read_seq(&entry.id);
        let screen = match deadline {
            Some(by) => {
                let rem = by.saturating_duration_since(tokio::time::Instant::now());
                if rem.is_zero() {
                    return Err(RexErr::Timeout);
                }
                self.rex.screen_within(&entry.session_id, &entry.block_id, rows, rem).await?
            }
            None => self.rex.screen(&entry.session_id, &entry.block_id, rows).await?,
        };
        Ok((screen, seq))
    }

    /// A child's screen as the server has it, with a feedback survey drawn over
    /// it set aside at most once per showing via [`SurveyState`].
    ///
    /// - Only the matching pre-submission owner token releases a `Claimed` slot
    ///   on Drop (waking the child watcher and waiting `send` callers).
    /// - Transitions to `Submitted` BEFORE `rex.write().await` so timeout or
    ///   cancellation treats delivery as uncertain and never presses `0` twice.
    /// - Partial survey frames (question without choices, or choices without
    ///   question: `has_survey_fragment`) NEVER clear an active state; only an
    ///   ordered, post-submission, non-blank non-fragment screen retires it.
    /// - Dismissal wait uses the child's `output_notify` + a single expiry timer
    ///   (zero stationary polling) and runs independently of `watch_child`'s
    ///   stream consumer.
    async fn screen_under_survey(&self, entry: &NativeSubagent, rows: usize, deadline: Option<tokio::time::Instant>, survey: &mut bool) -> Result<(String, u64), RexErr> {
        /// Releases ONLY the matching pre-submission `Claimed { token }` on Drop.
        struct SurveyClaim<'a> {
            service: &'a Service,
            id: &'a str,
            token: u64,
            submitted: bool,
        }
        impl Drop for SurveyClaim<'_> {
            fn drop(&mut self) {
                if self.submitted {
                    return;
                }
                let wake = {
                    let mut st = self.service.lock();
                    if let Some(live) = st.live.get_mut(self.id)
                        && live.survey == (SurveyState::Claimed { token: self.token })
                    {
                        live.survey = SurveyState::Idle;
                        live.pending_handoff = true;
                        live.handoff_failures = 0;
                        Some(live.survey_notify.clone())
                    } else {
                        None
                    }
                };
                if let Some(n) = wake {
                    n.notify_waiters();
                    self.service.poke(self.id);
                }
            }
        }

        let (mut screen, mut rpc_seq) = self.read_screen_once(entry, rows, deadline).await?;
        let Some(agent) = entry.cli.screen_agent() else { return Ok((screen, rpc_seq)) };
        loop {
            if olo_agent_screen::parse_survey(agent, &screen).is_none() {
                let weak_fragment = olo_agent_screen::has_survey_fragment(agent, &screen);
                let strong_fragment = olo_agent_screen::has_strong_survey_fragment(agent, &screen);
                let activity = self.lock().live.get(&entry.id).map_or(Activity::Idle, |l| l.activity().0);
                let cls_now = classify_screen_rich(entry.cli, activity, &screen, true);
                // Retire `Submitted`/`Stays` ONLY on positive evidence of a different
                // foreground state (running turn, prompt, approval, folder trust,
                // recognized question, or API error) — never on even a short partial
                // survey row (`1:`, `[0]`, `[1]`) or ambiguous non-empty fragment!
                let positive_other = !weak_fragment
                    && !cls_now.approval_fragment
                    && (is_positively_elsewhere(&cls_now) || cls_now.approval.is_some() || cls_now.folder_trust.is_some() || cls_now.recognized_question || cls_now.api_error.is_some());
                let wake = {
                    let mut st = self.lock();
                    if let Some(live) = st.live.get_mut(&entry.id) {
                        // Only retire `Submitted` or `Stays` on an ORDERED, positively
                        // different foreground reading begun strictly after submission.
                        // Never retire an active `Claimed` reservation from another reader!
                        let can_retire = rpc_seq > live.accepted_seq && positive_other;
                        match live.survey {
                            SurveyState::Submitted { submitted_at_seq, .. } if can_retire && rpc_seq > submitted_at_seq => {
                                live.survey = SurveyState::Idle;
                                Some(live.survey_notify.clone())
                            }
                            SurveyState::Stays if can_retire => {
                                live.survey = SurveyState::Idle;
                                Some(live.survey_notify.clone())
                            }
                            _ => None,
                        }
                    } else {
                        None
                    }
                };
                if let Some(n) = wake {
                    n.notify_waiters();
                }
                // Astra #20: When already dismissing/staying (`survey != Idle`),
                // preserve `survey = true`; when `Idle`, require independent
                // `strong_fragment` evidence so an isolated `[1]` in ordinary
                // output never blocks normal `send`!
                let active_state = self.lock().live.get(&entry.id).is_some_and(|l| l.survey != SurveyState::Idle);
                *survey = strong_fragment || active_state;
                return Ok((screen, rpc_seq));
            }
            *survey = true;
            // (Never while a drafted feedback report is offered: the survey's
            // key is that box's key too, and nothing answers that box by itself.
            // Kept back, NOT marked Stays so it is still dismissed once the draft goes.)
            if olo_agent_screen::feedback_draft(agent, &screen).is_some() || self.redrawing_feedback(&entry.id, &screen).is_some() {
                break;
            }
            // Attempt to claim under the state lock.
            enum Decision {
                Claimed(u64),
                Done(Option<Arc<Notify>>),
            }
            let decision = {
                let mut st = self.lock();
                if st.frozen {
                    break;
                }
                let Some(live) = st.live.get_mut(&entry.id) else {
                    break;
                };
                // An adopted child's standing survey may already have had `0` pressed
                // by the predecessor service: mark `Stays` immediately, never press `0`.
                if live.adopted_pending {
                    live.survey = SurveyState::Stays;
                    Decision::Done(Some(live.survey_notify.clone()))
                } else {
                    match live.survey {
                        SurveyState::Stays => Decision::Done(None),
                        SurveyState::Claimed { .. } => Decision::Done(None),
                        SurveyState::Submitted { since, .. } => {
                            if since.elapsed() >= Self::SURVEY_GOES {
                                live.survey = SurveyState::Stays;
                                Decision::Done(Some(live.survey_notify.clone()))
                            } else {
                                Decision::Done(None)
                            }
                        }
                        SurveyState::Idle => {
                            live.survey_seq = live.survey_seq.wrapping_add(1);
                            let token = live.survey_seq;
                            live.survey = SurveyState::Claimed { token };
                            Decision::Claimed(token)
                        }
                    }
                }
            };
            let token = match decision {
                Decision::Claimed(token) => token,
                Decision::Done(wake) => {
                    if let Some(n) = wake {
                        n.notify_waiters();
                    }
                    break;
                }
            };
            let mut claim = SurveyClaim { service: self, id: &entry.id, token, submitted: false };
            // Verify fresh screen immediately before dispatching `0`.
            let (now_screen, verify_seq) = self.read_screen_once(entry, rows, deadline).await?;
            let found = olo_agent_screen::parse_survey(agent, &now_screen)
                .filter(|_| olo_agent_screen::feedback_draft(agent, &now_screen).is_none() && self.redrawing_feedback(&entry.id, &now_screen).is_none());
            screen = now_screen;
            rpc_seq = verify_seq;
            let Some(found) = found else {
                drop(claim);
                continue;
            };
            // Transition to `Submitted` BEFORE `rex.write().await` so timeout or
            // cancellation never resets the slot and never presses `0` twice.
            // Also refuse to authorize input if this verify read was superseded or
            // if ownership no longer holds.
            let seq_before_write = self.out_seq(&entry.id);
            let committed = {
                let mut st = self.lock();
                if !st.frozen
                    && let Some(live) = st.live.get_mut(&entry.id)
                    && live.survey == (SurveyState::Claimed { token })
                    && !live.adopted_pending
                    && verify_seq > live.accepted_seq
                {
                    live.accepted_seq = verify_seq;
                    live.read_seq += 1;
                    let submitted_at_seq = live.read_seq;
                    live.survey = SurveyState::Submitted { token, since: Instant::now(), submitted_at_seq };
                    true
                } else {
                    false
                }
            };
            if !committed {
                drop(claim);
                break;
            }
            claim.submitted = true;
            let write_res = match deadline {
                Some(by) => {
                    let rem = by.saturating_duration_since(tokio::time::Instant::now());
                    if rem.is_zero() { Err(RexErr::Timeout) } else { self.rex.write_within(&entry.session_id, &entry.block_id, found.dismiss, rem).await }
                }
                None => self.rex.write(&entry.session_id, &entry.block_id, found.dismiss).await,
            };
            if let Err(e) = write_res {
                // Delivery is uncertain once dispatched: keep `Submitted` so no
                // second `0` is sent, and notify waiters so `send` doesn't hang.
                if let Some((_, _, sn)) = self.child_notifies(&entry.id) {
                    sn.notify_waiters();
                }
                return Err(e);
            }
            // Wait for dismissal via per-child `output_notify` + ONE expiry timer
            // (zero stationary polling when `stream_connected`; 250 ms fallback
            // only while disconnected). Track `survey_deadline` (900 ms) separately
            // from the caller's shorter `deadline` so a short caller deadline NEVER
            // prematurely marks a live survey `Stays`!
            let survey_deadline = tokio::time::Instant::now() + Self::SURVEY_GOES;
            let wait_until = deadline.map_or(survey_deadline, |by| survey_deadline.min(by));
            let notifies = self.child_notifies(&entry.id);
            let mut last_read_out = seq_before_write;
            let mut last_read_sgen = self.stream_gen(&entry.id);
            let mut final_checked = false;
            let mut fallback_due = (!self.stream_connected(&entry.id)).then(|| tokio::time::Instant::now() + Duration::from_millis(250));
            loop {
                let cur_out = self.out_seq(&entry.id);
                let cur_sgen = self.stream_gen(&entry.id);
                let now_inst = tokio::time::Instant::now();
                let survey_expired = now_inst >= survey_deadline;
                let caller_expired = deadline.is_some_and(|by| now_inst >= by);
                if caller_expired && !survey_expired {
                    // Caller's short deadline elapsed before SURVEY_GOES: keep
                    // `Submitted` (do NOT prematurely mark `Stays`), wake waiters,
                    // and report Timeout.
                    if let Some((_, _, sn)) = notifies.as_ref() {
                        sn.notify_waiters();
                    }
                    return Err(RexErr::Timeout);
                }
                let fallback_ready = fallback_due.is_some_and(|d| now_inst >= d);
                // Always perform one final screen read at `survey_deadline` if the
                // last read still showed the survey (even if an early unrelated byte
                // triggered a read at 50 ms).
                if cur_out != last_read_out || cur_sgen != last_read_sgen || fallback_ready || (survey_expired && !final_checked) {
                    last_read_out = cur_out;
                    last_read_sgen = cur_sgen;
                    if survey_expired {
                        final_checked = true;
                    }
                    fallback_due = (!self.stream_connected(&entry.id)).then(|| tokio::time::Instant::now() + Duration::from_millis(250));
                    match self.read_screen_once(entry, rows, deadline).await {
                        Ok((s, sq)) => {
                            screen = s;
                            rpc_seq = sq;
                            if olo_agent_screen::parse_survey(agent, &screen).is_none() {
                                break;
                            }
                        }
                        Err(e) => {
                            if let Some((_, _, sn)) = notifies.as_ref() {
                                sn.notify_waiters();
                            }
                            return Err(e);
                        }
                    }
                }
                if survey_expired {
                    // Survey did not clear within `SURVEY_GOES`: mark `Stays`
                    // (only if still our `Submitted { token }`!) and wake waiters.
                    let wake = {
                        let mut st = self.lock();
                        if let Some(live) = st.live.get_mut(&entry.id)
                            && matches!(live.survey, SurveyState::Submitted { token: t, .. } if t == token)
                        {
                            live.survey = SurveyState::Stays;
                            Some(live.survey_notify.clone())
                        } else {
                            None
                        }
                    };
                    if let Some(n) = wake {
                        n.notify_waiters();
                    }
                    break;
                }
                let sleep_to = fallback_due.map_or(wait_until, |f| f.min(wait_until));
                if let Some((ref out_n, ref st_n, _)) = notifies {
                    let out_wait = out_n.notified();
                    tokio::pin!(out_wait);
                    out_wait.as_mut().enable();
                    let st_wait = st_n.notified();
                    tokio::pin!(st_wait);
                    st_wait.as_mut().enable();
                    if self.out_seq(&entry.id) != last_read_out || self.stream_gen(&entry.id) != last_read_sgen {
                        if fallback_due.is_none() && !self.stream_connected(&entry.id) {
                            fallback_due = Some(tokio::time::Instant::now() + Duration::from_millis(250));
                        }
                        continue;
                    }
                    if fallback_due.is_none() && !self.stream_connected(&entry.id) {
                        fallback_due = Some(tokio::time::Instant::now() + Duration::from_millis(250));
                        continue;
                    }
                    tokio::select! {
                        _ = out_wait => {
                            if fallback_due.is_none() && !self.stream_connected(&entry.id) {
                                fallback_due = Some(tokio::time::Instant::now() + Duration::from_millis(250));
                            }
                        }
                        _ = st_wait => {
                            if self.lock().live.get(&entry.id).is_none_or(|l| l.exit_code.is_some()) {
                                break;
                            }
                            if fallback_due.is_none() && !self.stream_connected(&entry.id) {
                                fallback_due = Some(tokio::time::Instant::now() + Duration::from_millis(250));
                            }
                        }
                        _ = tokio::time::sleep_until(sleep_to) => {}
                    }
                } else {
                    tokio::time::sleep_until(sleep_to).await;
                }
            }
            continue;
        }
        Ok((screen, rpc_seq))
    }

    /// Where a child's list is kept: in its folder of the service's
    /// own, beside its minder's rules, so that a service started in this
    /// one's place still goes by it.
    fn leave_file(&self, id: &str) -> PathBuf {
        self.paths.dir.join("minders").join(id).join("approve-all-but.txt")
    }

    fn start_file(&self, id: &str) -> PathBuf {
        self.paths.dir.join("minders").join(id).join("started-with.json")
    }

    /// What a child was started with, kept in its own folder so that it
    /// can be started again as it was (`resume`): the arguments as they
    /// reached the service (a file named in them is its text by then: a
    /// minder's rules, a list), less its prompt, which is said once and
    /// is nobody's to keep. The owner's alone to read: an `--env` or a
    /// `--settings` may hold what is nobody else's.
    pub fn keep_start(&self, id: &str, raw: &Value) {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let Some(args) = raw.get("args").and_then(Value::as_array) else { return };
        let args: Vec<&str> = args.iter().filter_map(Value::as_str).collect();
        let (mut kept, mut after) = (Vec::with_capacity(args.len()), false);
        let mut it = args.into_iter();
        while let Some(arg) = it.next() {
            match arg {
                _ if after => kept.push(arg),
                "--" => {
                    after = true;
                    kept.push(arg);
                }
                "--prompt" | "-p" => {
                    it.next();
                }
                a if a.starts_with("--prompt=") => {}
                _ => kept.push(arg),
            }
        }
        let file = self.start_file(id);
        let written = std::fs::create_dir_all(file.parent().unwrap_or(&self.paths.dir))
            .and_then(|()| std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&file))
            .and_then(|mut f| f.write_all(json!({ "args": kept }).to_string().as_bytes()));
        if let Err(e) = written {
            logged!("olo agents: what {id} was started with couldn't be kept ({e}): it can't be started again by `resume`");
        }
    }

    /// What a child was started with (`keep_start`), where it was kept.
    pub fn kept_start(&self, id: &str) -> Option<Vec<String>> {
        let kept: Value = serde_json::from_str(&std::fs::read_to_string(self.start_file(id)).ok()?).ok()?;
        Some(kept["args"].as_array()?.iter().filter_map(|a| a.as_str().map(str::to_owned)).collect())
    }

    /// Atomically publishes a child's approval list via a private `0o600`
    /// sibling temp file + `sync_all()` + `fs::rename` on a blocking worker
    /// thread so a slow filesystem write never stalls the single-thread Tokio
    /// runtime, serialized per child via `leave_locks` (Astra #25).
    async fn write_leave_file_atomic(&self, id: &str, text: &str) -> std::io::Result<()> {
        let file = self.leave_file(id);
        let fallback_parent = self.paths.dir.clone();
        let text = text.to_owned();
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            use std::io::Write as _;
            use std::os::unix::fs::OpenOptionsExt as _;
            use std::sync::atomic::{AtomicU64, Ordering};
            static LEAVE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

            let parent = file.parent().unwrap_or(&fallback_parent);
            std::fs::create_dir_all(parent)?;

            struct TempGuard {
                path: PathBuf,
                armed: bool,
            }
            impl Drop for TempGuard {
                fn drop(&mut self) {
                    if self.armed {
                        let _ = std::fs::remove_file(&self.path);
                    }
                }
            }

            let mut created = None;
            for _ in 0..64 {
                let n = LEAVE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let tmp = parent.join(format!(".approve-all-but.tmp.{}.{n}", std::process::id()));
                match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp) {
                    Ok(f) => {
                        created = Some((tmp, f));
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e),
                }
            }
            let Some((tmp, mut f)) = created else {
                return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "couldn't allocate unique leave temp file"));
            };
            let mut guard = TempGuard { path: tmp.clone(), armed: true };
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, &file)?;
            guard.armed = false;
            Ok(())
        })
        .await
        .map_err(|e| std::io::Error::other(format!("leave writer task failed: {e}")))?
    }

    /// Removes any on-disk approval list for `id` on a blocking worker.
    /// Returns `Ok(true)` if removed, `Ok(false)` if already absent, or `Err`
    /// if an existing file could NOT be removed (Astra #14: never report
    /// revocation success while an old active file remains on disk!).
    async fn remove_leave_file_blocking(&self, id: &str) -> std::io::Result<bool> {
        let file = self.leave_file(id);
        tokio::task::spawn_blocking(move || match std::fs::remove_file(&file) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        })
        .await
        .map_err(|e| std::io::Error::other(format!("leave remove task failed: {e}")))?
    }

    /// Gives the child `id` a list (`text`: a pattern a line) from now,
    /// in another's place if it had one: how many patterns. A line that
    /// is no pattern is refused, and nothing changes.
    pub async fn set_leave(&self, id: &str, text: &str) -> Result<usize, String> {
        let list = super::leave::LeaveList::parse(text)?;
        let file = self.leave_file(id);
        let lock = self.leave_lock(id);
        let _guard = lock.lock().await;
        if self.lock().frozen {
            return Err("the agents service is shutting down".into());
        }
        self.write_leave_file_atomic(id, text).await.map_err(|e| format!("{}: {e}", file.display()))?;
        let n = list.patterns().len();
        {
            let mut st = self.lock();
            st.leave.insert(id.to_owned(), Some(Arc::new(list)));
            if let Some(live) = st.live.get_mut(id) {
                // Invalidate any prior transition dedupe so a standing unanswered
                // approval box is immediately re-evaluated against the new list.
                live.last_state = None;
                live.last_key = None;
                live.read = None;
                live.pending_handoff = true;
                live.handoff_failures = 0;
                live.unconfirmed = false;
                live.confirm_in_flight = None;
                live.check_gen = live.check_gen.wrapping_add(1);
            }
            st.log.reset_child_dedupe(id);
        }
        self.notify_child_state(id);
        self.changed.notify_waiters();
        self.poke(id);
        Ok(n)
    }

    /// Takes the child's list away durably: everything it asks leave for is
    /// asked again. Returns `Err` if an existing active file on disk cannot
    /// be neutralized (Astra #14 / #25).
    pub async fn clear_leave(&self, id: &str) -> Result<bool, String> {
        let file = self.leave_file(id);
        let lock = self.leave_lock(id);
        let _guard = lock.lock().await;
        let had = self.remove_leave_file_blocking(id).await.map_err(|e| format!("couldn't remove {}: {e}", file.display()))?;
        let was = self.lock().leave.insert(id.to_owned(), None).flatten().is_some() || had;
        if was {
            self.notify_child_state(id);
            self.changed.notify_waiters();
        }
        Ok(was)
    }

    /// The child's list, if it has one.
    pub fn leave_of(&self, id: &str) -> Option<Arc<super::leave::LeaveList>> {
        if let Some(known) = self.lock().leave.get(id) {
            return known.clone();
        }
        // (Its file, read once: a list that can't be read as it was
        // written allows nothing, and says so in the log.)
        let list = std::fs::read_to_string(self.leave_file(id)).ok().and_then(|text| match super::leave::LeaveList::parse(&text) {
            Ok(list) => Some(Arc::new(list)),
            Err(e) => {
                logged!("olo agents: the list kept for {id} isn't one any more ({e}): everything it asks is asked");
                None
            }
        });
        self.lock().leave.insert(id.to_owned(), list.clone());
        list
    }

    /// What the service allowed by a child's list, kept with what its
    /// minder answered (`olo agent mind NAME`): the whole of what was
    /// asked.
    fn leave_given(&self, id: &str, asked: &str) {
        use std::io::Write as _;
        let line = json!({ "at_ms": now_unix_ms(), "did": "allowed", "said": asked, "by": "list" }).to_string();
        let dir = self.paths.dir.join("minders").join(id);
        if std::fs::create_dir_all(&dir).is_ok()
            && let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("answers.jsonl"))
        {
            let _ = writeln!(f, "{line}");
        }
    }

    /// Atomically marks the standing approval box `standing` as answered
    /// under an already-held state lock, advancing both `check_gen` and
    /// `event_gen` and returning `(box_number, answer_event_gen)`.
    /// Fails if the box was already marked answered or was replaced.
    pub(super) fn box_mark_answered_locked(st: &mut State, id: &str, standing: &str) -> Result<(u64, u64), ()> {
        let live = st.live.get_mut(id).ok_or(())?;
        let cur = live.box_now.as_mut().ok_or(())?;
        if cur.key() != standing || cur.answered {
            return Err(());
        }
        cur.answered = true;
        live.check_gen = live.check_gen.wrapping_add(1);
        live.event_gen = live.event_gen.wrapping_add(1);
        Ok((cur.number, live.event_gen))
    }

    /// True when box `number` was already retired by an ordered, positively
    /// `elsewhere` reading (`Live::last_elsewhere_box >= number`).
    pub(super) fn box_was_retired_elsewhere(&self, id: &str, number: u64) -> bool {
        self.lock().live.get(id).is_some_and(|l| l.last_elsewhere_box >= number)
    }

    /// True if a reading showing an approval or folder-trust question must
    /// NOT be published or granted right now:
    /// - For an approval: either its box is already answered, or it is no
    ///   longer the exact unanswered `box_now` held for this child.
    /// - For a folder-trust prompt: startup `--trust` still owns it (or is
    ///   actively answering it, or waiting for its path within the deadline).
    pub(super) fn question_suppressed_locked(st: &State, id: &str, cls: &ScreenClassification, boxed: Option<&LookedBox>) -> bool {
        if cls.approval.is_some() {
            let live_ok = boxed.filter(|b| !b.answered).is_some_and(|b| st.live.get(id).and_then(|l| l.box_now).is_some_and(|cur| !cur.answered && cur.number == b.number && cur.hash == b.hash));
            if !live_ok {
                return true;
            }
        }
        if let Some(asked) = cls.folder_trust.as_ref()
            && st.live.get(id).and_then(|l| l.trust.as_ref()).is_some_and(|trust| trust.on_its_way(asked))
        {
            return true;
        }
        // Suppress partial approval fragments while an approval or startup
        // trust prompt is actively dismissing so a brief redraw never emits a
        // spurious `waiting_question` ("dialog redrawing").
        cls.approval_fragment && st.live.get(id).is_some_and(|l| l.box_now.is_some_and(|b| b.answered) || l.trust.as_ref().is_some_and(|t| t.answering))
    }

    /// True iff `box_now` is still the exact instance `box_key` and has not
    /// been answered (read-only: never mints a new box from a stale reading).
    pub(super) fn box_still_unanswered(&self, id: &str, box_key: &str) -> bool {
        self.lock().live.get(id).and_then(|l| l.box_now).is_some_and(|b| !b.answered && b.key() == box_key)
    }

    /// Reserve the next arrow on this question only. A replacement
    /// cannot inherit the expected movement or the old guard's cleanup.
    pub(super) fn expect_arrow(&self, id: &str, number: u64, to: Option<usize>, by_list: Option<ListReply>) -> bool {
        let mut st = self.lock();
        let Some(live) = st.live.get_mut(id) else { return false };
        let Some(current) = live.box_now.as_mut().filter(|b| b.number == number) else { return false };
        if to.is_some() && (current.answered || by_list.is_some() && live.list_skip.is_some() || by_list == Some(ListReply::Automatic) && live.list_menu.paused()) {
            return false;
        }
        current.arrow_to = to;
        true
    }

    /// The keys of a folder's trust are on their way (`mark_answered` marks
    /// that folder's single attempt as spent). Records a dedupe boundary so
    /// any underlying chooser question confirms and publishes cleanly once
    /// trust finishes.
    pub(super) fn trust_taken(&self, id: &str, which: Option<String>, mark_answered: bool) {
        let mut st = self.lock();
        if st.frozen {
            return;
        }
        if let Some(live) = st.live.get_mut(id) {
            if let Some(trust) = live.trust.as_mut() {
                if mark_answered {
                    trust.answered.insert(which);
                }
                trust.answering = true;
            }
            live.read = None;
            live.last_state = None;
            live.last_key = None;
            live.check_gen = live.check_gen.wrapping_add(1);
        }
    }

    /// Its keys are no longer on their way: what still stands is read
    /// again, and told as any other question.
    pub(super) fn trust_keys_done(&self, id: &str) {
        {
            let mut st = self.lock();
            if st.frozen {
                return;
            }
            if let Some(live) = st.live.get_mut(id) {
                if let Some(trust) = live.trust.as_mut() {
                    trust.answering = false;
                }
                live.read = None;
                live.last_state = None;
                live.last_key = None;
                live.pending_handoff = true;
                live.handoff_failures = 0;
            }
            st.log.reset_child_dedupe(id);
        }
        self.notify_child_state(id);
        self.changed.notify_waiters();
        self.poke(id);
    }

    /// The answering of a child's folders at its start is over (answered,
    /// its time up, a question that isn't its own): what stands is read
    /// again and told.
    pub(super) fn trust_over(&self, id: &str) {
        {
            let mut st = self.lock();
            if st.frozen {
                return;
            }
            if let Some(live) = st.live.get_mut(id) {
                live.trust = None;
                live.read = None;
                live.last_state = None;
                live.last_key = None;
                live.pending_handoff = true;
                live.handoff_failures = 0;
            }
            st.log.reset_child_dedupe(id);
        }
        self.notify_child_state(id);
        self.changed.notify_waiters();
        self.poke(id);
    }

    /// Finishes an answered box once `approve`'s wait for it is over:
    /// the box is put away if it is still that one (`number`: never a
    /// newer one that took its place), and what was read of the screen
    /// with it, so that what stands next is read afresh and is another
    /// box. One that didn't go (`Stays`), or went with nothing to say
    /// where its agent is (`Blank`), is kept out of the list for the
    /// entire showing (`ListSkip`, no wall-clock expiry) unless a positive
    /// ordered `elsewhere` reading already retired this box (`last_elsewhere_box`).
    /// Also resets dedupe ONLY if no post-answer event (`latest_event_gen >= answer_event_gen`)
    /// has already been recorded — independent of the 2,000-event ring!
    pub fn box_finish(&self, id: &str, number: u64, end: BoxEnd, answer_event_gen: Option<u64>) {
        let recorded = {
            let mut st = self.lock();
            let mut should_reset = false;
            let mut rec = None;
            if let Some(live) = st.live.get_mut(id) {
                if let Some(cur) = live.box_now
                    && cur.number == number
                {
                    if end == BoxEnd::Gone {
                        live.list_menu = ListMenu::default();
                    } else if live.last_elsewhere_box < number {
                        live.list_skip = Some(ListSkip::from_box(cur));
                    }
                    live.box_now = None;
                    rec = Some(live.box_seq());
                }
                live.read = None;
                live.pending_handoff = true;
                live.handoff_failures = 0;
                if answer_event_gen.is_none_or(|g| live.latest_event_gen < g) {
                    live.last_state = None;
                    live.last_key = None;
                    live.check_gen = live.check_gen.wrapping_add(1);
                    should_reset = true;
                }
            }
            if should_reset {
                st.log.reset_child_dedupe(id);
            }
            rec.is_some_and(|rec| Self::box_recorded_locked(&mut st, id, rec))
        };
        if recorded {
            self.saved();
        }
        self.notify_child_state(id);
        self.changed.notify_waiters();
        self.poke(id);
    }

    /// The registry's record of a child's boxes (`SubagentRegistry::boxes`)
    /// made `rec`, where that changes it: whether it did, for a save. A
    /// box answered and gone is so in it at once, never left open there
    /// for a restart to adopt again (Neon, round 1).
    fn box_recorded_locked(st: &mut State, id: &str, rec: olo_rex_link::agents::BoxSeq) -> bool {
        if st.reg.boxes.get(id) == Some(&rec) || (rec == olo_rex_link::agents::BoxSeq::default() && !st.reg.boxes.contains_key(id)) {
            return false;
        }
        st.reg.boxes.insert(id.to_owned(), rec);
        true
    }

    /// Conditionally clears `box_now` ONLY if it is still `expected_number`
    /// so a stale miss during navigation can never wipe a successor box.
    pub fn box_gone(&self, id: &str, expected_number: u64) {
        let recorded = {
            let mut st = self.lock();
            let rec = st.live.get_mut(id).filter(|live| live.box_now.is_some_and(|cur| cur.number == expected_number)).map(|live| {
                live.box_now = None;
                live.read = None;
                live.box_seq()
            });
            rec.is_some_and(|rec| Self::box_recorded_locked(&mut st, id, rec))
        };
        if recorded {
            self.saved();
        }
    }

    /// Checks `list_allows` under an already-held state lock (assuming
    /// `self.leave_of(id)` has loaded the child's leave list into `st.leave`).
    pub(super) fn list_allows_locked(st: &State, id: &str, ap: &olo_agent_screen::ApprovalPrompt, reply: ListReply) -> Option<String> {
        // (The parser's one word of whether the box shows all of what it
        // asks: folded, cut, or hanging on an operator, it is asked.)
        if reply == ListReply::Automatic && (ap.drawing_choice || st.live.get(id).is_some_and(|live| live.list_menu.paused())) {
            return None;
        }
        if !ap.command_whole || st.live.get(id).and_then(|l| l.list_skip).is_some_and(|skip| skip.matches(ap)) {
            return None;
        }
        let asked = super::leave::asked(ap.tool.as_deref(), ap.command.as_deref(), &ap.question)?;
        let list = st.leave.get(id)?.as_ref()?;
        // Keep matching the original text too. An existing anchored
        // exception may name the arguments without the tool heading.
        if ap.subject.as_deref().is_some_and(|subject| list.excepts_subject(subject, ap.command.as_deref())) {
            return None;
        }
        (list.excepts(&asked).is_none() && ap.choices.iter().filter(|c| c.kind == olo_agent_screen::ChoiceKind::Once).count() == 1).then_some(asked)
    }

    /// What a child asks, as its list is asked it, where the list allows
    /// it: the whole of the request (one cut short on the screen, or
    /// folded, is nobody's to allow unread), with one answer that is a
    /// yes for this once. Asked when the list judges a box, and again as
    /// the answer is about to be written: a list taken away meanwhile
    /// (`mind NAME --approve-none`) allows nothing.
    pub(super) fn list_allows(&self, id: &str, ap: &olo_agent_screen::ApprovalPrompt, reply: ListReply) -> Option<String> {
        let _ = self.leave_of(id)?;
        Self::list_allows_locked(&self.lock(), id, ap, reply)
    }

    /// An approval as it is told (`approval_to_json`), labelled with the
    /// exact `box_key` captured on the reading that produced `ap` (never
    /// re-reading live `box_now` after `inspect`). The tests' shorter
    /// form of [`Self::approval_json_of`].
    #[cfg(test)]
    pub fn approval_json_with_box(ap: &olo_agent_screen::ApprovalPrompt, pending: &[Value], box_key: Option<&str>) -> Value {
        let mut told = olo_rex_link::agents::approval_to_json(ap, pending);
        told["box"] = json!(box_key);
        told
    }

    /// [`Self::approval_json_with_box`] for the box `boxed` as the
    /// reading that produced `ap` held it, with when it opened and when
    /// its CLI says it will refuse it by itself ([`stamp_box`]).
    pub fn approval_json_of(ap: &olo_agent_screen::ApprovalPrompt, pending: &[Value], boxed: Option<&LookedBox>) -> Value {
        let mut told = olo_rex_link::agents::approval_to_json(ap, pending);
        stamp_box(&mut told, boxed);
        told
    }

    /// A child was given work (a prompt at its start, a message sent and
    /// submitted while it rested): `cursor` is what its giver was
    /// answered with, and for `within` its rest is the rest before that
    /// turn (`state::Expected`).
    pub fn expect_work(&self, entry: &NativeSubagent, cursor: u64, within: Duration, transcript_known: bool) {
        // (How long its conversation's file is now, where it has one:
        // grown later, with its turn over, a turn was there unseen.)
        let transcript_len = transcript_known.then(|| transcript_metadata(entry, None).map_or(0, |m| m.len()));
        if let Some(live) = self.lock().live.get_mut(&entry.id) {
            let now = now_unix_ms();
            // (A prompt at its start: its turn can have begun from the
            // moment the service asked for its tab, `started_at`. A
            // message: from now, before it is typed.)
            let turn_from_ms = if transcript_known { now } else { to_unix_ms(entry.started_at).max(0) as u64 };
            live.given += 1;
            live.expects = Some(state::Expected { cursor, given_ms: now, until_ms: now + within.as_millis() as u64, transcript_len, turn_from_ms, seq: live.given });
            if entry.cli == olo_rex_link::agents::AgentCli::Codex {
                live.codex_prompt = live.expects.map(CodexPrompt::new);
            }
        }
    }

    /// Forgets what was last made of a child (after typing into it: the
    /// next thing it shows is an event even where it looks the same).
    /// Also advances `check_gen` and `event_gen` so in-flight pre-typing
    /// confirmation tasks never overwrite post-typing state.
    pub fn reset_edge(&self, entry: &NativeSubagent, clear_seen_working: bool) {
        let mut st = self.lock();
        if let Some(live) = st.live.get_mut(&entry.id) {
            live.last_state = None;
            live.last_key = None;
            live.read = None;
            live.check_gen = live.check_gen.wrapping_add(1);
            live.event_gen = live.event_gen.wrapping_add(1);
            if clear_seen_working {
                live.seen_working = false;
            }
        }
        st.log.reset_child_dedupe(&entry.id);
    }

    /// Has a child's watcher read its screen now.
    pub fn poke(&self, id: &str) {
        if let Some(live) = self.lock().live.get(id) {
            live.poke.notify_one();
        }
    }

    // ---- What is read of the agents themselves (their transcripts, their processes) ----

    /// Each child's agent as this host has it: the conversation it is
    /// in, its last message whole, the tool call it waits on, what it
    /// runs. What was found of a conversation is kept.
    pub async fn inspect(self: &Arc<Self>, entries: &[NativeSubagent]) -> HashMap<String, Value> {
        self.inspect_for(entries, Inspection::State).await.0
    }

    pub(super) async fn inspect_status(self: &Arc<Self>, entry: &NativeSubagent) -> HashMap<String, Value> {
        self.inspect_for(std::slice::from_ref(entry), Inspection::Status).await.0
    }

    async fn inspect_for(self: &Arc<Self>, entries: &[NativeSubagent], purpose: Inspection) -> (HashMap<String, Value>, Option<RolloutFile>) {
        let entries: Vec<&NativeSubagent> = entries.iter().filter(|e| e.cli.is_agent()).collect();
        if entries.is_empty() {
            return (HashMap::new(), None);
        }
        let mut readers = Vec::with_capacity(entries.len());
        let items: Vec<crate::agent::InspectItemRequest> = {
            let st = self.lock();
            readers.extend(entries.iter().map(|e| st.live.get(&e.id).map(|live| live.transcript_reader.clone())));
            entries
                .iter()
                .map(|e| crate::agent::InspectItemRequest {
                    id: e.id.clone(),
                    cli: e.cli.binary().to_owned(),
                    exited: e.exited_at.is_some(),
                    // Never feed an exited record's recycled `last_pid` into live process discovery.
                    shell_pid: if e.exited_at.is_some() { 0 } else { st.live.get(&e.id).and_then(|l| l.pid).or(e.last_pid).unwrap_or(0) },
                    cwd: e.cwd.clone().unwrap_or_default(),
                    known_session_id: e.effective_session_id().map(str::to_owned),
                    known_transcript: e.transcript_path.clone(),
                    started_at: e.started_at,
                })
                .collect()
        };
        // (Files and `/proc`, read off the service's own thread.)
        #[cfg(test)]
        let fixture = self.paths.dir.clone();
        let Ok((found, file)) = tokio::task::spawn_blocking(move || {
            let mut file = None;
            let mut readers = readers.into_iter();
            let arm = |path: Option<&std::path::Path>| {
                if purpose == Inspection::WatchFile
                    && let Some(path) = path
                {
                    file = RolloutWatch::arm(path);
                }
                readers.next().flatten()
            };
            #[cfg(test)]
            let found = crate::agent::inspect_fixture(items, &fixture, arm);
            #[cfg(not(test))]
            let found = crate::agent::inspect_watching(&items, purpose == Inspection::Status, arm);
            (found, file)
        })
        .await
        else {
            return (HashMap::new(), None);
        };
        let mut map = HashMap::new();
        let mut changed = false;
        {
            let mut st = self.lock();
            for item in found {
                let Ok(mut v) = serde_json::to_value(&item) else { continue };
                if let Some(turn) = item.codex_turn {
                    v["codex_turn"] = Value::String(turn);
                }
                if item.awaiting_claude_answer {
                    v["awaiting_claude_answer"] = Value::Bool(true);
                }
                let Some(id) = v["id"].as_str().map(str::to_owned) else { continue };
                if !st.frozen && entries.iter().find(|e| e.id == id).is_some_and(|entry| st.has_start(entry)) {
                    changed |= st.reg.update_discovered(&id, v["cli_session_id"].as_str(), v["session_confidence"].as_str(), v["transcript_path"].as_str(), v["pid"].as_i64().map(|p| p as i32));
                }
                map.insert(id, v);
            }
        }
        if changed {
            self.save.notify_one();
        }
        (map, file.and_then(RolloutWatch::register))
    }

    pub fn pending_tools(info: Option<&Value>) -> Vec<Value> {
        if let Some(arr) = info.and_then(|v| v["pending_tools"].as_array()).filter(|a| !a.is_empty()) {
            return arr.clone();
        }
        info.map(|v| &v["pending_tool"]).filter(|v| !v.is_null()).map(|v| vec![v.clone()]).unwrap_or_default()
    }

    // ---- What happens to a child ----

    /// [`record`](Self::record) for what isn't a state of the child's:
    /// what its minder (or the child itself) has for the parent. Always
    /// written, as a new event.
    pub fn record_beside(&self, event: SubagentEvent) -> u64 {
        self.record_beside_if(event, |_| true).unwrap_or_else(|| self.cursor())
    }

    pub(super) fn record_beside_if(&self, event: SubagentEvent, accept: impl FnOnce(&mut State) -> bool) -> Option<u64> {
        let seq = {
            let mut st = self.lock();
            if st.frozen || !accept(&mut st) {
                return None;
            }
            let seq = st.log.push_beside(event.clone());
            let mut event = event;
            event.seq = seq;
            st.reg.event_seq = seq;
            // (Followers that asked: told of an escalation as it is
            // written, under the same lock, so a follower's order is the
            // log's.)
            if event.event == olo_rex_link::agents::minder::ESCALATION {
                let _ = self.told.send(olo_rex_link::agents::wire::Told::Escalation { event: Box::new(event) });
            }
            seq
        };
        self.save.notify_one();
        self.changed.notify_waiters();
        Some(seq)
    }

    /// Put the event in order and wake the writer and watchers. A
    /// reply must wait for its cursor to reach the journal before it
    /// leaves the service.
    pub fn record(&self, event: SubagentEvent) -> u64 {
        self.record_turn(event, None, None)
    }

    fn record_turn(&self, event: SubagentEvent, queued: Option<state::Expected>, exit_reply: Option<String>) -> u64 {
        let seq = {
            let mut st = self.lock();
            if st.frozen {
                return st.log.latest_seq();
            }
            if let Some(given) = queued {
                let Some(live) = st.live.get_mut(&event.id).filter(|l| l.codex_prompt.as_ref().is_some_and(|p| p.given == given)) else { return st.log.latest_seq() };
                // The later turn has its own answer. It cannot inherit
                // the original request's cursor.
                live.answers = None;
                live.expects = None;
                live.codex_prompt = None;
                live.held_until = None;
            }
            let before = st.log.latest_seq();
            let seq = st.log.push(event.clone());
            if seq > before {
                let mut event = event;
                event.seq = seq;
                st.reg.event_seq = seq;
                if event.state == SubagentLiveState::Exited
                    && let Some(minder) = st.reg.minder_of(&event.id).filter(|m| m.is_shared_minder()).map(|m| m.id.clone())
                {
                    let mut frozen = event.clone();
                    frozen.last_message = exit_reply;
                    st.pending_exit_reports.entry(minder.clone()).or_default().insert(event.id.clone());
                    st.pending_exits.entry(minder).or_default().insert(event.id.clone(), frozen);
                }
                if let Some(live) = st.live.get_mut(&event.id) {
                    live.latest_event = Some(event.clone());
                    live.latest_event_gen = live.event_gen;
                    live.pending_handoff = false;
                    live.handoff_failures = 0;
                    live.unconfirmed = false;
                    live.confirm_in_flight = None;
                }
            }
            seq
        };
        self.save.notify_one();
        self.changed.notify_waiters();
        seq
    }

    /// Atomically validates that a confirmation task was not superseded
    /// (`check_gen == generation`, `event_gen == expected_event_gen`, and any
    /// approval/trust prompt is still unsuppressed) under the SAME lock that
    /// records the event. Returns `Some(seq)` if recorded.
    fn record_confirmed(&self, id: &str, generation: u64, expected_event_gen: u64, cls: &ScreenClassification, boxed: Option<&LookedBox>, event: SubagentEvent) -> Option<u64> {
        let seq = {
            let mut st = self.lock();
            if st.frozen {
                return None;
            }
            let live = st.live.get(id)?;
            if live.check_gen != generation || live.event_gen != expected_event_gen {
                return None;
            }
            if Self::question_suppressed_locked(&st, id, cls, boxed) {
                return None;
            }
            let before = st.log.latest_seq();
            let seq = st.log.push(event.clone());
            if seq > before {
                st.reg.event_seq = seq;
            }
            if let Some(live) = st.live.get_mut(id) {
                if matches!(event.state, SubagentLiveState::Done | SubagentLiveState::Idle | SubagentLiveState::Error) {
                    live.codex_prompt = None;
                }
                live.pending_handoff = false;
                live.handoff_failures = 0;
                live.unconfirmed = false;
                live.confirm_in_flight = None;
                if seq > before {
                    let mut event = event;
                    event.seq = seq;
                    live.latest_event = Some(event.clone());
                    live.latest_event_gen = live.event_gen;
                } else if seq > 0 && live.latest_event.as_ref().is_none_or(|e| e.seq <= seq) {
                    // Duplicate confirmation (e.g., after handover when `live.latest_event`
                    // started as None): populate the live cache with the original `seq` and
                    // current verified payload (including this generation's box key) so a
                    // later ring rollover cannot evict this standing prompt (Astra R2 #3).
                    let mut event = event;
                    event.seq = seq;
                    live.latest_event = Some(event);
                    live.latest_event_gen = live.event_gen;
                }
            }
            seq
        };
        self.save.notify_one();
        self.changed.notify_waiters();
        Some(seq)
    }

    pub fn event_of(&self, entry: &NativeSubagent, state: SubagentLiveState, summary: Option<String>, dedupe_key: String) -> SubagentEvent {
        let ancestors = self.lock().reg.ancestor_windows(HOST, &entry.session_id, &entry.window_id);
        SubagentEvent {
            seq: 0,
            timestamp_ms: now_unix_ms(),
            host_key: HOST.to_owned(),
            session_id: entry.session_id.clone(),
            parent_window_id: entry.parent_window_id.clone(),
            ancestor_windows: ancestors,
            id: entry.id.clone(),
            name: entry.name.clone(),
            window_id: entry.window_id.clone(),
            block_id: entry.block_id.clone(),
            resume_id: entry.resume_id.clone(),
            cli_session_id: entry.effective_session_id().map(str::to_owned),
            event: state.as_str().to_owned(),
            state,
            summary,
            last_message: None,
            approval: None,
            error: None,
            tail: Vec::new(),
            dedupe_key,
            // (The turn it is of, where its child was seen to take one up.)
            answers: self.lock().live.get(&entry.id).and_then(|l| l.answers),
            minding: None,
        }
    }

    /// Tells followers how a child stands, where that differs from what
    /// they were last told. Reads the current registry entry and sends
    /// the frame under the state lock so a late screen read never puts a
    /// moved worker back under its old parent in Rex.
    fn tell(&self, id: &str, state: SubagentLiveState, summary: Option<String>) {
        self.tell_locked(&mut self.lock(), id, state, summary, false);
    }

    fn tell_locked(&self, st: &mut State, id: &str, state: SubagentLiveState, summary: Option<String>, codex_turn: bool) {
        // (What a working child last printed changes with every line: not said.)
        let summary = if state == SubagentLiveState::Working { None } else { summary };
        let Some(entry) = st.reg.entries.iter().rev().find(|e| e.id == id && e.exited_at.is_none()).cloned() else { return };
        let Some(live) = st.live.get_mut(id) else { return };
        if live.told.as_ref().is_some_and(|(s, m, turn)| *s == state && *m == summary && *turn == codex_turn) {
            return;
        }
        if live.told.as_ref().is_none_or(|(old, ..)| *old != state) {
            live.last_state_change_at = now_unix_ms();
        }
        live.told = Some((state, summary.clone(), codex_turn));
        // Suppress public follower frames while `begin_attached` is still
        // awaiting durable registry persistence so a rollback never leaks.
        if !live.committed {
            return;
        }
        let _ = self.frames.send(Frame::Agent { agent: Box::new(AgentView { entry, state, summary, codex_turn }) });
    }

    fn child_view(st: &State, entry: NativeSubagent) -> AgentView {
        let (state, summary, codex_turn) = match (entry.exited_at, st.live.get(&entry.id).and_then(|l| l.told.clone())) {
            (Some(_), _) => (SubagentLiveState::Exited, None, false),
            (None, Some(told)) => told,
            (None, None) => (SubagentLiveState::Working, None, false),
        };
        AgentView { entry, state, summary, codex_turn }
    }

    /// The registry has something to write.
    pub fn saved(&self) {
        self.save.notify_one();
    }

    /// Says a thing to followers.
    pub fn said(&self, frame: Frame) {
        let _ = self.frames.send(frame);
    }

    /// Tells followers a child's record as it is now (it started, was
    /// found out more of, exited), serialized with state updates under
    /// the state lock so move frames and state frames cannot reorder.
    pub fn tell_entry(&self, id: &str) {
        let st = self.lock();
        if st.provisional_ids.contains(id) {
            return;
        }
        let Some(entry) = st.reg.entries.iter().rev().find(|e| e.id == id).cloned() else { return };
        if entry.exited_at.is_none() && st.live.get(id).is_some_and(|l| !l.committed) {
            return;
        }
        let _ = self.frames.send(Frame::Agent { agent: Box::new(Self::child_view(&st, entry)) });
    }

    /// Tells followers a tab an agent made as it stands now
    /// (`SubagentRegistry::tabs`: placed, moved under another, its label
    /// changed): a record like a child's, its `tab` set, so that whoever
    /// draws the tree puts it under its parent. It runs for as long as
    /// its tab is there, and what runs in it is its pane's to say.
    pub fn tell_tab(&self, id: &str) {
        let st = self.lock();
        let Some(entry) = st.reg.tabs.iter().find(|t| t.id == id).cloned() else { return };
        let _ = self.frames.send(Frame::Agent { agent: Box::new(AgentView { entry, state: SubagentLiveState::Working, summary: None, codex_turn: false }) });
    }

    /// Tabs agents made have closed (`SubagentRegistry::close_tab`: the
    /// records that went, the children and the tabs that moved up):
    /// followers are told where what moved stands now, then that the
    /// tabs are gone (in that order: nothing is at the top level for a
    /// moment between).
    fn tabs_closed(&self, (gone, children, tabs): (Vec<NativeSubagent>, Vec<String>, Vec<String>)) {
        if gone.is_empty() {
            return;
        }
        for id in &children {
            self.tell_entry(id);
        }
        for id in &tabs {
            self.tell_tab(id);
        }
        for tab in gone {
            self.said(Frame::Gone { id: tab.id });
        }
        self.saved();
    }

    /// A child's program ended (`code`), or its tab closed (none).
    pub(super) fn exit(self: &Arc<Self>, expected: &NativeSubagent, code: Option<i32>) {
        let id = expected.id.as_str();
        let last_reply;
        let moved: Vec<String>;
        let moved_tabs: Vec<String>;
        let orphaned_minded: Vec<String>;
        let notifies: Option<(Arc<Notify>, Arc<Notify>, Arc<Notify>)>;
        let entry = {
            let mut st = self.lock();
            if st.frozen {
                return;
            }
            // A close reply or process event can follow an exit, a prune
            // and another adoption. Check before touching even a pending exit.
            let Some(entry) = st.reg.entries.iter().rev().find(|e| same_start(e, expected)).cloned() else { return };
            if let Some(live) = st.live.get_mut(id)
                && !live.committed
            {
                if let Some(code) = code {
                    live.pending_exit_code = Some(code);
                } else {
                    live.pending_tab_closed = true;
                }
                return;
            }
            notifies = st.live.get(id).map(|l| (l.output_notify.clone(), l.state_notify.clone(), l.survey_notify.clone()));
            if let Some(live) = st.live.get_mut(id) {
                if let Some(code) = code {
                    live.exit_code = Some(code);
                }
                live.rollout_watch = None;
                if let Some((_, timer)) = live.model_check.take() {
                    timer.abort();
                }
                live.pending_handoff = false;
                live.unconfirmed = false;
                live.confirm_in_flight = None;
            }
            // A transcript can be resumed in another tab after exit.
            // Keep only what this worker had already confirmed.
            last_reply = st.reg.minder_of(id).filter(|m| m.is_shared_minder()).and_then(|_| {
                let live = st.live.get(id);
                if live.is_some_and(|l| l.expects.is_some() || l.latest_event_gen != l.event_gen || l.last_state == Some(SubagentLiveState::Working)) {
                    return None;
                }
                live.and_then(|l| l.latest_event.as_ref())
                    .or_else(|| st.log.last_state_of(id))
                    .filter(|ev| matches!(ev.state, SubagentLiveState::Done | SubagentLiveState::Idle | SubagentLiveState::Error))
                    .and_then(|ev| ev.last_message.clone())
            });
            // (Its own children go under its parent: said to followers too.)
            moved = st
                .reg
                .entries
                .iter()
                .filter(|e| {
                    e.session_id == entry.session_id && e.exited_at.is_none() && (e.parent_window_id == entry.window_id || e.minded_by.as_deref() == Some(entry.id.as_str())) && e.id != entry.id
                })
                .map(|e| e.id.clone())
                .collect();
            // (And the tabs it made itself.)
            moved_tabs = st.reg.tabs.iter().filter(|t| t.session_id == entry.session_id && t.parent_window_id == entry.window_id).map(|t| t.id.clone()).collect();
            orphaned_minded = st.reg.minded_by(&entry.id).into_iter().map(|e| e.id.clone()).collect();
            if !st.reg.mark_exited_with_code(HOST, &entry.session_id, &entry.window_id, code) {
                // (Said already; its tab closing after its program ended ends its watchers.)
                if code.is_none() {
                    st.stop_watching(id);
                }
                if let Some((out_n, st_n, sv_n)) = notifies {
                    out_n.notify_waiters();
                    st_n.notify_waiters();
                    sv_n.notify_waiters();
                }
                return;
            }
            st.watcher_seen.retain(|(w, a), _| a != id && watcher_owner_child(w) != Some(id));
            if entry.is_minder() {
                st.seen.retain(|(m, _), _| m != &entry.id);
                st.minding_seen.retain(|(m, _), _| m != &entry.id);
                st.told.retain(|(m, _), _| m != &entry.id);
                st.pending_rules_rev.retain(|(m, _), _| m != &entry.id);
                st.pending_exit_reports.remove(&entry.id);
                st.pending_exits.remove(&entry.id);
                st.unhealthy_minders.remove(&entry.id);
                st.closing_minders.remove(&entry.id);
                st.empty_gen.remove(&entry.id);
                if let Some(timer) = st.live.get_mut(&entry.id).and_then(|live| live.empty_timer.take()) {
                    timer.abort();
                }
            }
            if code.is_none() {
                st.stop_watching(id);
            }
            entry
        };
        if let Some((out_n, st_n, sv_n)) = notifies {
            out_n.notify_waiters();
            st_n.notify_waiters();
            sv_n.notify_waiters();
        }
        let (summary, error) = match code {
            Some(code) => (format!("exited (code {code})"), (code != 0).then(|| format!("process exited with code {code}"))),
            None => ("tab closed".to_owned(), None),
        };
        let mut event = self.event_of(&entry, SubagentLiveState::Exited, Some(summary), "exited".into());
        event.error = error;
        self.record_turn(event, None, last_reply);
        self.tell_entry(id);
        for child in &moved {
            self.tell_entry(child);
        }
        for tab in &moved_tabs {
            self.tell_tab(tab);
        }
        self.minding_ends(&entry, code, &orphaned_minded);
        self.idle.notify_one();
    }

    /// Releases every live agent still minded by a shared minder that
    /// hit a confirmed error (screen or transcript, without stopping its
    /// agents): marks the minder unhealthy so it is not reused, moves each
    /// live agent back under the minder's parent tab, clears `minded_by`,
    /// notifies followers, escalates to the lead, and arms the empty-minder
    /// shutdown timer so the errored minder does not occupy a tab forever.
    fn release_minded_on_error(self: &Arc<Self>, minder: &NativeSubagent, how: &str) {
        let released: Vec<String> = {
            let mut st = self.lock();
            if st.frozen {
                return;
            }
            st.unhealthy_minders.insert(minder.id.clone());
            let ids: Vec<String> = st.reg.minded_by(&minder.id).into_iter().map(|e| e.id.clone()).collect();
            for e in &mut st.reg.entries {
                if e.exited_at.is_none() && e.minded_by.as_deref() == Some(minder.id.as_str()) {
                    e.minded_by = None;
                    if e.parent_window_id == minder.window_id {
                        e.parent_window_id = minder.parent_window_id.clone();
                    }
                }
            }
            for id in &ids {
                *st.rules_gen.entry(id.clone()).or_insert(0) += 1;
            }
            st.seen.retain(|(m, _), _| m != &minder.id);
            st.minding_seen.retain(|(m, _), _| m != &minder.id);
            st.told.retain(|(m, _), _| m != &minder.id);
            st.pending_rules_rev.retain(|(m, _), _| m != &minder.id);
            st.pending_exit_reports.remove(&minder.id);
            st.pending_exits.remove(&minder.id);
            ids
        };
        self.saved();
        if !released.is_empty() {
            for id in &released {
                self.notify_child_state(id);
                self.tell_entry(id);
            }
            self.escalate_minder_ended(&released, how);
        }
        self.arm_empty_minder_if_idle(&minder.id, minder_reports());
    }

    /// Records an escalation on each still-live agent whose minder
    /// ended so the lead's watch is woken immediately and the agents'
    /// standing questions become the lead's again.
    pub(super) fn escalate_minder_ended(&self, agent_ids: &[String], how: &str) {
        for agent_id in agent_ids {
            let found = {
                let st = self.lock();
                st.reg.entries.iter().rev().find(|e| e.id == *agent_id && e.exited_at.is_none()).cloned().map(|it| {
                    let state = st.live.get(&it.id).and_then(|l| l.last_state).unwrap_or(SubagentLiveState::Working);
                    (it, state)
                })
            };
            if let Some((it, state)) = found {
                let msg = format!("Its minder ended ({how}): what it asks comes to you again.");
                let mut event = self.event_of(&it, state, Some(msg.clone()), String::new());
                event.event = olo_rex_link::agents::minder::ESCALATION.to_owned();
                event.last_message = Some(msg);
                self.record_beside(event);
            }
        }
    }

    /// Claude Code's offer to send a feedback report it has drafted ("1
    /// to review · 2 to send · 0 to dismiss") stands on a child's
    /// screen: whoever looks after the child is told, once for each
    /// showing of it, as an `escalation` on their watch (a minder's
    /// agent too: a minder may press no such key). The service answers
    /// it never, and nothing is typed into that screen while it shows
    /// (`Service::send`). The ShiftUp lead's item 48, 2026-11-27, with
    /// Ben's rule there: "no feedback report is ever sent, and nothing
    /// answers that box by itself".
    fn feedback_draft_seen(&self, entry: &NativeSubagent, screen: &str, keys: &str, state: SubagentLiveState) {
        // (By its id: a name may have a space in it, and "send worker
        // one --key 0" is another child and a word.)
        let msg = format!(
            "Feedback draft: Claude Code offers to send a feedback report it drafted ({}). Nothing answers it for you and nothing is typed into this child while it shows: `olo agent send {} --key 0` sets it aside.",
            keys, entry.id
        );
        let mut event = self.event_of(entry, state, Some(msg.clone()), String::new());
        event.event = olo_rex_link::agents::minder::ESCALATION.to_owned();
        event.last_message = Some(msg);
        event.tail = tail_of(screen, 10);
        self.record_beside(event);
    }

    /// A Codex child that runs another model or effort than it was started
    /// with (its own foot says which: `olo_agent_screen::codex_model_now`)
    /// has whoever looks after it told, once each change, as an
    /// `escalation` on their watch. Nothing in Olo sets a child's model
    /// after its start, so it was chosen in its own tab: a picker a
    /// message's Return answered, a command, a person. (ShiftUp's lead,
    /// 2026-12-01: a builder started on one model was found on another a
    /// day later, by Codex's own record; `status` still said the first.
    /// BUG-48.)
    fn model_seen(self: &Arc<Self>, entry: &NativeSubagent, looked: &Looked) {
        if entry.cli != olo_rex_link::agents::AgentCli::Codex {
            return;
        }
        let change = model_differs(entry, &looked.screen).map(|(_, now)| now);
        if change.is_none() && olo_agent_screen::codex_model_now(&looked.screen).is_none() {
            return;
        }
        let mut st = self.lock();
        let Some(live) = st.live.get_mut(&entry.id).filter(|l| l.exit_code.is_none() && l.accepted_seq == looked.seq) else { return };
        if let Some((pending, timer)) = &live.model_check {
            if change.as_ref() == Some(pending) {
                return;
            }
            timer.abort();
            live.model_check = None;
        }
        let Some(now) = change else {
            live.model_told = None;
            return;
        };
        if live.model_told.as_ref() == Some(&now) {
            return;
        }
        // The new footer may be the last thing the child writes. Read it
        // once more after the delay, even if the terminal stays quiet.
        let service = Arc::downgrade(self);
        let entry = entry.clone();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(MODEL_STANDS_MS);
        let timer = tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            if let Some(service) = service.upgrade() {
                service.confirm_model(&entry).await;
            }
        });
        live.model_check = Some((now, timer.abort_handle()));
    }

    async fn confirm_model(self: &Arc<Self>, entry: &NativeSubagent) {
        let (rows, output) = {
            let st = self.lock();
            let Some(live) = st.live.get(&entry.id).filter(|l| !st.frozen && l.exit_code.is_none()) else { return };
            (usize::from(live.rows), live.out_seq)
        };
        // This timer only reads. It must never dismiss a survey or type
        // into the tab to find the footer.
        let read = self.read_screen_once(entry, rows, None).await;
        let change = read.as_ref().ok().and_then(|(screen, _)| model_differs(entry, screen));
        let state = {
            let mut st = self.lock();
            let Some(live) = st.live.get_mut(&entry.id) else { return };
            // The child may have reverted and changed back during the
            // read. The later change has its own full delay.
            let Some((expected, _)) = live.model_check.take_if(|(_, timer)| timer.id() == tokio::task::id()) else { return };
            let Ok((_, seq)) = &read else { return };
            if live.accepted_seq > *seq || live.out_seq != output || change.as_ref().is_none_or(|(_, now)| *now != expected) {
                if live.accepted_seq < *seq {
                    live.read = None;
                }
                live.poke.notify_one();
                return;
            }
            live.last_state.unwrap_or(SubagentLiveState::Idle)
        };
        let (Ok((screen, seq)), Some((started, now))) = (read, change) else { return };
        let named = |(model, effort): &(String, String)| if effort.is_empty() { model.clone() } else { format!("{model} at {effort}") };
        let msg = format!("Model changed. `{}` now runs {}. It was started as {}. Check the tab or run `olo agent status {}` for details.", entry.id, named(&now), named(&started), entry.id);
        let mut event = self.event_of(entry, state, Some(msg.clone()), String::new());
        event.event = olo_rex_link::agents::minder::ESCALATION.to_owned();
        event.last_message = Some(msg);
        event.tail = tail_of(&screen, 10);
        self.record_beside_if(event, |st| {
            let Some(live) = st.live.get_mut(&entry.id) else { return false };
            if live.exit_code.is_some() || live.accepted_seq > seq || live.out_seq != output || live.model_check.is_some() {
                return false;
            }
            live.model_told = Some(now);
            true
        });
    }

    /// What a child's end means for minding.
    /// - An older 1:1 minder whose agent still runs: the parent is told
    ///   (an escalation on that agent), and what the agent asks reaches
    ///   the parent's watch again.
    /// - A shared minder whose agents still run: each live agent has
    ///   already been moved back under the minder's parent tab and
    ///   unminded in [`exit`]; unless this minder was torn down with an
    ///   ancestor's `stop --tree` (`let_go`), the lead is told on each
    ///   live agent.
    /// - A minded agent that exited: if its minder is an older 1:1
    ///   minder, or a shared minder with no live agents left, schedule
    ///   the minder to end after [`minder_reports`] (unless it reports
    ///   sooner or another agent is given to it meanwhile).
    fn minding_ends(self: &Arc<Self>, ended: &NativeSubagent, code: Option<i32>, orphaned_minded: &[String]) {
        let how = || match code {
            Some(code) => format!("exited (code {code})"),
            None => "its tab was closed".to_owned(),
        };
        if let Some(minded) = ended.minds.as_deref() {
            if self.lock().let_go.contains_key(&ended.id) {
                return;
            }
            self.escalate_minder_ended(&[minded.to_owned()], &how());
            return;
        }
        if ended.is_shared_minder() {
            let to_escalate: Vec<String> = {
                let st = self.lock();
                match st.let_go.get(&ended.id) {
                    Some(None) => return,
                    Some(Some(stopping)) => orphaned_minded.iter().filter(|id| !stopping.contains(*id)).cloned().collect(),
                    None => orphaned_minded.to_vec(),
                }
            };
            if !to_escalate.is_empty() {
                self.escalate_minder_ended(&to_escalate, &how());
            }
            return;
        }
        let Some(minder) = self.lock().reg.minder_of(&ended.id).cloned() else { return };
        if minder.is_shared_minder() {
            self.arm_empty_minder_if_idle(&minder.id, minder_reports());
            return;
        }
        self.end_minder_in(minder, minder_reports());
    }

    /// Arms a generation-checked empty-minder shutdown timer for shared
    /// minder `minder_id` if it currently has zero live assignments and
    /// zero pending reservations. Any earlier timer's generation is
    /// superseded so a subsequent empty period always gets its full grace
    /// time; on expiry, the minder is atomically marked in
    /// `closing_minders` before releasing the lock so no concurrent start
    /// or move can select it while Rex closes its tab.
    pub fn arm_empty_minder_if_idle(self: &Arc<Self>, minder_id: &str, after: Duration) {
        let armed = {
            let mut st = self.lock();
            if st.frozen {
                return;
            }
            let Some(m) = st.reg.entries.iter().rev().find(|e| e.id == minder_id && e.exited_at.is_none() && e.is_shared_minder()).cloned() else {
                return;
            };
            let idle = st.reg.minded_by(&m.id).is_empty() && st.pending_minds.get(&m.id).copied().unwrap_or(0) == 0 && !st.closing_minders.contains(&m.id);
            if !idle {
                return;
            }
            let epoch = Self::bump_empty_gen_locked(&mut st, &m.id);
            (m, epoch)
        };
        let (minder, epoch) = armed;
        let service = self.clone();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(after).await;
            struct TimerDoingGuard {
                service: Arc<Service>,
            }
            impl Drop for TimerDoingGuard {
                fn drop(&mut self) {
                    {
                        let mut st = self.service.lock();
                        st.doing = st.doing.saturating_sub(1);
                    }
                    self.service.idle.notify_one();
                }
            }
            let _doing = {
                let mut st = service.lock();
                if st.frozen || st.retiring {
                    return;
                }
                let still = st.reg.entries.iter().any(|e| e.id == minder.id && e.exited_at.is_none());
                let same_gen = st.empty_gen.get(&minder.id) == Some(&epoch);
                let idle = st.reg.minded_by(&minder.id).is_empty() && st.pending_minds.get(&minder.id).copied().unwrap_or(0) == 0;
                if still && same_gen && idle && !st.closing_minders.contains(&minder.id) {
                    st.closing_minders.insert(minder.id.clone());
                    if let Some(live) = st.live.get_mut(&minder.id) {
                        live.empty_timer = None;
                    }
                    st.doing += 1;
                    Some(TimerDoingGuard { service: service.clone() })
                } else {
                    None
                }
            };
            if _doing.is_some() {
                let _ = service.stop_tabs_inner(&minder, true, false, false, true).await;
                service.lock().closing_minders.remove(&minder.id);
            }
        })
        .abort_handle();
        {
            let mut st = self.lock();
            if st.empty_gen.get(minder_id) != Some(&epoch) {
                handle.abort();
                return;
            }
            if let Some(live) = st.live.get_mut(minder_id) {
                live.empty_timer = Some(handle.clone());
            }
        }
        let mut timers = self.timers.lock().unwrap_or_else(|e| e.into_inner());
        timers.retain(|h| !h.is_finished());
        timers.push(handle);
    }

    /// Re-arms shutdown timers for all currently empty live shared minders AND
    /// any live 1:1 legacy minders whose ward has already exited (used after
    /// reconcile AND when an aborted handover resumes — Astra #21 / Neon #1).
    fn rearm_empty_minders(self: &Arc<Self>) {
        let (empty_shared, ended_one_to_one): (Vec<String>, Vec<NativeSubagent>) = {
            let st = self.lock();
            let shared = st
                .reg
                .entries
                .iter()
                .filter(|e| {
                    e.exited_at.is_none() && e.is_shared_minder() && st.reg.minded_by(&e.id).is_empty() && st.pending_minds.get(&e.id).copied().unwrap_or(0) == 0 && !st.closing_minders.contains(&e.id)
                })
                .map(|e| e.id.clone())
                .collect();
            let one_to_one = st
                .reg
                .entries
                .iter()
                .filter(|e| e.exited_at.is_none() && !e.is_shared_minder() && e.minds.as_deref().is_some_and(|ward_id| !st.reg.entries.iter().any(|w| w.id == ward_id && w.exited_at.is_none())))
                .cloned()
                .collect();
            (shared, one_to_one)
        };
        for mid in empty_shared {
            self.arm_empty_minder_if_idle(&mid, minder_reports());
        }
        for m in ended_one_to_one {
            self.end_minder_in(m, minder_reports());
        }
    }

    /// Stops a minder whose agents have ended, `after` that long:
    /// shared minders go through generation-checked [`arm_empty_minder_if_idle`];
    /// older 1:1 minders stop directly once their time is up.
    pub fn end_minder_in(self: &Arc<Self>, minder: NativeSubagent, after: Duration) {
        if minder.is_shared_minder() {
            self.arm_empty_minder_if_idle(&minder.id, after);
            return;
        }
        let service = self.clone();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(after).await;
            struct TimerDoingGuard {
                service: Arc<Service>,
            }
            impl Drop for TimerDoingGuard {
                fn drop(&mut self) {
                    {
                        let mut st = self.service.lock();
                        st.doing = st.doing.saturating_sub(1);
                    }
                    self.service.idle.notify_one();
                }
            }
            let _doing = {
                let mut st = service.lock();
                if !st.frozen && !st.retiring && st.reg.entries.iter().any(|e| e.id == minder.id && e.exited_at.is_none()) {
                    st.doing += 1;
                    Some(TimerDoingGuard { service: service.clone() })
                } else {
                    None
                }
            };
            if _doing.is_some() {
                let _ = service.stop_tabs_inner(&minder, true, false, false, true).await;
            }
        })
        .abort_handle();
        let mut timers = self.timers.lock().unwrap_or_else(|e| e.into_inner());
        timers.retain(|h| !h.is_finished());
        timers.push(handle);
    }

    /// Schedules at most one bounded backoff retry for a child with
    /// `pending_handoff == true` or an unconfirmed standing transition whose
    /// screen reread failed transiently. After 5 failed retries, emits an
    /// `escalation` so the owner knows a standing prompt could not be re-read.
    fn schedule_handoff_retry(self: &Arc<Self>, entry: &NativeSubagent) {
        const BACKOFF_MS: [u64; 5] = [250, 500, 1000, 1500, 2000];
        let delay = {
            let mut st = self.lock();
            if st.frozen {
                return;
            }
            let Some(live) = st.live.get_mut(&entry.id) else { return };
            if (!live.pending_handoff && !live.unconfirmed) || live.handoff_retry_armed {
                return;
            }
            live.handoff_failures = live.handoff_failures.saturating_add(1);
            if (live.handoff_failures as usize) > BACKOFF_MS.len() {
                live.pending_handoff = false;
                live.unconfirmed = false;
                live.confirm_in_flight = None;
                live.handoff_failures = 0;
                None
            } else {
                live.handoff_retry_armed = true;
                Some(Duration::from_millis(BACKOFF_MS[(live.handoff_failures - 1) as usize]))
            }
        };
        if let Some(wait) = delay {
            let (service, id) = (self.clone(), entry.id.clone());
            tokio::spawn(async move {
                tokio::time::sleep(wait).await;
                if service.lock().frozen {
                    return;
                }
                if let Some(live) = service.lock().live.get_mut(&id) {
                    live.handoff_retry_armed = false;
                }
                service.poke(&id);
            });
        } else {
            let state = self.lock().live.get(&entry.id).and_then(|l| l.last_state).unwrap_or(SubagentLiveState::Working);
            let msg = "Screen reread failed repeatedly after answering or releasing a prompt: check the child's status to see if a question is still standing.".to_owned();
            let mut event = self.event_of(entry, state, Some(msg.clone()), String::new());
            event.event = olo_rex_link::agents::minder::ESCALATION.to_owned();
            event.last_message = Some(msg);
            self.record_beside(event);
        }
    }

    /// Publish the requested turn before the state of a queued turn.
    /// An active spinner can span both, with no idle frame between them.
    async fn queued_codex_answer(self: &Arc<Self>, entry: &NativeSubagent) {
        if entry.cli != olo_rex_link::agents::AgentCli::Codex {
            return;
        }
        let (given, scan) = {
            let mut st = self.lock();
            let Some(live) = st.live.get_mut(&entry.id) else { return };
            let Some(prompt) = &mut live.codex_prompt else { return };
            if entry.transcript_path.is_none() && (live.pid.is_none() || std::mem::replace(&mut prompt.looked_up, true)) {
                return;
            }
            (prompt.given, prompt.scan.clone())
        };
        let path = match &entry.transcript_path {
            Some(path) => PathBuf::from(path),
            None => {
                let inspected = self.inspect(std::slice::from_ref(entry)).await;
                let Some(path) = inspected.get(&entry.id).and_then(|v| v["transcript_path"].as_str()) else { return };
                PathBuf::from(path)
            }
        };
        let Ok(Ok(Some(reply))) = tokio::task::spawn_blocking(move || scan.lock().unwrap_or_else(|e| e.into_inner()).before_next(&path, given.turn_from_ms, given.transcript_len)).await else {
            return;
        };
        let state = if reply.error.is_some() { SubagentLiveState::Error } else { SubagentLiveState::Done };
        let mut event = self.event_of(entry, state, reply.error.clone(), format!("codex:{}", reply.id));
        event.answers = Some(given.cursor);
        event.last_message = reply.message;
        event.error = reply.error;
        self.record_turn(event, Some(given), None);
    }

    /// Record a change once it has held for [`CONFIRM`]. Include the
    /// full last message and any pending tool from the transcript.
    async fn transition(self: &Arc<Self>, id: &str) {
        let (entry, force_fresh) = {
            let st = self.lock();
            if st.frozen {
                return;
            }
            if st.live.get(id).is_some_and(|l| !l.committed) {
                return;
            }
            let Some(entry) = st.reg.entries.iter().rev().find(|e| e.id == id && e.exited_at.is_none()).cloned() else { return };
            let force = st.live.get(id).is_some_and(|l| l.confirm_in_flight.is_none() && (l.pending_handoff || l.unconfirmed));
            (entry, force)
        };
        self.queued_codex_answer(&entry).await;
        let looked = self.look(&entry, force_fresh).await;
        if self.lock().frozen {
            return;
        }
        if looked.rpc_failed {
            // Never treat a transient RPC failure as `Working("starting")` and
            // never silently drop a first quiet prompt, pending handoff, or
            // unconfirmed standing transition.
            if let Some(live) = self.lock().live.get_mut(id) {
                live.unconfirmed = true;
            }
            self.schedule_handoff_retry(&entry);
            return;
        }
        if looked.live && !looked.ordered {
            // Astra #18: Superseded by a newer concurrent live reading (e.g. a
            // racing `status` RPC that populated the cache without scheduling
            // confirmation). Arm bounded retry/poke whenever no confirmation is
            // in flight so a quiet standing prompt is NEVER stranded!
            let needs_retry = {
                let mut st = self.lock();
                if let Some(live) = st.live.get_mut(id)
                    && live.confirm_in_flight.is_none()
                {
                    live.unconfirmed = true;
                    true
                } else {
                    false
                }
            };
            if needs_retry {
                self.schedule_handoff_retry(&entry);
            }
            return;
        }
        let turn_screen = (entry.cli == olo_rex_link::agents::AgentCli::Codex && !looked.reports && looked.cls.state == SubagentLiveState::Idle).then(|| olo_agent_screen::fingerprint(&looked.screen));
        let read_expecting = looked.expected;
        self.model_seen(&entry, &looked);
        let cls = looked.cls;
        // Its tab is gone (the server said so of its screen): its end is
        // said once, as an end is said (`exit`), whichever word of it
        // comes first: this, or the server's own event that the tab
        // closed. Never as a state that held.
        if cls.state == SubagentLiveState::Exited {
            if matches!(self.anchor_presence(&entry).await, TabPresence::Gone) {
                self.exit(&entry, None);
            }
            return;
        }
        if self.text_watchers.load(std::sync::atomic::Ordering::Relaxed) > 0 {
            self.changed.notify_waiters();
        }
        // (Which box stands, or that none does: a box come after one
        // that went is another, though it asks the very same. Key the
        // transition by `box:<key>` so a second identical box never matches
        // `live.last_key` from box 1. If this showing was already answered
        // and the child has not yet redrawn, do not re-trigger confirmation.)
        let (key, box_answered) = match (cls.approval.as_ref(), looked.boxed.as_ref()) {
            (Some(ap), Some(lb)) => (lb.transition_key(ap), lb.answered),
            // (A box the service doesn't hold as standing: the reading
            // came back out of its order, or the box was finished since.
            // Read afresh.)
            (Some(_), None) => {
                if let Some(live) = self.lock().live.get_mut(id) {
                    live.read = None;
                }
                self.poke(id);
                return;
            }
            (None, _) => (subkey(&cls), false),
        };
        // (An answer on its way, a box's or a folder's trust: nothing to
        // tell of what still stands on the screen, and what was being
        // confirmed from before the answer is of before it. Recording this
        // suppression as a dedupe boundary (`last_state = None; last_key = None`)
        // ensures returning to an ordinary quiet chooser Q after `--trust`
        // finishes always confirms and publishes Q.)
        let trust_on_its_way = cls.folder_trust.as_ref().is_some_and(|asked| self.lock().live.get(id).and_then(|l| l.trust.as_ref()).is_some_and(|trust| trust.on_its_way(asked)));
        let frag_dismissing = cls.approval_fragment && self.lock().live.get(id).is_some_and(|l| l.box_now.is_some_and(|b| b.answered) || l.trust.as_ref().is_some_and(|t| t.answering));
        if box_answered || trust_on_its_way || frag_dismissing {
            if let Some(live) = self.lock().live.get_mut(id) {
                live.check_gen = live.check_gen.wrapping_add(1);
                live.last_state = None;
                live.last_key = None;
                live.unconfirmed = false;
                live.confirm_in_flight = None;
            }
            if trust_on_its_way {
                self.changed.notify_waiters();
            }
            return;
        }
        let mut look_again = None;
        let starting = cls.state == SubagentLiveState::Working && cls.summary.as_deref() == Some(state::STARTING);
        let blank_start = starting && looked.screen.trim().is_empty();
        // (A question told, and now a working indicator on the screen with no
        // box on it, a call beside the question at work: read again, with
        // its conversation's file, before Working is told in its place, as
        // `status` reads the two together. Round 2: Working replaced a
        // question for followers and new snapshots while it still stood.)
        let asked_still;
        let watch_questions;
        let confirm_token = {
            let mut st = self.lock();
            if st.frozen {
                return;
            }
            // (Worked out before anything is taken for gone: a working
            // indicator over a question told is no proof the question is
            // gone, and only its confirmation says. Neon and Astra, round 3:
            // the question's dedupe was reset first, and its confirmation
            // wrote the question again.)
            // A minder can join after the question was asked. After
            // handover even the journal may no longer contain it.
            watch_questions = matches!(cls.state, SubagentLiveState::Working | SubagentLiveState::Idle) && entry.cli.is_agent() && st.reg.minder_of(id).is_some();
            asked_still = cls.state == SubagentLiveState::Working
                && cls.approval.is_none()
                && (watch_questions || st.live.get(id).is_some_and(|l| l.told.as_ref().is_some_and(|(s, ..)| *s == SubagentLiveState::WaitingQuestion)));
            if !asked_still
                && cls.state == SubagentLiveState::Working
                && is_positively_elsewhere(&cls)
                && matches!(st.log.last_recorded_of(id), Some((SubagentLiveState::WaitingApproval | SubagentLiveState::WaitingQuestion, _)))
            {
                st.log.reset_child_dedupe(id);
            }
            let Some(live) = st.live.get_mut(id) else { return };
            // A confirmed positive `Working` reading proves any prior prompt
            // is gone, so a pending post-answer handoff is satisfied.
            if !asked_still && cls.state == SubagentLiveState::Working && is_positively_elsewhere(&cls) {
                live.pending_handoff = false;
                live.handoff_failures = 0;
                live.unconfirmed = false;
                live.confirm_in_flight = None;
            }
            // The request to check a blank tab is no evidence of work.
            if cls.state != SubagentLiveState::Idle && !starting && !(cls.state == SubagentLiveState::WaitingQuestion && looked.screen.trim().is_empty()) {
                live.seen_working = true;
            }
            if state::takes_up(cls.in_turn, read_expecting, live.expects)
                && let Some(given) = live.expects.take()
            {
                live.answers = Some(given.cursor);
            }
            let kept = match cls.state {
                SubagentLiveState::Working if blank_start => {
                    let until = live.blank_start_deadline(read_expecting, looked.pre_read_out_seq);
                    if until.is_some_and(|due| due <= now_unix_ms()) {
                        // The deadline passed between the read and arming
                        // the timer. The next look skips the cached frame.
                        live.poke.notify_one();
                        None
                    } else {
                        until
                    }
                }
                SubagentLiveState::Working if starting && entry.cli == olo_rex_link::agents::AgentCli::Agy => live.expects.map(|x| x.until_ms).filter(|until| *until > now_unix_ms()),
                SubagentLiveState::Idle | SubagentLiveState::Done => match state::rest_now(now_unix_ms(), live.expects, None) {
                    state::Rest::Kept { until_ms } => Some(until_ms),
                    state::Rest::Told { .. } => None,
                },
                _ => None,
            };
            let was_kept = live.held_until.is_some();
            if kept.is_some() && live.held_until != kept {
                look_again = kept;
            }
            live.held_until = kept;
            // (The same as it last stood: nothing new to make of it,
            // unless it has pending work or a pending handoff / failed
            // confirmation with NO active confirmation already in flight —
            // folding `pending_handoff` under `confirm_in_flight.is_none()`
            // ensures blinking screens cannot livelock an active confirmation.)
            // (A question told and the indicator over it drawing on: each
            // output read again with the file, one confirmation at a time, so
            // an answer given under the indicator ends the question. Round 3:
            // the same screen was passed over, the question told for the rest
            // of the turn.)
            let needs_confirm_retry = (live.unconfirmed || live.pending_handoff || (asked_still && live.rollout_watch.is_none())) && live.confirm_in_flight.is_none();
            let same = live.last_state == Some(cls.state) && live.last_key.as_deref() == Some(key.as_str());
            // A clock can change every reading of the same Codex prompt.
            // The confirmation rereads the screen and the file. Let it
            // finish unless the prompt or this turn has changed.
            if same && live.turn_screen.is_some() && turn_screen.is_some() && live.confirm_in_flight == Some(live.check_gen) {
                return;
            }
            if same && live.turn_screen == turn_screen && ((!was_kept && kept.is_none() && live.expects.is_none() && !needs_confirm_retry) || (watch_questions && live.confirm_in_flight.is_some())) {
                return;
            }
            live.turn_screen = turn_screen;
            live.rollout_watch = None;
            live.last_state = Some(cls.state);
            live.last_key = Some(key.clone());
            live.check_gen = live.check_gen.wrapping_add(1);
            if cls.state == SubagentLiveState::Working && !asked_still {
                live.unconfirmed = false;
                live.confirm_in_flight = None;
                None
            } else {
                live.unconfirmed = true;
                live.confirm_in_flight = Some(live.check_gen);
                Some((live.check_gen, live.event_gen))
            }
        };
        if let Some(until_ms) = look_again {
            let (service, id) = (self.clone(), id.to_owned());
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(until_ms.saturating_sub(now_unix_ms()) + 150)).await;
                let st = service.lock();
                if !st.frozen
                    && let Some(live) = st.live.get(&id)
                    && (!blank_start || live.held_until == Some(until_ms))
                {
                    live.poke.notify_one();
                }
            });
        }
        let check_file = matches!(entry.cli, olo_rex_link::agents::AgentCli::Codex | olo_rex_link::agents::AgentCli::Claude)
            && matches!(cls.state, SubagentLiveState::Idle | SubagentLiveState::Done)
            && confirm_token.is_some();
        if !check_file && !asked_still {
            self.tell(id, cls.state, cls.summary.clone());
        }
        // (A question come or gone: who waits on that looks at once.)
        if cls.folder_trust.is_some() || cls.approval.is_some() || cls.state == SubagentLiveState::Exited || cls.state == SubagentLiveState::Working {
            self.changed.notify_waiters();
        }
        let Some((generation, confirm_event_gen)) = confirm_token else { return };
        let (service, id_owned) = (self.clone(), id.to_owned());
        let task = tokio::spawn(async move {
            let id = id_owned;
            struct ConfirmGuard {
                service: Arc<Service>,
                id: String,
                generation: u64,
            }
            impl Drop for ConfirmGuard {
                fn drop(&mut self) {
                    if let Some(live) = self.service.lock().live.get_mut(&self.id)
                        && live.confirm_in_flight == Some(self.generation)
                    {
                        live.confirm_in_flight = None;
                    }
                }
            }
            let confirm_guard = ConfirmGuard { service: service.clone(), id: id.clone(), generation };

            tokio::time::sleep(CONFIRM).await;
            let current = |service: &Service| {
                let st = service.lock();
                !st.frozen && st.live.get(&id).is_some_and(|l| l.check_gen == generation && l.event_gen == confirm_event_gen)
            };
            if !current(&service) {
                return;
            }
            let Some(entry) = service.lock().reg.entries.iter().rev().find(|e| e.id == id && e.exited_at.is_none()).cloned() else { return };
            let again = service.look(&entry, true).await;
            if !current(&service) {
                return;
            }
            if again.rpc_failed {
                drop(confirm_guard);
                service.schedule_handoff_retry(&entry);
                return;
            }
            if !again.is_fresh_ordered() {
                drop(confirm_guard);
                service.poke(&id);
                return;
            }
            if again.cls.state == SubagentLiveState::Exited {
                // (Gone meanwhile: its end is `exit`'s to say.)
                drop(confirm_guard);
                service.poke(&id);
                return;
            }
            let (again_box, again_key, again_answered) = match (again.cls.approval.as_ref(), again.boxed.as_ref()) {
                (Some(ap), Some(lb)) => (Some(lb.key.clone()), lb.transition_key(ap), lb.answered),
                (Some(_), None) => {
                    drop(confirm_guard);
                    service.poke(&id);
                    return;
                }
                (None, _) => (None, subkey(&again.cls), false),
            };
            if again_answered {
                if let Some(live) = service.lock().live.get_mut(&id) {
                    live.unconfirmed = false;
                }
                return;
            }
            if Self::question_suppressed_locked(&service.lock(), &id, &again.cls, again.boxed.as_ref()) {
                if let Some(live) = service.lock().live.get_mut(&id) {
                    live.unconfirmed = false;
                }
                return;
            }
            if again.cls.state != cls.state || again_key != key {
                // (It didn't hold: what it shows now is read in its turn.)
                drop(confirm_guard);
                service.poke(&id);
                return;
            }
            // A short turn can fit between screen reads. Its final
            // record can arrive after this idle prompt, with no other
            // output and no pending send to check again for an answer.
            let watch_answer = (again.cls.state == SubagentLiveState::Idle && (entry.cli != olo_rex_link::agents::AgentCli::Codex || !again.reports))
                || (again.cls.state == SubagentLiveState::Done && entry.cli == olo_rex_link::agents::AgentCli::Claude);
            let purpose = if watch_questions || watch_answer { Inspection::WatchFile } else { Inspection::State };
            let (inspected, rollout) = service.inspect_for(std::slice::from_ref(&entry), purpose).await;
            // (What took a while to read may have been overtaken.)
            if !current(&service) {
                return;
            }
            if Self::question_suppressed_locked(&service.lock(), &id, &again.cls, again.boxed.as_ref()) {
                if let Some(live) = service.lock().live.get_mut(&id) {
                    live.unconfirmed = false;
                }
                return;
            }
            let info = inspected.get(&id);
            let entry = service.lock().reg.entries.iter().rev().find(|e| e.id == id).cloned().unwrap_or(entry);
            // Inspection may have discovered the rollout for the first time.
            service.queued_codex_answer(&entry).await;
            if !current(&service) {
                return;
            }
            let last_message = info.and_then(|v| v["last_message"].as_str()).map(str::to_owned);
            let pending = Self::pending_tools(info);
            // Label with the EXACT box key captured on `again`, never re-reading live `box_now`.
            let approval = again.cls.approval.as_ref().map(|ap| Self::approval_json_of(ap, &pending, again.boxed.as_ref()));
            let given = service.lock().live.get(&id).and_then(|l| l.expects);
            let turn_ms = info.and_then(|v| v["turn_started_ms"].as_u64());
            let its_turn = state::of_the_turn_given(turn_ms, given);
            let tx = info.and_then(|v| v["transcript_state"].as_str()).filter(|_| its_turn);
            let (state, error, _) = olo_rex_link::agents::effective_state(&again.cls, tx, info.and_then(|v| v["transcript_error"].as_str()).filter(|_| its_turn), true);
            let file_turn = file_turn_on(&entry, info, state, again.reports, tx, turn_ms);
            let codex_turn = file_turn && entry.cli == olo_rex_link::agents::AgentCli::Codex;
            let watched = if let Some(file) = rollout
                && info.and_then(|v| v["transcript_path"].as_str()) == entry.transcript_path.as_deref()
                && (matches!(state, SubagentLiveState::Idle | SubagentLiveState::Done) || watch_questions && matches!(state, SubagentLiveState::Working | SubagentLiveState::WaitingQuestion))
            {
                let deadline = (codex_turn && last_message.is_none()).then(|| transcript_written_ms(&entry, info).saturating_add(turn_on_ms()));
                let mut st = service.lock();
                if st.frozen {
                    return;
                }
                let Some(live) = st.live.get_mut(&id).filter(|l| l.check_gen == generation && l.event_gen == confirm_event_gen && l.exit_code.is_none()) else { return };
                live.rollout_watch = Some(RolloutWatch::new(&service, &id, file, deadline));
                true
            } else {
                false
            };
            // (A question told, the indicator over it, and its file asks no
            // longer: answered. Working is told as any working reading is,
            // and no event written: no reading of Working writes one. Neon,
            // round 3: a "working" event was written, and the ring moved.)
            if state == SubagentLiveState::Working && cls.state == SubagentLiveState::Working {
                {
                    let mut st = service.lock();
                    if st.frozen {
                        return;
                    }
                    if !st.live.get(&id).is_some_and(|l| l.check_gen == generation && l.event_gen == confirm_event_gen) {
                        return;
                    }
                    if matches!(st.log.last_recorded_of(&id), Some((SubagentLiveState::WaitingApproval | SubagentLiveState::WaitingQuestion, _))) {
                        st.log.reset_child_dedupe(&id);
                    }
                    if let Some(live) = st.live.get_mut(&id) {
                        live.unconfirmed = false;
                        live.confirm_in_flight = None;
                        live.pending_handoff = false;
                        live.handoff_failures = 0;
                    }
                }
                service.tell(&id, SubagentLiveState::Working, None);
                service.changed.notify_waiters();
                return;
            }
            if file_turn {
                {
                    let mut st = service.lock();
                    if st.frozen {
                        return;
                    }
                    let Some(live) = st.live.get_mut(&id) else { return };
                    if live.check_gen != generation || live.event_gen != confirm_event_gen || live.exit_code.is_some() {
                        return;
                    }
                    live.held_until = (!watched).then(|| now_unix_ms() + state::TURN_ON_LOOK_MS);
                    live.seen_working = true;
                    live.unconfirmed = false;
                    if let Some(given) = live.expects.filter(|x| again.expected == Some(x.seq)) {
                        live.answers = Some(given.cursor);
                        live.expects = None;
                    }
                    // Publish the evidence under the same generation check.
                    service.tell_locked(&mut st, &id, SubagentLiveState::Working, None, codex_turn);
                }
                if !watched {
                    // No known path yet or no inotify slot available.
                    tokio::time::sleep(Duration::from_millis(state::TURN_ON_LOOK_MS)).await;
                    if !service.lock().frozen {
                        drop(confirm_guard);
                        service.poke(&id);
                    }
                }
                return;
            }
            if matches!(state, SubagentLiveState::Idle | SubagentLiveState::Done) {
                let written = written_turn(&entry, info);
                let mut st = service.lock();
                if st.frozen {
                    return;
                }
                let Some(live) = st.live.get_mut(&id) else { return };
                match state::rest_now(now_unix_ms(), live.expects, written) {
                    state::Rest::Kept { until_ms } => {
                        live.held_until = Some(until_ms);
                        if !std::mem::replace(&mut live.relook, true) {
                            let (service, id) = (service.clone(), id.clone());
                            let wait = until_ms.saturating_sub(now_unix_ms()).clamp(50, 1000);
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(wait)).await;
                                if service.lock().frozen {
                                    return;
                                }
                                if let Some(live) = service.lock().live.get_mut(&id) {
                                    live.relook = false;
                                }
                                service.poke(&id);
                            });
                        }
                        return;
                    }
                    state::Rest::Told { answered } => {
                        if let Some(cursor) = answered {
                            (live.answers, live.expects, live.seen_working) = (Some(cursor), None, true);
                        }
                        live.held_until = None;
                    }
                }
            }
            // Showing-scoped list suppression (no wall-clock expiry), and
            // require a clear foreground (no staying/pending survey overlay!).
            let list_skipped = again.cls.approval.as_ref().is_some_and(|ap| service.lock().live.get(&id).is_some_and(|l| l.list_skip.is_some_and(|skip| skip.matches(ap))));
            if state == SubagentLiveState::WaitingApproval
                && !list_skipped
                && !again.survey
                && !again.survey_pending
                && let Some(ap) = &again.cls.approval
                && let Some(box_key_for_list) = again_box.as_deref().filter(|bk| service.box_still_unanswered(&id, bk))
                && let Some(asked) = service.list_allows(&id, ap, ListReply::Automatic)
            {
                // Track in-flight `--by-list` approval under `st.doing` so
                // handover drain waits for it and retirement/freeze never lets
                // a detached confirmation task type into a PTY or write
                // `answers.jsonl` across the final snapshot.
                struct DoingGuard {
                    service: Arc<Service>,
                }
                impl Drop for DoingGuard {
                    fn drop(&mut self) {
                        {
                            let mut st = self.service.lock();
                            st.doing = st.doing.saturating_sub(1);
                        }
                        self.service.idle.notify_one();
                    }
                }
                let admitted = {
                    let mut st = service.lock();
                    if st.retiring || st.frozen {
                        false
                    } else {
                        st.doing += 1;
                        true
                    }
                };
                if !admitted {
                    return;
                }
                let _doing = DoingGuard { service: service.clone() };
                let from = super::ops::Caller { session: Some(entry.session_id.clone()), window: None, window_from_block: false, block: None, child: None };
                let args = vec![json!(id.clone()), json!("--once"), json!("--by-list"), json!("--box"), json!(box_key_for_list), json!("--json")];
                let answered = service.approve_from(&json!({ "args": args }), &from, ListReply::Automatic).await;
                if answered.ok {
                    if let Some(live) = service.lock().live.get_mut(&id) {
                        live.unconfirmed = false;
                        live.pending_handoff = false;
                    }
                    service.leave_given(&id, &asked);
                    return;
                }
                if answered.data["dismissed"] == false {
                    logged!("olo agents: {id} asked leave its list allows and couldn't be answered ({}): it is asked as any other", answered.stderr.trim());
                    return;
                }
                if !service.box_still_unanswered(&id, box_key_for_list) {
                    return;
                }
                logged!("olo agents: {id} asked leave its list allows and couldn't be answered ({}): it is asked as any other", answered.stderr.trim());
            }
            let dedupe = if state == SubagentLiveState::WaitingApproval
                && let Some(lb) = again.boxed.as_ref()
            {
                // Generation-independent dedupe (`b{n}-{hash}`) prevents a
                // service crash/restart from re-emitting an already-reported
                // standing box while `approval["box"]` (`b{n}-g{gen}-{hash}`)
                // still uniquely binds every `--box` / `ToldGrant` token to
                // this service generation!
                lb.dedupe_key()
            } else if state == SubagentLiveState::Done
                && tx == Some("done")
                && entry.cli == olo_rex_link::agents::AgentCli::Codex
                && let Some(turn) = info.and_then(|v| v["codex_turn"].as_str())
            {
                // Two manual turns can give the same answer or both
                // finish silently, without a new send cursor.
                format!("codex:{turn}")
            } else if !key.is_empty() {
                key
            } else if state == SubagentLiveState::WaitingQuestion {
                transcript_question_key(info, turn_ms)
            } else if let Some(message) = &last_message {
                use std::hash::{Hash as _, Hasher as _};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                message.hash(&mut h);
                format!("msg:{:x}", h.finish())
            } else {
                format!("scr:{:x}", olo_agent_screen::fingerprint(&again.screen))
            };
            let mut event = service.event_of(&entry, state, summary_of(state, &again.cls, info), dedupe);
            // (Of a box that couldn't be read, its question and its rows
            // are what there is to tell: the agent's last message, from
            // before the box, read as its progress to whoever was told.)
            event.last_message = if again.cls.approval_fragment { None } else { last_message };
            event.approval = approval;
            event.error = super::ops::error_words(state, error, &again.screen);
            if state == SubagentLiveState::Error
                && let Some(why) = &event.error
            {
                event.summary = Some(why.clone());
            }
            event.tail = tail_of(&again.screen, 10);
            // (Followers are told what the event says, its question from the
            // conversation's file where the screen is at rest: never the
            // screen's own "at prompt". Astra and Neon, round 1.)
            let told = event.summary.clone();
            if service.record_confirmed(&id, generation, confirm_event_gen, &again.cls, again.boxed.as_ref(), event).is_some() {
                service.tell(&id, state, told.clone());
                if entry.is_shared_minder() {
                    if state == SubagentLiveState::Error {
                        let how = told.as_deref().unwrap_or("API error");
                        service.release_minded_on_error(&entry, how);
                    } else if service.lock().unhealthy_minders.remove(&entry.id) {
                        service.saved();
                    }
                }
            }
        });
        if let Some(live) = self.lock().live.get_mut(id) {
            live.tasks.retain(|h| !h.is_finished());
            live.tasks.push(task.abort_handle());
        } else {
            task.abort();
        }
    }

    /// Watches a live child using TWO independent cooperating tasks:
    /// 1. Stream reader: pumps `stream.next()` without EVER calling `transition()`
    ///    inline, incrementing `out_seq` and notifying `output_notify.notify_waiters()`
    ///    immediately so dismissal waits (`screen_under_survey`, `approve`,
    ///    `trust_at_start`, `send`) wake with zero polling and zero deadlock.
    /// 2. Transition runner: debounces output (`QUIET`/`AT_MOST`) and wakes on
    ///    `poke`, calling `transition()` independently of stream consumption.
    pub fn watch_child(self: &Arc<Self>, entry: &NativeSubagent) {
        let (service, entry) = (self.clone(), entry.clone());
        let (poke, output_notify) = {
            let mut st = self.lock();
            let live = st.live.entry(entry.id.clone()).or_insert_with(Live::new);
            for old in live.tasks.drain(..) {
                old.abort();
            }
            (live.poke.clone(), live.output_notify.clone())
        };
        let id = entry.id.clone();
        // A pruned program can leave one read in flight. Its notifications
        // belong to that registration even when another takes the same ID.
        let watcher = output_notify.clone();

        // Task 1: Stream reader (never blocks on `transition()`).
        let (svc_stream, ent_stream, out_n_stream, poke_stream) = (service.clone(), entry.clone(), output_notify.clone(), poke.clone());
        let stream_task = tokio::spawn(async move {
            svc_stream.learn(&ent_stream).await;
            let mut retry = Duration::from_millis(250);
            loop {
                // Astra #4: Ensure `session.attach` succeeded before opening the
                // block stream (and re-attach on reconnect after a transient
                // failure) so a child kept live during reconcile is never
                // permanently stranded without streams or block events!
                if !svc_stream.lock().sessions.get(&ent_stream.session_id).is_some_and(|s| s.attached) && svc_stream.attach(&ent_stream.session_id).await.is_err() {
                    // (An error's code ends no child: only its tab seen
                    // to be gone does, by a whole view of its session, or
                    // by the list where the view says the session is
                    // missing. `anchor_presence` is that rule. BUG-17.)
                    if matches!(svc_stream.anchor_presence(&ent_stream).await, TabPresence::Gone) {
                        svc_stream.exit(&ent_stream, None);
                        return;
                    }
                    tokio::time::sleep(retry).await;
                    retry = (retry * 2).min(Duration::from_secs(30));
                    continue;
                }
                let mut stream = match svc_stream.rex.stream(&ent_stream.session_id, &ent_stream.block_id).await {
                    Ok(stream) => stream,
                    // (The same: a "not found" from the stream's own request
                    // (its data ticket's, generic) is no proof its tab went.)
                    Err(_) => {
                        if matches!(svc_stream.anchor_presence(&ent_stream).await, TabPresence::Gone) {
                            svc_stream.exit(&ent_stream, None);
                            return;
                        }
                        if let Some(s) = svc_stream.lock().sessions.get_mut(&ent_stream.session_id) {
                            s.attached = false;
                        }
                        tokio::time::sleep(retry).await;
                        retry = (retry * 2).min(Duration::from_secs(30));
                        continue;
                    }
                };
                retry = Duration::from_millis(250);
                // Mark stream connected and wake all waiters + initial transition.
                if let Some(live) = svc_stream.lock().live.get_mut(&ent_stream.id).filter(|l| Arc::ptr_eq(&l.output_notify, &out_n_stream)) {
                    live.stream_connected = true;
                    live.stream_gen = live.stream_gen.wrapping_add(1);
                    live.out_seq += 1;
                }
                out_n_stream.notify_waiters();
                svc_stream.notify_child_state(&ent_stream.id);
                poke_stream.notify_one();
                loop {
                    match stream.next().await {
                        Said::Output(_) => {
                            if let Some(live) = svc_stream.lock().live.get_mut(&ent_stream.id).filter(|l| Arc::ptr_eq(&l.output_notify, &out_n_stream)) {
                                live.out_seq += 1;
                                live.last_output_at = now_unix_ms();
                            }
                            out_n_stream.notify_waiters();
                        }
                        Said::Exited(code) => {
                            svc_stream.exit(&ent_stream, Some(code));
                            // (Its tab may stay: watched until it closes.)
                        }
                        Said::Resized { rows } => {
                            if let Some(live) = svc_stream.lock().live.get_mut(&ent_stream.id).filter(|l| Arc::ptr_eq(&l.output_notify, &out_n_stream)) {
                                live.rows = rows;
                                live.read = None;
                                live.out_seq += 1;
                            }
                            out_n_stream.notify_waiters();
                        }
                        Said::Closed => {
                            if let Some(live) = svc_stream.lock().live.get_mut(&ent_stream.id).filter(|l| Arc::ptr_eq(&l.output_notify, &out_n_stream)) {
                                live.stream_connected = false;
                                live.stream_gen = live.stream_gen.wrapping_add(1);
                            }
                            // Wake all wait loops immediately on disconnect so
                            // they arm their 250 ms fallback instead of waiting
                            // indefinitely on a dead stream!
                            out_n_stream.notify_waiters();
                            svc_stream.notify_child_state(&ent_stream.id);
                            break;
                        }
                    }
                }
                if matches!(svc_stream.anchor_presence(&ent_stream).await, TabPresence::Gone) {
                    svc_stream.exit(&ent_stream, None);
                    return;
                }
                tokio::time::sleep(retry).await;
            }
        });

        // Task 2: Transition runner (debounced output + immediate `poke`).
        let (svc_tx, id_tx, out_n_tx, poke_tx) = (service.clone(), id.clone(), output_notify, poke);
        let transition_task = tokio::spawn(async move {
            let mut last_seen = svc_tx.out_seq(&id_tx);
            let mut unread: Option<(tokio::time::Instant, tokio::time::Instant)> = None;
            loop {
                if !svc_tx.lock().live.contains_key(&id_tx) {
                    return;
                }
                let out_wait = out_n_tx.notified();
                tokio::pin!(out_wait);
                out_wait.as_mut().enable();
                let poke_wait = poke_tx.notified();
                tokio::pin!(poke_wait);
                poke_wait.as_mut().enable();
                let cur = svc_tx.out_seq(&id_tx);
                if cur != last_seen {
                    last_seen = cur;
                    let now = tokio::time::Instant::now();
                    unread = Some((unread.map_or(now, |(first, _)| first), now));
                    continue;
                }
                let (quiet, at_most) = svc_tx.transition_cadence(&id_tx);
                let due = unread.map(|(first, last)| (last + quiet).min(first + at_most));
                tokio::select! {
                    _ = out_wait => {}
                    _ = async { tokio::time::sleep_until(due.unwrap_or_else(tokio::time::Instant::now)).await }, if due.is_some() => {
                        unread = None;
                        svc_tx.transition(&id_tx).await;
                    }
                    _ = poke_wait => {
                        unread = None;
                        svc_tx.transition(&id_tx).await;
                    }
                }
            }
        });

        if let Some(live) = self.lock().live.get_mut(&id).filter(|l| Arc::ptr_eq(&l.output_notify, &watcher)) {
            live.tasks.push(stream_task.abort_handle());
            live.tasks.push(transition_task.abort_handle());
        } else {
            stream_task.abort();
            transition_task.abort();
        }
    }

    /// Output debounce cadence for child `id`: uses the slower
    /// [`WORKING_QUIET`]/[`WORKING_AT_MOST`] pair only once the child is
    /// confirmed steadily [`SubagentLiveState::Working`] with no pending
    /// transition, approval box, prompt handoff, trust window, or survey.
    fn transition_cadence(&self, id: &str) -> (Duration, Duration) {
        let steady = {
            let st = self.lock();
            st.live.get(id).is_some_and(|l| {
                l.committed
                    && l.last_state == Some(SubagentLiveState::Working)
                    && l.seen_working
                    && !l.unconfirmed
                    && !l.pending_handoff
                    && !l.adopted_pending
                    && l.confirm_in_flight.is_none()
                    && l.box_now.is_none()
                    && l.expects.is_none()
                    && l.held_until.is_none()
                    && l.trust.as_ref().is_none_or(|t| Instant::now() >= t.until)
                    && matches!(l.survey, SurveyState::Idle | SurveyState::Stays)
            })
        };
        if steady { (WORKING_QUIET, WORKING_AT_MOST) } else { (QUIET, AT_MOST) }
    }

    async fn anchor_presence(&self, entry: &NativeSubagent) -> TabPresence {
        self.inventory_presence(&entry.session_id, |s| s.has_anchor(entry)).await
    }

    pub(super) async fn window_presence(&self, entry: &NativeSubagent) -> TabPresence {
        self.inventory_presence(&entry.session_id, |s| s.windows.contains(&entry.window_id)).await
    }

    /// Whether `session` is certainly gone: the server's own list, read
    /// now, doesn't hold it. A list that can't be read proves nothing.
    async fn session_certainly_gone(&self, session: &str) -> bool {
        matches!(self.session_ids().await, Ok(ids) if !ids.iter().any(|s| s == session))
    }

    async fn inventory_presence(&self, session: &str, present: impl Fn(&Sess) -> bool) -> TabPresence {
        match self.read_inventory(session).await {
            Ok(inventory) if present(&inventory) => TabPresence::Present,
            // (Not there, in a reading that may have been asked before
            // its tab was moved back and answered after: a reading from
            // before a move ended a live child. Read once more, asked
            // now; gone where that agrees. Astra, BUG-17.)
            Ok(_) => match self.read_inventory(session).await {
                Ok(again) if present(&again) => TabPresence::Present,
                Ok(_) => TabPresence::Gone,
                Err(e) if session_missing(&e) && self.session_certainly_gone(session).await => TabPresence::Gone,
                Err(e) => TabPresence::Unknown(e.to_string()),
            },
            // (A session the server says it doesn't have is gone only if
            // the list agrees: a view error alone proves nothing.)
            Err(e) if session_missing(&e) || matches!(&e, RexErr::Api { code, .. } if code == "bad_request") => match self.session_ids().await {
                Ok(ids) if !ids.iter().any(|s| s == session) => TabPresence::Gone,
                Ok(_) => TabPresence::Unknown("session.view rejected a listed session id".into()),
                Err(e2) => TabPresence::Unknown(e2.to_string()),
            },
            Err(e) => TabPresence::Unknown(e.to_string()),
        }
    }

    /// What a child's terminal is: its process, its size, what its
    /// program has said of itself.
    async fn learn(self: &Arc<Self>, entry: &NativeSubagent) {
        let said_before = self.lock().live.get(&entry.id).map_or(0, |l| l.status_seq);
        let (process, size, status) = tokio::join!(
            self.rex.terminal(&entry.session_id, &entry.block_id, "process", json!({})),
            self.rex.terminal(&entry.session_id, &entry.block_id, "size", json!({})),
            self.rex.terminal(&entry.session_id, &entry.block_id, "program_status", json!({})),
        );
        let exit_code = process.as_ref().ok().and_then(|p| p["last_exit"]["exit_code"].as_i64()).map(|c| c as i32);
        {
            let mut st = self.lock();
            if !st.has_start(entry) {
                return;
            }
            let Some(live) = st.live.get_mut(&entry.id) else { return };
            if let Ok(p) = &process {
                live.pid = p["child"]["pid"].as_i64().or_else(|| p["foreground"]["pid"].as_i64()).map(|p| p as i32).filter(|p| *p > 0).or(live.pid);
            }
            if let Ok(s) = &size {
                live.rows = s["rows"].as_u64().unwrap_or(0) as u16;
            }
            // (Its records as they stood when asked. A word of its own
            // that came while the three were asked is newer than that:
            // "done", come between, was written over with the "working"
            // of the asking, and a still terminal stayed at work. A code
            // review, 2026-11-27.)
            if let Ok(s) = &status
                && live.status_seq == said_before
            {
                live.statuses = s["records"].as_array().into_iter().flatten().filter_map(|r| Live::program_status(entry.cli, r["id"].as_str().unwrap_or_default(), r)).collect();
                live.reported |= !live.statuses.is_empty();
            }
        }
        if let Some(code) = exit_code {
            self.exit(entry, Some(code));
        }
    }

    // ---- What the server says unasked ----

    async fn on_event(self: &Arc<Self>, event: Event) {
        if self.lock().frozen {
            return;
        }
        match event {
            // A program of this host connected (a `rex` command; a
            // client that stays, too): who it is, kept for as long as it
            // is connected (`client_disconnected`), for the panes it
            // makes (`block_owner_changed`).
            Event::Made { session, client, maker } => {
                let mut st = self.lock();
                let now = Instant::now();
                st.made.retain(|_, (at, _)| now.duration_since(*at) < MAKER_KEPT);
                st.new_windows.retain(|_, (at, _)| now.duration_since(*at) < MAKER_KEPT);
                // (Never without bound, should a going be missed: the oldest go.)
                if st.makers.len() >= MAKERS_MOST
                    && let Some(oldest) = st.makers.iter().min_by_key(|(_, (at, _))| *at).map(|(key, _)| key.clone())
                {
                    st.makers.remove(&oldest);
                }
                st.makers.insert((session, client), (now, Arc::new(maker)));
            }
            // (Said and nothing more: where a tab is at the top level
            // that an agent made, this line at its time is why.)
            Event::Unread { session, pid } => {
                logged!("olo agents: a program that connected to {session} (pid {pid}) had gone before it could be read: if it made a tab, that tab stays at the top level");
            }
            Event::Session { session, kind, payload } => {
                {
                    let mut st = self.lock();
                    if !st.server_sessions.contains(&session) {
                        st.server_sessions.insert(session.clone());
                    }
                    if kind != "block_event"
                        && let Some(owner) = self.rex.creation_owner.as_deref()
                        && let Some(sess) = st.sessions.get_mut(&session)
                    {
                        sess.observe_creation(owner, &kind, &payload);
                    }
                }
                let child_of = |st: &State, window: Option<&str>, block: Option<&str>| {
                    st.reg
                        .entries
                        .iter()
                        .rev()
                        .find(|e| e.session_id == session && st.live.contains_key(&e.id) && (window.is_some_and(|w| e.window_id == w) || block.is_some_and(|b| e.block_id == b)))
                        .cloned()
                };
                match kind.as_str() {
                    "window_closed" | "block_closed" => {
                        let (entry, closed) = {
                            let mut st = self.lock();
                            if let Some(sess) = st.sessions.get_mut(&session) {
                                sess.invalidate();
                            }
                            // (A tab an agent made: its record goes, and
                            // what stood under it moves to its parent.)
                            let closed = match payload["window_id"].as_str().filter(|_| kind == "window_closed") {
                                Some(window) => {
                                    st.new_windows.remove(&(session.clone(), window.to_owned()));
                                    st.reg.close_tab(HOST, &session, window)
                                }
                                None => None,
                            };
                            (child_of(&st, payload["window_id"].as_str(), payload["block_id"].as_str()), closed)
                        };
                        if let Some((tab, children, tabs)) = closed {
                            self.tabs_closed((vec![tab], children, tabs));
                        }
                        if let Some(entry) = entry {
                            self.exit(&entry, None);
                        }
                    }
                    "window_created" | "block_created" | "session_view_changed" | "active_window_changed" => {
                        let waits = {
                            let mut st = self.lock();
                            if let Some(sess) = st.sessions.get_mut(&session) {
                                sess.invalidate();
                            }
                            if kind == "window_created"
                                && let Some(window) = payload["window_id"].as_str()
                            {
                                st.new_windows.insert((session.clone(), window.to_owned()), (Instant::now(), payload["label"].as_str().unwrap_or_default().to_owned()));
                            }
                            // (A pane whose maker is known waits for its
                            // tab: placed once the session shows both.
                            // Not for long: one made in a tab that was
                            // there before, a split, never meets a new
                            // tab, and would have the session read again
                            // at each of its changes.)
                            st.made.retain(|_, (at, _)| at.elapsed() < MAKER_KEPT);
                            kind != "active_window_changed" && st.made.keys().any(|(s, _)| *s == session)
                        };
                        if waits {
                            self.place_made_soon(&session);
                        }
                    }
                    // The pane a `rex` command made is its maker's.
                    "block_owner_changed" => {
                        if payload["reason"].as_str() == Some("create")
                            && let Some(block) = payload["block_id"].as_str()
                            && let Some(owner) = payload["owner"].as_str().or_else(|| payload["owner"]["client_id"].as_str())
                        {
                            let known = {
                                let mut st = self.lock();
                                let maker = st.makers.get(&(session.clone(), owner.to_owned())).map(|(_, maker)| maker.clone());
                                match maker {
                                    Some(maker) => st.made.insert((session.clone(), block.to_owned()), (Instant::now(), maker)).is_none(),
                                    None => false,
                                }
                            };
                            if known {
                                self.place_made_soon(&session);
                            }
                        }
                    }
                    "client_disconnected" => {
                        if let Some(client) = payload["client_id"].as_str() {
                            self.lock().makers.remove(&(session.clone(), client.to_owned()));
                        }
                    }
                    // A tab an agent made, renamed: its title is its label
                    // (ignoring Rex's default "Window <id>" placeholder).
                    "window_label_changed" => {
                        if let (Some(window), Some(label)) = (payload["window_id"].as_str(), payload["label"].as_str()) {
                            let renamed = {
                                let mut st = self.lock();
                                if let Some((_, was)) = st.new_windows.get_mut(&(session.clone(), window.to_owned())) {
                                    *was = label.to_owned();
                                }
                                explicit_label(label, window).and_then(|explicit| {
                                    st.reg.tabs.iter_mut().find(|t| t.session_id == session && t.window_id == window && t.title != explicit).map(|t| {
                                        t.title = explicit.to_owned();
                                        t.id.clone()
                                    })
                                })
                            };
                            if let Some(id) = renamed {
                                self.tell_tab(&id);
                                self.saved();
                            }
                        }
                    }
                    "block_event" => {
                        let name = payload["event"].as_str().or_else(|| payload["name"].as_str()).unwrap_or_default();
                        let Some(entry) = child_of(&self.lock(), None, payload["block_id"].as_str()) else { return };
                        let (id, cli) = (&entry.id, entry.cli);
                        let inner = if payload["payload"].is_null() { &payload["data"] } else { &payload["payload"] };
                        match name {
                            "program_status_changed" => {
                                let name = inner["id"].as_str().unwrap_or_default();
                                let said = Live::program_status(cli, name, &inner["record"]);
                                let (before, after) = {
                                    let mut st = self.lock();
                                    let Some(live) = st.live.get_mut(id) else { return };
                                    let before = live.activity();
                                    live.reported |= said.is_some();
                                    live.status_seq += 1;
                                    match (live.statuses.iter().position(|(key, _, _)| key == name), said) {
                                        (Some(i), Some(value)) => live.statuses[i] = value,
                                        (None, Some(value)) => live.statuses.push(value),
                                        (Some(i), None) => {
                                            live.statuses.remove(i);
                                        }
                                        (None, None) => {}
                                    }
                                    (before, live.activity())
                                };
                                // A new error can replace the old one without any terminal output.
                                // Other changes to the wording can wait for the next read.
                                if before.0 != after.0 || (after.0 == Activity::Error && before.1 != after.1) {
                                    self.poke(id);
                                }
                            }
                            "program_status_removed" => {
                                let gone: Vec<&str> = inner["ids"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                                if let Some(live) = self.lock().live.get_mut(id) {
                                    live.statuses.retain(|(name, _, _)| !gone.contains(&name.as_str()));
                                    live.reported |= cli != olo_rex_link::agents::AgentCli::Codex || gone.iter().any(|id| matches!(*id, "" | "default" | "codex"));
                                    live.status_seq += 1;
                                }
                                self.poke(id);
                            }
                            "process_changed" => {
                                let service = self.clone();
                                tokio::spawn(async move {
                                    let Ok(p) = service.rex.terminal(&entry.session_id, &entry.block_id, "process", json!({})).await else { return };
                                    {
                                        let mut st = service.lock();
                                        if !st.has_start(&entry) {
                                            return;
                                        }
                                        let Some(live) = st.live.get_mut(&entry.id) else { return };
                                        live.pid = p["child"]["pid"].as_i64().or_else(|| p["foreground"]["pid"].as_i64()).map(|p| p as i32).filter(|p| *p > 0).or(live.pid);
                                    }
                                    match p["last_exit"]["exit_code"].as_i64() {
                                        Some(code) => service.exit(&entry, Some(code as i32)),
                                        None => service.poke(&entry.id),
                                    }
                                });
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            Event::Server { kind, payload } => {
                if kind == "session_created"
                    && let Some(session) = payload["session"]["session_id"].as_str().or_else(|| payload["session_id"].as_str())
                {
                    self.lock().server_sessions.insert(session.to_owned());
                }
                if kind == "session_destroyed"
                    && let Some(session) = payload["session_id"].as_str()
                {
                    let (entries, tabs): (Vec<_>, Vec<String>) = {
                        let mut st = self.lock();
                        st.sessions.remove(session);
                        st.server_sessions.remove(session);
                        st.makers.retain(|(s, _), _| s != session);
                        st.made.retain(|(s, _), _| s != session);
                        st.new_windows.retain(|(s, _), _| s != session);
                        // (The tabs agents made in it went with it.)
                        let tabs = st.reg.tabs.iter().filter(|t| t.session_id == session).map(|t| t.id.clone()).collect();
                        st.reg.tabs.retain(|t| t.session_id != session);
                        (st.reg.entries.iter().filter(|e| e.session_id == session && e.exited_at.is_none()).cloned().collect(), tabs)
                    };
                    if !tabs.is_empty() {
                        for id in tabs {
                            self.said(Frame::Gone { id });
                        }
                        self.saved();
                    }
                    for entry in entries {
                        self.exit(&entry, None);
                    }
                    // (With its last session gone, nothing is left to wait for.)
                    self.idle.notify_one();
                }
            }
            Event::Closed(_) => {}
        }
    }

    // ---- The tabs agents make themselves ----

    /// [`Self::place_made`], off the thread that takes the server's
    /// events.
    fn place_made_soon(self: &Arc<Self>, session: &str) {
        let (service, session) = (self.clone(), session.to_owned());
        tokio::spawn(async move { service.place_made(&session).await });
    }

    /// Places the tabs of `session` whose makers are known under the
    /// tabs they were made from (`maker`): each pane a `rex` command made
    /// (`made`) that the session now shows in a tab the server made a
    /// moment ago (`new_windows`; a pane made in an older tab is a split
    /// of that tab, and no tab of its own). One with no parent to be
    /// found stays where the server put it, at the top level.
    async fn place_made(self: &Arc<Self>, session: &str) {
        if self.seen(session).await.is_err() {
            return;
        }
        let ready: Vec<(String, String, String, Arc<Maker>)> = {
            let mut st = self.lock();
            if st.frozen {
                return;
            }
            let Some(sess) = st.sessions.get(session) else { return };
            let ready: Vec<_> = st
                .made
                .iter()
                .filter(|((of, _), _)| of == session)
                .filter_map(|((_, block), (_, maker))| {
                    let window = sess.blocks.get(block)?;
                    let (_, label) = st.new_windows.get(&(session.to_owned(), window.clone()))?;
                    Some((block.clone(), window.clone(), label.clone(), maker.clone()))
                })
                .collect();
            for (block, window, ..) in &ready {
                st.made.remove(&(session.to_owned(), block.clone()));
                st.new_windows.remove(&(session.to_owned(), window.clone()));
            }
            ready
        };
        for (block, window, label, maker) in ready {
            // (The service's own child's tab, or one placed already.)
            if self.lock().reg.is_placed(HOST, session, &window) {
                continue;
            }
            let Some((parent_window, parent_block, why)) = self.parent_of_maker(session, &maker).await else {
                logged!("olo agents: a tab made in {session} ({window}) stays at the top level: no agent's here made it (pid {})", maker.chain[0].pid);
                continue;
            };
            if parent_window == window {
                continue;
            }
            let title = match explicit_label(&label, &window) {
                Some(explicit) => explicit.to_owned(),
                None => self.rex.terminal(session, &block, "process", json!({})).await.ok().map(|p| placed_tab_title(&p)).unwrap_or_default(),
            };
            let mut tab = NativeSubagent {
                id: String::new(),
                name: None,
                host_key: HOST.to_owned(),
                session_id: session.to_owned(),
                window_id: window.clone(),
                block_id: block,
                parent_window_id: parent_window.clone(),
                parent_block_id: parent_block,
                cli: olo_rex_link::agents::AgentCli::Command,
                model: String::new(),
                effort: String::new(),
                title,
                role: None,
                cwd: None,
                resume_id: None,
                cli_session_id: None,
                transcript_path: None,
                // (What its maker could ask of the desktop from a tab it
                // made was never the service's to narrow: as it was.)
                desktop_policy: olo_rex_link::agents::DesktopPolicy::Inherit,
                stream_mode: false,
                started_at: now_unix_ms() as i64,
                exited_at: None,
                exit_code: None,
                last_pid: None,
                created_rev: 0,
                seen_live: true,
                exited_by_sync: false,
                session_confidence: None,
                add_dirs: Vec::new(),
                command: Vec::new(),
                minds: None,
                minded_by: None,
                shared_minder: false,
                tab: true,
            };
            // Placed where the session, as the server has it now, still
            // has both tabs: read again where something was said to
            // change while its parent was looked for (it may have closed).
            let mut placed = false;
            // (Why not, where it isn't: said in the log, so that a tab
            // at the top level is never without its reason.)
            let mut why_not = "its session couldn't be read";
            for _ in 0..3 {
                if self.seen(session).await.is_err() {
                    break;
                }
                let mut st = self.lock();
                if st.frozen {
                    return;
                }
                let Some(sess) = st.sessions.get(session) else {
                    why_not = "its session is gone";
                    break;
                };
                if !sess.fresh {
                    why_not = "its session went on changing while it was read";
                    continue;
                }
                if sess.windows.contains(&window) && sess.windows.contains(&parent_window) {
                    tab.id = loop {
                        let id = olo_rex_link::agents::new_tab_id();
                        if !st.reg.tabs.iter().any(|t| t.id == id) {
                            break id;
                        }
                    };
                    placed = st.reg.place_tab(tab.clone());
                    why_not = "it has a place already, or its parent stands under it";
                } else {
                    why_not = "it, or the tab it was made from, has closed";
                }
                break;
            }
            if placed {
                self.saved();
                self.tell_tab(&tab.id);
                logged!("olo agents: a tab made in {session} ({window}) is under {parent_window}: {why}");
            } else {
                logged!("olo agents: a tab made in {session} ({window}) is not placed under {parent_window}: {why_not}");
            }
        }
    }

    /// The tab a maker's tab goes under (its window and the pane it was
    /// made from, and why, for the log), by who the maker is (`maker`):
    /// the child of this service whose program is of its family; else
    /// the pane its `REX_BLOCK` names, where that pane's own program is
    /// of its family and either an agent is too (between the two) or the
    /// pane's tab has a place under another itself; else the Codex child
    /// whose conversation its `CODEX_THREAD_ID` names. None for anybody
    /// else's (a person's own shell: the tab is theirs, at the top
    /// level).
    async fn parent_of_maker(self: &Arc<Self>, session: &str, maker: &Arc<Maker>) -> Option<(String, Option<String>, &'static str)> {
        {
            let st = self.lock();
            for kin in &maker.chain {
                if let Some(e) = st.reg.entries.iter().rev().find(|e| e.exited_at.is_none() && st.live.get(&e.id).is_some_and(|l| l.pid == Some(kin.pid))) {
                    // (A child of another session's: no tab of this one's is under it.)
                    return (e.session_id == session).then(|| (e.window_id.clone(), Some(e.block_id.clone()), "a child's command made it"));
                }
            }
        }
        if let Some(named) = maker.block.as_deref() {
            let at = {
                let st = self.lock();
                st.sessions.get(session).and_then(|sess| {
                    let bare = named.trim_start_matches("block:");
                    [named.to_owned(), format!("block:{bare}"), bare.to_owned()].into_iter().find_map(|block| sess.blocks.get(&block).map(|window| (block, window.clone())))
                })
            };
            if let Some((block, window)) = at
                && let Ok(p) = self.rex.terminal(session, &block, "process", json!({})).await
                && let Some(pid) = p["child"]["pid"].as_i64().and_then(|pid| i32::try_from(pid).ok())
                && maker.has(pid)
            {
                if self.lock().reg.is_placed(HOST, session, &window) {
                    return Some((window, Some(block), "made from a tab that has a place itself"));
                }
                let family = maker.clone();
                return tokio::task::spawn_blocking(move || family.agent_within(pid)).await.unwrap_or(false).then_some((window, Some(block), "an agent's command made it, from its pane"));
            }
        }
        let thread = maker.codex_thread.as_deref()?;
        let st = self.lock();
        st.reg
            .entries
            .iter()
            .rev()
            .find(|e| e.exited_at.is_none() && e.session_id == session && e.cli == olo_rex_link::agents::AgentCli::Codex && e.effective_session_id() == Some(thread))
            .map(|e| (e.window_id.clone(), Some(e.block_id.clone()), "a Codex child's command made it"))
    }

    /// The tabs agents made, as the service before this one wrote them
    /// down: those the server still has stay where they were placed; one
    /// whose session is gone, or whose tab its session no longer has, is
    /// let go of (a session that can't be read keeps its own: gone is
    /// said only of what a reading shows gone).
    async fn tabs_kept(self: &Arc<Self>) {
        let of: HashSet<String> = self.lock().reg.tabs.iter().map(|t| t.session_id.clone()).collect();
        if of.is_empty() {
            return;
        }
        let Ok(live) = self.session_ids().await else { return };
        for session in of {
            if live.contains(&session) {
                let _ = self.refresh(&session).await;
            } else if self.session_certainly_gone(&session).await {
                let mut st = self.lock();
                st.reg.tabs.retain(|t| t.session_id != session);
                drop(st);
                self.saved();
            }
        }
    }

    /// A minder can outlive the helper that wrote its command. Only
    /// replace Olo's complete, executable template. A local edit, link
    /// or change of permissions must survive an upgrade untouched.
    fn refresh_minder_command(&self, id: &str, shared: bool, helper: &str) -> std::io::Result<()> {
        use olo_rex_link::agents::minder;
        use std::io::{Read as _, Write as _};
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
        use std::path::Path;

        if !Self::is_safe_child_id(id) {
            return Ok(());
        }
        let directory = |p: PathBuf| std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(p);
        let held = |d: &std::fs::File| PathBuf::from(format!("/proc/self/fd/{}", d.as_raw_fd()));
        let owner = std::fs::metadata(&self.paths.dir)?.uid();
        let minders = directory(self.paths.dir.join("minders"))?;
        let dir = directory(held(&minders).join(id))?;
        if minders.metadata()?.uid() != owner || dir.metadata()?.uid() != owner {
            return Ok(());
        }
        let command = held(&dir).join(minder::COMMAND);
        let read = || -> std::io::Result<Option<(u64, u64, String)>> {
            let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&command)?;
            let meta = f.metadata()?;
            if !meta.is_file() || meta.nlink() != 1 || meta.uid() != owner || meta.mode() & 0o7777 != 0o700 || meta.len() > 16384 {
                return Ok(None);
            }
            let mut text = String::new();
            f.take(16385).read_to_string(&mut text)?;
            Ok(Some((meta.dev(), meta.ino(), text)))
        };
        let Some(original) = read()? else { return Ok(()) };
        let Some(quoted) = original.2.lines().find_map(|line| line.strip_prefix("helper='")?.strip_suffix('\'')) else { return Ok(()) };
        let old = quoted.replace("'\\''", "'");
        let path = Path::new(&old);
        if !path.is_absolute() || !path.file_name().and_then(|name| name.to_str()).is_some_and(|name| name == "olo-rex-link" || name.starts_with("olo-rex-link-")) {
            return Ok(());
        }
        let generated = |program: &str| if shared { minder::multi_script(program) } else { minder::script(program, id) };
        let previous = generated(&old);
        // Before shared minders, the one-to-one command invoked the
        // ordinary send client, which also handled local file options.
        if original.2 != previous && (shared || original.2 != previous.replacen("agent mind-send", "agent send", 1)) {
            return Ok(());
        }
        let current = generated(helper);
        if current == original.2 {
            return Ok(());
        }
        let temp = held(&dir).join(format!(".mind.{}.tmp", self.incarnation));
        let mut out = std::fs::OpenOptions::new().write(true).mode(0o700).create_new(true).open(&temp)?;
        let result = (|| -> std::io::Result<bool> {
            out.write_all(current.as_bytes())?;
            out.set_permissions(std::fs::Permissions::from_mode(0o700))?;
            out.sync_all()?;
            drop(out);
            // A helper can be replaced during an upgrade. Check both
            // ends again before publishing a command the minder may
            // immediately run.
            let running = std::fs::metadata("/proc/self/exe")?;
            let file = std::fs::metadata(helper)?;
            if (file.dev(), file.ino()) != (running.dev(), running.ino()) || read()?.as_ref() != Some(&original) {
                return Ok(false);
            }
            std::fs::rename(&temp, &command)?;
            Ok(true)
        })();
        if !matches!(result, Ok(true)) {
            let _ = std::fs::remove_file(&temp);
        }
        result.map(|_| ())
    }

    /// What a new service does with what the last one wrote down: each
    /// child whose tab the server still has is watched again, and each
    /// whose tab is confirmed gone has exited (after a restart of the server
    /// every one has, and keeps its conversation's id to be taken up again).
    ///
    /// Keeps a running child when its anchor's presence is unknown.
    async fn reconcile(self: &Arc<Self>) -> Result<(), String> {
        let mine: Vec<NativeSubagent> = self.lock().reg.entries.iter().filter(|e| e.exited_at.is_none()).cloned().collect();
        let mut sessions: HashSet<String> = {
            let mut last_err = None;
            let mut found = None;
            for attempt in 0..3 {
                match self.session_ids().await {
                    Ok(ids) => {
                        found = Some(ids.into_iter().collect());
                        break;
                    }
                    Err(e) => {
                        last_err = Some(e);
                        if attempt < 2 {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                    }
                }
            }
            match found {
                Some(s) => s,
                None if mine.is_empty() => HashSet::new(),
                None => {
                    return Err(format!("couldn't verify live Rex sessions during reconcile: {}", last_err.map_or_else(|| "unknown error".into(), |e| e.to_string())));
                }
            }
        };
        let wanted: HashSet<String> = mine.iter().map(|e| e.session_id.clone()).filter(|s| sessions.contains(s)).collect();
        let mut unknown_sessions: HashSet<String> = HashSet::new();
        // (Only the decisions the reading is for: the children whose
        // anchor it found. The reading itself is in the cache.)
        let mut anchored: HashSet<String> = HashSet::new();
        for session in &wanted {
            let children: Vec<&NativeSubagent> = mine.iter().filter(|e| &e.session_id == session).collect();
            let mut got = None;
            for attempt in 0..3 {
                match self.refresh_saying(session, |s| children.iter().filter(|e| s.has_anchor(e)).map(|e| e.id.clone()).collect::<Vec<_>>()).await {
                    Ok(found) => {
                        got = Some(found);
                        break;
                    }
                    // (Gone only where the list, read again, agrees: the
                    // list just read named it, and a view's error alone
                    // proves nothing. It ended every running child of a
                    // session still there. Astra, BUG-17.)
                    Err(e) if session_missing(&e) => {
                        if self.session_certainly_gone(session).await {
                            sessions.remove(session);
                        }
                        break;
                    }
                    Err(_) if attempt < 2 => {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    Err(_) => break,
                }
            }
            match got {
                Some(found) => anchored.extend(found),
                None if sessions.contains(session) => {
                    unknown_sessions.insert(session.clone());
                }
                None => {}
            }
        }
        for entry in mine {
            let session_exists = sessions.contains(&entry.session_id);
            let session_unknown = unknown_sessions.contains(&entry.session_id);
            let there = anchored.contains(&entry.id);
            let keep_live = if session_unknown {
                true
            } else if session_exists && there {
                match self.attach(&entry.session_id).await {
                    Ok(()) => true,
                    // (Its view was just read and held this child: an
                    // attach that says the session is missing ends it only
                    // where the list agrees.)
                    Err(e) if session_missing(&e) && self.session_certainly_gone(&entry.session_id).await => false,
                    Err(e) => {
                        logged!("olo agents: reconcile attach failed transiently for {} ({}): keeping live and retrying via watcher", entry.id, e);
                        true
                    }
                }
            } else {
                false
            };
            if keep_live {
                // (One that a service before this rule left as its own: let go of now.)
                self.never_its_size(&entry).await;
                // Explicitly mark reconciled children as `adopted_pending = true`
                // (never inferred from wall-clock `started_at < began_ms`) so any
                // standing approval box or survey is suppressed from auto-answering
                // until resolved on an ordered, conclusive live frame.
                // Also: for ANY live minded child whose last recorded state was
                // `WaitingApproval` (whether `seen >= last_seq` OR `seen < last_seq`!),
                // reset its dedupe and arm `pending_handoff` so the new service
                // records a fresh event with this service's box key instead of
                // leaving an unread pre-handover approval stranded by `still_stands`!
                // For `WaitingQuestion`, reset dedupe when `seen >= last_seq`.
                {
                    let mut st = self.lock();
                    let mut live = Live::new();
                    live.adopted_pending = true;
                    live.saw_agent = st.reg.turns.contains_key(&entry.id)
                        || st
                            .log
                            .last_state_of(&entry.id)
                            .is_some_and(|ev| matches!(ev.state, SubagentLiveState::Idle | SubagentLiveState::Done | SubagentLiveState::Error | SubagentLiveState::WaitingApproval));
                    // Restore the last confirmed box number and content hash for an adopted
                    // child so a still-open box #2+ keeps its original `box:b{n}-{hash}`
                    // dedupe identity across handover while minting a fresh generation key
                    // (Astra R2 #5).
                    let logged = logged_box_of(&st.log, &entry.id);
                    live.restore_boxes(logged, st.reg.boxes.get(&entry.id).copied());
                    if entry.is_shared_minder() && st.log.last_state_of(&entry.id).is_some_and(|ev| ev.state == SubagentLiveState::Error) {
                        st.unhealthy_minders.insert(entry.id.clone());
                    }
                    // The turn it was in, as the service before last wrote
                    // of it: its end, told by this one, answers what that
                    // turn answered. (Begun anew, the end of a turn that
                    // spanned the handover answered nothing, and the `run`
                    // or `send --wait` that waited for it said "unanswered"
                    // of an agent that had answered: ShiftUp's lead,
                    // 2026-12-01, across the replacement at 10:41. BUG-49.)
                    // By what the service before wrote of it (`turns`, with
                    // the registry); else by its last event; else, for one
                    // that has rested at nothing yet (at work since its
                    // start: no event of its own), by the cursor as it
                    // stood when it was started, which is what its `start`
                    // was answered with. (A service from before `turns`
                    // writes none: the last two are for its children.)
                    live.answers = st.reg.turns.get(&entry.id).copied().or_else(|| match st.log.last_state_of(&entry.id) {
                        Some(ev) if ev.dedupe_key.starts_with("codex:") => None,
                        Some(ev) => ev.answers,
                        None => st.log.cursor_at(to_unix_ms(entry.started_at).max(0) as u64),
                    });
                    if let Some(&given) = st.reg.codex_prompts.get(&entry.id) {
                        live.codex_prompt = Some(CodexPrompt::new(given));
                        live.given = given.seq;
                        if live.answers != Some(given.cursor) {
                            live.expects = Some(given);
                        }
                    }
                    if let Some(minder_id) = st.reg.minder_of(&entry.id).map(|m| m.id.clone())
                        && let Some((last_state, last_seq)) = st.log.last_recorded_of(&entry.id)
                        && (last_state == SubagentLiveState::WaitingApproval
                            || (last_state == SubagentLiveState::WaitingQuestion && st.seen.get(&(minder_id, entry.id.clone())).copied().unwrap_or(0) >= last_seq))
                    {
                        st.log.reset_child_dedupe(&entry.id);
                        live.pending_handoff = true;
                    }
                    st.live.insert(entry.id.clone(), live);
                }
                self.watch_child(&entry);
            } else {
                self.lock().live.insert(entry.id.clone(), Live::new());
                self.exit(&entry, None);
            }
        }
        // Only anchored, live registry relationships identify commands
        // to refresh. A role label does not confer a minder's rights.
        let commands: Vec<_> = {
            let st = self.lock();
            st.reg
                .entries
                .iter()
                .filter(|m| m.exited_at.is_none() && m.host_key == HOST && anchored.contains(&m.id))
                .filter_map(|m| {
                    if m.is_shared_minder() {
                        return Some((m.id.clone(), true));
                    }
                    let id = m.minds.as_ref()?;
                    let worker = st.reg.entries.iter().find(|w| w.id == *id && w.host_key == HOST && w.session_id == m.session_id && w.exited_at.is_none())?;
                    (!m.shared_minder && anchored.contains(id) && worker.window_id == m.parent_window_id && st.reg.minder_of(id).is_some_and(|owner| owner.id == m.id)).then(|| (id.clone(), false))
                })
                .collect()
        };
        if !commands.is_empty() {
            let service = self.clone();
            let updated = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                let exe = std::env::current_exe()?;
                let Some(helper) = exe.to_str().filter(|s| !s.contains(['\n', '\r'])) else { return Ok(()) };
                for (id, shared) in commands {
                    if let Err(e) = service.refresh_minder_command(&id, shared, helper)
                        && e.kind() != std::io::ErrorKind::NotFound
                    {
                        logged!("olo agents: kept the existing minder command for {id}: {e}");
                    }
                }
                Ok(())
            })
            .await;
            match updated {
                Ok(Ok(())) => {}
                Ok(Err(e)) => logged!("olo agents: couldn't identify the current helper for minders: {e}"),
                Err(e) => logged!("olo agents: couldn't update the minder commands: {e}"),
            }
        }
        // Re-arm the empty-minder timer for any live shared minder left
        // empty across a handover/restart so it never sits indefinitely.
        self.rearm_empty_minders();
        Ok(())
    }

    async fn never_its_size(&self, entry: &NativeSubagent) {
        let _ = self.rex.call("session.disown_block", json!({ "session_id": entry.session_id, "block_ids": [entry.block_id] })).await;
    }

    /// A child begins: written down, watched, said to followers.
    pub async fn begin(self: &Arc<Self>, entry: NativeSubagent, adopted: bool) -> Result<(), String> {
        self.begin_attached(entry, None, None, None, adopted, None, None).await.map(|_| ())
    }

    /// Closes a newly created tab again when its registration fails: two
    /// attempts, then a whole view of its session to see whether it went.
    /// Returns `(tab_closed, why not)`. What is said of a tab that stays is
    /// the caller's to say: that its record is kept for recovery where it
    /// keeps one, where it is (`left_open`) where it keeps none. (One
    /// warning promised a kept record on paths that kept none: BUG-14.)
    async fn rollback_close_tab(&self, entry: &NativeSubagent) -> (bool, Option<String>) {
        let mut tab_closed = false;
        let mut last_close_err = None;
        for attempt in 0..2 {
            match self.rex.call("session.close_window", json!({ "session_id": entry.session_id, "window_id": entry.window_id })).await {
                Ok(_) => {
                    tab_closed = true;
                    last_close_err = None;
                    break;
                }
                Err(ce) => {
                    last_close_err = Some(ce);
                    if attempt == 0 {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        }
        if !tab_closed {
            if matches!(self.window_presence(entry).await, TabPresence::Gone) {
                tab_closed = true;
            } else if let Some(ce) = last_close_err {
                logged!("olo agents: rollback failed to close tab {} for {}: {ce}", entry.window_id, entry.id);
                return (false, Some(ce.to_string()));
            }
        }
        (tab_closed, None)
    }

    /// What is said of a new tab that couldn't be closed again where no
    /// record of it is kept: where it is, for whoever asked to close it.
    fn left_open(entry: &NativeSubagent, close_error: &str) -> String {
        format!(" (also failed to close tab {}: {close_error}; it is left open with no record of it: `rex window close {}`)", entry.window_id, entry.window_id)
    }

    /// Registers a newly started child, atomically validating any chosen
    /// shared minder, converting its pending reservation to a live assignment
    /// (disarming `pending_guard` under the SAME lock so a persistence failure
    /// never double-decrements `pending_minds`), installing any validated
    /// startup `--approve-all-but` list BEFORE starting `watch_child`, and
    /// spawning startup folder-trust BEFORE awaiting `write_now()`.
    ///
    /// Follower `Frame::Agent` broadcasts stay suppressed (`live.committed =
    /// false`) until `write_now()` commits `registry.json` atomically; on
    /// failure, rolls back memory and the leave file, aborts tasks, verifies
    /// the tab's close, and re-arms empty-minder shutdown once.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn begin_attached(
        self: &Arc<Self>,
        mut entry: NativeSubagent,
        fallback_parent: Option<&str>,
        mut pending_guard: Option<(&str, &mut super::ops::PendingMindGuard)>,
        trust_until: Option<Instant>,
        adopted: bool,
        expect_work: Option<(u64, Duration)>,
        leave_text: Option<&str>,
    ) -> Result<(NativeSubagent, Option<String>, Option<Result<usize, String>>), String> {
        let interrupted = || format!("the agents service stopped while registering tab {}. Check the tab before starting another worker.", entry.window_id);
        let attached = self.attach(&entry.session_id).await;
        if self.lock().frozen {
            return Err(interrupted());
        }
        if let Err(e) = attached {
            if !adopted {
                let (tab_closed, close_warn) = self.rollback_close_tab(&entry).await;
                if !tab_closed {
                    // Neon #2 / Astra #13: Tab could not be closed: fall back
                    // cleanly to parent/lead (`minded_by = None`), disarm
                    // `pending_guard` (re-arming any reused idle minder), mark
                    // record in `unsaved_recovery_ids`, and schedule persistence!
                    entry.minded_by = None;
                    if let Some(lead) = fallback_parent {
                        entry.parent_window_id = lead.to_owned();
                    }
                    let rearm_empty_minder = {
                        let mut st = self.lock();
                        let consumed = if let Some((mid, guard)) = pending_guard.take() {
                            if let Some(n) = st.pending_minds.get_mut(mid) {
                                *n = n.saturating_sub(1);
                                if *n == 0 {
                                    st.pending_minds.remove(mid);
                                }
                            }
                            guard.disarm();
                            Some(mid.to_owned())
                        } else {
                            None
                        };
                        st.reserved_ids.remove(&entry.id);
                        st.unsaved_recovery_ids.insert(entry.id.clone());
                        st.reg.register(entry.clone());
                        st.live.insert(entry.id.clone(), Live::new());
                        consumed.filter(|mid| st.reg.minded_by(mid).is_empty() && st.pending_minds.get(mid).copied().unwrap_or(0) == 0)
                    };
                    self.watch_child(&entry);
                    self.saved();
                    self.tell_entry(&entry.id);
                    if let Some(mid) = rearm_empty_minder {
                        self.arm_empty_minder_if_idle(&mid, minder_reports());
                    }
                }
                let warn = close_warn.map(|ce| format!(" (also failed to close tab {}: {ce}; kept live record `{}` for recovery)", entry.window_id, entry.id)).unwrap_or_default();
                return Err(format!("the new tab couldn't be watched: {e}{warn}"));
            }
            return Err(format!("the new tab couldn't be watched: {e}"));
        }
        self.never_its_size(&entry).await;
        // Atomically write any validated startup leave list on a blocking worker
        // BEFORE registration/watch_child starts. If installation fails, neutralize
        // any pre-existing file on disk so a restart can NEVER resurrect an old
        // allow-all file; if an existing file cannot be removed, fail registration!
        let mut leave_res: Option<Result<usize, String>> = None;
        let mut parsed_leave: Option<Arc<super::leave::LeaveList>> = None;
        let mut leave_disabled_on_error = false;
        let mut wrote_leave_file = false;
        if let Some(text) = leave_text {
            let lock = self.leave_lock(&entry.id);
            let _leave_guard = lock.lock().await;
            if self.lock().frozen {
                return Err(interrupted());
            }
            match super::leave::LeaveList::parse(text) {
                Ok(list) => {
                    let file = self.leave_file(&entry.id);
                    match self.write_leave_file_atomic(&entry.id, text).await {
                        Ok(()) => {
                            wrote_leave_file = true;
                            leave_res = Some(Ok(list.patterns().len()));
                            parsed_leave = Some(Arc::new(list));
                        }
                        Err(e) => {
                            if let Err(rm_err) = self.remove_leave_file_blocking(&entry.id).await {
                                let (_, close_warn) = if adopted { (true, None) } else { self.rollback_close_tab(&entry).await };
                                let warn = close_warn.map(|ce| Self::left_open(&entry, &ce)).unwrap_or_default();
                                return Err(format!("--approve-all-but failed ({e}) and couldn't neutralize existing list file ({rm_err}){warn}"));
                            }
                            leave_disabled_on_error = true;
                            leave_res = Some(Err(format!("{}: {e}", file.display())));
                        }
                    }
                }
                Err(e) => {
                    if let Err(rm_err) = self.remove_leave_file_blocking(&entry.id).await {
                        let (_, close_warn) = if adopted { (true, None) } else { self.rollback_close_tab(&entry).await };
                        let warn = close_warn.map(|ce| Self::left_open(&entry, &ce)).unwrap_or_default();
                        return Err(format!("--approve-all-but invalid ({e}) and couldn't neutralize existing list file ({rm_err}){warn}"));
                    }
                    leave_disabled_on_error = true;
                    leave_res = Some(Err(e));
                }
            }
        }
        let mut minder_lost: Option<String> = None;
        let mut consumed_minder: Option<String> = None;
        {
            let mut st = self.lock();
            if st.frozen {
                return Err(interrupted());
            }
            if let Some((mid, guard)) = pending_guard.take() {
                if let Some(n) = st.pending_minds.get_mut(mid) {
                    *n = n.saturating_sub(1);
                    if *n == 0 {
                        st.pending_minds.remove(mid);
                    }
                }
                // Disarm the guard atomically under the SAME lock that consumes
                // its reservation so a subsequent `write_now()` rollback never
                // decrements another concurrent start's reservation!
                guard.disarm();
                consumed_minder = Some(mid.to_owned());
            }
            if let Some(mid) = entry.minded_by.clone() {
                let minder_ok = st.reg.entries.iter().rev().find(|e| e.id == mid && e.exited_at.is_none() && e.is_shared_minder()).filter(|m| {
                    !st.closing_minders.contains(&m.id)
                        && !st.unhealthy_minders.contains(&m.id)
                        && st.live.get(&m.id).and_then(|l| l.last_state) != Some(SubagentLiveState::Error)
                        && st.sessions.get(&entry.session_id).is_some_and(|s| s.windows.contains(&m.window_id))
                });
                if let Some(m) = minder_ok {
                    entry.parent_window_id = m.window_id.clone();
                    Self::bump_empty_gen_locked(&mut st, &mid);
                } else {
                    entry.minded_by = None;
                    if let Some(lead) = fallback_parent {
                        entry.parent_window_id = lead.to_owned();
                    }
                    minder_lost = Some(format!("selected minder `{mid}` ended or became unavailable while the agent was starting"));
                }
            }
            st.reserved_ids.remove(&entry.id);
            st.provisional_ids.insert(entry.id.clone());
            st.reg.register(entry.clone());
            if let Some(list) = parsed_leave {
                st.leave.insert(entry.id.clone(), Some(list));
            } else if leave_disabled_on_error {
                // Explicitly cache disabled (`None`) so `leave_of` never re-reads
                // disk on a failed startup list write.
                st.leave.insert(entry.id.clone(), None);
            }
            let mut live = Live::new();
            live.committed = false;
            live.adopted_pending = adopted;
            live.trust = trust_until.map(|until| TrustAtStart::of(&entry, until));
            if let Some((cursor, within)) = expect_work {
                let now = now_unix_ms();
                let turn_from_ms = to_unix_ms(entry.started_at).max(0) as u64;
                live.given = 1;
                live.expects = Some(state::Expected { cursor, given_ms: now, until_ms: now + within.as_millis() as u64, transcript_len: None, turn_from_ms, seq: 1 });
                if entry.cli == olo_rex_link::agents::AgentCli::Codex {
                    live.codex_prompt = live.expects.map(CodexPrompt::new);
                }
            }
            st.live.insert(entry.id.clone(), live);
            st.idle_since = None;
        }
        // Start watching and startup folder-trust BEFORE awaiting durable write
        // so a slow background save never consumes the 15 s trust window.
        // Public follower frames remain suppressed until `live.committed = true`.
        self.watch_child(&entry);
        if let Some(until) = trust_until {
            self.spawn_trust_at_start(&entry, until);
        }
        // Written down before anybody is told it started: a service killed the
        // moment after knows the tab for its child. Commit ONLY this entry
        // alongside already-committed records (excluding unrelated provisional
        // entries). Roll back cleanly on failure, keeping an owned recovery
        // record if Rex refuses to close the live tab.
        if let Err(e) = self.write_now_committing(&[entry.id.as_str()]).await {
            if self.lock().frozen {
                return Err(interrupted());
            }
            logged!("olo agents: failed to persist registry for {}: {e}", entry.id);
            let (tab_closed, close_warning) = if adopted { (true, None) } else { self.rollback_close_tab(&entry).await };
            if tab_closed {
                {
                    let mut st = self.lock();
                    if let Some(live) = st.live.get_mut(&entry.id) {
                        for task in live.tasks.drain(..) {
                            task.abort();
                        }
                    }
                }
                if wrote_leave_file {
                    let _ = self.remove_leave_file_blocking(&entry.id).await;
                }
                let rearm_empty_minder = {
                    let mut st = self.lock();
                    st.provisional_ids.remove(&entry.id);
                    st.unsaved_recovery_ids.remove(&entry.id);
                    st.reg.entries.retain(|r| r.id != entry.id);
                    st.live.remove(&entry.id);
                    st.leave.remove(&entry.id);
                    if let Some(sess) = st.sessions.get_mut(&entry.session_id) {
                        sess.invalidate();
                        sess.windows.remove(&entry.window_id);
                        sess.blocks.remove(&entry.block_id);
                    }
                    consumed_minder.filter(|mid| st.reg.minded_by(mid).is_empty() && st.pending_minds.get(mid).copied().unwrap_or(0) == 0)
                };
                if let Some(mid) = rearm_empty_minder {
                    self.arm_empty_minder_if_idle(&mid, minder_reports());
                }
            } else {
                // Neon #2 / Astra #13: Close failed and tab is still live:
                // detach from any minder (`minded_by = None`, reset parent to
                // `fallback_parent`) so `ops.rs::start`'s error cleanup safely
                // removes `rules_path` and cleans up any fresh empty minder,
                // mark as `unsaved_recovery_ids` until durably persisted, and
                // schedule background save!
                let (deferred_code, deferred_tab_closed, rearm_empty_minder) = {
                    let mut st = self.lock();
                    st.provisional_ids.remove(&entry.id);
                    st.unsaved_recovery_ids.insert(entry.id.clone());
                    if let Some(reg_entry) = st.reg.entries.iter_mut().rev().find(|r| r.id == entry.id) {
                        reg_entry.minded_by = None;
                        if let Some(lead) = fallback_parent {
                            reg_entry.parent_window_id = lead.to_owned();
                        }
                    }
                    let rearm = consumed_minder.filter(|mid| st.reg.minded_by(mid).is_empty() && st.pending_minds.get(mid).copied().unwrap_or(0) == 0);
                    let (dc, dtc) = if let Some(live) = st.live.get_mut(&entry.id) {
                        live.committed = true;
                        (live.pending_exit_code.take(), std::mem::take(&mut live.pending_tab_closed))
                    } else {
                        (None, false)
                    };
                    (dc, dtc, rearm)
                };
                self.saved();
                self.tell_entry(&entry.id);
                if let Some(mid) = rearm_empty_minder {
                    self.arm_empty_minder_if_idle(&mid, minder_reports());
                }
                if let Some(code) = deferred_code {
                    self.exit(&entry, Some(code));
                }
                if deferred_tab_closed {
                    self.exit(&entry, None);
                }
            }
            // (This path keeps its record, above.)
            let warn = close_warning.map(|ce| format!(" (also failed to close tab {}: {ce}; kept live record `{}` for recovery)", entry.window_id, entry.id)).unwrap_or_default();
            return Err(format!("couldn't persist subagent registry: {e}{warn}"));
        }
        // Note: `write_now_committing` already cleared `entry.id` from
        // `provisional_ids` under `state` mutex BEFORE releasing `write_lock` (Astra #1).
        let (deferred_code, deferred_tab_closed) = {
            let mut st = self.lock();
            if let Some(live) = st.live.get_mut(&entry.id) {
                live.committed = true;
                (live.pending_exit_code.take(), std::mem::take(&mut live.pending_tab_closed))
            } else {
                (None, false)
            }
        };
        if minder_lost.is_some()
            && let Some(mid) = consumed_minder
        {
            self.arm_empty_minder_if_idle(&mid, minder_reports());
        }
        self.tell_entry(&entry.id);
        if let Some(code) = deferred_code {
            self.exit(&entry, Some(code));
        }
        if deferred_tab_closed {
            self.exit(&entry, None);
        } else if deferred_code.is_none() {
            self.poke(&entry.id);
        }
        Ok((entry, minder_lost, leave_res))
    }

    /// Independent verification for a pathless primary folder-trust prompt:
    /// requires a verified current **foreground** PID (never falling back to
    /// outer launch shell `child.pid` or cached `live.pid`) and readable
    /// `/proc/{pid}/cwd` matching `primary` in the control connection's
    /// PID namespace. If any of that evidence is missing, leave the
    /// prompt for the person.
    async fn process_cwd_matches_primary(&self, entry: &NativeSubagent, primary: Option<&str>, deadline: tokio::time::Instant) -> bool {
        let Some(primary_norm) = primary.and_then(norm_dir) else { return false };
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return false;
        }
        let Ok(p) = self.rex.terminal_within(&entry.session_id, &entry.block_id, "process", json!({}), rem).await else {
            return false;
        };
        let Some(pid) = p["foreground"]["pid"].as_i64().and_then(|v| i32::try_from(v).ok()).filter(|v| *v > 0) else {
            return false;
        };
        #[cfg(test)]
        let proc_root = &self.paths.dir.join("proc");
        #[cfg(not(test))]
        let proc_root = std::path::Path::new("/proc");
        if !self.rex.shares_proc_pids(proc_root) {
            return false;
        }
        let Ok(proc_cwd) = std::fs::read_link(proc_root.join(format!("{pid}/cwd"))) else {
            return false;
        };
        if norm_dir(&proc_cwd.to_string_lossy()).as_deref() == Some(primary_norm.as_str()) {
            return true;
        }
        let primary_canon = std::fs::canonicalize(&primary_norm).ok();
        let proc_canon = std::fs::canonicalize(&proc_cwd).ok();
        matches!((primary_canon, proc_canon), (Some(a), Some(b)) if a == b)
    }

    /// Startup `--trust` worker spawned immediately upon registration:
    /// - Strictly bounded by `until` (captured BEFORE `session.new_window`) on
    ///   all reads, locks, and key writes (`look_until`, `write_within`).
    /// - Requires `looked.is_fresh_ordered()` and re-checks `TrustAtStart::owns_parts`,
    ///   `persons_trust` AND intended folder on EVERY verifying frame (including after Down).
    /// - Verifies process cwd binding on pathless primary prompts (fail-closed)
    ///   and revalidates the prompt + selection if the screen changed during
    ///   the process query.
    /// - Waits across pathless `--add-dir` partial frames without claiming.
    /// - Separates `arrows_sent` from `answered` (Return submitted) and waits
    ///   through blank repaints for the full 3 s navigation budget.
    /// - Never exits early on blank `Working("starting")` between primary and
    ///   `--add-dir` prompts; exits early only on positive `in_turn` / `AT_PROMPT`
    ///   or once all launch folders are answered.
    /// - Zero stationary polling while `stream_connected` (250 ms fallback only
    ///   while disconnected).
    fn spawn_trust_at_start(self: &Arc<Self>, entry: &NativeSubagent, until: Instant) {
        let (service, entry) = (self.clone(), entry.clone());
        let id = entry.id.clone();
        let task = tokio::spawn(async move {
            let deadline = tokio::time::Instant::from_std(until);
            let primary: Option<String> = entry.cwd.as_deref().and_then(norm_dir);
            let add_dirs: Vec<String> = entry.add_dirs.iter().filter_map(|d| norm_dir(d)).collect();
            let which = TrustAtStart::which;
            let is_own = |trust: &olo_agent_screen::FolderTrustPrompt| TrustAtStart::owns_parts(primary.as_deref(), &add_dirs, trust) && !persons_trust(trust);

            struct AtStart<'a>(&'a Service, &'a str);
            impl Drop for AtStart<'_> {
                fn drop(&mut self) {
                    self.0.trust_over(self.1);
                }
            }
            let _at_start = AtStart(&service, &entry.id);

            struct OnItsWay<'a>(&'a Service, &'a str);
            impl Drop for OnItsWay<'_> {
                fn drop(&mut self) {
                    self.0.trust_keys_done(self.1);
                }
            }

            let notifies = service.child_notifies(&entry.id);
            // Returns `Some(true)` if woken by fallback/disconnect (caller MUST
            // force a fresh live read), `Some(false)` on stream/state change, or
            // `None` when `until_inst` expired.
            let wait_for_change = |last_out: u64, last_sgen: u64, until_inst: tokio::time::Instant| {
                let svc = service.clone();
                let id_w = entry.id.clone();
                let notifies = notifies.clone();
                async move {
                    let now_inst = tokio::time::Instant::now();
                    if now_inst >= until_inst {
                        return None;
                    }
                    let disconnected = !svc.stream_connected(&id_w);
                    let fallback = disconnected.then(|| (now_inst + Duration::from_millis(250)).min(until_inst));
                    let sleep_to = fallback.unwrap_or(until_inst);
                    if let Some((out_n, st_n, _)) = notifies {
                        let out_wait = out_n.notified();
                        tokio::pin!(out_wait);
                        out_wait.as_mut().enable();
                        let st_wait = st_n.notified();
                        tokio::pin!(st_wait);
                        st_wait.as_mut().enable();
                        if svc.out_seq(&id_w) != last_out {
                            return Some(false);
                        }
                        if svc.stream_gen(&id_w) != last_sgen {
                            return Some(true);
                        }
                        tokio::select! {
                            _ = out_wait => Some(svc.stream_gen(&id_w) != last_sgen),
                            _ = st_wait => Some(svc.stream_gen(&id_w) != last_sgen),
                            _ = tokio::time::sleep_until(sleep_to) => (fallback.is_some() && tokio::time::Instant::now() < until_inst).then_some(true),
                        }
                    } else {
                        tokio::time::sleep_until(sleep_to).await;
                        (fallback.is_some() && tokio::time::Instant::now() < until_inst).then_some(true)
                    }
                }
            };

            let mut arrows_sent: HashSet<Option<String>> = HashSet::new();
            let mut answered: HashSet<Option<String>> = HashSet::new();
            let mut need_fresh = false;
            loop {
                if tokio::time::Instant::now() >= deadline || service.lock().frozen {
                    break;
                }
                let out_before = service.out_seq(&entry.id);
                let sgen_before = service.stream_gen(&entry.id);
                let looked = service.look_until(&entry, need_fresh, Some(deadline)).await;
                need_fresh = false;
                if looked.cls.state == SubagentLiveState::Exited || service.lock().frozen {
                    break;
                }
                if looked.rpc_failed || looked.survey || looked.survey_pending {
                    let Some(force) = wait_for_change(out_before, sgen_before, deadline).await else { break };
                    need_fresh = force;
                    continue;
                }
                if let Some(trust) = looked.cls.folder_trust {
                    // Partial `--add-dir` frame whose path hasn't drawn yet:
                    // wait on output without claiming or pressing Return.
                    if trust.is_add_dir && trust.folder.is_none() {
                        if add_dirs.is_empty() {
                            break;
                        }
                        let Some(force) = wait_for_change(out_before, sgen_before, deadline).await else { break };
                        need_fresh = force;
                        continue;
                    }
                    if !is_own(&trust) {
                        break;
                    }
                    if answered.contains(&which(&trust)) {
                        let Some(force) = wait_for_change(out_before, sgen_before, deadline).await else { break };
                        need_fresh = force;
                        continue;
                    }
                    if !trust.marked {
                        let Some(force) = wait_for_change(out_before, sgen_before, deadline).await else { break };
                        need_fresh = force;
                        continue;
                    }
                    // Acquire per-child answer lock strictly within deadline.
                    let answers = service.answer_lock(&entry.id);
                    let _held = tokio::select! {
                        held = answers.lock_owned() => held,
                        _ = tokio::time::sleep_until(deadline) => break,
                    };
                    if tokio::time::Instant::now() >= deadline || service.lock().frozen {
                        break;
                    }
                    let out_locked = service.out_seq(&entry.id);
                    let sgen_locked = service.stream_gen(&entry.id);
                    let fresh = service.look_until(&entry, true, Some(deadline)).await;
                    if fresh.cls.state == SubagentLiveState::Exited || service.lock().frozen {
                        break;
                    }
                    if !fresh.is_fresh_ordered() || fresh.survey || fresh.survey_pending {
                        drop(_held);
                        let Some(force) = wait_for_change(out_locked, sgen_locked, deadline).await else { break };
                        need_fresh = force;
                        continue;
                    }
                    let Some(mut trust) = fresh.cls.folder_trust else {
                        drop(_held);
                        let Some(force) = wait_for_change(out_locked, sgen_locked, deadline).await else { break };
                        need_fresh = force;
                        continue;
                    };
                    if trust.is_add_dir && trust.folder.is_none() {
                        drop(_held);
                        if add_dirs.is_empty() {
                            break;
                        }
                        let Some(force) = wait_for_change(out_locked, sgen_locked, deadline).await else { break };
                        need_fresh = force;
                        continue;
                    }
                    if !is_own(&trust) {
                        break;
                    }
                    if !trust.is_add_dir && trust.folder.is_none() {
                        if !service.process_cwd_matches_primary(&entry, primary.as_deref(), deadline).await {
                            break;
                        }
                        // ALWAYS perform one fresh ordered screen recheck right
                        // after the process query (even when `!stream_connected`)
                        // so a prompt change or survey appearing during the RPC
                        // can never receive stale arrows or Return!
                        let recheck = service.look_until(&entry, true, Some(deadline)).await;
                        if recheck.cls.state == SubagentLiveState::Exited || service.lock().frozen {
                            break;
                        }
                        if !recheck.is_fresh_ordered() || recheck.survey || recheck.survey_pending {
                            drop(_held);
                            let Some(force) = wait_for_change(out_locked, sgen_locked, deadline).await else { break };
                            need_fresh = force;
                            continue;
                        }
                        let Some(rt) = recheck.cls.folder_trust else {
                            drop(_held);
                            let Some(force) = wait_for_change(out_locked, sgen_locked, deadline).await else { break };
                            need_fresh = force;
                            continue;
                        };
                        if !is_own(&rt) || which(&rt) != which(&trust) {
                            break;
                        }
                        trust = rt;
                    }
                    let key = which(&trust);
                    if answered.contains(&key) {
                        drop(_held);
                        let Some(force) = wait_for_change(out_locked, sgen_locked, deadline).await else { break };
                        need_fresh = force;
                        continue;
                    }
                    if !trust.marked {
                        drop(_held);
                        let Some(force) = wait_for_change(out_locked, sgen_locked, deadline).await else { break };
                        need_fresh = force;
                        continue;
                    }
                    if tokio::time::Instant::now() >= deadline || service.lock().frozen {
                        break;
                    }

                    // Mark keys on their way (do not mark Return answered until Return is committed).
                    let delta = trust.trust_index as isize - trust.selected_index as isize;
                    service.trust_taken(&entry.id, key.clone(), false);
                    let _on_its_way = OnItsWay(&service, &entry.id);
                    let same_target = |t: &olo_agent_screen::FolderTrustPrompt| is_own(t) && which(t) == key;

                    let mut landed = delta == 0;
                    if delta != 0 {
                        if arrows_sent.contains(&key) {
                            // Already sent arrows for this prompt once: do not walk again.
                            answered.insert(key.clone());
                            service.trust_taken(&entry.id, key.clone(), true);
                            drop(_on_its_way);
                            continue;
                        }
                        arrows_sent.insert(key.clone());
                        let arrow = if delta > 0 { "\x1b[B" } else { "\x1b[A" };
                        let mut out_before_arrows = service.out_seq(&entry.id);
                        let mut sgen_before_arrows = service.stream_gen(&entry.id);
                        let mut pressed = true;
                        for step in 0..delta.unsigned_abs() {
                            if service.survey_active(&entry.id) || service.lock().frozen {
                                pressed = false;
                                break;
                            }
                            // Astra #16: After an intervening sleep between arrows,
                            // re-verify the live foreground screen before pressing
                            // the next arrow so a survey or different dialog never
                            // receives startup-trust arrow keys!
                            if step > 0 {
                                let step_now = service.look_ordered(&entry, Some(deadline)).await;
                                if !step_now.is_fresh_ordered()
                                    || step_now.survey
                                    || step_now.survey_pending
                                    || service.survey_active(&entry.id)
                                    || !step_now.cls.folder_trust.as_ref().is_some_and(same_target)
                                {
                                    pressed = false;
                                    break;
                                }
                            }
                            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                            if rem.is_zero() || service.lock().frozen || service.rex.write_within(&entry.session_id, &entry.block_id, arrow, rem).await.is_err() {
                                pressed = false;
                                break;
                            }
                            if step + 1 < delta.unsigned_abs() {
                                let sleep_to = (tokio::time::Instant::now() + Duration::from_millis(50)).min(deadline);
                                tokio::time::sleep_until(sleep_to).await;
                            }
                        }
                        if pressed {
                            let by = (tokio::time::Instant::now() + Duration::from_secs(3)).min(deadline);
                            loop {
                                if tokio::time::Instant::now() >= by || service.lock().frozen {
                                    break;
                                }
                                if service.out_seq(&entry.id) == out_before_arrows
                                    && service.stream_gen(&entry.id) == sgen_before_arrows
                                    && wait_for_change(out_before_arrows, sgen_before_arrows, by).await.is_none()
                                {
                                    break;
                                }
                                out_before_arrows = service.out_seq(&entry.id);
                                sgen_before_arrows = service.stream_gen(&entry.id);
                                let again = service.look_until(&entry, true, Some(by)).await;
                                if again.cls.state == SubagentLiveState::Exited || service.lock().frozen {
                                    break;
                                }
                                if !again.is_fresh_ordered() {
                                    continue;
                                }
                                if again.survey || again.survey_pending {
                                    // Survey overlay appeared on top of trust dialog: abort without Return!
                                    break;
                                }
                                match again.cls.folder_trust {
                                    Some(t) if !same_target(&t) => {
                                        // Out-of-scope or different folder appeared after Down: abort without Return!
                                        break;
                                    }
                                    Some(t) if !t.is_add_dir && t.folder.is_none() => {
                                        if !service.process_cwd_matches_primary(&entry, primary.as_deref(), by).await {
                                            break;
                                        }
                                        // End verification with a fresh ordered screen read right after
                                        // the process query (including when `!stream_connected`) so a
                                        // prompt or mark change during the RPC can never receive Return!
                                        let recheck = service.look_until(&entry, true, Some(by)).await;
                                        if recheck.cls.state == SubagentLiveState::Exited || service.lock().frozen || !recheck.is_fresh_ordered() || recheck.survey || recheck.survey_pending {
                                            break;
                                        }
                                        let Some(rt) = recheck.cls.folder_trust else { break };
                                        if !same_target(&rt) {
                                            break;
                                        }
                                        if rt.marked && rt.selected_index == rt.trust_index {
                                            landed = true;
                                            break;
                                        }
                                    }
                                    Some(t) if t.marked && t.selected_index == t.trust_index => {
                                        landed = true;
                                        break;
                                    }
                                    Some(_) => {}
                                    // Blank repaint: wait through full `by` budget unless agent is positively elsewhere or in an approval.
                                    None if is_positively_elsewhere(&again.cls) || again.cls.approval.is_some() => break,
                                    None => {}
                                }
                            }
                        }
                    }

                    // Single Return per prompt, strictly within deadline.
                    answered.insert(key.clone());
                    service.trust_taken(&entry.id, key.clone(), true);
                    let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if landed && !rem.is_zero() && !service.lock().frozen {
                        let mut out_before_ret = service.out_seq(&entry.id);
                        let mut sgen_before_ret = service.stream_gen(&entry.id);
                        if service.rex.write_within(&entry.session_id, &entry.block_id, "\r", rem).await.is_ok() {
                            let by = (tokio::time::Instant::now() + Duration::from_secs(3)).min(deadline);
                            let mut none_since: Option<tokio::time::Instant> = None;
                            loop {
                                if tokio::time::Instant::now() >= by || service.lock().frozen {
                                    break;
                                }
                                let blank_due = none_since.map(|s| (s + Duration::from_millis(150)).min(by));
                                let wake_at = blank_due.unwrap_or(by);
                                let cur_out = service.out_seq(&entry.id);
                                if cur_out == out_before_ret
                                    && service.stream_gen(&entry.id) == sgen_before_ret
                                    && !none_since.is_some_and(|s| s.elapsed() >= Duration::from_millis(150))
                                    && wait_for_change(out_before_ret, sgen_before_ret, wake_at).await.is_none()
                                    && !none_since.is_some_and(|s| s.elapsed() >= Duration::from_millis(150))
                                {
                                    break;
                                }
                                out_before_ret = service.out_seq(&entry.id);
                                sgen_before_ret = service.stream_gen(&entry.id);
                                let again = service.look_until(&entry, true, Some(by)).await;
                                if again.cls.state == SubagentLiveState::Exited {
                                    break;
                                }
                                if !again.is_fresh_ordered() {
                                    continue;
                                }
                                match again.cls.folder_trust {
                                    Some(t) if same_target(&t) => none_since = None,
                                    Some(_) => break,
                                    None if is_positively_elsewhere(&again.cls) || again.cls.approval.is_some() => break,
                                    None => match none_since {
                                        Some(since) if since.elapsed() >= Duration::from_millis(150) => break,
                                        Some(_) => {}
                                        None => none_since = Some(tokio::time::Instant::now()),
                                    },
                                }
                            }
                        }
                    }
                    drop(_on_its_way);
                    if add_dirs.is_empty() {
                        break;
                    }
                    continue;
                }
                // Do NOT terminate early on a blank frame (`Working("starting")`):
                // only exit early on positive evidence of a running turn or prompt!
                if !answered.is_empty() && is_positively_elsewhere(&looked.cls) {
                    break;
                }
                let Some(force) = wait_for_change(out_before, sgen_before, deadline).await else {
                    break;
                };
                need_fresh = force;
            }
        });
        if let Some(live) = self.lock().live.get_mut(&id) {
            live.tasks.push(task.abort_handle());
        } else {
            task.abort();
        }
    }

    // ---- What is written down ----

    /// Test-only delay/barrier/handover hooks are honored ONLY when
    /// `OLO_REX_AGENTS_DIR` is an absolute isolated path (matching `Paths::of`
    /// and `client::service_env_from`).
    pub(super) fn test_env_allowed() -> bool {
        olo_rex_link::agents::wire::is_isolated_agents_dir(std::env::var_os("OLO_REX_AGENTS_DIR").as_deref())
    }

    /// The background writer coalesces changes and retries a failed
    /// save three times. Further changes can wake it after a pause.
    /// A command that needs a durable reply still saves directly.
    async fn writer(self: Arc<Self>, mut stop: tokio::sync::oneshot::Receiver<()>) {
        let mut failures = 0usize;
        loop {
            tokio::select! {
                biased;
                _ = &mut stop => return,
                _ = self.save.notified() => {}
            }
            if let Err(e) = self.write(true).await {
                logged!("olo agents: background save failed: {e}");
                let pauses = [100, 400, 1600, 5000];
                let pause = pauses[failures.min(pauses.len() - 1)];
                failures = failures.saturating_add(1);
                tokio::select! {
                    _ = &mut stop => return,
                    _ = tokio::time::sleep(Duration::from_millis(pause)) => {}
                }
                if failures < pauses.len() {
                    self.saved();
                }
            } else {
                failures = 0;
            }
        }
    }

    pub(crate) async fn write_now_committing(self: &Arc<Self>, committing_ids: &[&str]) -> std::io::Result<()> {
        self.write_with_commit(false, committing_ids, false, &[]).await
    }

    pub(crate) async fn write_now(self: &Arc<Self>) -> std::io::Result<()> {
        self.write_with_commit(false, &[], false, &[]).await
    }

    async fn final_save(self: &Arc<Self>) -> std::io::Result<()> {
        self.write_with_commit(false, &[], true, &[]).await
    }

    /// The registry and outgoing event replies both pass this point
    /// on a blocking worker holding the same writer permit. No journal
    /// I/O or serialization runs under the service state lock.
    fn append_events(&self, through: u64) -> std::io::Result<()> {
        use std::io::Write as _;
        use std::os::unix::fs::{FileExt as _, OpenOptionsExt as _};
        let (since, repair) = {
            let st = self.lock();
            if st.journal_seq >= through {
                return Ok(());
            }
            (st.journal_seq, st.repair_journal)
        };
        let f = std::fs::OpenOptions::new().create(true).read(true).append(true).mode(0o600).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(&self.paths.events)?;
        let meta = f.metadata()?;
        if !meta.is_file() {
            return Err(std::io::Error::other("the agents event log isn't a regular file"));
        }
        let mut last = [0];
        if meta.len() > 0 {
            f.read_exact_at(&mut last, meta.len() - 1)?;
        }
        let tail = {
            let st = self.lock();
            if repair || (meta.len() > 0 && last[0] != b'\n') || (meta.len() == 0 && since != 0) || st.log.oldest_seq() > since.saturating_add(1) { None } else { Some(st.log.after_seq(since)) }
        };
        let Some(tail) = tail else {
            // Keep only complete events from the bounded ring. Its
            // oldest sequence tells a watcher about any gap.
            drop(f);
            return self.compact_events_if_needed(0);
        };
        let Some(to) = tail.last().map(|ev| ev.seq).filter(|&n| n >= through) else {
            return Err(std::io::Error::other("the requested event isn't in the agents log"));
        };
        let mut writer = std::io::BufWriter::new(f);
        self.lock().repair_journal = true;
        for event in &tail {
            serde_json::to_writer(&mut writer, event)?;
            writer.write_all(b"\n")?;
        }
        writer.flush()?;
        writer.get_ref().sync_data()?;
        let mut st = self.lock();
        st.journal_seq = to;
        st.repair_journal = false;
        Ok(())
    }

    async fn journal_through(self: &Arc<Self>, seq: u64) -> std::io::Result<()> {
        if self.lock().journal_seq >= seq {
            return Ok(());
        }
        let record = async {
            let permit = self.write_lock.clone().lock_owned().await;
            if self.lock().journal_seq >= seq {
                return Ok(());
            }
            let service = self.clone();
            tokio::task::spawn_blocking(move || {
                let _held = permit;
                service.append_events(seq)
            })
            .await
            .map_err(|e| std::io::Error::other(format!("event writer failed: {e}")))?
        };
        tokio::time::timeout(Duration::from_secs(5), record).await.map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "the agents event log is still being saved"))?
    }

    /// Compaction runs on the same writer as appends. It catches up
    /// with events recorded during the first sync. Any later events
    /// stay in the ring for the next append.
    fn compact_events_if_needed(&self, threshold: u64) -> std::io::Result<()> {
        self.compact_events_with_hook(threshold, || {})
    }

    fn compact_events_with_hook(&self, threshold: u64, mut after_snapshot: impl FnMut()) -> std::io::Result<()> {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::sync::atomic::{AtomicU64, Ordering};
        static COMPACT_SEQ: AtomicU64 = AtomicU64::new(1);

        if threshold > 0 && !std::fs::metadata(&self.paths.events).is_ok_and(|m| m.len() > threshold) {
            return Ok(());
        }
        let (mut snap_seq, snap_events) = self.lock().log.snapshot();

        struct TempGuard {
            path: PathBuf,
            armed: bool,
        }
        impl Drop for TempGuard {
            fn drop(&mut self) {
                if self.armed {
                    let _ = std::fs::remove_file(&self.path);
                }
            }
        }

        let mut created = None;
        for _ in 0..64 {
            let n = COMPACT_SEQ.fetch_add(1, Ordering::Relaxed);
            let cand = self.paths.events.with_extension(format!("jsonl.tmp.{}.{n}", std::process::id()));
            match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&cand) {
                Ok(f) => {
                    created = Some((cand, f));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        let Some((tmp, f)) = created else {
            return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "couldn't allocate unique compaction temp file"));
        };
        let mut guard = TempGuard { path: tmp.clone(), armed: true };
        let mut writer = std::io::BufWriter::new(f);
        for ev in &snap_events {
            let mut line = serde_json::to_string(ev).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            line.push('\n');
            writer.write_all(line.as_bytes())?;
        }
        writer.flush()?;
        let mut f = writer.into_inner().map_err(|e| e.into_error())?;
        // Always `sync_all()` completely OFF the global state mutex so slow
        // storage never blocks the single-threaded Tokio reactor!
        f.sync_all()?;
        after_snapshot();

        let tail = self.lock().log.after_seq(snap_seq);
        for event in &tail {
            serde_json::to_writer(&mut f, event)?;
            f.write_all(b"\n")?;
            snap_seq = event.seq;
        }
        if !tail.is_empty() {
            f.sync_all()?;
        }
        drop(f);
        std::fs::rename(&tmp, &self.paths.events)?;
        guard.armed = false;
        let mut st = self.lock();
        st.journal_seq = snap_seq;
        st.repair_journal = false;
        Ok(())
    }

    /// `the_writers`: the writer task's own write (which isolated tests may
    /// gate with `OLO_REX_AGENTS_TEST_WRITER_DELAY_MS` or
    /// `OLO_REX_AGENTS_TEST_WRITER_BARRIER` when `OLO_REX_AGENTS_DIR` is set).
    async fn write(self: &Arc<Self>, the_writers: bool) -> std::io::Result<()> {
        self.write_with_commit(the_writers, &[], false, &[]).await
    }

    /// Snapshots committed registry state (plus any `committing_ids` explicitly
    /// being committed by this request, excluding all OTHER provisional entries
    /// so an unrelated writer can never publish a registration that later rolls
    /// back!) and persists `minder-state.json` then `registry.json`.
    async fn write_with_commit(self: &Arc<Self>, the_writers: bool, committing_ids: &[&str], final_save: bool, adoption: &[NativeSubagent]) -> std::io::Result<()> {
        // (Its turn first, then the copy: what is written is what is
        // newest when the write before it has landed.)
        let held = self.write_lock.clone().lock_owned().await;
        // An operation that queued behind the final write still has the
        // older in-memory registry. It cannot supersede that write.
        if !final_save && self.lock().frozen {
            return if the_writers { Ok(()) } else { Err(std::io::Error::other("the agents service stopped before saving this change")) };
        }
        let test_ok = the_writers && Self::test_env_allowed();
        let slow = if test_ok { std::env::var("OLO_REX_AGENTS_TEST_WRITER_DELAY_MS").ok().and_then(|v| v.parse::<u64>().ok()).filter(|ms| *ms > 0).map(|ms| ms.min(5000)) } else { None };
        let barrier = if test_ok {
            std::env::var("OLO_REX_AGENTS_TEST_WRITER_BARRIER").ok().and_then(|v| {
                let (enter, release) = v.split_once(':')?;
                (!enter.is_empty() && !release.is_empty()).then(|| (PathBuf::from(enter), PathBuf::from(release)))
            })
        } else {
            None
        };
        let (mut reg, minder_state, persisted_recovery_ids, unfinished) = {
            let mut st = self.lock();
            // (Box records go with their children, wherever those went:
            // pruned, trimmed, a start undone. Astra and Neon, round 1.)
            st.reg.drop_orphan_boxes();
            // The registry limits how many exited workers a long-running
            // minder can still name. Its private replies must expire too.
            if !st.pending_exits.is_empty() {
                let State { reg, pending_exit_reports, pending_exits, .. } = &mut *st;
                let kept: HashSet<_> = reg.entries.iter().filter(|e| e.exited_at.is_some()).filter_map(|e| Some((e.minded_by.as_deref()?, e.id.as_str()))).collect();
                pending_exit_reports.retain(|owner, workers| {
                    workers.retain(|id| kept.contains(&(owner.as_str(), id.as_str())));
                    !workers.is_empty()
                });
                pending_exits.retain(|owner, replies| {
                    replies.retain(|id, _| pending_exit_reports.get(owner).is_some_and(|ids| ids.contains(id)));
                    !replies.is_empty()
                });
            }
            let ms = MinderStateDisk::from_state(&st);
            let mut reg = st.reg.clone();
            // (Each live child's turn, as it stands now: `SubagentRegistry::turns`.)
            reg.turns = st.live.iter().filter_map(|(id, live)| live.answers.map(|answers| (id.clone(), answers))).collect();
            if !st.provisional_ids.is_empty() {
                reg.entries.retain(|e| !st.provisional_ids.contains(&e.id) || committing_ids.contains(&e.id.as_str()));
                reg.drop_orphan_boxes();
            }
            reg.codex_prompts = reg.entries.iter().filter(|e| e.exited_at.is_none()).filter_map(|e| Some((e.id.clone(), st.live.get(&e.id)?.codex_prompt.as_ref()?.given))).collect();
            let rec_ids: Vec<String> = reg.entries.iter().filter(|e| st.unsaved_recovery_ids.contains(&e.id)).map(|e| e.id.clone()).collect();
            let unfinished = if final_save { std::mem::take(&mut st.opening_starts) } else { HashMap::new() };
            (reg, ms, rec_ids, unfinished)
        };
        // An older desktop may delete its only copy after our receipt.
        // Check the actual snapshot. A prune can run while we wait for
        // the writer, including during a repeated adoption.
        if !adoption.is_empty() {
            let saved: HashMap<_, _> = reg.entries.iter().map(|e| (e.id.as_str(), e)).collect();
            if !adoption.iter().all(|entry| saved.get(entry.id.as_str()).is_some_and(|other| same_import(entry, other))) {
                return Err(std::io::Error::other("the child records changed before they could be saved"));
            }
        }
        let commit_owned: Vec<String> = committing_ids.iter().map(|s| (*s).to_owned()).collect();
        let service = self.clone();
        let paths = self.paths.clone();
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let _held = held;
            if let Some((enter, release)) = barrier
                && !enter.exists()
            {
                let _ = std::fs::write(&enter, b"entered\n");
                let wait_until = Instant::now() + Duration::from_secs(15);
                while !release.exists() && Instant::now() < wait_until {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if !release.exists() {
                    let _ = std::fs::write(enter.with_extension("expired"), b"expired\n");
                }
            }
            if let Some(ms) = slow {
                std::thread::sleep(Duration::from_millis(ms));
            }
            service.append_events(reg.event_seq).map_err(|e| std::io::Error::new(e.kind(), format!("couldn't save the agents event log: {e}")))?;
            for entry in unfinished.into_values() {
                service.recover_start(&mut reg, entry)?;
            }
            // Write `minder-state.json` FIRST and publish `registry.json` LAST
            // so `registry.json`'s atomic rename is the registration commit
            // point: a failure on either save never leaves a rolled-back child
            // published in `registry.json` on disk!
            minder_state.save_to(&paths.dir.join("minder-state.json"))?;
            reg.save_to(&paths.registry)?;
            // Astra #1: Clear successfully committed IDs from `provisional_ids`
            // (and any persisted `unsaved_recovery_ids`) under the state mutex
            // BEFORE releasing `write_lock` (`_held`) so no queued writer B can
            // snapshot without A and erase A after A returns success!
            if !commit_owned.is_empty() || !persisted_recovery_ids.is_empty() {
                let mut st = service.lock();
                for id in &commit_owned {
                    st.provisional_ids.remove(id);
                    st.unsaved_recovery_ids.remove(id);
                }
                for id in &persisted_recovery_ids {
                    st.unsaved_recovery_ids.remove(id);
                }
            }
            if let Err(e) = service.compact_events_if_needed(16 << 20) {
                logged!("olo agents: events compaction failed: {e}");
            }
            Ok(())
        })
        .await
        .map_err(|e| std::io::Error::other(format!("writer task failed: {e}")))?
    }

    /// Only on the final writer, after all earlier commits. Never replace
    /// a registered tab or its permissions with an unfinished start.
    fn recover_start(&self, reg: &mut SubagentRegistry, mut entry: NativeSubagent) -> std::io::Result<()> {
        let conflicts = |other: &NativeSubagent| {
            other.id == entry.id || (other.host_key == entry.host_key && other.session_id == entry.session_id && (other.window_id == entry.window_id || other.block_id == entry.block_id))
        };
        if reg.entries.iter().chain(&reg.tabs).any(conflicts) {
            return Ok(());
        }
        reg.turns.remove(&entry.id);
        reg.boxes.remove(&entry.id);
        reg.codex_prompts.remove(&entry.id);
        // A provisional ID may already have appeared in a tab or a list.
        // Keep it if its startup approval list can be disabled. A writer
        // still installing that list must never authorize the recovered tab.
        let file = self.leave_file(&entry.id);
        let disabled = file.with_file_name(format!("interrupted-{:08x}.txt", self.incarnation));
        let lease = self.leave_lock(&entry.id).try_lock_owned();
        let clean = lease.is_ok()
            && match std::fs::symlink_metadata(&file) {
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
                Ok(meta) if meta.is_file() => matches!(std::fs::symlink_metadata(&disabled), Err(e) if e.kind() == std::io::ErrorKind::NotFound) && std::fs::rename(&file, &disabled).is_ok(),
                _ => false,
            };
        if !clean {
            let old = entry.id.clone();
            let root = self.paths.dir.join("minders");
            std::fs::create_dir_all(&root)?;
            let mut reserved = false;
            for _ in 0..64 {
                let id = olo_rex_link::agents::new_subagent_id();
                if id == old || reg.entries.iter().chain(&reg.tabs).any(|e| e.id == id) {
                    continue;
                }
                match std::fs::create_dir(root.join(&id)) {
                    Ok(()) => {
                        entry.id = id;
                        reserved = true;
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e),
                }
            }
            if !reserved {
                return Err(std::io::Error::other("could not reserve a clean ID for an interrupted start"));
            }
            logged!("olo agents: recovering tab {} as {} because {} can still have startup permissions", entry.window_id, entry.id, old);
        }
        reg.entries.push(entry);
        Ok(())
    }

    // ---- Those that ask ----

    /// `frame` as a follower of `scope` is told it ([`FollowScope`]): a
    /// snapshot of what it may see; an agent of its own; a record gone of
    /// one it was shown; nothing else. `shown`: what it has been shown.
    ///
    /// `tabs`: whether it is told the tabs agents made themselves
    /// (`SubagentRegistry::tabs`), each a place in the tree: only a
    /// follower of everything that said it knows one from a child
    /// (`wire::CAP_TABS`). No agent's follower is told one as a child of
    /// its own; and a desktop of before would take one for a child, and
    /// ask its record what its pane may do of the desktop.
    fn scoped_frame(&self, frame: Frame, scope: &FollowScope, tabs: bool, shown: &mut HashSet<String>) -> Option<Frame> {
        let tabs = tabs && *scope == FollowScope::Host;
        let frame = match frame {
            // Only the desktop's Activity feed needs the open-turn flag.
            Frame::Agent { mut agent } if !tabs => {
                if agent.entry.tab {
                    return None;
                }
                agent.codex_turn = false;
                Frame::Agent { agent }
            }
            Frame::Snapshot { proto, cursor, mut agents } if !tabs => {
                agents.retain_mut(|a| {
                    a.codex_turn = false;
                    !a.entry.tab
                });
                Frame::Snapshot { proto, cursor, agents }
            }
            frame => frame,
        };
        if *scope == FollowScope::Host {
            return Some(frame);
        }
        match frame {
            Frame::Snapshot { proto, cursor, agents } => {
                let st = self.lock();
                let agents: Vec<AgentView> = agents.into_iter().filter(|a| scope.sees_agent(&st.reg, &a.entry)).collect();
                *shown = agents.iter().map(|a| a.entry.id.clone()).collect();
                Some(Frame::Snapshot { proto, cursor, agents })
            }
            Frame::Agent { agent } => {
                let sees = scope.sees_agent(&self.lock().reg, &agent.entry);
                if sees {
                    shown.insert(agent.entry.id.clone());
                }
                sees.then_some(Frame::Agent { agent })
            }
            Frame::Gone { id } => shown.remove(&id).then_some(Frame::Gone { id }),
        }
    }

    /// Whether a follower of `scope` may go on being told: a child's, while
    /// it runs (round 2: an exited child's following went on); a pane's,
    /// while its session, read again where it has changed, puts the pane in
    /// the window it was scoped by (round 3: a pane moved to another window
    /// was told its old one's questions; a session that can't be read ends
    /// it, and the follower asks again).
    async fn scope_stands(&self, scope: &FollowScope) -> bool {
        match scope {
            FollowScope::Subtree { child: Some(id), .. } => self.lock().reg.entries.iter().rev().any(|e| e.id == *id && e.exited_at.is_none()),
            FollowScope::Subtree { session, window, block: Some(block), .. } => {
                self.seen(session).await.is_ok() && self.lock().sessions.get(session).is_some_and(|s| s.fresh && s.blocks.get(block) == Some(window))
            }
            _ => true,
        }
    }

    /// Subscribe while the registry is locked so the first update after
    /// a snapshot cannot show an older state. Leave out provisional entries.
    fn snapshot(&self) -> (Frame, broadcast::Receiver<Frame>) {
        let st = self.lock();
        let updates = self.frames.subscribe();
        let cursor = st.log.latest_seq();
        let agents = st
            .reg
            .entries
            .iter()
            .filter(|entry| !st.provisional_ids.contains(&entry.id) && !(entry.exited_at.is_none() && st.live.get(&entry.id).is_some_and(|l| !l.committed)))
            .map(|entry| Self::child_view(&st, entry.clone()))
            // (The tabs agents made, each under its parent: `tell_tab`.)
            .chain(st.reg.tabs.iter().map(|tab| AgentView { entry: tab.clone(), state: SubagentLiveState::Working, summary: None, codex_turn: false }))
            .collect();
        (Frame::Snapshot { proto: PROTO, cursor, agents }, updates)
    }

    /// Validates that an adopted child ID is a single normal filesystem
    /// component (rejecting empty, `/`, `\`, `..`, `.`, or NUL so list/rules
    /// path joins can never escape agentd's state directory — Astra Addl #1).
    fn is_safe_child_id(id: &str) -> bool {
        if id.is_empty() || id.len() > 128 || id.contains('\0') || id.contains('/') || id.contains('\\') {
            return false;
        }
        let mut comps = std::path::Path::new(id).components();
        matches!((comps.next(), comps.next()), (Some(std::path::Component::Normal(_)), None))
    }

    /// Children an earlier Olo's desktop kept (it was their keeper then):
    /// taken over once, those whose tabs are still there as live.
    ///
    /// - Rejects missing/malformed JSON payloads or unsafe path IDs (exit 2;
    ///   never acknowledges `"Took over 0"`).
    /// - Serializes concurrent migrations through commit via `adopt_lock`.
    /// - Validates batch-internal duplicates/conflicts AND checks in-flight
    ///   `provisional_ids`/`reserved_ids` and durable committed records
    ///   (flushing any `unsaved_recovery_ids` before acknowledging duplicates).
    /// - Uses three-way anchor presence (`Present` / `Gone` / `Unknown`) so a
    ///   temporary Rex error never stamps a live child as exited.
    /// - Fails WITHOUT `"Took over"` in stdout if ANY live registration or
    ///   durable ended-record persistence fails.
    async fn adopt(self: &Arc<Self>, obj: Option<&Value>) -> Response {
        let Some(agents_val) = obj.and_then(|v| v.get("agents")) else {
            return Response::err("adopt", "malformed adopt payload: missing `agents` array", 2);
        };
        if !agents_val.is_array() {
            return Response::err("adopt", "malformed adopt payload: `agents` must be an array", 2);
        }
        let given: Vec<NativeSubagent> = match serde_json::from_value(agents_val.clone()) {
            Ok(v) => v,
            Err(e) => return Response::err("adopt", format!("malformed adopt payload: {e}"), 2),
        };
        // Pre-validate every ID is a safe single path component AND check
        // batch-internal duplicates/conflicts BEFORE staging anything (Astra #3 / Addl #1).
        let mut deduped: Vec<NativeSubagent> = Vec::with_capacity(given.len());
        let durable_ids: Vec<_> = given.iter().map(|e| e.id.clone()).collect();
        for entry in given {
            if !Self::is_safe_child_id(&entry.id) {
                return Response::err("adopt", format!("invalid adopted child id `{}`: must be a single path component", entry.id), 2);
            }
            if let Some(prev) = deduped.iter().find(|e| e.id == entry.id || (e.session_id == entry.session_id && e.window_id == entry.window_id)) {
                // Never discard evidence from a second record. In particular,
                // a legacy record without a PID cannot stand in for both
                // an exited program and a later live one.
                if same_start(prev, &entry) && prev.last_pid == entry.last_pid && prev.exited_at.is_some() == entry.exited_at.is_some() {
                    continue;
                }
                return Response::err(
                    "adopt",
                    format!("conflicting records inside adopt batch: `{}` (tab {}/{}) vs `{}` (tab {}/{})", prev.id, prev.session_id, prev.window_id, entry.id, entry.session_id, entry.window_id),
                    1,
                );
            }
            deduped.push(entry);
        }
        let _adopt_guard = self.adopt_lock.lock().await;
        let mut taken = 0usize;
        let mut ended_added: Vec<String> = Vec::new();
        let mut confirm_existing = false;
        for mut entry in deduped.iter().cloned() {
            entry.host_key = HOST.to_owned();
            entry.forget_guessed_session();
            // Imported records never carry minder privileges or assignments:
            // strip them unconditionally so `adopt` cannot forge a minder.
            entry.shared_minder = false;
            entry.minded_by = None;
            entry.minds = None;
            if entry.role.as_deref().is_some_and(|r| r.trim().eq_ignore_ascii_case("minder")) {
                entry.role = None;
            }
            // Check against in-flight starts (`reserved_ids`, other `provisional_ids`),
            // already-staged `ended_added`, and durable committed records (Astra #3 / #13 / Neon #6).
            enum DupOutcome {
                New,
                Existing,
                Conflict(String),
            }
            let dup_check = {
                let st = self.lock();
                if st.reserved_ids.contains(&entry.id) {
                    DupOutcome::Conflict(format!("adopted entry `{}` conflicts with an in-flight start", entry.id))
                } else if let Some(existing) = st.reg.entries.iter().find(|e| e.id == entry.id || (e.session_id == entry.session_id && e.window_id == entry.window_id)) {
                    let exact = same_import(existing, &entry);
                    let other_provisional = st.provisional_ids.contains(&existing.id) && !ended_added.contains(&existing.id);
                    if other_provisional {
                        DupOutcome::Conflict(format!("adopted entry `{}` conflicts with an uncommitted in-flight registration", entry.id))
                    } else if !exact {
                        DupOutcome::Conflict(format!(
                            "conflicting existing record `{}` (tab {}/{}) for adopted entry `{}` (tab {}/{})",
                            existing.id, existing.session_id, existing.window_id, entry.id, entry.session_id, entry.window_id
                        ))
                    } else {
                        DupOutcome::Existing
                    }
                } else {
                    DupOutcome::New
                }
            };
            match dup_check {
                DupOutcome::Existing => {
                    // Include unsaved recovery records in this same
                    // checked write before confirming them as duplicates.
                    confirm_existing = true;
                    continue;
                }
                DupOutcome::New => {}
                DupOutcome::Conflict(why) => {
                    if !ended_added.is_empty() {
                        let mut st = self.lock();
                        st.reg.entries.retain(|r| !ended_added.contains(&r.id));
                        for id in &ended_added {
                            st.provisional_ids.remove(id);
                        }
                    }
                    return Response::err("adopt", why, 1);
                }
            }
            if entry.exited_at.is_none() {
                match self.anchor_presence(&entry).await {
                    TabPresence::Present => {
                        if let Err(e) = self.begin(entry, true).await {
                            if !ended_added.is_empty() {
                                let mut st = self.lock();
                                st.reg.entries.retain(|r| !ended_added.contains(&r.id));
                                for id in &ended_added {
                                    st.provisional_ids.remove(id);
                                }
                            }
                            return Response::err("adopt", format!("failed to persist adopted live child: {e}"), 1);
                        }
                        taken += 1;
                    }
                    TabPresence::Gone => {
                        entry.exited_at = Some(now_unix_ms() as i64);
                        let id = entry.id.clone();
                        {
                            let mut st = self.lock();
                            st.provisional_ids.insert(id.clone());
                            st.reg.entries.push(entry);
                        }
                        ended_added.push(id);
                        taken += 1;
                    }
                    TabPresence::Unknown(why) => {
                        if !ended_added.is_empty() {
                            let mut st = self.lock();
                            st.reg.entries.retain(|r| !ended_added.contains(&r.id));
                            for id in &ended_added {
                                st.provisional_ids.remove(id);
                            }
                        }
                        return Response::err("adopt", format!("couldn't verify tab presence for live child `{}`: {why}", entry.id), 1);
                    }
                }
            } else {
                let id = entry.id.clone();
                {
                    let mut st = self.lock();
                    st.provisional_ids.insert(id.clone());
                    st.reg.entries.push(entry);
                }
                ended_added.push(id);
                taken += 1;
            }
        }
        // A live import commits one child at a time. The first can
        // exit and be pruned before the next child's commit.
        if deduped.len() > 1 || !ended_added.is_empty() || confirm_existing {
            let commit_refs: Vec<&str> = ended_added.iter().map(String::as_str).collect();
            if let Err(e) = self.write_with_commit(false, &commit_refs, false, &deduped).await {
                let mut st = self.lock();
                st.reg.entries.retain(|r| !ended_added.contains(&r.id));
                for id in &ended_added {
                    st.provisional_ids.remove(id);
                }
                return Response::err("adopt", format!("failed to persist adopted child records: {e}"), 1);
            }
            // The commit already removed `ended_added` from
            // `provisional_ids` under `state` mutex BEFORE releasing `write_lock`.
            for id in &ended_added {
                self.tell_entry(id);
            }
        }
        Response::ok(format!("Took over {taken} child record(s).\n"), json!({ "ok": true, "adopted": taken, "durable_ids": durable_ids }))
    }

    /// One connection: a request, and its answer (or, for `follow`,
    /// everything and then each change until the asker goes).
    async fn serve_one(self: Arc<Self>, stream: UnixStream) {
        self.serve_from(stream, std::path::Path::new("/proc"), option_env!("OLO_RELEASE_TAG")).await;
    }

    async fn serve_from(self: Arc<Self>, stream: UnixStream, proc_root: &std::path::Path, release: Option<&str>) {
        let peer_pid = stream.peer_cred().ok().and_then(|c| c.pid());
        // (The account's own alone: the socket's folder is too, and this says so again.)
        if stream.peer_cred().map(|c| c.uid()).ok() != Some(unsafe { libc::geteuid() }) {
            return;
        }
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read);
        let mut line = String::new();
        let mut limited = (&mut lines).take(REQUEST_MOST as u64);
        let said = |answer: &Response| serde_json::to_string(answer).unwrap_or_default() + "\n";
        if limited.read_line(&mut line).await.is_err() || !line.ends_with('\n') {
            if line.len() >= REQUEST_MOST {
                let _ = write
                    .write_all(
                        format!("\n{}", said(&Response::err("", format!("a request of more than {} MiB (a long prompt goes in a file the agent is told to read)", REQUEST_MOST >> 20), 2))).as_bytes(),
                    )
                    .await;
            }
            return;
        }
        let Ok(mut req) = serde_json::from_str::<Request>(&line) else {
            let _ = write.write_all(format!("\n{}", said(&Response::err("", "a request that isn't one", 2))).as_bytes()).await;
            return;
        };
        req.peer = peer_pid;
        // Authenticate and gate the caller BEFORE protocol/later-build handover,
        // `follow`, `adopt`, `retire`, `ping`, or `policy` so a restricted caller
        // (minder, exited child, or child calling `adopt`) can never trigger a
        // service handover or reach service-wide operations. For `policy`,
        // authenticate strictly by the querying peer's PID (never `req.block`,
        // which names the subject pane Rex is asking about).
        let caller = if req.op == "policy" { self.caller_by_peer(peer_pid) } else { self.caller(&req, peer_pid).await };
        if let Some(refused) = self.gate_caller(&req, &caller) {
            let wire = if req.op == "follow" { said(&refused) } else { format!("\n{}", said(&refused)) };
            let _ = write.write_all(wire.as_bytes()).await;
            let _ = write.shutdown().await;
            return;
        }
        // A retire that names the service it means (`--expect-pid PID`),
        // read before anything else is done with it: another service by
        // now refuses it, nothing done, and a word without a number is no
        // word (Astra and Neon, round 1: a later build's retire was a
        // handover before the pid was looked at, and `--expect-pid` with
        // no value, or as `--expect-pid=PID`, retired whatever ran).
        // (A retire in a later protocol than this build's: its words may mean
        // what this build can't read, and nothing is done by them. Round 2:
        // it passed both the version gate and the hold's.)
        if req.op == "retire" && req.proto > PROTO {
            let refused = Response::err("retire", format!("this host's agents service speaks protocol {PROTO}, and a retire of protocol {} is not one it can read: nothing was done", req.proto), 69);
            let _ = write.write_all(format!("\n{}", said(&refused)).as_bytes()).await;
            let _ = write.shutdown().await;
            return;
        }
        if req.op == "retire"
            && let Some(refused) = expect_pid_refusal(&req.args)
        {
            let _ = write.write_all(format!("\n{}", said(&refused)).as_bytes()).await;
            let _ = write.shutdown().await;
            return;
        }
        // A new protocol still asks the old service to hand over.
        // Explicit retirement has its own checks and named successor.
        let next = if req.op == "retire" { None } else { peer_pid.and_then(|pid| later_helper(proc_root, pid, release, &req)) };
        if req.op != "retire" && (req.proto > PROTO || next.is_some()) {
            match self.held() {
                None => {
                    let _ = write.write_all(format!("\n{}", said(&Response { ok: false, stdout: String::new(), stderr: String::new(), code: 75, data: json!({ "handover": true }) })).as_bytes()).await;
                    if let Some(next) = next {
                        *self.successor.lock().unwrap_or_else(|e| e.into_inner()) = Some(next);
                    }
                    self.retire.notify_one();
                    return;
                }
                // Held (`held`): this service stays the one that
                // serves. A later build that speaks as this one does is
                // answered by it like any asker; one that speaks what
                // this one doesn't is told why it can't be.
                Some(why) if req.proto > PROTO => {
                    let msg = format!(
                        "this host's agents service is held at the build it runs, and a later Olo's `olo agent` speaks what that build doesn't: it is answered once the hold is lifted ({}: {why})",
                        self.hold_file().display()
                    );
                    let _ = write.write_all(format!("\n{}", said(&Response::err(&req.op, msg, 69))).as_bytes()).await;
                    return;
                }
                Some(why) => {
                    if !self.said_held.swap(true, std::sync::atomic::Ordering::Relaxed) {
                        logged!("a later build of the helper asked, and was answered by this one, not handed the service: held ({}: {why})", self.hold_file().display());
                    }
                }
            }
        }
        if req.op == "follow" {
            if self.lock().retiring {
                return;
            }
            // (Whose agents and words it is told: `FollowScope`. A pane named
            // and not found is told nothing at all.)
            let scope = match follow_scope(&req, &caller) {
                Ok(scope) => scope,
                Err(refused) => {
                    let _ = write.write_all(said(&refused).as_bytes()).await;
                    let _ = write.shutdown().await;
                    return;
                }
            };
            // (Escalations beside the frames, for a follower that asked:
            // `wire::CAP_ESCALATION`. None for one of before.)
            let mut told = req.caps.iter().any(|c| c == olo_rex_link::agents::wire::CAP_ESCALATION).then(|| self.told.subscribe());
            let mut last_told = self.lock().log.latest_seq();
            let mut shown: HashSet<String> = HashSet::new();
            // (The tabs agents made, for a follower that knows one from a
            // child: `wire::CAP_TABS`.)
            let tabs = req.caps.iter().any(|c| c == olo_rex_link::agents::wire::CAP_TABS);
            let (first, mut frames) = self.snapshot();
            let Some(first) = self.scoped_frame(first, &scope, tabs, &mut shown) else { return };
            if write.write_all((serde_json::to_string(&first).unwrap_or_default() + "\n").as_bytes()).await.is_err() {
                return;
            }
            // (What a follower sends is no part of the protocol: read into a
            // buffer of its own size, and let go, never gathered: Astra, round 2.)
            let mut sent = [0u8; 256];
            loop {
                tokio::select! {
                    _ = self.wait_retiring() => return,
                    note = async { told.as_mut().expect("guarded").recv().await }, if told.is_some() => {
                        if matches!(note, Err(broadcast::error::RecvError::Closed)) {
                            told = None;
                            continue;
                        }
                        let notes = {
                            let st = self.lock();
                            let (notes, now) = told_after(note, last_told, |ev| scope.sees_event(ev), &st.log);
                            last_told = now;
                            notes
                        };
                        if !notes.is_empty() && let Err(e) = self.journal_through(last_told).await {
                            logged!("olo agents: cannot forward an unsaved escalation: {e}");
                            return;
                        }
                        if !self.scope_stands(&scope).await {
                            return;
                        }
                        for note in notes {
                            if write.write_all((serde_json::to_string(&note).unwrap_or_default() + "\n").as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                    frame = frames.recv() => {
                        let frame = match frame {
                            Ok(frame) => frame,
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                let (snapshot, updates) = self.snapshot();
                                frames = updates;
                                snapshot
                            }
                            Err(broadcast::error::RecvError::Closed) => return,
                        };
                        if !self.scope_stands(&scope).await {
                            return;
                        }
                        let Some(frame) = self.scoped_frame(frame, &scope, tabs, &mut shown) else { continue };
                        if write.write_all((serde_json::to_string(&frame).unwrap_or_default() + "\n").as_bytes()).await.is_err() {
                            return;
                        }
                    }
                    // (The follower went, or closed its side.)
                    n = lines.read(&mut sent) => if n.unwrap_or(0) == 0 { return },
                }
            }
        }
        // Check `retiring` atomically under `self.lock()` right alongside
        // incrementing `doing` / `active_watches` BEFORE writing `TAKEN` (`\n`),
        // so any connection accepted after retirement begins gets `NotTaken`
        // and retries cleanly on the successor.
        let waits = matches!(req.op.as_str(), "watch" | "wait");
        let is_retire = req.op == "retire";
        struct ActiveOpGuard<'a> {
            service: &'a Service,
            waits: bool,
            counted: bool,
        }
        impl Drop for ActiveOpGuard<'_> {
            fn drop(&mut self) {
                if !self.counted {
                    return;
                }
                {
                    let mut st = self.service.lock();
                    if self.waits {
                        st.active_watches = st.active_watches.saturating_sub(1);
                    } else {
                        st.doing = st.doing.saturating_sub(1);
                    }
                }
                self.service.idle.notify_one();
            }
        }
        {
            let mut st = self.lock();
            if st.retiring {
                return;
            }
            if waits {
                st.active_watches += 1;
            } else if !is_retire {
                st.doing += 1;
            }
        }
        let active_guard = ActiveOpGuard { service: &self, waits, counted: !is_retire };
        // Taken: said before anything is done (`wire::TAKEN`).
        if tokio::time::timeout(Duration::from_secs(5), write.write_all(b"\n")).await.map_or(true, |r| r.is_err()) {
            return;
        }
        // A disconnected desktop cannot confirm a delivery. Stop the
        // routed request before it types more or presses Return. The
        // sender treats a lost response as uncertain and never replays it.
        // (An asker sends nothing between its request and the answer's end:
        // its end is read for, into a buffer of its own size, and anything it
        // sends then is no part of the protocol and lets the watch go, never
        // gathered into a line that has no end (Astra, round 2). Its receipt
        // is read only after the answer, `RECEIPT_ACK`.)
        let mut sent = [0u8; 64];
        let mut answer = if req.op == "tell-routed" {
            tokio::select! {
                biased;
                _ = lines.read(&mut sent) => None,
                answer = self.answer(&req, &caller) => Some(answer),
            }
        } else if waits {
            tokio::select! {
                answer = self.answer(&req, &caller) => Some(answer),
                _ = self.wait_retiring() => None,
                _ = lines.read(&mut sent) => None,
            }
        } else {
            Some(self.answer(&req, &caller).await)
        };
        if let Some(reply) = answer.as_mut()
            && reply.ok
            && (waits || req.op == "escalate")
            && let Some(seq) = reply.data["cursor"].as_u64()
            && let Err(e) = self.journal_through(seq).await
        {
            if let Some(token) = reply.data["receipt"].as_u64() {
                self.receipt_lost(token);
            }
            *reply = Response::err(&req.op, format!("the service could not save this event: {e}"), 1);
        }
        // End mutation accounting (`st.doing` / `st.active_watches`) as soon as
        // the operation itself finishes, BEFORE writing the reply over the client
        // socket, and bound reply delivery so a stalled client reader can NEVER
        // block handover drain! Save a delivery kept for its receipt
        // (`wire::CAP_RECEIPT`): its accounting stands until the receipt is in
        // and written, or its time is up (the write's 10 s, `receipt_within`),
        // so a handover's last save never writes it as it was while it is on
        // its way, to be told again by the successor (Neon, round 1).
        let receipt = answer.as_ref().and_then(|a| a.data["receipt"].as_u64());
        if receipt.is_none() {
            drop(active_guard);
        }
        if let Some(answer) = answer {
            let bytes = said(&answer);
            let written = tokio::time::timeout(Duration::from_secs(10), async {
                let whole = write.write_all(bytes.as_bytes()).await.is_ok();
                if receipt.is_some() {
                    let _ = write.flush().await;
                } else {
                    let _ = write.shutdown().await;
                }
                whole
            })
            .await
            .unwrap_or(false);
            // A delivery kept for its receipt (`wire::CAP_RECEIPT`): it
            // stands once the asker says it read the answer whole, and is
            // put back to be told again where it never says so. The write
            // half stays open until the watermark is durable on disk so the
            // client's bounded EOF wait never races a `kill -9` crash.
            if let Some(token) = receipt {
                // (Its words and its newline, and not a byte more read: a
                // line that runs on, or ends unended, is no receipt. Astra,
                // round 1.)
                let want = format!("{} {token}\n", olo_rex_link::agents::wire::RECEIPT_ACK);
                let mut ack = Vec::with_capacity(want.len() + 1);
                let mut bounded = (&mut lines).take(want.len() as u64 + 1);
                let arrived = written && matches!(tokio::time::timeout(receipt_within(), bounded.read_until(b'\n', &mut ack)).await, Ok(Ok(_))) && ack == want.as_bytes();
                if arrived {
                    if self.receipt_arrived(token)
                        && let Err(e) = self.write_now().await
                    {
                        logged!("olo agents: a delivery's receipt came and its watermark couldn't be written: {e}");
                    }
                } else {
                    logged!("olo agents: a delivery's answer wasn't seen to arrive (receipt {token}): kept to be told again");
                    self.receipt_lost(token);
                }
                let _ = write.shutdown().await;
            }
        }
    }

    async fn answer(self: &Arc<Self>, req: &Request, caller: &super::ops::Caller) -> Response {
        match req.op.as_str() {
            // (`hands_over`: it starts its successor itself, `retire --to`;
            // `expects`: it is retired only by an asker that names it,
            // `retire --expect-pid PID`.)
            "ping" => Response::ok(String::new(), json!({ "ok": true, "proto": PROTO, "pid": std::process::id(), "cursor": self.lock().log.latest_seq(), "hands_over": true, "expects": true })),
            // (`--expect-pid PID`: checked as the request came in,
            // `expect_pid_refusal`, before any handover.)
            // (Held: only one that says it knows of the hold ends this
            // service; `tools/dev/host-upgrade --even-if-held`.)
            "retire" if !req.args.iter().any(|a| a == "--even-if-held") && self.held().is_some() => Response::err(
                "retire",
                format!("this host's agents service is held at the build it runs ({}: {}); `retire --even-if-held` ends it all the same", self.hold_file().display(), self.held().unwrap_or_default()),
                69,
            ),
            "retire" => {
                // (`--to HELPER`: its successor, started by this service
                // itself as it ends, so no other build's can start in
                // between.) Wait on the handover-outcome oneshot (outside
                // `st.doing` accounting) so callers receive a non-zero error
                // if handover aborts on drain timeout or failed save (Neon #1 / Astra #22)!
                let to = req.args.iter().position(|a| a == "--to").map(|i| req.args.get(i + 1).map(PathBuf::from));
                let names_successor = to.is_some();
                if let Some(to) = to {
                    let Some(to) = to else { return Response::err("retire", "--to requires the helper that takes over (its whole path)", 2) };
                    let pinned = match successor_pinned(&to, &to) {
                        Ok(pinned) => pinned,
                        Err(why) => return Response::err("retire", format!("--to {}: {why}", to.display()), 2),
                    };
                    *self.successor.lock().unwrap_or_else(|e| e.into_inner()) = Some((to, pinned));
                }
                // (Ended past its hold with no successor named: the hold no
                // longer holds this build, and the next asker starts its own;
                // said so once the retirement is committed, `serve`.)
                if !names_successor && req.args.iter().any(|a| a == "--even-if-held") {
                    self.clear_serving_build.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                let (tx, rx) = tokio::sync::oneshot::channel();
                self.retire_waiters.lock().unwrap_or_else(|e| e.into_inner()).push(tx);
                self.retire.notify_one();
                match tokio::time::timeout(Duration::from_secs(75), rx).await {
                    Ok(Ok(Ok(()))) => Response::ok(String::new(), json!({ "ok": true, "handed_over": true })),
                    Ok(Ok(Err(why))) => Response::err("retire", why, 1),
                    Ok(Err(_)) => Response::ok(String::new(), json!({ "ok": true })),
                    Err(_) => Response::err("retire", "timed out waiting for handover outcome", 1),
                }
            }
            "adopt" => self.adopt(req.obj.as_ref()).await,
            "policy" => self.policy(req).await,
            _ => self.agent_op(req, caller).await,
        }
    }

    /// Which child a process (or the pane it names) is, and what that
    /// child may ask of the desktop: what a desktop asks before it does
    /// something for a pane it doesn't know as a child. The process's
    /// ancestors say whose tab it runs in, whatever pane it names.
    async fn policy(self: &Arc<Self>, req: &Request) -> Response {
        let pid = req.obj.as_ref().and_then(|o| o["pid"].as_i64()).map(|p| p as i32).filter(|p| *p > 1);
        let child = self.caller(req, pid).await.child;
        Response::ok(String::new(), json!({ "ok": true, "child": child.as_ref().map(|c| &c.id), "desktop": child.as_ref().map(|c| c.desktop_policy.describe()) }))
    }
}

/// The lock a running service holds: the file is locked for as long as
/// its descriptor lives.
fn take_lock(paths: &Paths) -> Option<std::fs::File> {
    use std::os::fd::AsRawFd as _;
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&paths.lock).ok()?;
    // SAFETY: a lock on a descriptor this function owns.
    (unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(file)
}

fn private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } {
        return Err(std::io::Error::other(format!("{} isn't a folder of this account's", dir.display())));
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// Reaps abandoned temp files from interrupted previous saves/compactions
/// once this service holds the exclusive service lock.
fn reap_stale_temps(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for ent in entries.flatten() {
        let name = ent.file_name();
        let s = name.to_string_lossy();
        if s.starts_with("events.jsonl.tmp.") || s.starts_with("registry.json.tmp.") || s.starts_with("minder-state.json.tmp.") || s.starts_with("serving-build.tmp.") {
            let _ = std::fs::remove_file(ent.path());
        }
    }
}

/// Service-private minder delivery state persisted across handovers so a
/// running minder keeps its per-subject cursors, rules generations, and
/// pending exit reports without replaying already-delivered events.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct MinderStateDisk {
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    unhealthy_minders: HashSet<String>,
    #[serde(default)]
    seen: Vec<(String, String, u64)>,
    #[serde(default)]
    minding_seen: Vec<(String, String, u64)>,
    #[serde(default)]
    watcher_seen: Vec<(String, String, u64)>,
    #[serde(default)]
    rules_gen: HashMap<String, u64>,
    #[serde(default)]
    pending_rules_rev: Vec<(String, String, u64, String)>,
    #[serde(default)]
    pending_exit_reports: HashMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pending_exits: HashMap<String, HashMap<String, SubagentEvent>>,
}

impl MinderStateDisk {
    fn from_state(st: &State) -> Self {
        // (A watermark a delivery moved that isn't known to have arrived
        // is written as it stood before: a service that ends meanwhile
        // leaves the prompt to be told again, never told to nobody.)
        let before_receipt = |moved: Moved, w: &str, a: &str, seq: u64| -> Option<u64> {
            match st.pending_receipts.values().find(|r| r.moved == moved && r.wk == w && r.agent_id == a && r.inserted_seq == seq) {
                Some(r) => r.prev,
                None => Some(seq),
            }
        };
        let kept = |moved: Moved, marks: &HashMap<(String, String), u64>| -> Vec<(String, String, u64)> {
            marks.iter().filter_map(|((w, a), s)| before_receipt(moved, w, a, *s).map(|s| (w.clone(), a.clone(), s))).collect()
        };
        Self {
            unhealthy_minders: st.unhealthy_minders.clone(),
            seen: kept(Moved::Seen, &st.seen),
            minding_seen: kept(Moved::Minding, &st.minding_seen),
            watcher_seen: kept(Moved::Watcher, &st.watcher_seen),
            rules_gen: st.rules_gen.clone(),
            pending_rules_rev: st.pending_rules_rev.iter().map(|((m, a), (g, p))| (m.clone(), a.clone(), *g, p.clone())).collect(),
            pending_exit_reports: st.pending_exit_reports.iter().map(|(m, s)| (m.clone(), s.iter().cloned().collect())).collect(),
            pending_exits: st.pending_exits.clone(),
        }
    }

    fn load_from(path: &std::path::Path) -> Self {
        std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    fn max_seen_seq(&self) -> u64 {
        self.seen.iter().map(|(_, _, s)| *s).chain(self.minding_seen.iter().map(|(_, _, s)| *s)).chain(self.watcher_seen.iter().map(|(_, _, s)| *s)).max().unwrap_or(0)
    }

    fn save_to(&self, path: &std::path::Path) -> std::io::Result<()> {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(1);

        struct TempGuard {
            path: PathBuf,
            armed: bool,
        }
        impl Drop for TempGuard {
            fn drop(&mut self) {
                if self.armed {
                    let _ = std::fs::remove_file(&self.path);
                }
            }
        }

        let json = serde_json::to_string(self).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let mut created = None;
        for _ in 0..64 {
            let tmp = path.with_extension(format!("json.tmp.{}.{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
            match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp) {
                Ok(f) => {
                    created = Some((tmp, f));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        let Some((tmp, mut f)) = created else {
            return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "couldn't allocate unique minder-state temp file"));
        };
        let mut guard = TempGuard { path: tmp.clone(), armed: true };
        f.write_all(json.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)?;
        guard.armed = false;
        Ok(())
    }
}

fn load_events(paths: &Paths, start_seq: u64) -> SubagentEventLog {
    use olo_rex_link::agents::events::MAX_EVENT_LOG;
    use std::io::{BufRead as _, Read as _};
    use std::os::unix::fs::OpenOptionsExt as _;

    // A partial UTF-8 character must affect only its own line. Keep
    // memory proportional to the ring, even after a long gap between
    // compactions. Older logs can contain out-of-order rows.
    let mut events = std::collections::BTreeMap::new();
    let mut skipped = 0usize;
    let load = (|| -> std::io::Result<()> {
        let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&paths.events)?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::other("the agents event log isn't a regular file"));
        }
        let mut input = std::io::BufReader::new(file);
        let mut row = Vec::new();
        loop {
            row.clear();
            if (&mut input).take(16 << 20).read_until(b'\n', &mut row)? == 0 {
                break;
            }
            if !row.ends_with(b"\n") {
                input.skip_until(b'\n')?;
                skipped += 1;
                continue;
            }
            let Ok(event) = serde_json::from_slice::<SubagentEvent>(&row) else {
                skipped += 1;
                continue;
            };
            events.entry(event.seq).or_insert(event);
            if events.len() > MAX_EVENT_LOG {
                events.pop_first();
            }
        }
        Ok(())
    })();
    if let Err(e) = load
        && e.kind() != std::io::ErrorKind::NotFound
    {
        logged!("olo agents: couldn't read the event log: {e}");
    }
    if skipped != 0 {
        logged!("olo agents: skipped {skipped} incomplete or invalid event log rows");
    }
    let log = SubagentEventLog::restored(events.into_values().collect(), start_seq);
    // (`OLO_REX_AGENTS_TEST_RING`: a ring of so many, for a test that rolls
    // it with a few events.)
    match std::env::var("OLO_REX_AGENTS_TEST_RING").ok().filter(|_| Service::test_env_allowed()).and_then(|v| v.parse::<usize>().ok()) {
        Some(max) => log.with_max(max),
        None => log,
    }
}

/// A tab's explicit label, if somebody gave it one. Rex assigns an
/// unlabelled tab `"Window "` followed by the last 8 characters of its
/// window id (`apps/rex/src/hub.rs::tab_label`), which is a placeholder
/// rather than a name (`NEST-NAMES`).
fn explicit_label<'a>(label: &'a str, window: &str) -> Option<&'a str> {
    let label = label.trim();
    let placeholder = label.strip_prefix("Window ").is_some_and(|id| id.len() == 8 && window.ends_with(id));
    (!label.is_empty() && !placeholder).then_some(label)
}

fn is_bare_shell(name: &str) -> bool {
    matches!(name, "sh" | "bash" | "zsh" | "dash" | "fish")
}

/// First meaningful command extracted from a `sh -c` / `bash -c` script,
/// skipping shell boilerplate (`trap`, `set`, `export`, `cd`, `umask`, …).
fn first_shell_command(script: &str) -> Vec<String> {
    for part in script.split(['\n', ';']).flat_map(|s| s.split("&&")) {
        let trimmed = part.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut words: Vec<String> = trimmed.split_whitespace().map(|w| w.trim_matches(|c| c == '\'' || c == '"').to_owned()).filter(|w| !w.is_empty()).collect();
        while words.first().is_some_and(|w| w.contains('=') && !w.starts_with('-') && w.bytes().next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')) {
            words.remove(0);
        }
        if words.first().is_some_and(|w| w == "exec") {
            words.remove(0);
        }
        let Some(head) = words.first() else { continue };
        if matches!(head.as_str(), "set" | "trap" | "export" | "cd" | "umask" | "unset" | "shopt" | "ulimit" | "source" | ".") {
            continue;
        }
        return words;
    }
    Vec::new()
}

/// Concise human title for a placed tab derived from its process argv,
/// peeling transparent launcher wrappers (`setsid`, `env`, `nohup`, `nice`,
/// `timeout`, `sh -c`/`bash -c`) so a row reads e.g. `just dev` instead of
/// `bash` over `setsid` (`NEST-NAMES`).
fn command_title_from_argv(argv: &[String]) -> Option<String> {
    let mut args: Vec<String> = argv.iter().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect();
    for _ in 0..6 {
        let first = args.first()?;
        let base = std::path::Path::new(first).file_name().and_then(|s| s.to_str()).unwrap_or(first.as_str()).to_owned();
        match base.as_str() {
            "env" => {
                let mut i = 1;
                while i < args.len() {
                    let a = args[i].as_str();
                    if a == "--" {
                        i += 1;
                        break;
                    } else if matches!(a, "-u" | "-C" | "--unset" | "--chdir") {
                        i += 2;
                    } else if a.starts_with('-') || (a.contains('=') && !a.starts_with('/')) {
                        i += 1;
                    } else {
                        break;
                    }
                }
                if i >= args.len() {
                    break;
                }
                args.drain(..i);
            }
            "setsid" | "nohup" | "nice" | "ionice" | "stdbuf" | "chrt" => {
                let mut i = 1;
                while i < args.len() {
                    let a = args[i].as_str();
                    if a == "--" {
                        i += 1;
                        break;
                    } else if matches!(a, "-n" | "-c" | "-p" | "-i" | "-o" | "-e") {
                        i += 2;
                    } else if a.starts_with('-') {
                        i += 1;
                    } else {
                        break;
                    }
                }
                if i >= args.len() {
                    break;
                }
                args.drain(..i);
            }
            "timeout" => {
                let mut i = 1;
                while i < args.len() {
                    let a = args[i].as_str();
                    if a == "--" {
                        i += 1;
                        break;
                    } else if matches!(a, "-k" | "-s" | "--kill-after" | "--signal") {
                        i += 2;
                    } else if a.starts_with('-') {
                        i += 1;
                    } else {
                        break;
                    }
                }
                // Skip timeout's duration positional argument.
                if i + 1 < args.len() {
                    args.drain(..=i);
                } else {
                    break;
                }
            }
            "sh" | "bash" | "zsh" | "dash" | "fish" => {
                let mut i = 1;
                let mut script_arg: Option<String> = None;
                while i < args.len() {
                    let a = args[i].as_str();
                    if a == "--" {
                        i += 1;
                        break;
                    } else if matches!(a, "-o" | "+o") {
                        i += 2;
                    } else if a == "-c" || (a.starts_with('-') && !a.starts_with("--") && a.ends_with('c')) {
                        script_arg = args.get(i + 1).cloned();
                        break;
                    } else if a.starts_with('-') || a.starts_with('+') {
                        i += 1;
                    } else {
                        break;
                    }
                }
                if let Some(script) = script_arg {
                    let inner = first_shell_command(&script);
                    if !inner.is_empty() {
                        args = inner;
                        continue;
                    }
                } else if i < args.len() {
                    // Running a script file directly (`bash /path/to/run.sh ...`).
                    args.drain(..i);
                    continue;
                }
                break;
            }
            _ => break,
        }
    }
    let first = args.first()?;
    let prog = std::path::Path::new(first).file_name().and_then(|s| s.to_str()).filter(|s| !s.is_empty()).unwrap_or(first.as_str());
    let mut parts: Vec<String> = vec![prog.to_owned()];
    let mut rest = args.iter().skip(1).peekable();
    if matches!(prog, "python" | "python3" | "node" | "ruby" | "perl") {
        // Skip interpreter flags like `-I`, `-u`, `-B` to surface the script name.
        while let Some(a) = rest.peek() {
            if a.starts_with('-') && a.as_str() != "-m" {
                rest.next();
            } else {
                break;
            }
        }
    }
    for a in rest.take(3) {
        let short = if a.contains('/') && a.len() > 20 { std::path::Path::new(a).file_name().and_then(|s| s.to_str()).unwrap_or(a.as_str()) } else { a.as_str() };
        if !short.is_empty() {
            parts.push(short.to_owned());
        }
    }
    let joined = parts.join(" ");
    let title = match joined.char_indices().nth(48) {
        Some((i, _)) => format!("{}…", joined[..i].trim_end()),
        None => joined,
    };
    (!title.is_empty()).then_some(title)
}

fn read_proc_argv(pid: i32) -> Option<Vec<String>> {
    if pid <= 0 {
        return None;
    }
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let argv: Vec<String> = bytes.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect();
    (!argv.is_empty()).then_some(argv)
}

/// Human-readable title for an unlabelled placed tab from `terminal.process`.
fn placed_tab_title(p: &Value) -> String {
    let fg_title = p["foreground"]["pid"].as_i64().and_then(|pid| read_proc_argv(pid as i32)).and_then(|argv| command_title_from_argv(&argv));
    let child_title = p["child"]["pid"].as_i64().and_then(|pid| read_proc_argv(pid as i32)).and_then(|argv| command_title_from_argv(&argv));
    match (fg_title, child_title) {
        (Some(fg), Some(ch)) if is_bare_shell(&fg) && !is_bare_shell(&ch) => ch,
        (Some(fg), _) => fg,
        (None, Some(ch)) => ch,
        (None, None) => p["foreground"]["name"].as_str().or_else(|| p["child"]["name"].as_str()).unwrap_or_default().to_owned(),
    }
}

/// Runs the service for the Rex server at `server` until it has nothing
/// left to do. 0: ended in order, or another is running; 69: the server
/// couldn't be reached.
/// The lock's descriptor, where the service before this one handed it
/// down ([`start_successor`]): named in the environment.
const LOCK_FD: &str = "OLO_REX_AGENTS_LOCK_FD";
/// Optional write-end pipe descriptor handed to a successor so it can
/// signal once it has connected to Rex and called `session.attach_all`
/// (before the incumbent freezes `events_task`, closing `NEST-GAP`).
const READY_FD: &str = "OLO_REX_AGENTS_READY_FD";

/// Exit code and lock/handover-pipe handles returned from [`serve`] so the
/// caller (`client.rs`) explicitly drops the Tokio runtime BEFORE releasing
/// the exclusive lock and closing the successor's handover pipe.
pub struct ServeExit {
    pub code: i32,
    _lock: Option<std::fs::File>,
    _successor_pipe: Option<tokio::process::ChildStdin>,
}

impl ServeExit {
    fn exit(code: i32) -> Self {
        Self { code, _lock: None, _successor_pipe: None }
    }
}

/// Signals the incumbent that this successor has attached to Rex and is
/// buffering session events (`NEST-GAP`), then closes the ready fd.
fn signal_handover_ready() {
    let Some(fd) = std::env::var(READY_FD).ok().and_then(|v| v.parse::<i32>().ok()) else {
        return;
    };
    // SAFETY: called during single-threaded handover startup before spawning tasks.
    unsafe {
        std::env::remove_var(READY_FD);
        let b = b'R';
        let _ = libc::write(fd, (&raw const b).cast(), 1);
        libc::close(fd);
    }
}

/// Waits asynchronously up to `wait_dur` for the successor to signal on its
/// ready pipe (or close it on early failure/old binary). Never fails handover:
/// returns `true` if the successor explicitly signalled ready.
async fn wait_handover_ready(owned: std::os::fd::OwnedFd, wait_dur: Duration) -> bool {
    use std::os::fd::AsRawFd as _;
    let Ok(async_fd) = (unsafe { tokio::io::unix::AsyncFd::register_with_interest(owned, tokio::io::Interest::READABLE) }) else {
        return false;
    };
    let deadline = tokio::time::Instant::now() + wait_dur;
    let mut buf = [0u8; 8];
    loop {
        let Ok(Ok(mut ready)) = tokio::time::timeout_at(deadline, async_fd.readable()).await else {
            return false;
        };
        // SAFETY: valid owned fd and stack buffer.
        let n = unsafe { libc::read(async_fd.get_ref().as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            return true;
        }
        if n == 0 {
            return false;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::WouldBlock {
            ready.clear_ready();
            continue;
        }
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return false;
    }
}

/// Waits asynchronously for actual EOF on the inherited handover pipe (stdin)
/// using `AsyncFd` within `wait_dur`. Returns `Err` on timeout or read error
/// without leaving a lingering blocking thread behind.
async fn wait_pipe_eof(wait_dur: Duration) -> Result<(), String> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    // SAFETY: dup stdin with CLOEXEC so we own an independent descriptor and
    // set O_NONBLOCK on the inherited handover pipe.
    let owned: OwnedFd = unsafe {
        let fd = libc::fcntl(libc::STDIN_FILENO, libc::F_DUPFD_CLOEXEC, 3);
        if fd < 0 {
            return Err(format!("dup handover stdin failed: {}", std::io::Error::last_os_error()));
        }
        let owned = OwnedFd::from_raw_fd(fd);
        let flags = libc::fcntl(owned.as_raw_fd(), libc::F_GETFL);
        if flags < 0 || libc::fcntl(owned.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) != 0 {
            return Err(format!("set O_NONBLOCK on handover stdin failed: {}", std::io::Error::last_os_error()));
        }
        owned
    };
    wait_fd_eof(owned, wait_dur).await
}

async fn wait_fd_eof(owned: std::os::fd::OwnedFd, wait_dur: Duration) -> Result<(), String> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: `owned` is an owned descriptor moved into `AsyncFd` and closed only on Drop.
    let async_fd = unsafe { tokio::io::unix::AsyncFd::register_with_interest(owned, tokio::io::Interest::READABLE) }.map_err(|e| format!("register handover pipe with reactor failed: {e}"))?;
    let deadline = tokio::time::Instant::now() + wait_dur;
    let mut buf = [0u8; 64];
    loop {
        let mut ready = match tokio::time::timeout_at(deadline, async_fd.readable()).await {
            Ok(Ok(guard)) => guard,
            Ok(Err(e)) => return Err(format!("handover pipe poll error: {e}")),
            Err(_) => return Err(format!("predecessor did not close handover pipe within {}ms", wait_dur.as_millis())),
        };
        loop {
            // SAFETY: valid owned fd and stack buffer.
            let n = unsafe { libc::read(async_fd.get_ref().as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n == 0 {
                return Ok(());
            }
            if n > 0 {
                continue;
            }
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(e) if e == libc::EAGAIN || e == libc::EWOULDBLOCK => {
                    ready.clear_ready();
                    break;
                }
                _ => return Err(format!("handover pipe read error: {err}")),
            }
        }
    }
}

/// How a retirement ends once its final save is done: whether the hold's
/// word for this build is taken away (`clear_asked`: a retire past its
/// hold with no successor), and what its waiters are told. `successor`:
/// how starting a successor named went, where one was started.
fn retired_as(effective_why: &str, saved: bool, clear_asked: bool, successor: Option<&Result<(), String>>) -> (bool, Result<(), String>) {
    // (Done: the retirement asked for, and saved. The hold's word goes
    // only then, and a successor named is said to have taken over only
    // where it started. Astra, round 3.)
    let done = effective_why == "handed over" && saved;
    let told = match successor {
        _ if !done && !saved => Err(format!("handover ended without successor ({effective_why}): its final save failed")),
        _ if !done => Err(format!("handover ended without successor ({effective_why})")),
        Some(Err(e)) => Err(format!("its successor couldn't be started ({e}): whoever asks next starts a service")),
        _ => Ok(()),
    };
    (clear_asked && done, told)
}

/// A helper named to take over (`exe`, its whole path), opened as it is
/// checked (`at`: `exe` itself, or the very file a process runs,
/// `/proc/PID/exe`), and checked through what was opened: a program
/// named olo-rex-link…, a regular file of this account's that it may run.
/// `O_PATH`: nothing of it read, no wait on a pipe put at its name. It is
/// started through what was opened as this service ends, whatever is put
/// at its name meanwhile (Astra, round 3: the file at the name by then was
/// started, another than the one checked).
fn successor_pinned(exe: &std::path::Path, at: &std::path::Path) -> Result<std::fs::File, String> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
    let refused = || "not a helper of this account's own (a program named olo-rex-link…, by its whole path)".to_owned();
    let named = exe.is_absolute() && exe.file_name().is_some_and(|n| n.to_string_lossy().starts_with("olo-rex-link"));
    if !named {
        return Err(refused());
    }
    let pinned = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_CLOEXEC).open(at).map_err(|e| e.to_string())?;
    let meta = pinned.metadata().map_err(|e| e.to_string())?;
    // SAFETY: geteuid has no preconditions.
    if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(refused());
    }
    Ok(pinned)
}

/// A spawned successor service, held open across the incumbent's freeze +
/// final save (`NEST-GAP`). Dropping `stdin` delivers EOF so the successor
/// reads the final registry and serves; if final save fails or SIGTERM
/// interrupts handover, `child` is killed before releasing the lock.
struct SpawnedSuccessor {
    stdin: tokio::process::ChildStdin,
    ready: std::os::fd::OwnedFd,
    child: tokio::process::Child,
}

/// A predecessor can hand the service to an older helper which never
/// signals readiness. An unsuccessful launcher might also have passed
/// its input to a daemon. Refuse only a failed exit with no reader
/// left to receive the handover.
async fn successor_ready(ready: std::os::fd::OwnedFd, input: &tokio::process::ChildStdin, child: &mut tokio::process::Child, within: Duration) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd as _;
    let deadline = tokio::time::Instant::now() + within;
    if wait_handover_ready(ready, within).await {
        return Ok(true);
    }
    // Closing a descriptor can precede delivery of the exit status.
    // Use only the time left in the original readiness wait.
    if let Ok(Ok(status)) = tokio::time::timeout_at(deadline, child.wait()).await
        && !status.success()
    {
        let mut pipe = libc::pollfd { fd: input.as_raw_fd(), events: 0, revents: 0 };
        // SAFETY: one live pipe descriptor, no blocking or writes.
        if unsafe { libc::poll(&raw mut pipe, 1, 0) } > 0 && pipe.revents & libc::POLLERR != 0 {
            return Err(std::io::Error::other(format!("the successor exited before taking over ({status})")));
        }
    }
    Ok(false)
}

/// Starts the service that takes over from this one, as this one ends:
/// `exe agent --server SERVER serve`, in a session of its own, with
/// **this service's lock in its hand** (the lock's own descriptor, left
/// open across the exec in the child alone and named in [`LOCK_FD`]:
/// the lock is on the open file, so it is never free for another to
/// take), a [`READY_FD`] pipe so the successor signals once it has attached
/// to Rex and is buffering events (`NEST-GAP`), and its input a pipe this
/// service holds open until after its runtime has dropped: the successor
/// serves ONLY when that pipe reaches EOF.
fn start_successor(exe: &std::path::Path, server: &std::path::Path, paths: &Paths, lock: &std::fs::File) -> std::io::Result<SpawnedSuccessor> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::os::unix::process::CommandExt as _;
    let log = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(&paths.log)?;
    let mut ready_fds = [0i32; 2];
    // SAFETY: valid 2-element array for pipe2.
    if unsafe { libc::pipe2(ready_fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: pipe2 succeeded and returned two owned fds.
    let (ready_read, ready_write) = unsafe { (OwnedFd::from_raw_fd(ready_fds[0]), OwnedFd::from_raw_fd(ready_fds[1])) };
    let handed = lock.as_raw_fd();
    let ready_w = ready_write.as_raw_fd();
    let mut command = std::process::Command::new(exe);
    command
        .args(["agent", "--server"])
        .arg(server)
        .arg("serve")
        .env(LOCK_FD, handed.to_string())
        .env(READY_FD, ready_w.to_string())
        .stdin(std::process::Stdio::piped())
        .stdout(log.try_clone()?)
        .stderr(log)
        .current_dir("/");
    // SAFETY: between fork and exec, async-signal-safe calls only: a
    // session of its own, and the lock + ready-pipe write descriptors
    // cleared of CLOEXEC in the child alone.
    unsafe {
        command.pre_exec(move || {
            libc::setsid();
            if libc::fcntl(handed, libc::F_SETFD, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(ready_w, libc::F_SETFD, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = tokio::process::Command::from(command).spawn()?;
    drop(ready_write);
    let stdin = child.stdin.take().ok_or_else(|| std::io::Error::other("its input couldn't be held"))?;
    Ok(SpawnedSuccessor { stdin, ready: ready_read, child })
}

/// The lock the service before this one handed down, where it did: the
/// descriptor [`LOCK_FD`] names, taken only if it is this service's own
/// lock file (anything else named there is left alone).
fn handed_lock(paths: &Paths) -> Option<std::fs::File> {
    use std::os::fd::FromRawFd as _;
    use std::os::unix::fs::MetadataExt as _;
    let fd: i32 = std::env::var(LOCK_FD).ok()?.parse().ok()?;
    // SAFETY: before the runtime has any other thread; nothing else reads the environment now.
    unsafe { std::env::remove_var(LOCK_FD) };
    let ours = std::fs::metadata(&paths.lock).ok()?;
    // SAFETY: `fstat` on a number; nothing is owned until it is seen to be the lock.
    let theirs = unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        (libc::fstat(fd, &mut st) == 0).then_some(st)
    }?;
    if theirs.st_dev as u64 != ours.dev() || theirs.st_ino as u64 != ours.ino() {
        return None;
    }
    // SAFETY: the descriptor is this process's, handed down for this.
    unsafe {
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        Some(std::fs::File::from_raw_fd(fd))
    }
}

/// `SIGTERM` and `SIGINT` held back from here on (asked before the
/// runtime starts, so every thread of it holds them back too), and a
/// descriptor they are read from instead, with who sent them
/// (`signalfd`).
pub fn end_signals() -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd as _;
    // SAFETY: a signal set of this function's own, and two calls on it.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        if libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
            return None;
        }
        let fd = libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
        if fd < 0 {
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            return None;
        }
        Some(std::os::fd::OwnedFd::from_raw_fd(fd))
    }
}

/// A signal as the log has it: which, and its sender (its pid, what it
/// is and where it runs, read at once: it may be gone a moment later).
fn signal_said(info: &libc::signalfd_siginfo) -> String {
    let which = match info.ssi_signo as i32 {
        libc::SIGTERM => "SIGTERM",
        libc::SIGINT => "SIGINT",
        _ => "a signal",
    };
    let pid = info.ssi_pid;
    if pid == 0 {
        return format!("{which} from the kernel (code {})", info.ssi_code);
    }
    let read = |what: &str| std::fs::read(format!("/proc/{pid}/{what}")).ok();
    let command = read("cmdline").map(|b| b.split(|c| *c == 0).filter(|p| !p.is_empty()).map(|p| String::from_utf8_lossy(p).into_owned()).collect::<Vec<_>>().join(" ")).filter(|c| !c.is_empty());
    let command = command.map_or_else(|| "a process that has gone".to_owned(), |c| c.chars().take(200).collect());
    let cgroup = read("cgroup").and_then(|b| String::from_utf8_lossy(&b).lines().find_map(|l| l.strip_prefix("0::").map(str::to_owned))).map(|c| format!(", in {c}")).unwrap_or_default();
    format!("{which} from pid {pid} (uid {}): {command}{cgroup}", info.ssi_uid)
}

pub async fn serve(server: PathBuf, paths: Paths, signals: Option<std::os::fd::OwnedFd>) -> ServeExit {
    if let Err(e) = private_dir(&paths.dir).and_then(|()| paths.socket.parent().map_or(Ok(()), private_dir)) {
        logged!("olo agents: {e}");
        return ServeExit::exit(1);
    }
    // One service at a time. Handed its lock by the service before it
    // (`start_successor`): connect to Rex and attach session events BEFORE
    // waiting for EOF on the inherited handover pipe so tabs created during
    // the incumbent's freeze + final save are captured (`NEST-GAP`), while
    // still requiring actual EOF before reading the registry or binding the
    // socket.
    let waited = Instant::now();
    let (lock, rex, mut events) = if let Some(lock) = handed_lock(&paths) {
        let (rex, events) = match Rex::connect(&server).await {
            Ok(connected) => connected,
            Err(e) => {
                logged!("olo agents: the Rex server at {} couldn't be reached: {e}", server.display());
                return ServeExit::exit(69);
            }
        };
        if let Err(e) = rex.call("session.attach_all", json!({ "event_scope": "session" })).await {
            logged!("olo agents: the Rex server wouldn't say what happens in its sessions: {e}");
            return ServeExit::exit(69);
        }
        // Attached and buffering incoming Rex events (including immediate
        // Maker reads on `client_connected`): tell incumbent it may freeze.
        signal_handover_ready();
        let wait_dur = if Service::test_env_allowed() {
            std::env::var("OLO_REX_AGENTS_HANDOVER_WAIT_MS").ok().and_then(|v| v.parse::<u64>().ok()).filter(|ms| *ms > 0).map(Duration::from_millis).unwrap_or(Duration::from_secs(60))
        } else {
            Duration::from_secs(60)
        };
        if let Err(why) = wait_pipe_eof(wait_dur).await {
            logged!("olo agents: handover aborted without starting: {why}");
            return ServeExit::exit(75);
        }
        reap_stale_temps(&paths.dir);
        (lock, rex, events)
    } else {
        let lock = loop {
            if let Some(lock) = take_lock(&paths) {
                break lock;
            }
            // (It serves: this one has nothing to do. Wait budget exceeds the
            // retiring predecessor's drain + final-save window.)
            if std::os::unix::net::UnixStream::connect(&paths.socket).is_ok() || waited.elapsed() > Duration::from_secs(55) {
                return ServeExit::exit(0);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        // Exclusive service lock is held: reap any abandoned temp files left by
        // a previously killed compaction or save.
        reap_stale_temps(&paths.dir);
        let (rex, events) = match Rex::connect(&server).await {
            Ok(connected) => connected,
            Err(e) => {
                logged!("olo agents: the Rex server at {} couldn't be reached: {e}", server.display());
                return ServeExit::exit(69);
            }
        };
        if let Err(e) = rex.call("session.attach_all", json!({ "event_scope": "session" })).await {
            logged!("olo agents: the Rex server wouldn't say what happens in its sessions: {e}");
            return ServeExit::exit(69);
        }
        (lock, rex, events)
    };
    let mut reg = match SubagentRegistry::read_from(&paths.registry) {
        Ok(reg) => reg,
        Err(why) => {
            logged!("olo agents: {why}");
            return ServeExit::exit(69);
        }
    };
    // Advance monotonic service generation so approval box keys
    // (`b{n}-g{gen}-{inc:08x}-{hash:08x}`) can never collide across service
    // handovers or restarts even if the same child asks an identical prompt first.
    reg.service_gen = reg.service_gen.saturating_add(1);
    let minder_disk = MinderStateDisk::load_from(&paths.dir.join("minder-state.json"));
    let history = paths.clone();
    let cursor = reg.event_seq.max(minder_disk.max_seen_seq());
    let log = match tokio::task::spawn_blocking(move || load_events(&history, cursor)).await {
        Ok(log) => log,
        Err(e) => {
            logged!("olo agents: the event reader stopped: {e}");
            return ServeExit::exit(1);
        }
    };
    let _ = std::fs::remove_file(&paths.socket);
    let mut listener = match UnixListener::bind(&paths.socket) {
        Ok(listener) => listener,
        Err(e) => {
            logged!("olo agents: couldn't listen at {}: {e}", paths.socket.display());
            return ServeExit::exit(1);
        }
    };
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&paths.socket, std::fs::Permissions::from_mode(0o600));
    }
    // Persist the incremented `service_gen` AFTER binding the listening socket
    // (minimizing the socket-down handover window) and BEFORE accepting any
    // client request. Fail startup cleanly if persisting `service_gen` fails
    // so a generation is never served without durable reservation (in addition,
    // `incarnation` embeds a fresh random per-process token in every box key).
    if paths.registry.exists()
        && let Err(e) = reg.save_to(&paths.registry)
    {
        logged!("olo agents: couldn't persist service generation {}: {e}", reg.service_gen);
        drop(listener);
        let _ = std::fs::remove_file(&paths.socket);
        return ServeExit::exit(1);
    }
    let incarnation = new_service_incarnation();
    // (The build that serves, said where the next asker looks while a hold
    // is there: one that has ended by itself is started again as this
    // build, whoever asks: `wire::SERVING_BUILD`.)
    // Its path and its file's identity (`/proc/self/exe`, device and
    // inode): a file installed over that path since is another build, and
    // never started for this one (Astra, round 1).
    if let (Ok(exe), Ok(id)) = (std::env::current_exe(), std::fs::metadata("/proc/self/exe")) {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::MetadataExt as _;
        let mut said = exe.as_os_str().as_bytes().to_vec();
        said.extend_from_slice(format!("\n{} {}\n", id.dev(), id.ino()).as_bytes());
        let tmp = paths.dir.join(format!("{}.tmp.{}", olo_rex_link::agents::wire::SERVING_BUILD, std::process::id()));
        if let Err(e) = std::fs::write(&tmp, &said).and_then(|()| std::fs::rename(&tmp, paths.dir.join(olo_rex_link::agents::wire::SERVING_BUILD))) {
            let _ = std::fs::remove_file(&tmp);
            // (The build before's word left in place would name another
            // build than this one: taken away; and said either way, round 2.)
            match std::fs::remove_file(paths.dir.join(olo_rex_link::agents::wire::SERVING_BUILD)) {
                Ok(()) => logged!("olo agents: couldn't say which build serves ({e}): the build before's word taken away; a held service that ends is started as its asker's build"),
                Err(gone) if gone.kind() == std::io::ErrorKind::NotFound => logged!("olo agents: couldn't say which build serves ({e}): a held service that ends is started as its asker's build"),
                Err(kept) => logged!("olo agents: couldn't say which build serves ({e}), nor take the build before's word away ({kept}): a held service that ends may be started as another"),
            }
        }
    } else {
        logged!("olo agents: couldn't tell which file this build is: a held service that ends is started as its asker's build");
    }
    logged!(
        "olo agents: serving (pid {}, {}, gen {})",
        std::process::id(),
        std::env::current_exe().ok().and_then(|exe| exe.file_name().map(|name| name.to_string_lossy().into_owned())).unwrap_or_default(),
        reg.service_gen,
    );
    let (frames, _) = broadcast::channel(1024);
    let (retiring_tx, retiring_rx) = tokio::sync::watch::channel(false);
    let watcher_seen = {
        let live_ids: HashSet<&str> = reg.entries.iter().filter(|e| e.exited_at.is_none()).map(|e| e.id.as_str()).collect();
        let mut kept: HashMap<(String, String), u64> = minder_disk
            .watcher_seen
            .into_iter()
            .filter(|(w, a, _)| live_ids.contains(a.as_str()) && watcher_owner_child(w).is_none_or(|cid| live_ids.contains(cid)))
            .map(|(w, a, s)| ((w, a), s))
            .collect();
        while kept.keys().filter(|(w, _)| is_capped_watcher_key(w)).count() > MAX_DETACHED_WATCHER_SEEN {
            if let Some(old) = kept.iter().filter(|(k, _)| is_capped_watcher_key(&k.0)).min_by_key(|(_, v)| **v).map(|(k, _)| k.clone()) {
                kept.remove(&old);
            } else {
                break;
            }
        }
        kept
    };
    let service = Arc::new(Service {
        rex,
        paths: paths.clone(),
        st: Mutex::new(State {
            reg,
            journal_seq: log.latest_seq(),
            repair_journal: false,
            log,
            live: HashMap::new(),
            sessions: HashMap::new(),
            clients: 0,
            doing: 0,
            active_watches: 0,
            retiring: false,
            ending: false,
            opening_starts: HashMap::new(),
            frozen: false,
            idle_since: None,
            server_sessions: HashSet::new(),
            makers: HashMap::new(),
            made: HashMap::new(),
            new_windows: HashMap::new(),
            let_go: HashMap::new(),
            closing_minders: HashSet::new(),
            unhealthy_minders: minder_disk.unhealthy_minders,
            empty_gen: HashMap::new(),
            reserved_ids: HashSet::new(),
            provisional_ids: HashSet::new(),
            unsaved_recovery_ids: HashSet::new(),
            pending_names: HashSet::new(),
            opening_minder: None,
            told: HashMap::new(),
            rules_gen: minder_disk.rules_gen,
            pending_rules_rev: minder_disk.pending_rules_rev.into_iter().map(|(m, a, g, p)| ((m, a), (g, p))).collect(),
            seen: minder_disk.seen.into_iter().map(|(m, a, s)| ((m, a), s)).collect(),
            minding_seen: minder_disk.minding_seen.into_iter().map(|(m, a, s)| ((m, a), s)).collect(),
            watcher_seen,
            pending_receipts: HashMap::new(),
            receipt_seq: 0,
            pending_exit_reports: minder_disk.pending_exit_reports.into_iter().map(|(m, v)| (m, v.into_iter().collect())).collect(),
            pending_exits: minder_disk.pending_exits,
            pending_minds: HashMap::new(),
            leave: HashMap::new(),
        }),
        changed: Notify::new(),
        frames,
        told: broadcast::channel(told_cap()).0,
        text_watchers: AtomicUsize::new(0),
        save: Notify::new(),
        idle: Notify::new(),
        retire: Notify::new(),
        retiring_tx,
        retiring_rx,
        successor: std::sync::Mutex::new(None),
        said_held: std::sync::atomic::AtomicBool::new(false),
        minder_gate: tokio::sync::Mutex::new(()),
        worker_locks: Mutex::new(HashMap::new()),
        write_lock: Arc::new(tokio::sync::Mutex::new(())),
        incarnation,
        adopt_lock: tokio::sync::Mutex::new(()),
        timers: Mutex::new(Vec::new()),
        leave_locks: Mutex::new(HashMap::new()),
        retire_waiters: Mutex::new(Vec::new()),
        clear_serving_build: std::sync::atomic::AtomicBool::new(false),
    });
    let (stop_writer, writer_stops) = tokio::sync::oneshot::channel();
    let writer = tokio::spawn(service.clone().writer(writer_stops));
    if let Err(why) = service.reconcile().await {
        logged!("olo agents: reconcile failed without altering live records: {why}");
        drop(listener);
        let _ = std::fs::remove_file(&paths.socket);
        let _ = stop_writer.send(());
        let _ = writer.await;
        return ServeExit::exit(69);
    }

    // (The server's sessions, from the start: it says each one made or
    // gone after this.) And the tabs agents made, where they stood.
    if let Ok(sessions) = service.session_ids().await {
        service.lock().server_sessions.extend(sessions);
    }
    service.tabs_kept().await;

    let (ended_tx, mut ended) = mpsc::unbounded_channel::<&'static str>();
    let events_task = {
        let (service, ended) = (service.clone(), ended_tx.clone());
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if let Event::Closed(why) = &event {
                    logged!("olo agents: the Rex server's connection ended: {why}");
                    let _ = ended.send("the Rex server went away");
                    return;
                }
                service.on_event(event).await;
            }
            let _ = ended.send("the Rex server went away");
        })
    };
    let retire_task = {
        let (service, ended) = (service.clone(), ended_tx.clone());
        tokio::spawn(async move {
            loop {
                service.retire.notified().await;
                let _ = ended.send("handed over");
            }
        })
    };
    let signal_task = {
        let ended = ended_tx.clone();
        tokio::spawn(async move {
            if let Some(fd) = signals.and_then(|fd| unsafe { tokio::io::unix::AsyncFd::register(fd) }.ok()) {
                use std::os::fd::AsRawFd as _;
                loop {
                    let Ok(mut ready) = fd.readable().await else { return };
                    let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
                    let size = std::mem::size_of::<libc::signalfd_siginfo>();
                    let read = unsafe { libc::read(fd.get_ref().as_raw_fd(), (&raw mut info).cast(), size) };
                    if read == size as isize {
                        logged!("olo agents: told to end by {}", signal_said(&info));
                        let _ = ended.send("told to end");
                        return;
                    }
                    ready.clear_ready();
                }
            }
            use tokio::signal::unix::{SignalKind, signal};
            let (Ok(mut term), Ok(mut int)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) else { return };
            tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
            let _ = ended.send("told to end");
        })
    };
    let idle_task = {
        let (service, ended) = (service.clone(), ended_tx.clone());
        tokio::spawn(async move {
            loop {
                let since = {
                    let mut st = service.lock();
                    // (While the server has a session, an agent in it may
                    // make a tab, and whose it is can only be read as it
                    // is made, `maker`: gone ten minutes after its last
                    // child, the service wasn't there to read it, and the
                    // tab stood at the top level.)
                    let busy = st.clients > 0 || st.reg.entries.iter().any(|e| e.exited_at.is_none()) || !st.server_sessions.is_empty();
                    if busy {
                        st.idle_since = None;
                    } else if st.idle_since.is_none() {
                        st.idle_since = Some(Instant::now());
                    }
                    st.idle_since
                };
                match since {
                    None => service.idle.notified().await,
                    Some(since) if since.elapsed() >= IDLE_EXIT => {
                        let _ = ended.send("nothing left to do");
                        return;
                    }
                    Some(since) => {
                        tokio::select! {
                            _ = tokio::time::sleep(IDLE_EXIT.saturating_sub(since.elapsed())) => {}
                            _ = service.idle.notified() => {}
                        }
                    }
                }
            }
        })
    };
    let handover_drain_limit = if Service::test_env_allowed() {
        std::env::var("OLO_REX_AGENTS_TEST_DRAIN_MS").ok().and_then(|v| v.parse::<u64>().ok()).filter(|ms| *ms > 0).map(Duration::from_millis).unwrap_or(Duration::from_secs(45))
    } else {
        Duration::from_secs(45)
    };
    // Neon #1 / Astra #12: On SIGTERM (`"told to end"`), allow 65 s so an
    // admitted `start` spanning two 30 s Rex RPCs (`new_window` + `attach`)
    // drains to a safe point rather than being abandoned!
    let term_drain_limit = Duration::from_secs(65);
    let mut spawned_child = None;
    let mut fatal_before_spawn = None;
    let why = 'serve: loop {
        let why = loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let service = service.clone();
                    tokio::spawn(async move {
                        {
                            let mut st = service.lock();
                            st.clients += 1;
                            st.idle_since = None;
                        }
                        service.clone().serve_one(stream).await;
                        service.lock().clients -= 1;
                        service.idle.notify_one();
                    });
                }
                why = ended.recv() => break why.unwrap_or("ended"),
            }
        };
        let drain_limit = if why == "told to end" { term_drain_limit } else { handover_drain_limit };
        // Close admission atomically, drop listener + socket, cancel active
        // watches/followers via level-triggered `retiring_tx` (zero lost wakeup),
        // and drain ALL accepted requests + active watches before freezing.
        {
            let mut st = service.lock();
            st.retiring = true;
            st.ending = why != "handed over";
        }
        drop(listener);
        let _ = std::fs::remove_file(&paths.socket);
        let _ = service.retiring_tx.send(true);

        let finishing = Instant::now();
        loop {
            let idle_wait = service.idle.notified();
            tokio::pin!(idle_wait);
            idle_wait.as_mut().enable();
            let remaining = {
                let st = service.lock();
                st.doing + st.active_watches
            };
            if remaining == 0 || finishing.elapsed() >= drain_limit {
                break;
            }
            tokio::select! {
                _ = idle_wait => {}
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
        }
        // Never abandon accepted mutations across a handover timeout: if
        // non-watch operations (`doing > 0`) are still running after the drain
        // deadline on `"handed over"`, check whether a fatal end reason
        // (`"told to end"` / `"the Rex server went away"`) arrived meanwhile;
        // if not, abort handover, re-bind the socket (while still holding the
        // exclusive `lock`), rearm eligible shared + 1:1 minder timers, report
        // error to explicit `retire` callers, and resume!
        let remaining_doing = service.lock().doing;
        if remaining_doing > 0 && why == "handed over" {
            let mut fatal_why: Option<&'static str> = None;
            while let Ok(queued) = ended.try_recv() {
                if matches!(queued, "told to end" | "the Rex server went away") {
                    fatal_why = Some(queued);
                }
            }
            if let Some(fatal) = fatal_why {
                logged!("olo agents: handover drain timed out with {remaining_doing} operation(s), and fatal `{fatal}` arrived; shutting down");
                *service.successor.lock().unwrap_or_else(|e| e.into_inner()) = None;
                service.notify_retire_waiters(Err(format!("handover aborted: {fatal}")));
                break 'serve fatal;
            }
            let _ = std::fs::remove_file(&paths.socket);
            match UnixListener::bind(&paths.socket) {
                Ok(rebound) => {
                    {
                        use std::os::unix::fs::PermissionsExt as _;
                        let _ = std::fs::set_permissions(&paths.socket, std::fs::Permissions::from_mode(0o600));
                    }
                    *service.successor.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    {
                        let mut st = service.lock();
                        st.retiring = false;
                    }
                    let _ = service.retiring_tx.send(false);
                    service.rearm_empty_minders();
                    let abort_msg = format!("handover aborted ({remaining_doing} accepted operation(s) still running after {}s drain); resuming service", drain_limit.as_secs());
                    logged!("olo agents: {abort_msg}");
                    service.notify_retire_waiters(Err(abort_msg));
                    listener = rebound;
                    continue 'serve;
                }
                Err(e) => {
                    logged!("olo agents: handover drain timed out with {remaining_doing} operation(s) running and socket rebind failed ({e}); shutting down without spawning successor");
                    *service.successor.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    service.notify_retire_waiters(Err(format!("handover aborted and socket rebind failed: {e}")));
                    break 'serve "drain timeout";
                }
            }
        }
        // Neon #1 / Astra #11: For `"handed over"`, run recoverable preflight
        // `write_now()` (with one 100 ms retry) BEFORE setting `st.frozen = true`!
        // Because `st.retiring == true && st.doing == 0`, no client mutations
        // can run, while live background exits/events/watchers continue intact
        // so a failed preflight save + resume drops ZERO events, watchers, or
        // 1:1 minder timers!
        if why == "handed over" {
            let mut preflight = service.write_now().await;
            if preflight.is_err() {
                tokio::time::sleep(Duration::from_millis(100)).await;
                preflight = service.write_now().await;
            }
            let mut fatal_why: Option<&'static str> = None;
            while let Ok(queued) = ended.try_recv() {
                if matches!(queued, "told to end" | "the Rex server went away") {
                    fatal_why = Some(queued);
                }
            }
            if let Some(fatal) = fatal_why {
                logged!("olo agents: handover interrupted by fatal `{fatal}`; shutting down without spawning successor");
                *service.successor.lock().unwrap_or_else(|e| e.into_inner()) = None;
                service.notify_retire_waiters(Err(format!("handover aborted: {fatal}")));
                break 'serve fatal;
            }
            // Keep the incumbent recoverable until the named successor
            // has had a chance to attach. The input pipe keeps it from
            // reading the registry before the final save.
            let preflight = async {
                preflight.map_err(|e| format!("handover preflight save failed: {e}"))?;
                let heir = service.successor.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some((exe, pinned)) = heir {
                    use std::os::fd::AsRawFd as _;
                    let through = PathBuf::from(format!("/proc/self/fd/{}", pinned.as_raw_fd()));
                    let SpawnedSuccessor { stdin, ready, mut child } = start_successor(&through, &server, &paths, &lock).map_err(|e| format!("couldn't start the successor: {e}"))?;
                    let attached = tokio::select! {
                        result = successor_ready(ready, &stdin, &mut child, Duration::from_millis(1500)) => result.map_err(|e| e.to_string())?,
                        queued = ended.recv() => {
                            if let Some(q @ ("told to end" | "the Rex server went away")) = queued {
                                fatal_before_spawn = Some(q);
                            }
                            false
                        }
                    };
                    if attached {
                        logged!("olo agents: successor attached to Rex before freeze ({})", exe.display());
                    }
                    spawned_child = Some((exe, stdin, child));
                }
                Ok::<_, String>(())
            }
            .await;
            if let Err(e) = preflight {
                let _ = std::fs::remove_file(&paths.socket);
                if let Ok(rebound) = UnixListener::bind(&paths.socket) {
                    {
                        use std::os::unix::fs::PermissionsExt as _;
                        let _ = std::fs::set_permissions(&paths.socket, std::fs::Permissions::from_mode(0o600));
                    }
                    *service.successor.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    {
                        let mut st = service.lock();
                        st.retiring = false;
                    }
                    let _ = service.retiring_tx.send(false);
                    service.rearm_empty_minders();
                    let abort_msg = format!("{e}. The current agents service is still running.");
                    logged!("olo agents: {abort_msg}");
                    service.notify_retire_waiters(Err(abort_msg));
                    listener = rebound;
                    continue 'serve;
                }
                logged!("olo agents: {e}. The service could not reopen its socket.");
                *service.successor.lock().unwrap_or_else(|e| e.into_inner()) = None;
                service.notify_retire_waiters(Err(e));
                break 'serve "handover failed";
            }
        }
        break 'serve why;
    };
    // On shutdown or after a successful handover preflight, stop the
    // workers and drain the writer. Only final_save can change the
    // registry after this point. Keep the successor waiting on its
    // pipe until that save completes.
    {
        let mut st = service.lock();
        st.frozen = true;
        for live in st.live.values_mut() {
            for task in live.tasks.drain(..) {
                task.abort();
            }
        }
    }
    for t in service.timers.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
        t.abort();
    }
    events_task.abort();
    retire_task.abort();
    signal_task.abort();
    idle_task.abort();
    tokio::task::yield_now().await;

    let _ = stop_writer.send(());
    let _ = writer.await;
    let final_save = service.final_save().await;
    if let Err(ref e) = final_save {
        logged!("olo agents: final save failed before ending ({why}): {e}");
    }
    // Astra #12: Check whether SIGTERM (`"told to end"`) arrived during the
    // final save before releasing the handover pipe to the successor!
    while let Ok(queued) = ended.try_recv() {
        if matches!(queued, "told to end" | "the Rex server went away") {
            fatal_before_spawn = Some(queued);
        }
    }
    let effective_why = fatal_before_spawn.unwrap_or(why);
    let can_spawn = effective_why == "handed over" && final_save.is_ok();
    let clear_asked = service.clear_serving_build.swap(false, std::sync::atomic::Ordering::SeqCst);
    let mut spawned = spawned_child.as_ref().map(|_| Ok(()));
    let successor_pipe = match spawned_child {
        Some((exe, stdin, _child)) if can_spawn => {
            logged!("olo agents: its successor is started ({}): it has this service's lock, and serves once this one has ended", exe.display());
            Some(stdin)
        }
        Some((exe, stdin, mut child)) => {
            logged!("olo agents: aborting pre-spawned successor ({}) because handover ended as `{effective_why}`", exe.display());
            let _ = child.kill().await;
            drop(stdin);
            spawned = None;
            None
        }
        None => None,
    };
    let (take_marker, mut told) = retired_as(effective_why, final_save.is_ok(), clear_asked, spawned.as_ref());
    // (Its retirement done and saved: a retire past its hold with no
    // successor takes the hold's word for this build away now, and says
    // where it couldn't; not done, the word stays.)
    if take_marker {
        match std::fs::remove_file(paths.dir.join(olo_rex_link::agents::wire::SERVING_BUILD)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                logged!("olo agents: retired past its hold, and the hold's word for this build couldn't be taken away ({e}): the next asker may start this build again");
                told = Err(format!("ended, and the hold's word for this build couldn't be taken away: {e}"));
            }
            _ => {}
        }
    } else if clear_asked {
        logged!(
            "olo agents: a retire past its hold ended as it wasn't asked ({effective_why}{}): the hold's word for this build stays",
            if final_save.is_ok() { "" } else { ", its final save failed" }
        );
    }
    service.notify_retire_waiters(told);
    // Let any waiting `retire` connection flush its outcome reply before exit.
    tokio::time::sleep(Duration::from_millis(20)).await;
    logged!("olo agents: ending ({effective_why})");
    ServeExit { code: i32::from(final_save.is_err()), _lock: Some(lock), _successor_pipe: successor_pipe }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A retirement ends as it was done: the hold's word for this build
    /// taken away only where the retirement asked for was done and saved;
    /// handed over only where a successor named was started (Astra, round
    /// 3: the word went after a failed final save, and a successor that
    /// never started was said to have taken over).
    #[test]
    fn a_retirement_ends_as_it_was_done() {
        let started: Result<(), String> = Ok(());
        let failed: Result<(), String> = Err("No such file or directory".into());
        let mut wrong = Vec::new();
        if retired_as("handed over", false, true, None).0 {
            wrong.push("the hold's word taken away after a failed final save");
        }
        if retired_as("told to end", true, true, None).0 {
            wrong.push("the hold's word taken away for an end that was no retirement");
        }
        if retired_as("handed over", true, true, None) != (true, Ok(())) {
            wrong.push("a retirement done and saved, its word kept");
        }
        if retired_as("handed over", true, false, Some(&failed)).1.is_ok() {
            wrong.push("a successor that never started, said to have taken over");
        }
        if retired_as("handed over", true, false, Some(&started)) != (false, Ok(())) {
            wrong.push("a successor started, not said so");
        }
        if retired_as("handed over", false, false, Some(&started)).1.is_ok() {
            wrong.push("a failed final save said to be handed over");
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The log's time is the calendar's: the first second, a leap day,
    /// and the handover its want was found at.
    #[test]
    fn the_logs_time_is_the_calendars() {
        assert_eq!(stamp_of(0), "1970-01-01 00:00:00Z");
        assert_eq!(stamp_of(1_709_208_000), "2024-02-29 12:00:00Z");
        assert_eq!(stamp_of(1_795_743_906), "2026-11-27 01:45:06Z");
        assert_eq!(stamp_of(1_798_761_599), "2026-12-31 23:59:59Z");
    }
}

#[cfg(test)]
mod box_tests {
    use super::*;
    use olo_agent_screen::{Agent, parse_approval};

    fn asking(command: &str) -> olo_agent_screen::ApprovalPrompt {
        let rule = "─".repeat(60);
        let dashed = "╌".repeat(60);
        let screen = format!(
            "● Bash({command})\n{rule}\n Bash command\n Make it so\n{dashed}\n │ {command}\n{dashed}\n Do you want to proceed?\n ❯ 1. Yes\n   2. Yes, and don’t ask again for: {command}\n   3. No\n Esc to cancel · Tab to amend\n"
        );
        parse_approval(Agent::Claude, &screen).expect("a box")
    }

    #[test]
    fn a_box_is_what_the_latest_reading_says() {
        let (a, b) = (asking("ls"), asking("cargo test"));
        let mut live = Live::new();
        // A reading in its order: its box, numbered; read again, the same.
        let first = live.box_after(Some(&a), false, 1, 0x1111_2222).0.unwrap();
        assert!(first.key.starts_with("b1-g1-11112222-") && !first.answered);
        assert_eq!(live.box_after(Some(&a), false, 1, 0x1111_2222).0, Some(first.clone()));
        // One that only reads (begun before the last taken): its own box where that stands, none for another's, and nothing changed.
        assert_eq!(peek_box(&live, Some(&a)), Some(first.clone()));
        assert_eq!(peek_box(&live, Some(&b)), None);
        assert_eq!(live.box_now.map(|x| x.number), Some(1));
        // Its answer written: kept through a frame with no box on it, and still answered when seen again.
        live.box_now.as_mut().unwrap().answered = true;
        assert_eq!(live.box_after(None, false, 1, 0x1111_2222), (None, false));
        let seen_again = live.box_after(Some(&a), false, 1, 0x1111_2222).0.unwrap();
        assert_eq!((seen_again.key, seen_again.answered), (first.key.clone(), true), "a repaint's empty frame put an answered box away");
        // A12: Same answered request whose choice list grows (2 -> 3 rows) MUST stay attached to the answered box (never minting a fresh box!)
        let mut a_two = a.clone();
        a_two.choices.remove(1);
        let mut grow = Live::new();
        let g1 = grow.box_after(Some(&a_two), false, 1, 0x1111_2222).0.unwrap();
        grow.box_now.as_mut().unwrap().answered = true;
        let g1_three = grow.box_after(Some(&a), false, 1, 0x1111_2222).0.unwrap();
        assert_eq!((g1_three.key, g1_three.answered), (g1.key, true), "A12: 2->3 choice redraw of same submitted request must stay answered");
        assert!(ListSkip::from_box(grow.box_now.unwrap()).matches(&a), "A12: ListSkip must match 2->3 choice redraw of same request");
        // A positive reading elsewhere retires the question even during navigation.
        live.box_now.as_mut().unwrap().arrow_to = Some(1);
        assert_eq!(live.box_after(None, true, 1, 0x1111_2222), (None, true));
        assert_eq!(live.last_elsewhere_box, 1);
        let successor = live.box_after(Some(&a), false, 1, 0x1111_2222).0.unwrap();
        assert!(successor.key.starts_with("b2-g1-11112222-") && !successor.answered, "identical box after positive elsewhere must get fresh number");
        // A8: Different incarnation token produces a distinct box key EVEN IF service_gen stayed identical (e.g. older helper dropped service_gen)!
        let mut after_handover = Live::new();
        let handover_box = after_handover.box_after(Some(&a), false, 1, 0x3333_4444).0.unwrap();
        assert!(handover_box.key.starts_with("b1-g1-33334444-"));
        assert_ne!(handover_box.key, first.key, "distinct per-process incarnation must never collide even with equal service_gen");
        // Another box in its place is another, unanswered.
        let second = live.box_after(Some(&b), false, 1, 0x1111_2222).0.unwrap();
        assert!(second.key.starts_with("b3-g1-11112222-") && !second.answered);
        // One not answered stays through a frame that has none, nothing to answer on it (round 1:
        // a repaint between two seconds of a countdown numbered it again) …
        assert_eq!(live.box_after(None, false, 1, 0x1111_2222), (None, false));
        assert_eq!(live.box_now.map(|x| x.number), Some(3));
        assert_eq!(live.box_after(Some(&b), false, 1, 0x1111_2222).0.unwrap().key, second.key);
        // … and goes with the agent seen elsewhere: the very same asked again after that is another.
        live.box_after(None, true, 1, 0x1111_2222);
        assert!(live.box_now.is_none());
        assert!(live.box_after(Some(&b), false, 1, 0x1111_2222).0.unwrap().key.starts_with("b4-g1-11112222-"));
        // A box kept from the list stays so through frames with none (no wall-clock expiry!), and is let go by another box.
        live.list_skip = Some(ListSkip::from_box(live.box_now.unwrap()));
        live.box_after(None, false, 1, 0x1111_2222);
        live.box_after(Some(&b), false, 1, 0x1111_2222);
        assert!(live.list_skip.is_some(), "kept from the list through an empty frame");
        live.box_after(Some(&a), false, 1, 0x1111_2222);
        assert!(live.list_skip.is_none());
        // …and by the agent seen plainly somewhere else: the same asked after that is another box, and the list's.
        live.list_skip = Some(ListSkip::from_box(live.box_now.unwrap()));
        live.box_after(None, true, 1, 0x1111_2222);
        assert!(live.list_skip.is_none(), "kept from the list though the agent was seen at work since");
        // The first conclusive reading of a child taken over (`adopted_pending`): what stands then is kept from the list.
        let mut taken_over = Live::new();
        taken_over.adopted_pending = true;
        // Blank frame does NOT clear `adopted_pending`.
        taken_over.box_after(None, false, 1, 0x1111_2222);
        assert!(taken_over.adopted_pending, "blank frame must not resolve adoption");
        taken_over.box_after(Some(&a), false, 1, 0x1111_2222);
        assert!(!taken_over.adopted_pending);
        assert!(taken_over.list_skip.is_some_and(|s| s.matches(&a)));
    }

    /// Claude Code's box as it counts down ("will automatically block
    /// this request in M:SS"), its countdown right under its last
    /// answer, in a pane narrow enough to wrap it.
    fn counting_down(command: &str, left: &str) -> String {
        let rule = "─".repeat(60);
        let dashed = "╌".repeat(60);
        format!(
            "● Bash({command})\n{rule}\n Bash command\n Make it so\n{dashed}\n │ {command}\n{dashed}\n Do you want to proceed?\n ❯ 1. Yes\n   2. Yes, and don’t ask again for: {command}\n   3. No\n ⚠ Claude Code will automatically block this request in\n {left}, to avoid holding up an unattended session\n Esc to cancel · Tab to amend\n"
        )
    }

    /// A box is the same box from one second of its countdown to the next
    /// (the ShiftUp lead's 29), says when it opened and when its CLI will
    /// refuse it by itself (their 28), and its number and opening go on
    /// across a restart from the registry's own record, wherever the event
    /// log's ring has got to (#23).
    #[test]
    fn a_counting_down_box_is_one_box_with_its_times_kept() {
        let t0 = now_unix_ms();
        let a = parse_approval(Agent::Claude, &counting_down("make deploy", "1:50")).expect("a box");
        let a_later = parse_approval(Agent::Claude, &counting_down("make deploy", "1:49")).expect("the same box a second on");
        assert_eq!(state::box_hash(&a), state::box_hash(&a_later), "its countdown is no part of it");
        assert_eq!((a.auto_block_secs, a_later.auto_block_secs), (Some(110), Some(109)));
        let mut live = Live::new();
        let first = live.box_after(Some(&a), false, 3, 0x1111_2222).0.unwrap();
        let t1 = now_unix_ms();
        assert!((t0..=t1).contains(&first.opened_ms), "opened between {t0} and {t1}: {}", first.opened_ms);
        let blocks = first.blocks_at_ms.expect("when it is refused");
        assert!((t0 + 110_000..=t1 + 110_000).contains(&blocks), "{blocks}");
        let again = live.box_after(Some(&a_later), false, 3, 0x1111_2222).0.unwrap();
        assert_eq!((&again.key, again.number, again.opened_ms), (&first.key, first.number, first.opened_ms), "the same box, opened when it was");
        assert!(again.blocks_at_ms.is_some_and(|at| at <= blocks + 1_000 && at + 2_000 >= blocks), "as the latest reading says: {again:?} against {blocks}");
        // As it is told.
        let told = Service::approval_json_of(&a_later, &[], Some(&again));
        assert_eq!(told["box"], json!(again.key));
        assert_eq!(told["opened_at"], json!(first.opened_ms));
        assert_eq!(told["auto_block_at"], json!(again.blocks_at_ms));
        assert_eq!(told["choices"][2]["label"], json!("No"), "its last answer is its own");
        // A box with no countdown says nothing of one.
        let plain = parse_approval(Agent::Claude, &asking_screen("ls")).expect("a plain box");
        let plain_box = Live::new().box_after(Some(&plain), false, 3, 0x1111_2222).0.unwrap();
        let told_plain = Service::approval_json_of(&plain, &[], Some(&plain_box));
        assert!(told_plain["auto_block_at"].is_null() && told_plain["opened_at"].is_u64());
        assert!(Service::approval_json_of(&plain, &[], None)["opened_at"].is_null());

        // Kept: the last number and the open box, for the registry.
        let rec = live.box_seq();
        assert_eq!((rec.last, rec.open.map(|o| (o.number, o.hash, o.opened_ms, o.key_hash))), (1, Some((1, first.hash as u32, first.opened_ms, None))));
        assert!(rec.open.is_some_and(|o| o.blocks_at_ms.is_some()), "its deadline kept with it: {rec:?}");
        // A restart with the box's event gone from the ring: the same box,
        // still standing, keeps its number and its time …
        let mut after = Live::new();
        after.restore_boxes(None, Some(rec));
        let kept = after.box_after(Some(&a_later), false, 4, 0x3333_4444).0.unwrap();
        assert_eq!((kept.number, kept.opened_ms), (1, first.opened_ms));
        assert_ne!(kept.key, first.key, "a new service's key all the same");
        // … and the next box is numbered after every one before.
        let other = parse_approval(Agent::Claude, &counting_down("make test", "1:50")).unwrap();
        assert_eq!(after.box_after(Some(&other), false, 4, 0x3333_4444).0.unwrap().number, 2);
        let mut later = Live::new();
        later.restore_boxes(None, Some(olo_rex_link::agents::BoxSeq { last: 7, open: None }));
        assert!(later.box_after(Some(&a), false, 5, 0x5555_6666).0.unwrap().key.starts_with("b8-g5-"), "numbers go on from the last given");
        // The log's word where the registry is of an older service …
        let mut older = Live::new();
        older.restore_boxes(Some(AdoptedBox::logged(4, first.hash as u32, 0)), None);
        assert_eq!(older.box_after(Some(&a), false, 5, 0x5555_6666).0.unwrap().number, 4, "the box the log says stood keeps its number");
        assert_eq!(older.box_after(Some(&other), false, 5, 0x5555_6666).0.unwrap().number, 5);
        // … the record's where it has seen further (box 4 told, then gone,
        // up to box 9, which went too) …
        let mut newer = Live::new();
        newer.restore_boxes(Some(AdoptedBox::logged(4, first.hash as u32, 0)), Some(olo_rex_link::agents::BoxSeq { last: 9, open: None }));
        assert_eq!(newer.box_after(Some(&a), false, 5, 0x5555_6666).0.unwrap().number, 10, "what the log last told is gone by the record");
        // … and the log's where the record's last write hadn't landed.
        let mut ahead = Live::new();
        ahead.restore_boxes(
            Some(AdoptedBox::logged(11, first.hash as u32, 0)),
            Some(olo_rex_link::agents::BoxSeq { last: 9, open: Some(olo_rex_link::agents::OpenBox { number: 9, hash: 1, opened_ms: 5, blocks_at_ms: None, key_hash: None }) }),
        );
        assert_eq!(ahead.box_after(Some(&a), false, 5, 0x5555_6666).0.unwrap().number, 11);
        // The record goes to disk and back, and a registry without it reads.
        let mut reg = SubagentRegistry::default();
        reg.boxes.insert("sa-1".into(), rec);
        let back: SubagentRegistry = serde_json::from_str(&serde_json::to_string(&reg).unwrap()).unwrap();
        assert_eq!(back.boxes.get("sa-1"), Some(&rec));
        let old: SubagentRegistry = serde_json::from_str(r#"{"entries":[],"event_seq":3,"service_gen":2}"#).unwrap();
        assert!(old.boxes.is_empty());
        assert!(!serde_json::to_string(&old).unwrap().contains("boxes"), "nothing written where nothing is kept");
    }

    /// A box taken up from the build before by that build's key is that very
    /// box, by what its event recorded of it, and keeps the key its events
    /// were told with, across restarts and once seen; and a restart on a
    /// still frame goes on with the deadline told before, from the record
    /// or the event (Astra and Neon, round 2).
    #[test]
    fn a_box_taken_up_is_that_box_with_its_key_and_its_deadline() {
        let mut wrong = Vec::new();
        let rule = "─".repeat(60);
        let edit = |file: &str| {
            parse_approval(
                Agent::Claude,
                &format!("{rule}\n Do you want to make this edit to {file}?\n ❯ 1. Yes\n   2. Yes, allow all edits during this session (shift+tab)\n   3. No\n Esc to cancel\n"),
            )
            .unwrap()
        };
        let (one, two) = (edit("main1.rs"), edit("main2.rs"));
        assert_eq!(state::legacy_box_hash(&one), state::legacy_box_hash(&two), "this test's premise: the build before's key holds them for one");
        // (An event as a service wrote it: its key, and what it recorded of the box.)
        let logged = |dedupe: String, approval: Value| -> SubagentEventLog {
            let ev: SubagentEvent = serde_json::from_value(json!({
                "seq": 11, "timestamp_ms": 1, "host_key": "local", "session_id": "s", "parent_window_id": "w0", "id": "sa-1", "name": "one",
                "window_id": "w1", "cli_session_id": null, "event": "waiting_approval", "state": "waiting_approval", "summary": null,
                "last_message": null, "approval": approval, "error": null, "tail": [], "dedupe_key": dedupe
            }))
            .expect("an event as it was written");
            let mut log = SubagentEventLog::default();
            log.push(ev);
            log
        };
        let theirs = state::legacy_box_hash(&one) as u32;
        let key = format!("box:b7-{theirs:08x}");
        let recorded = json!({ "question": one.question, "screen_command": one.command, "choices": one.choices.iter().map(|c| json!({ "label": c.label })).collect::<Vec<_>>() });
        let before = logged(key.clone(), recorded);
        // Another edit in its place, seen first: another box.
        let mut taken = Live::new();
        taken.restore_boxes(logged_box_of(&before, "sa-1"), None);
        let other = taken.box_after(Some(&two), false, 3, 1).0.unwrap();
        if other.number == 7 {
            wrong.push(format!("main2.rs took up main1.rs's box: {other:?}"));
        }
        // The very box: box 7, its events' key kept, so what was told of it is it still.
        let mut same = Live::new();
        same.restore_boxes(logged_box_of(&before, "sa-1"), None);
        let seen = same.box_after(Some(&one), false, 3, 1).0.unwrap();
        if (seen.number, seen.dedupe_key()) != (7, key.clone()) {
            wrong.push(format!("the very box, not taken up as it was told: {seen:?}"));
        }
        // ... across a restart before it was seen again (the record, with its event's proof) ...
        let mut first = Live::new();
        first.restore_boxes(logged_box_of(&before, "sa-1"), None);
        first.box_after(None, false, 3, 1);
        let mut second = Live::new();
        second.restore_boxes(logged_box_of(&before, "sa-1"), Some(first.box_seq()));
        let again = second.box_after(Some(&one), false, 4, 1).0.unwrap();
        if (again.number, again.dedupe_key()) != (7, key.clone()) {
            wrong.push(format!("lost across a restart before it was seen: {again:?}"));
        }
        // ... and across one after (its record keeps the key its events are keyed by).
        let mut third = Live::new();
        third.restore_boxes(None, Some(same.box_seq()));
        let later = third.box_after(Some(&one), false, 5, 1).0.unwrap();
        if (later.number, later.dedupe_key()) != (7, key.clone()) {
            wrong.push(format!("lost across a restart after it was seen: {later:?}"));
        }
        // A deadline told, then a restart on a still frame: the same deadline, never a later one.
        let a = parse_approval(Agent::Claude, &counting_down("make deploy", "0:42")).unwrap();
        let mut told = Live::new();
        let at = told.box_after(Some(&a), false, 3, 1).0.unwrap().blocks_at_ms;
        std::thread::sleep(Duration::from_millis(30));
        let mut kept = Live::new();
        kept.restore_boxes(None, Some(told.box_seq()));
        let still = kept.box_after(Some(&a), false, 4, 1).0.unwrap();
        if still.blocks_at_ms != at {
            wrong.push(format!("a restart on a still frame moved its deadline: {at:?} then {:?}", still.blocks_at_ms));
        }
        // ... and from its event's word, where the event is ahead of the record.
        let from_event = logged(format!("box:b11-{:08x}", state::box_hash(&a) as u32), json!({ "question": a.question, "auto_block_at": at }));
        let mut ahead = Live::new();
        ahead.restore_boxes(logged_box_of(&from_event, "sa-1"), Some(olo_rex_link::agents::BoxSeq { last: 10, open: None }));
        let by_event = ahead.box_after(Some(&a), false, 4, 1).0.unwrap();
        if (by_event.number, by_event.blocks_at_ms) != (11, at) {
            wrong.push(format!("the event's deadline let go: {by_event:?} against {at:?}"));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A box keeps what it is as it is (round 1): one box across a reading
    /// with nothing on it (a repaint between two seconds of its countdown),
    /// and so across a restart on that reading (Astra's 12); the build
    /// before's key for a box still open adopts it, its number kept (their
    /// 13), and an event's opening is kept where that event wins (their
    /// 14); its deadline is the reading's that first said it, and none once
    /// a whole reading says none (their 15).
    #[test]
    fn a_box_keeps_its_number_and_its_times_as_they_are() {
        let mut wrong = Vec::new();
        let a = parse_approval(Agent::Claude, &counting_down("make deploy", "1:50")).unwrap();
        let a_later = parse_approval(Agent::Claude, &counting_down("make deploy", "1:49")).unwrap();
        // A blank between two seconds of it.
        let mut live = Live::new();
        let first = live.box_after(Some(&a), false, 3, 0x1111_2222).0.unwrap();
        live.box_after(None, false, 3, 0x1111_2222);
        let again = live.box_after(Some(&a_later), false, 3, 0x1111_2222).0.unwrap();
        if (&again.key, again.opened_ms) != (&first.key, first.opened_ms) {
            wrong.push(format!("numbered again after a blank: {first:?} then {again:?}"));
        }
        // A restart whose first reading is a blank: still open in the record, for the restart after.
        let mut restarted = Live::new();
        restarted.restore_boxes(None, Some(live.box_seq()));
        restarted.box_after(None, false, 4, 0x3333_4444);
        let mut twice = Live::new();
        twice.restore_boxes(None, Some(restarted.box_seq()));
        let found = twice.box_after(Some(&a), false, 5, 0x5555_6666).0.unwrap();
        if (found.number, found.opened_ms) != (first.number, first.opened_ms) {
            wrong.push(format!("lost across two restarts, the first on a blank: {found:?}"));
        }
        // The build before's own event for an open edit to main1.rs, as it wrote it: its
        // key made by its own identity (`box_hash` as it was, every digit of the question aside).
        let rule = "─".repeat(60);
        let edit = parse_approval(
            Agent::Claude,
            &format!("{rule}\n Do you want to make this edit to main1.rs?\n ❯ 1. Yes\n   2. Yes, allow all edits during this session (shift+tab)\n   3. No\n Esc to cancel\n"),
        )
        .unwrap();
        let theirs = {
            use std::hash::{Hash as _, Hasher as _};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            edit.tool.hash(&mut h);
            edit.command.hash(&mut h);
            edit.folded_lines.hash(&mut h);
            edit.question.chars().map(|c| if c.is_ascii_digit() { '#' } else { c }).collect::<String>().hash(&mut h);
            for c in &edit.choices {
                (c.index, c.kind.as_str(), &c.label).hash(&mut h);
            }
            h.finish()
        };
        assert_ne!(theirs as u32, state::box_hash(&edit) as u32, "this test's premise: the two identities differ for it");
        let logged_by = |dedupe: String, approval: Value| -> SubagentEventLog {
            let ev: SubagentEvent = serde_json::from_value(json!({
                "seq": 11, "timestamp_ms": 1, "host_key": "local", "session_id": "s", "parent_window_id": "w0", "id": "sa-1", "name": "one",
                "window_id": "w1", "cli_session_id": null, "event": "waiting_approval", "state": "waiting_approval", "summary": null,
                "last_message": null, "approval": approval, "error": null, "tail": [], "dedupe_key": dedupe
            }))
            .expect("an event as it was written");
            let mut log = SubagentEventLog::default();
            log.push(ev);
            log
        };
        let before = logged_by(format!("box:b7-{:08x}", theirs as u32), json!({ "question": edit.question, "box": format!("b7-g2-{:08x}", theirs as u32) }));
        let mut taken_over = Live::new();
        taken_over.restore_boxes(logged_box_of(&before, "sa-1"), None);
        let adopted = taken_over.box_after(Some(&edit), false, 3, 0x7777_8888).0.unwrap();
        if adopted.number != 7 {
            wrong.push(format!("the build before's open box numbered again: {adopted:?}"));
        }
        // An event of this build's, with when it opened: kept where it wins over the record.
        let opened = 1_700_000_000_000u64;
        let ours = logged_by(format!("box:b11-{:08x}", state::box_hash(&a) as u32), json!({ "question": a.question, "opened_at": opened }));
        let mut ahead = Live::new();
        ahead.restore_boxes(logged_box_of(&ours, "sa-1"), Some(olo_rex_link::agents::BoxSeq { last: 10, open: None }));
        let kept = ahead.box_after(Some(&a), false, 4, 0x1111_2222).0.unwrap();
        if (kept.number, kept.opened_ms) != (11, opened) {
            wrong.push(format!("the logged opening let go: {kept:?}"));
        }
        // Its deadline: the same clock read again is the same deadline, however late
        // the second reading; a whole reading without it says none.
        let mut ticking = Live::new();
        let at = ticking.box_after(Some(&a), false, 3, 0x1111_2222).0.unwrap().blocks_at_ms;
        std::thread::sleep(Duration::from_millis(30));
        let read_again = ticking.box_after(Some(&a), false, 3, 0x1111_2222).0.unwrap().blocks_at_ms;
        if read_again != at {
            wrong.push(format!("a still frame read again moved its deadline: {at:?} then {read_again:?}"));
        }
        let mut no_clock = a.clone();
        no_clock.auto_block_secs = None;
        let gone = ticking.box_after(Some(&no_clock), false, 3, 0x1111_2222).0.unwrap();
        if gone.blocks_at_ms.is_some() {
            wrong.push(format!("a countdown gone from the box still told: {gone:?}"));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A box answered and gone is so in the registry's record at once
    /// (Neon's 6: left open there, a restart adopted it again), and the
    /// record goes with its child (Astra's 24: kept for ever), from what
    /// is written and from what is read back.
    #[tokio::test]
    async fn a_box_record_follows_its_box_and_its_child() {
        let mock = spawn_mock_service("box-record", Arc::new(move |_idx, _method, _payload| Box::pin(async move { Ok(json!({ "modes": [] })) }))).await;
        let (a, b) = (asking("rm -rf build"), asking("rm -rf dist"));
        let mut wrong = Vec::new();
        let open_one = |ap: &olo_agent_screen::ApprovalPrompt| {
            let mut st = mock.service.lock();
            if !st.reg.entries.iter().any(|e| e.id == "sa-1") {
                st.reg.entries.push(test_entry("sa-1", "one"));
            }
            let live = st.live.entry("sa-1".into()).or_insert_with(Live::new);
            let number = live.box_after(Some(ap), false, 1, 1).0.unwrap().number;
            let rec = live.box_seq();
            st.reg.boxes.insert("sa-1".into(), rec);
            number
        };
        let open_in_record = || mock.service.lock().reg.boxes.get("sa-1").and_then(|r| r.open).map(|o| o.number);
        let n = open_one(&a);
        mock.service.box_finish("sa-1", n, BoxEnd::Gone, None);
        if open_in_record().is_some() {
            wrong.push(format!("answered and gone, still open in the record: {:?}", mock.service.lock().reg.boxes.get("sa-1")));
        }
        let n = open_one(&b);
        mock.service.box_gone("sa-1", n);
        if open_in_record().is_some() {
            wrong.push(format!("gone, still open in the record: {:?}", mock.service.lock().reg.boxes.get("sa-1")));
        }
        // Its child let go of: its record too, in memory and on disk.
        mock.service.lock().reg.entries.retain(|e| e.id != "sa-1");
        mock.service.write_now().await.unwrap();
        if !mock.service.lock().reg.boxes.is_empty() {
            wrong.push("a pruned child's box record kept in memory".to_owned());
        }
        let registry = std::fs::read_to_string(&mock.service.paths.registry).unwrap_or_default();
        if registry.contains("sa-1") {
            wrong.push(format!("a pruned child's box record written: {registry}"));
        }
        // A registry written so before: read without it.
        let mut old = SubagentRegistry::default();
        old.boxes.insert("sa-gone".into(), olo_rex_link::agents::BoxSeq { last: 3, open: None });
        let file = mock.service.paths.dir.join("old-registry.json");
        std::fs::write(&file, serde_json::to_string(&old).unwrap()).unwrap();
        if !SubagentRegistry::read_from(&file).unwrap().boxes.is_empty() || !SubagentRegistry::load_from(&file).boxes.is_empty() {
            wrong.push("an orphan box record read back".to_owned());
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A question told from the conversation's file alone (the screen at
    /// rest) says what its `AskUserQuestion` asks, not the idle screen's
    /// "at prompt"; and the same question asked twice in one turn, two
    /// calls with ids of their own, is two questions (a code review's 26
    /// and 12, 2026-11-28).
    #[test]
    fn a_question_from_the_file_is_told_by_what_it_asks() {
        let rule = "─".repeat(60);
        let idle_screen = format!("● Let me ask.\n{rule}\n❯ \n{rule}\n  ? for shortcuts\n");
        let cls = olo_rex_link::agents::classify_screen_rich(olo_rex_link::agents::AgentCli::Claude, olo_rex_link::agents::Activity::Idle, &idle_screen, true);
        assert_eq!(cls.summary.as_deref(), Some(state::AT_PROMPT));
        let info = |id: &str| json!({ "transcript_state": "waiting", "pending_tools": [{ "id": id, "tool": "AskUserQuestion", "arguments": { "questions": [{ "question": "Ship it to staging first?", "header": "Ship" }] } }] });
        let entry = test_entry("sa-ask", "asker");
        let (a, b) = (info("toolu_a"), info("toolu_b"));
        let (st, ..) = standing(&entry, &cls, Some(&a), true, (false, None));
        assert_eq!(st, SubagentLiveState::WaitingQuestion);
        assert_eq!(summary_of(st, &cls, Some(&a)).as_deref(), Some("Ship it to staging first?"));
        // (Shown on the screen, the screen's words: what is drawn is what is asked.)
        let mut shown = cls.clone();
        shown.state = SubagentLiveState::WaitingQuestion;
        shown.summary = Some("Ship it to staging first? (on screen)".into());
        assert_eq!(summary_of(SubagentLiveState::WaitingQuestion, &shown, Some(&a)), shown.summary);
        assert_eq!(summary_of(SubagentLiveState::Idle, &cls, Some(&a)), cls.summary, "only a question is told by its question");
        assert_ne!(transcript_question_key(Some(&a), Some(1)), transcript_question_key(Some(&b), Some(1)), "asked again: another question");
        assert_eq!(transcript_question_key(Some(&a), Some(1)), transcript_question_key(Some(&a), Some(1)));
        // A sibling call that waits beside it, then completes: still the one question.
        let mut beside = a.clone();
        beside["pending_tools"].as_array_mut().unwrap().insert(0, json!({ "id": "toolu_ls", "tool": "Bash", "command": "ls" }));
        assert_eq!(transcript_question_key(Some(&beside), Some(1)), transcript_question_key(Some(&a), Some(1)), "a sibling's completion changes no question");
    }

    // ---- Deterministic mock `rex.control.v1` harness for real RPC/concurrency tests ----

    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message;

    type MockHandler = Arc<dyn Fn(usize, &str, &Value) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, (&'static str, String)>> + Send>> + Send + Sync>;

    /// The handler's word for "answer with no payload at all" (a malformed
    /// acknowledgement, as a broken server might send it).
    const NO_PAYLOAD_ACK: &str = "\u{0}no-payload";
    const CLOSE_WITHOUT_REPLY: &str = "\u{0}disconnect";
    const DROP_REPLY: &str = "\u{0}drop";

    struct MockRex {
        service: Arc<Service>,
        _task: tokio::task::JoinHandle<()>,
        _scratch: tempfile::TempDir,
    }

    impl MockRex {
        // The private socket's peer runs in this process. Give the
        // service its own view of procfs, including the peer's namespace.
        fn process_view(&self) -> String {
            let root = self.service.paths.dir.join("proc");
            let pid = std::process::id();
            std::fs::create_dir_all(root.join("self/ns")).unwrap();
            std::fs::create_dir_all(root.join(format!("{pid}/ns"))).unwrap();
            std::fs::write(root.join("self/status"), format!("NStgid:\t{pid}\n")).unwrap();
            std::fs::write(root.join("self/ns/pid"), "").unwrap();
            std::fs::hard_link(root.join("self/ns/pid"), root.join(format!("{pid}/ns/pid"))).unwrap();
            std::os::unix::fs::symlink(&self.service.paths.dir, root.join(format!("{pid}/cwd"))).unwrap();
            self.service.paths.dir.display().to_string()
        }
    }

    impl Drop for MockRex {
        fn drop(&mut self) {
            self._task.abort();
        }
    }

    fn asking_screen(command: &str) -> String {
        let rule = "─".repeat(60);
        let dashed = "╌".repeat(60);
        format!(
            "● Bash({command})\n{rule}\n Bash command\n Make it so\n{dashed}\n │ {command}\n{dashed}\n Do you want to proceed?\n ❯ 1. Yes\n   2. Yes, and don’t ask again for: {command}\n   3. No\n Esc to cancel · Tab to amend\n"
        )
    }

    fn claude_survey_screen() -> String {
        let rule = "─".repeat(60);
        format!("● Done.\n{rule}\n● How is Claude doing this session? (optional)\n  1: Bad    2: Fine   3: Good   0: Dismiss\n{rule}\n❯ \n{rule}\n")
    }

    fn test_entry(id: &str, name: &str) -> NativeSubagent {
        NativeSubagent {
            id: id.to_owned(),
            name: Some(name.to_owned()),
            host_key: HOST.to_owned(),
            session_id: "sess-1".to_owned(),
            window_id: format!("win-{id}"),
            block_id: format!("blk-{id}"),
            parent_window_id: "win-lead".to_owned(),
            parent_block_id: Some("blk-lead".to_owned()),
            cli: olo_rex_link::agents::AgentCli::Claude,
            model: "sonnet".to_owned(),
            effort: "high".to_owned(),
            title: name.to_owned(),
            role: None,
            cwd: Some("/var/tmp".to_owned()),
            resume_id: None,
            session_confidence: None,
            cli_session_id: None,
            transcript_path: None,
            desktop_policy: olo_rex_link::agents::DesktopPolicy::None,
            stream_mode: false,
            started_at: now_unix_ms() as i64,
            exited_at: None,
            exit_code: None,
            last_pid: None,
            created_rev: 1,
            seen_live: true,
            exited_by_sync: false,
            add_dirs: Vec::new(),
            command: Vec::new(),
            minds: None,
            minded_by: None,
            shared_minder: false,
            tab: false,
        }
    }

    async fn spawn_mock_service(tag: &str, handler: MockHandler) -> MockRex {
        spawn_mock_revision(tag, None, handler).await
    }

    async fn spawn_mock_revision(tag: &str, revision: Option<u64>, handler: MockHandler) -> MockRex {
        let (scratch, dir) = crate::scratch::new(tag);
        std::fs::create_dir_all(dir.join("agents")).unwrap();
        let sock = dir.join("rex.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let handler = handler.clone();
                let calls = calls.clone();
                tokio::spawn(async move {
                    #[allow(clippy::result_large_err)]
                    let Ok(ws) = tokio_tungstenite::accept_hdr_async(
                        stream,
                        |req: &tokio_tungstenite::tungstenite::handshake::server::Request, mut resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                            if let Some(proto) = req.headers().get("Sec-WebSocket-Protocol").cloned() {
                                resp.headers_mut().insert("Sec-WebSocket-Protocol", proto);
                            }
                            Ok(resp)
                        },
                    )
                    .await
                    else {
                        return;
                    };
                    let (mut tx, mut rx) = ws.split();
                    // Handshake: expect `hello`, reply `welcome`.
                    let Some(Ok(Message::Text(hello))) = rx.next().await else { return };
                    let mut welcome = json!({ "type": "welcome", "protocol": "rex.control.v1", "limits": { "max_message_bytes": 1 << 20 } });
                    if let Some(max) = revision {
                        let hello: Value = serde_json::from_str(&hello).unwrap();
                        welcome["api_revision"] = json!(max.min(hello["api_revision"].as_u64().unwrap()));
                        welcome["api_min_revision"] = json!(1);
                        welcome["api_server_revision"] = json!(max);
                        welcome["client"]["id"] = json!("client:service");
                    }
                    if tx.send(Message::Text(welcome.to_string().into())).await.is_err() {
                        return;
                    }
                    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();
                    let writer = tokio::spawn(async move {
                        while let Some(msg) = out_rx.recv().await {
                            if tx.send(msg).await.is_err() {
                                break;
                            }
                        }
                    });
                    while let Some(Ok(msg)) = rx.next().await {
                        let Message::Text(text) = msg else { continue };
                        let Ok(req) = serde_json::from_str::<Value>(&text) else { continue };
                        if req["type"] != "request" {
                            continue;
                        }
                        let id = req["id"].as_str().unwrap_or_default().to_owned();
                        let method = req["method"].as_str().unwrap_or_default().to_owned();
                        let payload = req["payload"].clone();
                        let idx = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let handler = handler.clone();
                        let out_tx = out_tx.clone();
                        tokio::spawn(async move {
                            let resp = match handler(idx, &method, &payload).await {
                                Ok(val) => json!({ "type": "response", "id": id, "ok": true, "payload": val }),
                                // (A server that says nothing of what it answered: no payload at all.)
                                Err((NO_PAYLOAD_ACK, _)) => json!({ "type": "response", "id": id, "ok": false }),
                                Err((DROP_REPLY, _)) => return,
                                Err((CLOSE_WITHOUT_REPLY, _)) => {
                                    let _ = out_tx.send(Message::Close(None));
                                    return;
                                }
                                Err((code, message)) => json!({ "type": "response", "id": id, "ok": false, "error": { "code": code, "message": message } }),
                            };
                            let _ = out_tx.send(Message::Text(resp.to_string().into()));
                        });
                    }
                    writer.abort();
                });
            }
        });

        let (mut rex, _events) = Rex::connect(&sock).await.expect("mock Rex connect");
        if revision.is_some() {
            Arc::get_mut(&mut rex).unwrap().answer_within = Duration::from_millis(500);
        }
        let adir = dir.join("agents");
        let paths = Paths { socket: adir.join("sock"), lock: adir.join("lock"), registry: adir.join("registry.json"), events: adir.join("events.jsonl"), log: adir.join("service.log"), dir: adir };
        let (frames, _) = broadcast::channel(64);
        let (retiring_tx, retiring_rx) = tokio::sync::watch::channel(false);
        let service = Arc::new(Service {
            rex,
            paths,
            st: Mutex::new(State {
                reg: SubagentRegistry::default(),
                log: SubagentEventLog::default(),
                journal_seq: 0,
                repair_journal: false,
                live: HashMap::new(),
                sessions: HashMap::new(),
                clients: 0,
                doing: 0,
                active_watches: 0,
                retiring: false,
                ending: false,
                opening_starts: HashMap::new(),
                frozen: false,
                idle_since: None,
                server_sessions: HashSet::new(),
                makers: HashMap::new(),
                made: HashMap::new(),
                new_windows: HashMap::new(),
                let_go: HashMap::new(),
                closing_minders: HashSet::new(),
                unhealthy_minders: HashSet::new(),
                empty_gen: HashMap::new(),
                reserved_ids: HashSet::new(),
                provisional_ids: HashSet::new(),
                unsaved_recovery_ids: HashSet::new(),
                pending_names: HashSet::new(),
                opening_minder: None,
                told: HashMap::new(),
                rules_gen: HashMap::new(),
                pending_rules_rev: HashMap::new(),
                seen: HashMap::new(),
                minding_seen: HashMap::new(),
                watcher_seen: HashMap::new(),
                pending_receipts: HashMap::new(),
                receipt_seq: 0,
                pending_exit_reports: HashMap::new(),
                pending_exits: HashMap::new(),
                pending_minds: HashMap::new(),
                leave: HashMap::new(),
            }),
            changed: Notify::new(),
            frames,
            // (Two: a follower falls behind at the third, `follow_escalations_*`.)
            told: broadcast::channel(2).0,
            text_watchers: AtomicUsize::new(0),
            save: Notify::new(),
            idle: Notify::new(),
            retire: Notify::new(),
            retiring_tx,
            retiring_rx,
            successor: std::sync::Mutex::new(None),
            said_held: std::sync::atomic::AtomicBool::new(false),
            minder_gate: tokio::sync::Mutex::new(()),
            worker_locks: Mutex::new(HashMap::new()),
            write_lock: Arc::new(tokio::sync::Mutex::new(())),
            incarnation: new_service_incarnation(),
            adopt_lock: tokio::sync::Mutex::new(()),
            timers: Mutex::new(Vec::new()),
            leave_locks: Mutex::new(HashMap::new()),
            retire_waiters: Mutex::new(Vec::new()),
            clear_serving_build: std::sync::atomic::AtomicBool::new(false),
        });
        MockRex { service, _task: task, _scratch: scratch }
    }

    #[tokio::test]
    async fn a_reextracted_helper_cannot_take_an_agents_service_back() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        use std::time::UNIX_EPOCH;
        let mut mock = spawn_mock_service("helper-order", Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) }))).await;
        let root = mock._scratch.path();
        // Keep the service's hold and both executable links in this test.
        Arc::get_mut(&mut mock.service).unwrap().paths.dir = root.join("agents/local");
        let proc = root.join("proc");
        let peer = proc.join(std::process::id().to_string()).join("exe");
        std::fs::create_dir_all(proc.join("self")).unwrap();
        std::fs::create_dir_all(peer.parent().unwrap()).unwrap();
        let file = |name: &str, when| {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let f = std::fs::File::create(&path).unwrap();
            f.set_modified(UNIX_EPOCH + Duration::from_secs(when)).unwrap();
            f.set_permissions(std::fs::Permissions::from_mode(0o700)).unwrap();
            path
        };
        let ours = file("olo-rex-link-current", 200);
        let before = file("olo-rex-link-before", 100);
        let after = file("olo-rex-link-after", 300);
        let outside = file("other/olo-rex-link-after", 300);
        let different = file("some-program", 300);
        symlink(&ours, proc.join("self/exe")).unwrap();
        let ask = async |local: Option<&str>, path: &std::path::Path, release: Option<&str>, proto: u32| {
            if peer.is_symlink() {
                std::fs::remove_file(&peer).unwrap();
            }
            symlink(path, &peer).unwrap();
            let mut req = json!({"op":"ping","proto":proto});
            if let Some(tag) = release {
                req["release_tag"] = json!(tag);
            }
            let (mut client, server) = UnixStream::pair().unwrap();
            let send = async {
                client.write_all((req.to_string() + "\n").as_bytes()).await.unwrap();
                let mut line = String::new();
                client.read_to_string(&mut line).await.unwrap();
                serde_json::from_str::<Response>(line.trim()).unwrap()
            };
            let serve = mock.service.clone().serve_from(server, &proc, local);
            let (reply, ()) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(send, serve) }).await.expect("private ping");
            assert_eq!(reply.data["handover"] == true, reply.code == 75, "{reply:?}");
            reply.code
        };
        let old = Some("v2026.12.29.9");
        let new = Some("v2026.12.29.10");
        let invalid = Some("v2026.12.29.bad");
        let mut wrong = Vec::new();
        for (why, local, path, release, proto, expected) in [
            ("extracted old release", new, &after, old, PROTO, 0),
            ("same release", new, &after, new, PROTO, 0),
            ("legacy or dev helper", new, &after, None, PROTO, 0),
            ("invalid peer stamp", new, &after, invalid, PROTO, 0),
            ("invalid local stamp", invalid, &after, new, PROTO, 0),
            ("update 10 after 9", old, &before, new, PROTO, 75),
            ("next release day", new, &before, Some("v2026.12.30"), PROTO, 75),
            ("same file", old, &ours, new, PROTO, 0),
            ("outside folder", old, &outside, new, PROTO, 0),
            ("other program", old, &different, new, PROTO, 0),
            ("legacy incumbent", None, &after, new, PROTO, 75),
            ("earlier dev helper", None, &before, None, PROTO, 0),
            ("later dev helper", None, &after, None, PROTO, 75),
            ("older protocol", new, &after, None, 0, 0),
            ("new protocol", new, &before, None, PROTO + 1, 75),
        ] {
            let code = ask(local, path, release, proto).await;
            if code != expected {
                wrong.push(format!("{why} got {code}, expected {expected}"));
            }
        }
        std::fs::write(root.join("host-upgrade.hold"), "active jobs").unwrap();
        assert_eq!(ask(old, &after, new, PROTO).await, 0);
        assert_eq!(ask(old, &after, new, PROTO + 1).await, 69);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    struct MessageTarget {
        mock: MockRex,
        screen: Arc<Mutex<Value>>,
        writes: Arc<Mutex<Vec<String>>>,
    }

    #[derive(Default)]
    struct HeldInput {
        arrived: Notify,
        pending: std::sync::atomic::AtomicBool,
        inspected: Notify,
        release: Notify,
        refuse: bool,
    }

    impl MessageTarget {
        async fn new(cli: olo_rex_link::agents::AgentCli, after_write: Option<&'static str>) -> Self {
            Self::redrawing(cli, after_write, Vec::new()).await
        }

        async fn redrawing(cli: olo_rex_link::agents::AgentCli, after_write: Option<&'static str>, frames: Vec<String>) -> Self {
            Self::scripted(cli, after_write, frames, None).await
        }

        async fn scripted(cli: olo_rex_link::agents::AgentCli, after_write: Option<&'static str>, frames: Vec<String>, held: Option<Arc<HeldInput>>) -> Self {
            let screen = Arc::new(Mutex::new(json!({ "content": "● Done.\n────────────────────────\n❯ \n────────────────────────\n" })));
            let writes = Arc::new(Mutex::new(Vec::new()));
            let (seen, typed) = (screen.clone(), writes.clone());
            let mock = spawn_mock_service(
                "message-target",
                Arc::new(move |_, method, payload| {
                    if let Some(held) = &held {
                        use std::sync::atomic::Ordering;
                        if method == "com.superlogical.terminal.format" && held.pending.load(Ordering::SeqCst) {
                            held.inspected.notify_one();
                        }
                        let input = match method {
                            "com.superlogical.terminal.write" => payload["args"]["data"].as_str().filter(|key| *key != "\r"),
                            "block.event" if payload["event"]["payload"]["action"] == "press" => payload["event"]["payload"]["key"].as_str(),
                            _ => None,
                        };
                        if let Some(input) = input {
                            let (held, typed, key) = (held.clone(), typed.clone(), input.to_owned());
                            return Box::pin(async move {
                                held.pending.store(true, Ordering::SeqCst);
                                held.arrived.notify_one();
                                held.release.notified().await;
                                held.pending.store(false, Ordering::SeqCst);
                                if held.refuse {
                                    return Err(("denied", "write refused".into()));
                                }
                                typed.lock().unwrap().push(key);
                                Ok(json!({}))
                            });
                        }
                    }
                    let reply = match method {
                        "session.list" => json!({ "sessions": [{ "session_id": "sess-1" }] }),
                        "session.view" => json!({ "session_id": "sess-1", "windows": [
                            { "window_id": "win-lead", "layers": [{ "blocks": [{ "block_id": "block:blk-lead" }] }] },
                            { "window_id": "win-sa-w", "layers": [{ "blocks": [{ "block_id": "blk-sa-w" }] }] }
                        ] }),
                        "com.superlogical.terminal.format" => seen.lock().unwrap().clone(),
                        "com.superlogical.terminal.program_status" => json!({"records":seen.lock().unwrap()["records"]}),
                        "com.superlogical.terminal.modes" if held.is_some() => json!({"modes":[{"name":"bracketed_paste","set":true}]}),
                        "com.superlogical.terminal.process" if after_write.is_some() => json!({ "foreground": { "pid": 2_000_000_001, "name": cli.binary() } }),
                        "com.superlogical.terminal.blob_read" => json!({ "id": 1, "total": 100, "data": "x", "eof": false }),
                        "com.superlogical.terminal.write" => {
                            let mut keys = typed.lock().unwrap();
                            keys.push(payload["args"]["data"].as_str().unwrap().to_owned());
                            if let Some(text) = frames.get(keys.len() - 1).map(String::as_str).or(after_write) {
                                *seen.lock().unwrap() = json!({ "content": text });
                            }
                            json!({})
                        }
                        _ => json!({}),
                    };
                    Box::pin(async move { Ok(reply) })
                }),
            )
            .await;
            let mut worker = test_entry("sa-w", "worker");
            worker.cli = cli;
            worker.started_at -= 60_000;
            {
                let mut st = mock.service.lock();
                st.live.insert(worker.id.clone(), Live::new());
                st.reg.register(worker);
            }
            Self { mock, screen, writes }
        }

        async fn ask(&self, op: &str, args: &[&str]) -> Response {
            let lead = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-lead".into()), window_from_block: true, block: Some("block:blk-lead".into()), child: None };
            self.mock.service.agent_op(&Request { op: op.into(), args: args.iter().map(|s| (*s).to_owned()).collect(), ..Default::default() }, &lead).await
        }

        fn add_other_pane(&self) {
            let mut st = self.mock.service.lock();
            let other = test_entry("sa-other", "other");
            st.live.insert(other.id.clone(), Live::new());
            st.reg.register(other);
        }
    }

    const DRAFT: &str = "● Done.\n  1 to review · 2 to send · 0 to dismiss\n────────────────────────\n❯ \n────────────────────────\n";

    #[tokio::test]
    async fn a_stop_with_an_unreadable_history_keeps_the_file_and_tab() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Command, None).await;
        let file = target.mock.service.paths.dir.join("saved.txt");
        std::fs::write(&file, "previous history").unwrap();
        *target.screen.lock().unwrap() = json!({});
        let read = target.ask("read", &["worker", "--scrollback"]).await;
        let stop = target.ask("stop", &["worker", "--force", "--save", file.to_str().unwrap()]).await;
        assert_eq!(std::fs::read_to_string(file).unwrap(), "previous history");
        assert!(!read.ok && !stop.ok, "{read:?} {stop:?}");
        let status = target.ask("status", &["worker", "--json"]).await;
        assert_eq!(status.data["running"], true);
    }

    #[tokio::test]
    async fn a_stop_in_progress_prevents_another_close_and_new_starts_under_that_tab() {
        let closing = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let closes = Arc::new(AtomicUsize::new(0));
        let starts = Arc::new(AtomicUsize::new(0));
        let mock = spawn_mock_service(
            "closing",
            Arc::new({
                let (closing, release, closes, starts) = (closing.clone(), release.clone(), closes.clone(), starts.clone());
                move |_, method, _| {
                    let first = method == "session.close_window" && closes.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
                    if method == "session.new_window" {
                        starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    let (closing, release) = (closing.clone(), release.clone());
                    Box::pin(async move {
                        if first {
                            closing.notify_one();
                            tokio::time::timeout(Duration::from_secs(5), release.notified()).await.expect("release the first close");
                        }
                        Ok(json!({}))
                    })
                }
            }),
        )
        .await;
        let mut worker = test_entry("sa-w", "worker");
        worker.cli = olo_rex_link::agents::AgentCli::Command;
        {
            let mut st = mock.service.lock();
            let mut sess = Sess { fresh: true, ..Sess::default() };
            sess.windows.extend(["win-lead".into(), worker.window_id.clone()]);
            st.sessions.insert("sess-1".into(), sess);
            st.live.insert(worker.id.clone(), Live::new());
            st.reg.register(worker);
        }
        let lead = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-lead".into()), window_from_block: true, block: Some("blk-lead".into()), child: None };
        let stop = Request { op: "stop".into(), args: vec!["worker".into(), "--tree".into(), "--force".into()], ..Default::default() };
        let start = Request { op: "start".into(), args: ["--command", "--parent", "win-sa-w", "--", "echo"].map(str::to_owned).to_vec(), ..Default::default() };
        let first = mock.service.agent_op(&stop, &lead);
        let during = async {
            tokio::time::timeout(Duration::from_secs(3), closing.notified()).await.expect("first stop reached Rex");
            let started = mock.service.agent_op(&start, &lead).await;
            let stopped = mock.service.agent_op(&stop, &lead).await;
            release.notify_one();
            (started, stopped)
        };
        let (closed, (started, stopped)) = tokio::join!(first, during);
        assert!(closed.ok && !started.ok && !stopped.ok, "{closed:?} {started:?} {stopped:?}");
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_late_close_cannot_end_a_replacement_with_the_same_id() {
        let closing = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let mock = spawn_mock_service(
            "late-close",
            Arc::new({
                let (closing, release) = (closing.clone(), release.clone());
                move |_, method, request| {
                    let (closing, release) = (closing.clone(), release.clone());
                    let close = method == "session.close_window";
                    let view = method == "session.view" && request["session_id"] == "sess-2";
                    Box::pin(async move {
                        if close {
                            closing.notify_one();
                            release.notified().await;
                        }
                        if view {
                            return Ok(json!({"session_id":"sess-2","windows":[{"window_id":"win-other","layers":[{"blocks":[{"block_id":"blk-other"}]}]}]}));
                        }
                        Ok(json!({}))
                    })
                }
            }),
        )
        .await;
        let service = &mock.service;
        let mut worker = test_entry("sa-first", "first");
        worker.cli = olo_rex_link::agents::AgentCli::Command;
        {
            let mut st = service.lock();
            st.live.insert(worker.id.clone(), Live::new());
            st.reg.register(worker.clone());
        }
        let caller = crate::agentd::ops::Caller { session: None, window: None, window_from_block: false, block: None, child: None };
        let mut replacement = test_entry("other", "replacement");
        replacement.cli = worker.cli;
        replacement.session_id = "sess-2".into();
        replacement.id = worker.id.clone();
        let batch = json!({"agents":[replacement]});
        let replace = async {
            closing.notified().await;
            service.exit(&worker, None);
            let pruned = service.agent_op(&Request { op: "prune".into(), args: vec!["--all".into(), "--json".into()], ..Default::default() }, &caller).await;
            assert_eq!(pruned.data["pruned"], 1, "{pruned:?}");
            let answer = service.adopt(Some(&batch)).await;
            assert!(answer.ok, "{answer:?}");
            release.notify_one();
        };
        let close = service.stop_tabs(&worker, true, true, false);
        let ((stopped, failed), ()) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(close, replace) }).await.expect("close and replacement");
        assert_eq!(stopped, [worker.id]);
        assert!(failed.is_empty(), "{failed:?}");
        let duplicate = service.adopt(Some(&batch)).await;
        assert!(duplicate.ok && duplicate.data["adopted"] == 0, "{duplicate:?}");
        let saved = SubagentRegistry::read_from(&service.paths.registry).unwrap();
        let [current] = saved.entries.as_slice() else { panic!("expected only the replacement") };
        assert_eq!(current.block_id, replacement.block_id);
        assert!(current.exited_at.is_none(), "the close belonged to the old tab");
    }

    #[tokio::test]
    async fn the_same_pane_can_hold_two_different_starts() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Command, None).await;
        let service = &target.mock.service;
        let mut old = test_entry("sa-first", "first");
        old.started_at = 1_700_000_000;
        old.last_pid = Some(111);
        old.exited_at = Some(1_700_000_001_000);
        let mut later = old.clone();
        later.started_at = 1_700_000_002_000;
        later.exited_at = None;
        let conflict = service.adopt(Some(&json!({"agents":[old, later]}))).await;
        assert!(!conflict.ok && conflict.data["durable_ids"].is_null(), "{conflict:?}");
        assert!(service.adopt(Some(&json!({"agents":[old]}))).await.ok);
        let mut same = old.clone();
        same.started_at *= 1000;
        let retry = service.adopt(Some(&json!({"agents":[old, same]}))).await;
        assert!(retry.ok && retry.data["adopted"] == 0, "{retry:?}");
        assert_eq!(retry.data["durable_ids"], json!(["sa-first", "sa-first"]));
        let other = service.adopt(Some(&json!({"agents":[later]}))).await;
        assert!(!other.ok && other.data["durable_ids"].is_null(), "{other:?}");

        // A second program may have started in the same second.
        later.started_at = old.started_at;
        later.last_pid = Some(222);
        let mut without_pid = old.clone();
        without_pid.last_pid = None;
        for records in [json!([later]), json!([without_pid, later])] {
            let answer = service.adopt(Some(&json!({"agents":records}))).await;
            assert!(!answer.ok && answer.data["durable_ids"].is_null(), "{answer:?}");
        }
        old.started_at = 0;
        later.started_at = 0;
        let unknown = service.adopt(Some(&json!({"agents":[old, later]}))).await;
        assert!(!unknown.ok && unknown.data["durable_ids"].is_null(), "{unknown:?}");
    }

    #[tokio::test]
    async fn an_adopted_codex_cannot_claim_another_tabs_thread_by_folder() {
        use olo_rex_link::agents::AgentCli;
        let target = MessageTarget::new(AgentCli::Command, None).await;
        let service = &target.mock.service;
        let file = service.paths.dir.join("rollout-sibling.jsonl");
        std::fs::write(&file, "kept").unwrap();
        let mut old = test_entry("sa-old", "old");
        old.cli = AgentCli::Codex;
        old.exited_at = Some(now_unix_ms() as i64);
        old.session_confidence = Some("daemon".into());
        old.cli_session_id = Some("sibling".into());
        old.transcript_path = Some(file.display().to_string());
        old.resume_id = Some("chosen".into());
        let mut sibling = test_entry("sa-sibling", "other");
        sibling.cli = AgentCli::Codex;
        sibling.exited_at = old.exited_at;
        sibling.cli_session_id = Some("sibling".into());
        sibling.transcript_path = old.transcript_path.clone();
        let mut legacy = json!(sibling);
        legacy.as_object_mut().unwrap().remove("session_confidence");
        let batch = json!({"agents": [old, legacy]});
        let adopted = service.adopt(Some(&batch)).await;
        assert!(adopted.ok, "{adopted:?}");
        for reg in [service.lock().reg.clone(), SubagentRegistry::read_from(&service.paths.registry).unwrap()] {
            let get = |sid| reg.resolve_target_scoped(HOST, Some("sess-1"), None, false, sid).unwrap();
            let resumed = get("chosen");
            assert_eq!(resumed.effective_session_id(), Some("chosen"));
            assert!(resumed.transcript_path.is_none());
            assert_eq!(get("sibling").id, "sa-sibling");
            assert_eq!(get("sibling").transcript_path, sibling.transcript_path);
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "kept");
    }

    #[tokio::test]
    async fn an_adoption_cannot_acknowledge_a_record_pruned_before_the_registry_write() {
        for duplicate in [false, true] {
            let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Command, None).await;
            let service = &target.mock.service;
            let mut old = test_entry("sa-old", "old");
            old.exited_at = Some(now_unix_ms() as i64);
            let batch = json!({"agents":[old]});
            if duplicate {
                assert!(service.adopt(Some(&batch)).await.ok);
            }

            // Queue the adoption behind an earlier registry writer. The
            // user removes the record before the next snapshot is taken.
            let writer = service.write_lock.lock().await;
            let adopting = service.adopt(Some(&batch));
            tokio::pin!(adopting);
            tokio::select! {
                biased;
                answer = &mut adopting => panic!("unexpected early response: {answer:?}"),
                _ = std::future::ready(()) => {}
            }
            let pruned = target.ask("prune", &["--all", "--json"]).await;
            assert_eq!(pruned.data["pruned"], 1, "{pruned:?}");
            drop(writer);
            let answer = tokio::time::timeout(Duration::from_secs(5), adopting).await.unwrap();
            assert!(!answer.ok && answer.data["durable_ids"].is_null(), "duplicate={duplicate}: {answer:?}");
            service.write_now().await.unwrap();
            let saved = SubagentRegistry::read_from(&service.paths.registry).unwrap();
            assert!(!saved.entries.iter().any(|e| e.id == old.id));
            assert!(service.adopt(Some(&batch)).await.ok, "an unconfirmed record should still be transferable");
        }
    }

    #[tokio::test]
    async fn a_live_import_rechecks_earlier_children_before_acknowledging_the_batch() {
        let mut first = test_entry("sa-first", "first");
        first.cli = olo_rex_link::agents::AgentCli::Command;
        let mut next = test_entry("sa-next", "next");
        next.cli = first.cli;
        next.session_id = "sess-2".into();
        let second = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let mock = spawn_mock_service(
            "adopt-live",
            Arc::new({
                let (second, resume) = (second.clone(), resume.clone());
                move |_, method, payload| {
                    let (second, resume) = (second.clone(), resume.clone());
                    let view = method == "session.view";
                    let later = payload["session_id"] == "sess-2";
                    Box::pin(async move {
                        if !view {
                            return Ok(json!({}));
                        }
                        if later {
                            second.notify_one();
                            resume.notified().await;
                        }
                        let (sid, win, block) = if later { ("sess-2", "win-sa-next", "blk-sa-next") } else { ("sess-1", "win-sa-first", "blk-sa-first") };
                        Ok(json!({"session_id":sid,"windows":[{"window_id":win,"layers":[{"blocks":[{"block_id":block}]}]}]}))
                    })
                }
            }),
        )
        .await;
        let service = &mock.service;
        let batch = json!({"agents":[first, next]});
        let prune = async {
            second.notified().await;
            service.on_event(Event::Session { session: first.session_id.clone(), kind: "window_closed".into(), payload: json!({"window_id":first.window_id}) }).await;
            let caller = crate::agentd::ops::Caller { session: None, window: None, window_from_block: false, block: None, child: None };
            let pruned = service.agent_op(&Request { op: "prune".into(), args: vec!["--all".into(), "--json".into()], ..Default::default() }, &caller).await;
            assert_eq!(pruned.data["pruned"], 1, "{pruned:?}");
            resume.notify_one();
        };
        let (answer, ()) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(service.adopt(Some(&batch)), prune) }).await.expect("both live children reached the registry");
        let saved = SubagentRegistry::read_from(&service.paths.registry).unwrap();
        assert!(saved.entries.iter().any(|e| e.id == next.id));
        assert!(!saved.entries.iter().any(|e| e.id == first.id));
        assert!(!answer.ok && answer.data["durable_ids"].is_null(), "{answer:?}");
    }

    #[tokio::test]
    async fn an_adoption_acknowledges_only_the_children_saved_to_disk() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Command, None).await;
        let service = &target.mock.service;
        let mut old = test_entry("sa-old", "old");
        old.exited_at = Some(now_unix_ms() as i64);
        let batch = json!({ "agents": [old] });
        let legacy = service.paths.dir.join("legacy.json");
        let kept = SubagentRegistry { entries: vec![old.clone()], ..Default::default() };
        kept.save_to(&legacy).unwrap();
        for reply in [json!({"ok": true, "adopted": 1}), json!({"ok": true, "adopted": 1, "durable_ids": ["another"]})] {
            SubagentRegistry::finish_adoption(&legacy, &batch, &reply).unwrap();
            assert_eq!(SubagentRegistry::load_from(&legacy).entries, kept.entries);
        }
        for newly_taken in [1, 0] {
            let answer = service.adopt(Some(&batch)).await;
            assert!(answer.ok && answer.data["adopted"] == newly_taken, "{answer:?}");
            assert_eq!(answer.data["durable_ids"], json!(["sa-old"]));
            let saved: SubagentRegistry = serde_json::from_slice(&std::fs::read(&service.paths.registry).unwrap()).unwrap();
            assert!(saved.entries.iter().any(|e| e.id == "sa-old"));
            if newly_taken == 0 {
                // An overlapping handover or a newer local edit must
                // survive a late receipt for a different snapshot.
                let mut edited = kept.clone();
                edited.entries[0].title.push_str(" (renamed)");
                edited.save_to(&legacy).unwrap();
                SubagentRegistry::finish_adoption(&legacy, &batch, &answer.data).unwrap();
                assert_eq!(SubagentRegistry::load_from(&legacy).entries, edited.entries);
                kept.save_to(&legacy).unwrap();
                SubagentRegistry::finish_adoption(&legacy, &batch, &answer.data).unwrap();
                assert!(!legacy.exists());
            }
        }
        // The former registry is gone. An in-memory duplicate cannot
        // confirm that the desktop can remove its only remaining copy.
        std::fs::remove_file(&service.paths.registry).unwrap();
        std::fs::create_dir(&service.paths.registry).unwrap();
        let failed = service.adopt(Some(&batch)).await;
        assert!(!failed.ok && failed.data["durable_ids"].is_null(), "{failed:?}");
    }

    #[tokio::test]
    async fn a_minder_keeps_a_workers_last_confirmed_reply_when_its_tab_closes() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
        let service = &target.mock.service;
        let mut minder = test_entry("sa-m", "minder");
        minder.shared_minder = true;
        let worker = {
            let mut st = service.lock();
            st.log = SubagentEventLog::default().with_max(1);
            st.reg.entries[0].minded_by = Some(minder.id.clone());
            st.reg.entries[0].parent_window_id = minder.window_id.clone();
            st.live.insert(minder.id.clone(), Live::new());
            st.reg.register(minder.clone());
            st.reg.entries[0].clone()
        };
        let caller = crate::agentd::ops::Caller {
            session: Some(minder.session_id.clone()),
            window: Some(minder.window_id.clone()),
            window_from_block: true,
            block: Some(minder.block_id.clone()),
            child: Some(minder),
        };
        let mut done = service.event_of(&worker, SubagentLiveState::Done, None, "answer".into());
        done.last_message = Some("The fix is in patch.diff".into());
        service.record(done);
        service.exit(&worker, None);
        let status = Request { op: "status".into(), args: vec![worker.id.clone(), "--json".into()], ..Default::default() };
        let first = service.agent_op(&status, &caller).await;
        assert_eq!(first.data["last_message"], "The fix is in patch.diff", "{first:?}");
        let other = test_entry("sa-other", "other");
        service.record(service.event_of(&other, SubagentLiveState::Done, None, "other".into()));
        let watch = Request { op: "watch".into(), args: ["sa-w", "--on", "exit", "--since", "0", "--timeout", "1", "--json"].map(str::to_owned).to_vec(), ..Default::default() };
        let exit = service.agent_op(&watch, &caller).await;
        assert_eq!(exit.data["last_message"], first.data["last_message"], "{exit:?}");
        let reported = service.agent_op(&Request { op: "escalate".into(), args: vec![worker.id, "Reported".into()], ..Default::default() }, &caller).await;
        assert!(reported.ok, "{reported:?}");
        let after = service.agent_op(&status, &caller).await;
        assert!(after.ok && after.data["last_message"].is_null(), "{after:?}");
    }

    #[tokio::test]
    async fn a_minder_watching_before_registration_gets_its_first_worker() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
        let service = &target.mock.service;
        let mut minder = test_entry("sa-m", "minder");
        minder.shared_minder = true;
        let req = Request {
            op: "watch".into(),
            session: minder.session_id.clone(),
            block: minder.block_id.clone(),
            args: ["--all", "--on", "minding", "--since", "0", "--timeout", "1", "--json"].map(str::to_owned).to_vec(),
            ..Default::default()
        };
        // Rex has opened the pane. Its program runs before the service
        // gets the window id back and registers the minder.
        let mut sess = Sess { fresh: true, ..Sess::default() };
        sess.windows.extend(["win-lead".into(), "win-sa-w".into()]);
        sess.blocks.insert("block:blk-lead".into(), "win-lead".into());
        service.lock().sessions.insert(minder.session_id.clone(), sess);
        let launch = service.minder_gate.lock().await;
        let opening = service.open_minder(&req.session);
        let ordinary = Request { op: "watch".into(), session: req.session.clone(), block: "block:blk-lead".into(), args: req.args.clone(), ..Default::default() };
        let lead = tokio::time::timeout(Duration::from_secs(2), service.caller(&ordinary, None)).await.expect("the lead can watch during a launch");
        assert_eq!(lead.window.as_deref(), Some("win-lead"));
        // Failure releases the wait without registering a minder.
        let (failed, ()) = tokio::join!(biased; service.caller(&req, None), async { drop(opening); drop(launch); });
        let reply = service.agent_op(&req, &failed).await;
        assert!(!reply.ok && reply.code != 124, "{reply:?}");
        let launch = service.minder_gate.lock().await;
        let opening = service.open_minder(&req.session);
        {
            let mut st = service.lock();
            let sess = st.sessions.get_mut(&req.session).unwrap();
            sess.windows.insert(minder.window_id.clone());
            sess.blocks.insert(minder.block_id.clone(), minder.window_id.clone());
        }
        let (caller, ()) = tokio::join!(biased; service.caller(&req, None), async {
            let mut st = service.lock();
            st.live.insert(minder.id.clone(), Live::new());
            st.reg.register(minder);
            drop(st);
            drop(opening);
            drop(launch);
        });
        let attached = target.ask("mind", &["worker", "--with", "minder", "--json"]).await;
        assert!(attached.ok, "{attached:?}");
        let reply = service.agent_op(&req, &caller).await;
        assert!(reply.ok && reply.data["event"] == "minding" && reply.data["id"] == "sa-w", "{reply:?}");
    }

    #[tokio::test]
    async fn a_minder_catching_up_after_detach_gets_only_the_current_assignment() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
        let service = &target.mock.service;
        let mut minder = test_entry("sa-m", "minder");
        minder.shared_minder = true;
        let req = Request {
            op: "watch".into(),
            session: minder.session_id.clone(),
            block: minder.block_id.clone(),
            args: ["--all", "--on", "minding", "--since", "0", "--timeout", "1", "--json"].map(str::to_owned).to_vec(),
            ..Default::default()
        };
        {
            let mut st = service.lock();
            let mut sess = Sess { fresh: true, ..Sess::default() };
            sess.windows.extend(["win-lead".into(), "win-sa-w".into(), minder.window_id.clone()]);
            sess.blocks.insert("block:blk-lead".into(), "win-lead".into());
            sess.blocks.insert(minder.block_id.clone(), minder.window_id.clone());
            st.sessions.insert(minder.session_id.clone(), sess);
            st.live.insert(minder.id.clone(), Live::new());
            st.reg.register(minder);
        }
        let caller = service.caller(&req, None).await;
        let attach = ["sa-w", "--with", "minder", "--json"];
        let added = target.ask("mind", &attach).await;
        assert!(added.ok, "{added:?}");
        let off = target.ask("mind", &["sa-w", "--off", "--json"]).await;
        assert!(off.ok, "{off:?}");
        // An older service could append a delayed start notification
        // after the lead detached the worker. Replay that journal.
        service.write_now().await.unwrap();
        let mut events: Vec<SubagentEvent> = std::fs::read_to_string(&service.paths.events).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let mut late = events.iter().find(|e| e.minding.as_ref().is_some_and(|m| m["action"] == "added")).unwrap().clone();
        late.seq = events.last().unwrap().seq + 1;
        events.push(late);
        service.lock().log = SubagentEventLog::restored(events, 0);
        let removed = service.agent_op(&req, &caller).await;
        assert!(removed.ok && removed.data["minding"]["action"] == "removed", "{removed:?}");
        let attached = target.ask("mind", &attach).await;
        assert!(attached.ok, "{attached:?}");
        let current = service.agent_op(&req, &caller).await;
        assert!(current.ok && current.data["minding"]["action"] == "added" && current.data["cursor"].as_u64() > attached.data["cursor"].as_u64(), "{current:?}");
    }

    #[tokio::test]
    async fn a_minder_recovers_a_transcript_question_under_a_working_screen() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
        let service = &target.mock.service;
        let rule = "─".repeat(60);
        *target.screen.lock().unwrap() = json!({"content": format!("✻ Thinking… (2s)\n{rule}\n❯ \n{rule}\n  esc to interrupt\n")});
        let path = service.paths.dir.join("worker.jsonl");
        let ask = |id: &str, question: &str| {
            let user = json!({"type":"user","timestamp":"2026-11-28T05:00:00Z","message":{"role":"user","content":"check port"}});
            let tool = json!({"type":"tool_use","id":id,"name":"AskUserQuestion","input":{"questions":[{"question":question}]}});
            let answer = json!({"type":"assistant","message":{"role":"assistant","stop_reason":"tool_use","content":[tool]}});
            std::fs::write(&path, format!("{user}\n{answer}\n")).unwrap();
        };
        ask("first", "Which port?");
        let mut minder = test_entry("sa-m", "minder");
        minder.shared_minder = true;
        let req = Request {
            op: "watch".into(),
            session: minder.session_id.clone(),
            block: minder.block_id.clone(),
            args: ["--all", "--on", "question", "--since", "0", "--timeout", "3", "--json"].map(str::to_owned).to_vec(),
            ..Default::default()
        };
        let worker = {
            let mut st = service.lock();
            let mut sess = Sess { fresh: true, ..Sess::default() };
            sess.windows.extend(["win-lead".into(), "win-sa-w".into(), minder.window_id.clone()]);
            sess.blocks.insert(minder.block_id.clone(), minder.window_id.clone());
            st.sessions.insert(minder.session_id.clone(), sess);
            st.live.insert(minder.id.clone(), Live::new());
            let worker = &mut st.reg.entries[0];
            worker.minded_by = Some(minder.id.clone());
            worker.parent_window_id = minder.window_id.clone();
            worker.transcript_path = Some(path.display().to_string());
            let worker = worker.clone();
            st.reg.register(minder.clone());
            worker
        };
        // Another 2,000 events reached the journal before handover.
        // The new service must find the question without the old event.
        let mut older = service.event_of(&worker, SubagentLiveState::WaitingQuestion, Some("Which port?".into()), "tx:waiting".into());
        older.seq = 1;
        let other = service.event_of(&minder, SubagentLiveState::Idle, None, String::new());
        let mut events = vec![older];
        events.extend((2..=2001).map(|seq| SubagentEvent { seq, ..other.clone() }));
        service.lock().log = SubagentEventLog::restored(events, 0);
        let caller = service.caller(&req, None).await;
        service.watch_child(&worker);
        service.poke(&worker.id);
        let question = service.agent_op(&req, &caller).await;
        assert!(question.ok && question.data["summary"] == "Which port?", "{question:?}");
        ask("second", "Which host?");
        let next = service.agent_op(&req, &caller).await;
        assert!(next.ok && next.data["summary"] == "Which host?", "{next:?}");
        service.exit(&worker, None);
    }

    #[tokio::test]
    async fn a_minder_move_checks_the_whole_leads_name_scope_before_replacing_rules() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
        let service = &target.mock.service;
        let mut minder = test_entry("sa-m", "minder");
        minder.shared_minder = true;
        let mut nested = test_entry("sa-n", "worker");
        nested.parent_window_id = "win-sa-w".into();
        {
            let mut st = service.lock();
            let mut sess = Sess { fresh: true, ..Sess::default() };
            sess.windows.extend(["win-lead".into(), "win-sa-w".into(), minder.window_id.clone(), nested.window_id.clone()]);
            sess.blocks.insert("block:blk-lead".into(), "win-lead".into());
            st.sessions.insert("sess-1".into(), sess);
            st.live.insert(minder.id.clone(), Live::new());
            st.reg.register(minder);
            st.live.insert(nested.id.clone(), Live::new());
            st.reg.register(nested);
        }
        let reply = target.ask("mind", &["sa-n", "--with", "minder", "--rules-text", "new rules", "--json"]).await;
        assert!(!reply.ok && reply.code == 2, "{reply:?}");
        let state = target.ask("mind", &["sa-n", "--json"]).await;
        assert!(state.ok && state.data["rules"].is_null() && state.data["minder"].is_null(), "{state:?}");
    }

    #[tokio::test]
    async fn a_minder_that_failed_stays_unavailable_across_handover() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
        let service = &target.mock.service;
        let minder = {
            let mut st = service.lock();
            st.reg.entries[0].shared_minder = true;
            st.reg.entries[0].clone()
        };
        service.record(service.event_of(&minder, SubagentLiveState::Error, Some("API Error: 529".into()), "failed".into()));
        service.reconcile().await.unwrap();
        {
            let mut st = service.lock();
            st.live.insert("sa-n".into(), Live::new());
            st.reg.register(test_entry("sa-n", "new"));
        }
        let reply = target.ask("mind", &["sa-n", "--with", "sa-w", "--json"]).await;
        assert!(!reply.ok, "{reply:?}");
        let state = target.ask("mind", &["sa-n", "--json"]).await;
        assert!(state.ok && state.data["minder"].is_null(), "{state:?}");
    }

    #[tokio::test]
    async fn a_codex_program_report_takes_precedence_over_a_launcher() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Codex, None).await;
        let service = &target.mock.service;
        *target.screen.lock().unwrap() = json!({ "content": "• All done.\n› Ask Codex to do anything\n" });
        let entry = service.lock().reg.entries[0].clone();
        for (id, app, state) in [("launcher", "build", "working"), ("job", "codex", "done")] {
            service
                .on_event(Event::Session {
                    session: entry.session_id.clone(),
                    kind: "block_event".into(),
                    payload: json!({ "block_id": entry.block_id, "event": "program_status_changed",
                    "payload": { "id": id, "record": { "app": app, "state": state } } }),
                })
                .await;
        }
        let read = service.look(&entry, false).await;
        assert_eq!(read.cls.state, SubagentLiveState::Done);
    }

    const CODEX_START: &str = r#"{"timestamp":"2026-01-01T00:00:00Z","type":"event_msg","payload":{"type":"task_started","turn_id":"one"}}"#;
    const CODEX_COMMENT: &str = r#"{"type":"event_msg","payload":{"type":"agent_message","phase":"commentary","message":"I will check."}}"#;

    fn private_codex_rollout(target: &MessageTarget, rows: &str) -> PathBuf {
        let path = target.mock.service.paths.dir.join("private-turn.jsonl");
        std::fs::write(&path, rows).unwrap();
        *target.screen.lock().unwrap() = json!({"content":"• I will check.\n\n› Ask Codex to do anything\n"});
        let mut st = target.mock.service.lock();
        st.reg.entries[0].transcript_path = Some(path.display().to_string());
        st.reg.entries[0].started_at = 1_700_000_000_000;
        path
    }

    #[tokio::test]
    async fn a_large_tool_result_cannot_hide_a_turn_or_answer_a_resumed_prompt() {
        use olo_rex_link::agents::AgentCli;
        let output = "r".repeat(700 * 1024);
        let target = MessageTarget::new(AgentCli::Codex, None).await;
        let call = json!({"type":"response_item","payload":{"type":"function_call","call_id":"a","name":"shell"}});
        let result = json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"a","output":output}});
        let rows = format!("{CODEX_START}\n{call}\n{result}\n{CODEX_COMMENT}\n");
        private_codex_rollout(&target, &rows);
        let active = target.ask("status", &["worker", "--json"]).await;
        let mut states = vec![active.data["state"].clone()];

        // A copied conversation can have a new mtime and an old answer.
        // The answer's start is on the far side of an oversized result.
        for cli in [AgentCli::Codex, AgentCli::Claude] {
            let target = MessageTarget::new(cli, None).await;
            let service = &target.mock.service;
            let path = service.paths.dir.join("resumed.jsonl");
            let worker = {
                let mut st = service.lock();
                let worker = &mut st.reg.entries[0];
                worker.transcript_path = Some(path.display().to_string());
                worker.started_at = 1_790_000_000_000;
                worker.clone()
            };
            service.expect_work(&worker, 0, Duration::from_secs(90), false);
            let file = if cli == AgentCli::Codex {
                *target.screen.lock().unwrap() = json!({"content":"• Last reply\n\n› Ask Codex to do anything\n"});
                let done = json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"one","last_agent_message":"Last reply"}});
                format!("{rows}{done}\n")
            } else {
                let prompt = json!({"type":"user","timestamp":"2026-01-01T00:00:00Z","message":{"role":"user","content":"Old prompt"}});
                let result = json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"a","content":output}]}});
                let done = json!({"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Last reply"}]}});
                format!("{prompt}\n{result}\n{done}\n")
            };
            std::fs::write(&path, file).unwrap();
            std::fs::File::open(&path).unwrap().set_modified(std::time::SystemTime::now()).unwrap();
            let resumed = target.ask("status", &["worker", "--json"]).await;
            states.push(resumed.data["state"].clone());
        }
        assert_eq!(states, [json!("working"), json!("working"), json!("working")]);
    }

    #[tokio::test]
    async fn a_quiet_codex_stream_and_an_idle_redraw_have_different_turns() {
        let mut states = Vec::new();
        for commentary in [true, false] {
            let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Codex, None).await;
            let rows = if commentary { format!("{CODEX_START}\n{CODEX_COMMENT}\n") } else { format!("{CODEX_START}\n") };
            let path = private_codex_rollout(&target, &rows);
            let quiet = std::time::SystemTime::now() - Duration::from_secs(12);
            std::fs::File::open(&path).unwrap().set_modified(quiet).unwrap();
            target.mock.service.lock().live.get_mut("sa-w").unwrap().last_output_at = if commentary { now_unix_ms() - 12_000 } else { now_unix_ms() };
            let status = target.ask("status", &["worker", "--json"]).await;
            assert!(status.ok, "{status:?}");
            states.push(status.data["state"].clone());
        }
        assert_eq!(states, [json!("working"), json!("idle")]);
    }

    #[tokio::test]
    async fn a_moving_idle_footer_cannot_postpone_confirmation_of_a_codex_reply() {
        for ticking in [false, true] {
            let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Codex, None).await;
            let service = &target.mock.service;
            let done = json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"one","last_agent_message":"Ready."}});
            private_codex_rollout(&target, &format!("{CODEX_START}\n{done}\n"));
            let entry = service.lock().reg.entries[0].clone();
            service.expect_work(&entry, 0, Duration::from_secs(90), false);
            // Keep repainting faster than the quarter-second confirmation.
            // A repeated frame and a ticking footer both leave the same
            // prompt in place. The watch itself bounds the repaint loop.
            let repaint = async {
                let mut tick = 0;
                loop {
                    *target.screen.lock().unwrap() = json!({"content":format!("• Ready.\n\n› Ask Codex to do anything\n  gpt-5.4 high · /work · 00:{tick:02}\n")});
                    service.lock().live.get_mut(&entry.id).unwrap().out_seq += 1;
                    service.transition(&entry.id).await;
                    if ticking {
                        tick += 1;
                    }
                    tokio::time::sleep(Duration::from_millis(90)).await;
                }
            };
            let answer = tokio::select! {
                reply = target.ask("watch", &["worker", "--since", "0", "--on", "done", "--timeout", "3", "--json"]) => reply,
                () = repaint => unreachable!(),
            };
            assert!(answer.ok && answer.data["last_message"] == "Ready." && answer.data["answers"] == 0, "ticking={ticking} {answer:?}");
            service.exit(&entry, None);
        }
    }

    #[tokio::test]
    async fn a_message_in_an_open_codex_turn_does_not_start_a_second_wait() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Codex, Some("• Working (2s • esc to interrupt)\n\n› Ask Codex to do anything\n")).await;
        private_codex_rollout(&target, &format!("{CODEX_START}\n{CODEX_COMMENT}\n"));
        let status = target.ask("status", &["worker", "--json"]).await;
        assert_eq!(status.data["state"], "working", "{status:?}");
        let result = target.ask("send", &["worker", "Check the UI too", "--enter", "--wait", "--json"]).await;
        assert!(result.ok && result.data["began_turn"] == false, "{result:?}");
        assert_eq!(*target.writes.lock().unwrap(), ["Check the UI too", "\r"]);
    }

    #[tokio::test]
    async fn a_watch_since_the_first_answer_receives_a_turn_typed_in_the_codex_tab() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Codex, None).await;
        let service = &target.mock.service;
        let finished = |text: &str| json!({"type":"event_msg","payload":{"type":"task_complete","last_agent_message":text}}).to_string();
        let first = format!("{CODEX_START}\n{}\n", finished("First answer"));
        let path = private_codex_rollout(&target, &first);
        let entry = service.lock().reg.entries[0].clone();
        service.watch_child(&entry);
        service.poke(&entry.id);
        let previous = target.ask("watch", &["worker", "--since", "0", "--on", "done", "--timeout", "3", "--json"]).await;
        assert!(previous.ok && previous.data["last_message"] == "First answer", "{previous:?}");
        // The person types directly in the tab. The prompt looks idle
        // again before the next screen read, without a program report.
        let second = CODEX_START.replace("one", "two").replace("00:00:00", "00:01:00");
        let both = format!("{first}{second}\n{}\n", finished("New answer"));
        std::fs::write(&path, &both).unwrap();
        *target.screen.lock().unwrap() = json!({"content":"• New answer\n\n› Ask Codex to do anything\n"});
        service.lock().live.get_mut("sa-w").unwrap().out_seq += 1;
        service.transition("sa-w").await;
        let next = target.ask("watch", &["worker", "--since", &previous.data["cursor"].to_string(), "--on", "done", "--timeout", "3", "--json"]).await;
        assert!(next.ok && next.data["last_message"] == "New answer", "{next:?}");

        // The next turn says exactly the same thing. No new terminal
        // output or send cursor distinguishes the two answers.
        let mut cursor = next.data["cursor"].as_u64().unwrap();
        let mut rows = both;
        for (id, message) in [("three", Some("New answer")), ("four", None), ("five", None)] {
            rows.push_str(&second.replace("two", id));
            rows.push('\n');
            rows.push_str(&json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":id,"last_agent_message":message}}).to_string());
            rows.push('\n');
            std::fs::write(&path, &rows).unwrap();
            let last = target.ask("watch", &["worker", "--since", &cursor.to_string(), "--on", "done", "--timeout", "3", "--json"]).await;
            assert!(last.ok && last.data["last_message"].as_str() == message && last.data["cursor"].as_u64() > Some(cursor), "{last:?}");
            cursor = last.data["cursor"].as_u64().unwrap();
        }
        service.exit(&entry, None);
    }

    #[tokio::test]
    async fn a_watch_follows_a_newly_discovered_rollout_to_its_delayed_completion() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Codex, None).await;
        let service = &target.mock.service;
        let sid = "11223344-5566-7788-9900-aabbccddeeff";
        let sessions = service.paths.dir.join("codex/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let path = sessions.join(format!("rollout-2026-01-01-{sid}.jsonl"));
        let finished = |id: &str, text: &str| json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":id,"last_agent_message":text}}).to_string();
        let first = format!("{CODEX_START}\n{}\n", finished("one", "First answer"));
        std::fs::write(&path, &first).unwrap();
        *target.screen.lock().unwrap() = json!({"content":"• First answer\n\n› Ask Codex to do anything\n"});
        let entry = {
            let mut st = service.lock();
            let worker = &mut st.reg.entries[0];
            worker.cli_session_id = Some(sid.into());
            worker.started_at = 1_700_000_000_000;
            worker.clone()
        };
        let snapshot = || {
            let (Frame::Snapshot { agents, .. }, _) = service.snapshot() else { unreachable!() };
            serde_json::to_value(agents.iter().find(|a| a.entry.id == entry.id).unwrap()).unwrap()
        };
        assert!(snapshot().get("codex_turn").is_none());
        service.watch_child(&entry);
        service.poke(&entry.id);
        let previous = target.ask("watch", &["worker", "--since", "0", "--on", "done", "--timeout", "3", "--json"]).await;
        assert!(previous.ok && previous.data["last_message"] == "First answer", "{previous:?}");

        // Only the rollout changes. Wait for the follower's Working
        // frame before writing the completion, with no terminal redraw.
        let mut frames = service.frames.subscribe();
        let active = format!("{first}{}\n{CODEX_COMMENT}\n", CODEX_START.replace("one", "two"));
        std::fs::write(&path, &active).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Frame::Agent { agent } = frames.recv().await.unwrap()
                    && agent.entry.id == entry.id
                    && agent.state == SubagentLiveState::Working
                {
                    let frame = serde_json::to_value(&agent).unwrap();
                    assert_eq!(frame["codex_turn"], true);
                    assert!(frame["summary"].is_null());
                    break;
                }
            }
        })
        .await
        .expect("no Working report for the next turn in the newly discovered file");
        assert_eq!(snapshot()["codex_turn"], true);
        std::fs::write(&path, format!("{active}{}\n", finished("two", "Final answer"))).unwrap();
        let next = target.ask("watch", &["worker", "--since", &previous.data["cursor"].to_string(), "--on", "done", "--timeout", "3", "--json"]).await;
        assert!(next.ok && next.data["last_message"] == "Final answer", "{next:?}");
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Frame::Agent { agent } = frames.recv().await.unwrap()
                    && agent.entry.id == entry.id
                    && agent.state != SubagentLiveState::Working
                {
                    assert!(serde_json::to_value(&agent).unwrap().get("codex_turn").is_none());
                    break;
                }
            }
        })
        .await
        .expect("the follower never saw the turn end");
        assert!(snapshot().get("codex_turn").is_none());
        service.exit(&entry, None);
    }

    #[tokio::test]
    async fn a_claude_done_report_waits_for_the_answer_after_a_tool() {
        use std::io::Write as _;
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
        let service = &target.mock.service;
        let file = service.paths.dir.join("answer.jsonl");
        let prompt = json!({"type":"user","message":{"role":"user","content":"Check the port"}});
        let progress = json!({"type":"assistant","message":{"id":"step","role":"assistant","stop_reason":"tool_use",
            "content":[{"type":"text","text":"Checking the port."},{"type":"tool_use","id":"t1","name":"Read","input":{}}]}});
        let result = json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"8080"}]}});
        std::fs::write(&file, format!("{prompt}\n{progress}\n{result}\n")).unwrap();
        let entry = {
            let mut st = service.lock();
            let worker = &mut st.reg.entries[0];
            worker.transcript_path = Some(file.display().to_string());
            worker.clone()
        };
        // The program reported Done before writing the final answer.
        // The terminal stays at the same prompt through both watches.
        target.screen.lock().unwrap()["records"] = json!([{"id":"claude","state":"done"}]);
        service.learn(&entry).await;
        service.watch_child(&entry);
        service.poke(&entry.id);
        let early = target.ask("watch", &["worker", "--since", "0", "--no-standing", "--on", "idle,done", "--timeout", "1", "--json"]).await;
        assert_eq!(early.code, 124, "{early:?}");
        let status = target.ask("status", &["worker", "--json"]).await;
        assert!(status.ok && status.data["state"] == "working", "{status:?}");

        let request = json!({"type":"api-request"});
        writeln!(std::fs::OpenOptions::new().append(true).open(&file).unwrap(), "{request}").unwrap();
        let pending = target.ask("status", &["worker", "--json"]).await;
        assert!(pending.ok && pending.data["state"] == "working", "{pending:?}");
        let answer = json!({"type":"assistant","message":{"id":"answer","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Port 8080."}]}});
        writeln!(std::fs::OpenOptions::new().append(true).open(&file).unwrap(), "{answer}").unwrap();
        let reply = target.ask("watch", &["worker", "--since", "0", "--no-standing", "--on", "idle,done", "--timeout", "3", "--json"]).await;
        assert!(reply.ok && reply.data["state"] == "done" && reply.data["last_message"] == "Port 8080.", "{reply:?}");
        service.exit(&entry, None);
    }

    #[tokio::test]
    async fn a_watch_gets_a_late_final_record_on_a_quiet_claude_or_antigravity_tab() {
        use olo_rex_link::agents::AgentCli;
        const AGY_PROMPT: &str = "────────────────────\n>\n────────────────────\n? for shortcuts\n";
        let mut missed = Vec::new();
        for cli in [AgentCli::Claude, AgentCli::Agy] {
            let target = MessageTarget::new(cli, (cli == AgentCli::Agy).then_some(AGY_PROMPT)).await;
            let service = &target.mock.service;
            let known = service.paths.dir.join("transcript.jsonl");
            let (file, prompt, done) = if cli == AgentCli::Claude {
                let prompt = json!({"type":"user","message":{"role":"user","content":"Check the port"}});
                let done = json!({"type":"assistant","message":{"id":"a","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Port checked."}]}});
                (known.clone(), prompt, done)
            } else {
                *target.screen.lock().unwrap() = json!({"content":AGY_PROMPT});
                let prompt = json!({"type":"USER_INPUT","content":"Check the port"});
                std::fs::write(&known, format!("{prompt}\n")).unwrap();
                (known.with_file_name("transcript_full.jsonl"), prompt, json!({"type":"PLANNER_RESPONSE","response":"Port checked."}))
            };
            std::fs::write(&file, format!("{prompt}\n")).unwrap();
            let entry = {
                let mut st = service.lock();
                let worker = &mut st.reg.entries[0];
                worker.transcript_path = Some(known.display().to_string());
                worker.clone()
            };
            // The turn fit between two screen reads. No pending send
            // or status request will check the conversation again.
            service.watch_child(&entry);
            service.poke(&entry.id);
            let idle = target.ask("watch", &["worker", "--since", "0", "--on", "idle", "--timeout", "3", "--json"]).await;
            assert!(idle.ok && idle.data["state"] == "idle", "{cli:?} {idle:?}");
            std::fs::write(&file, format!("{prompt}\n{done}\n")).unwrap();
            let answer = target.ask("watch", &["worker", "--since", &idle.data["cursor"].to_string(), "--on", "done", "--timeout", "2", "--json"]).await;
            if !answer.ok || answer.data["last_message"] != "Port checked." {
                missed.push((cli, answer));
            } else if cli == AgentCli::Agy {
                // A pending send compares the length of the same full
                // transcript. The compact copy still has only the prompt.
                let sent = target.ask("send", &["worker", "Check the host", "--enter", "--json"]).await;
                assert!(sent.ok && sent.data["began_turn"] == true, "{sent:?}");
                let question = json!({"type":"USER_INPUT","content":"Check the host"});
                let reply = json!({"type":"PLANNER_RESPONSE","response":"Host checked."});
                std::fs::write(&file, format!("{prompt}\n{done}\n{question}\n{reply}\n")).unwrap();
                let next = target.ask("watch", &["worker", "--since", &sent.data["cursor"].to_string(), "--on", "done", "--timeout", "3", "--json"]).await;
                assert!(next.ok && next.data["last_message"] == "Host checked." && next.data["answers"] == sent.data["cursor"], "{next:?}");
            }
            service.exit(&entry, None);
        }
        assert!(missed.is_empty(), "{missed:?}");
    }

    #[tokio::test]
    async fn a_queued_codex_turn_cannot_replace_the_requested_answer() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Codex, None).await;
        let service = &target.mock.service;
        let path = service.paths.dir.join("rollout-private.jsonl");
        let entry = {
            let mut st = service.lock();
            st.live.get_mut("sa-w").unwrap().statuses.push(("codex".into(), Activity::Working, None));
            let worker = &mut st.reg.entries[0];
            worker.transcript_path = Some(path.display().to_string());
            worker.started_at = 1_700_000_000_000;
            worker.clone()
        };
        service.expect_work(&entry, 0, Duration::from_secs(90), false);
        *target.screen.lock().unwrap() = json!({ "content": "• Working (1s • esc to interrupt)\n› Ask Codex to do anything\n" });
        let event = |ts: &str, payload: Value| json!({ "timestamp": ts, "type": "event_msg", "payload": payload }).to_string();
        let rows = [
            event("2020-01-01T00:00:00Z", json!({"type":"task_started", "turn_id":"earlier"})),
            event("2020-01-01T00:00:01Z", json!({"type":"task_complete", "turn_id":"earlier", "last_agent_message":"Before resume"})),
            event("2026-01-01T00:00:00Z", json!({"type":"task_started", "turn_id":"first"})),
            json!({"type":"response_item", "payload":{"type":"function_call_output", "output":"x".repeat(600_000)}}).to_string(),
            event("2026-01-01T00:00:00.100Z", json!({"type":"task_complete", "turn_id":"earlier", "last_agent_message":"Late duplicate"})),
            event("2026-01-01T00:00:00.500Z", json!({"type":"task_complete", "turn_id":"first", "last_agent_message":"Requested answer"})),
            event("2026-01-01T00:00:00.561Z", json!({"type":"task_started", "turn_id":"queued"})),
        ];
        let bytes = rows.join("\n") + "\n";
        // Split the first completion across the two reads. Its start
        // has already fallen out of the normal 512 KiB transcript tail.
        let split = bytes.find("Requested answer").unwrap();
        std::fs::write(&path, &bytes[..split]).unwrap();
        service.transition(&entry.id).await;
        std::fs::write(&path, bytes).unwrap();
        service.transition(&entry.id).await;
        let reply = target.ask("watch", &["worker", "--since", "0", "--on", "done", "--timeout", "1", "--json"]).await;
        assert!(reply.ok && reply.data["answers"] == 0 && reply.data["last_message"] == "Requested answer", "{reply:?}");
    }

    #[tokio::test]
    async fn a_watch_cannot_finish_a_prompt_with_the_previous_turns_done_status() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Codex, None).await;
        let service = &target.mock.service;
        *target.screen.lock().unwrap() = json!({ "content": "• Previous answer.\n› Ask Codex to do anything\n" });
        let entry = service.lock().reg.entries[0].clone();
        service.lock().live.get_mut(&entry.id).unwrap().statuses.push(("codex".into(), Activity::Done, None));
        service.expect_work(&entry, 7, Duration::from_secs(60), true);
        let reply = target.ask("watch", &["worker", "--on", "done", "--timeout", "1", "--json"]).await;
        assert_eq!(reply.code, 124, "{reply:?}");
    }

    #[tokio::test]
    async fn a_watch_reports_stalled_sign_in_after_the_start_deadline() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Agy, None).await;
        let service = &target.mock.service;
        *target.screen.lock().unwrap() = json!({ "content": " Welcome to the Antigravity CLI. You are currently not signed in.\n ⣷  Signing in...\n" });
        let entry = service.lock().reg.entries[0].clone();
        service.lock().live.get_mut(&entry.id).unwrap().statuses.push(("antigravity".into(), Activity::Blocked, Some("Sign in required".into())));
        service.expect_work(&entry, 7, Duration::ZERO, false);
        let reply = target.ask("watch", &["worker", "--on", "question", "--timeout", "2", "--json"]).await;
        assert!(reply.ok && reply.data["state"] == "waiting_question", "{reply:?}");
    }

    #[tokio::test]
    async fn a_slow_launch_reports_its_first_prompt_instead_of_the_shell() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
        let service = &target.mock.service;
        // The tab predates the old fifteen-second limit. The only
        // output is a login message from its shell.
        service.lock().reg.entries[0].started_at = now_unix_ms() as i64 - 60_000;
        let ready = target.screen.lock().unwrap().clone();
        *target.screen.lock().unwrap() = json!({"content":"[systemd]\nFailed Units: 1\n  example.service\n"});
        let pending = target.ask("status", &["worker", "--json"]).await;
        service.transition("sa-w").await;
        let early = target.ask("watch", &["worker", "--since", "0", "--on", "idle,done,question", "--timeout", "1", "--json"]).await;
        assert_eq!(early.code, 124, "{early:?}");
        assert!(pending.ok && pending.data["state"] == "working" && pending.data["summary"] == "starting", "{pending:?}");
        let (Frame::Snapshot { agents, .. }, _) = service.snapshot() else { unreachable!() };
        assert_eq!(agents[0].state, SubagentLiveState::Working);

        *target.screen.lock().unwrap() = ready;
        service.lock().live.get_mut("sa-w").unwrap().out_seq += 1;
        service.transition("sa-w").await;
        let idle = target.ask("watch", &["worker", "--since", "0", "--on", "idle", "--timeout", "3", "--json"]).await;
        let status = target.ask("status", &["worker", "--json"]).await;
        for reading in [idle, status] {
            assert!(reading.ok && reading.data["state"] == "idle" && reading.data["summary"] == "at prompt" && reading.data["answers"].is_null(), "{reading:?}");
        }
        assert!(target.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_turn_can_end_without_redrawing_the_input_field() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
        let service = &target.mock.service;
        *target.screen.lock().unwrap() = json!({"content":"✻ Thinking… (2s)\n────────────────────────\n❯ \n────────────────────────\n  esc to interrupt\n"});
        service.transition("sa-w").await;
        *target.screen.lock().unwrap() = json!({"content":"All checks passed.\n"});
        service.lock().live.get_mut("sa-w").unwrap().out_seq += 1;
        service.transition("sa-w").await;
        let idle = target.ask("watch", &["worker", "--since", "0", "--on", "idle", "--timeout", "3", "--json"]).await;
        assert!(idle.ok && idle.data["summary"] == "All checks passed.", "{idle:?}");
    }

    #[tokio::test]
    async fn a_watch_reports_a_blank_prompted_tab_without_more_output() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
        let service = &target.mock.service;
        let entry = service.lock().reg.entries[0].clone();
        *target.screen.lock().unwrap() = json!({"content": "  \n\n "});
        service.expect_work(&entry, 0, Duration::from_millis(500), false);
        let initial = target.ask("status", &["worker", "--json"]).await;
        assert!(initial.ok && initial.data["state"] == "working" && initial.data["summary"] == "starting", "{initial:?}");

        // No more output or status requests. The watch needs an event.
        service.watch_child(&entry);
        service.poke(&entry.id);
        let reply = target.ask("watch", &["worker", "--since", "0", "--no-standing", "--on", "question", "--timeout", "3", "--json"]).await;
        assert!(reply.ok && reply.data["state"] == "waiting_question" && reply.data["summary"].as_str().is_some_and(|s| s.contains("blank")), "{reply:?}");
        let status = target.ask("status", &["worker", "--json"]).await;
        assert!(status.ok && status.data["running"] == true && status.data["state"] == "waiting_question" && status.data["answers"].is_null(), "{status:?}");

        // A late turn can still answer the original prompt.
        let file = service.paths.dir.join("late.jsonl");
        let prompt = json!({"type":"user","message":{"role":"user","content":"Check the port"}});
        let done = json!({"type":"assistant","message":{"id":"a","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Port checked."}]}});
        std::fs::write(&file, format!("{prompt}\n{done}\n")).unwrap();
        *target.screen.lock().unwrap() = json!({"content": "● Port checked.\n────────────────────────\n❯ \n────────────────────────\n"});
        {
            let mut st = service.lock();
            st.reg.entries[0].transcript_path = Some(file.display().to_string());
            st.live.get_mut(&entry.id).unwrap().out_seq += 1;
        }
        service.poke(&entry.id);
        let answer = target.ask("watch", &["worker", "--since", &reply.data["cursor"].to_string(), "--on", "done", "--timeout", "3", "--json"]).await;
        assert!(answer.ok && answer.data["answers"] == 0 && answer.data["last_message"] == "Port checked.", "{answer:?}");
        assert!(target.writes.lock().unwrap().is_empty());
        service.exit(&entry, None);
    }

    #[tokio::test]
    async fn a_blank_tab_only_calls_for_help_while_starting_a_prompt() {
        use olo_rex_link::agents::AgentCli;
        const BUSY: &str = "✻ Thinking… (2s)\n────────────────────────\n❯ \n────────────────────────\n  esc to interrupt\n";
        for (cli, expected, screen, state) in [
            (AgentCli::Codex, Some(false), json!({"content": ""}), "waiting_question"),
            (AgentCli::Agy, Some(false), json!({"content": "\n"}), "waiting_question"),
            (AgentCli::Claude, None, json!({"content": ""}), "working"),
            (AgentCli::Claude, Some(true), json!({"content": ""}), "working"),
            (AgentCli::Claude, Some(false), json!({}), "working"),
            (AgentCli::Claude, Some(false), json!({"content": BUSY}), "working"),
        ] {
            let target = MessageTarget::new(cli, None).await;
            let service = &target.mock.service;
            let entry = service.lock().reg.entries[0].clone();
            *target.screen.lock().unwrap() = screen.clone();
            if let Some(later_send) = expected {
                service.expect_work(&entry, 0, Duration::ZERO, later_send);
            }
            let status = target.ask("status", &["worker", "--json"]).await;
            assert!(status.ok && status.data["state"] == state, "{cli:?}, {expected:?}, {screen}: {status:?}");
            if screen["content"] == BUSY {
                assert_eq!(status.data["answers"], 0, "{status:?}");
                *target.screen.lock().unwrap() = json!({"content": ""});
                service.reset_edge(&entry, false);
                let redraw = target.ask("status", &["worker", "--json"]).await;
                assert!(redraw.ok && redraw.data["state"] == "working", "{redraw:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_bulk_retry_counts_a_late_explanation_as_the_same_failed_codex_turn() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Codex, None).await;
        let failed = json!({"type":"event_msg","payload":{"type":"task_failed","turn_id":"one"}});
        let first = format!("{CODEX_START}\n{failed}\n");
        let path = private_codex_rollout(&target, &first);
        *target.screen.lock().unwrap() = json!({"content":"• Did it.\n\n› Ask Codex to do anything\n\n  GPT-6.2-Astra max · /work · Context 52% left\n"});
        let retry = ["--all-errored", "Continue", "--json"];
        let sent = target.ask("send", &retry).await;
        assert_eq!(sent.data["count"], 1, "a failure with no message still needs a retry: {sent:?}");

        let reason = json!({"type":"event_msg","payload":{"type":"error","turn_id":"one","message":"API Error: 529 Overloaded"}});
        let explained = format!("{first}{reason}\n");
        std::fs::write(&path, &explained).unwrap();
        let current = target.ask("status", &["worker", "--json"]).await;
        assert_eq!(current.data["error_status"], 529, "{current:?}");
        let duplicate = target.ask("send", &retry).await;
        assert_eq!(duplicate.data["count"], 0, "{duplicate:?}");
        assert!(duplicate.data["sent"][0]["skipped"].is_string());

        // A second turn with the same recorded timestamp and explanation
        // still needs its own retry.
        std::fs::write(&path, format!("{explained}{}", explained.replace("\"one\"", "\"two\""))).unwrap();
        let next = target.ask("send", &retry).await;
        assert_eq!(next.data["count"], 1, "{next:?}");
        assert_eq!(target.writes.lock().unwrap().as_slice(), ["Continue", "Continue"]);
    }

    #[tokio::test]
    async fn a_bulk_retry_leaves_a_persons_draft_alone_before_and_after_pasting() {
        use olo_rex_link::agents::AgentCli;
        let failed = |text: &str| format!("  ⎿  API Error: 529 Overloaded\n────────────────────────\n❯ {text}\n────────────────────────\n");
        let working = "✻ Thinking… (2s)\n────────────────────────\n❯ \n────────────────────────\n  esc to interrupt\n";
        let text = "Continue the review";
        let retry = ["--all-errored", text, "--enter", "--json"];
        for (before, pasted, writes) in
            [("Try \"another approach\"", text, vec![]), ("", "Continue the review tomorrow", vec![text]), ("", "Try \"edit <filename>\"", vec![text]), ("", text, vec![text, "\r"])]
        {
            let target = MessageTarget::redrawing(AgentCli::Claude, None, vec![failed(pasted), working.into()]).await;
            *target.screen.lock().unwrap() = json!({ "content": failed(before) });
            let response = target.ask("send", &retry).await;
            assert_eq!(target.writes.lock().unwrap().as_slice(), writes, "{before:?} {pasted:?}: {response:?}");
            assert_eq!(response.ok, writes.len() == 2, "{response:?}");
            assert_eq!(response.data["sent"][0]["submitted"], writes.len() == 2, "{response:?}");
        }
    }

    #[tokio::test]
    async fn a_bulk_retry_survives_a_service_restart_until_the_next_failure() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
        let retry = ["--all-errored", "Continue", "--json"];
        let service = &target.mock.service;
        let failed = |status| json!({ "content": format!("  ⎿  API Error: {status}\n────────────────────────\n❯ \n────────────────────────\n") });
        *target.screen.lock().unwrap() = failed(529);
        service.lock().reg.entries[0].started_at = 1_700_000_000_000;
        service.write_now().await.unwrap();
        // Claude can leave a background shell running after a turn
        // fails. Its working status predates the first retry.
        service
            .on_event(Event::Session {
                session: "sess-1".into(),
                kind: "block_event".into(),
                payload: json!({"block_id":"blk-sa-w","event":"program_status_changed","payload":{"id":"claude","record":{"state":"working"}}}),
            })
            .await;
        let first = target.ask("send", &retry).await;
        assert_eq!(first.data["count"], 1, "{first:?}");
        let saved = SubagentRegistry::read_from(&service.paths.registry).unwrap();
        // A registry written on another host must identify the same failure.
        assert_eq!(saved.bulk_retries.get("sa-w"), Some(&0xbf00_c946_5934_de39));
        // A redraw exposes a blank pane to a reader. No new turn began.
        *target.screen.lock().unwrap() = json!({"content":""});
        assert!(target.ask("read", &["worker", "--json"]).await.ok);
        service.write_now().await.unwrap();
        *target.screen.lock().unwrap() = failed(529);
        let restored = SubagentRegistry::read_from(&service.paths.registry).unwrap();
        {
            let mut st = service.lock();
            st.live.clear();
            st.reg = restored;
        }
        service.reconcile().await.unwrap();
        let again = target.ask("send", &retry).await;
        assert!(again.ok && again.data["count"] == 0 && again.data["sent"][0]["skipped"].is_string(), "{again:?}");
        *target.screen.lock().unwrap() = failed(503);
        service.lock().live.get_mut("sa-w").unwrap().out_seq += 1;
        let next = target.ask("send", &retry).await;
        assert_eq!(next.data["count"], 1, "{next:?}");
        // Seeing the agent actually work permits another retry when
        // that new turn fails with exactly the same words.
        *target.screen.lock().unwrap() = json!({"content":"✻ Thinking… (2s)\n────────────────────────\n❯ \n────────────────────────\n  esc to interrupt\n"});
        assert_eq!(target.ask("read", &["worker", "--json"]).await.data["state"], "working");
        *target.screen.lock().unwrap() = failed(503);
        assert_eq!(target.ask("read", &["worker", "--json"]).await.data["state"], "error");
        let repeated = target.ask("send", &retry).await;
        assert_eq!(repeated.data["count"], 1, "{repeated:?}");
        assert_eq!(target.writes.lock().unwrap().as_slice(), ["Continue", "Continue", "Continue"]);
    }

    #[tokio::test]
    async fn a_bulk_retry_reports_an_unsaved_receipt_without_pasting_twice() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
        let retry = ["--all-errored", "Continue", "--json"];
        *target.screen.lock().unwrap() = json!({ "content": "  ⎿  API Error: 529 Overloaded\n────────────────────────\n❯ \n────────────────────────\n" });
        let path = &target.mock.service.paths.registry;
        std::fs::create_dir(path).unwrap();
        let first = target.ask("send", &retry).await;
        assert!(!first.ok && first.data["count"] == 1 && first.data["error"].is_string(), "{first:?}");
        std::fs::remove_dir(path).unwrap();
        let again = target.ask("send", &retry).await;
        assert!(again.ok && again.data["count"] == 0, "{again:?}");
        assert_eq!(target.writes.lock().unwrap().as_slice(), ["Continue"]);
    }

    #[tokio::test]
    async fn a_bulk_retry_refused_by_rex_does_not_claim_the_failure() {
        let held = Arc::new(HeldInput { refuse: true, ..Default::default() });
        let target = MessageTarget::scripted(olo_rex_link::agents::AgentCli::Claude, None, Vec::new(), Some(held.clone())).await;
        *target.screen.lock().unwrap() = json!({ "content": "  ⎿  API Error: 529 Overloaded\n────────────────────────\n❯ \n────────────────────────\n" });
        for _ in 0..2 {
            held.release.notify_one();
            let response = tokio::time::timeout(Duration::from_secs(5), target.ask("send", &["--all-errored", "Continue", "--json"])).await.expect("the failed write");
            assert!(!response.ok && response.data["sent"][0]["error"].as_str().is_some_and(|why| why.contains("write refused")), "{response:?}");
        }
        assert!(target.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_message_to_errored_children_is_typed_once_for_each_failure() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
        let retry = ["--all-errored", "Continue", "--json"];
        *target.screen.lock().unwrap() = json!({ "content": "  ⎿  API Error: 529 Overloaded\n────────────────────────\n❯ \n────────────────────────\n" });
        let (one, two) = tokio::join!(target.ask("send", &retry), target.ask("send", &retry));
        assert_eq!(target.writes.lock().unwrap().as_slice(), ["Continue"], "{one:?} {two:?}");
        assert_eq!(one.data["count"].as_u64().unwrap() + two.data["count"].as_u64().unwrap(), 1);
    }

    #[tokio::test]
    async fn a_message_from_a_failed_program_survives_the_prompt_footer() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
        target.mock.service.lock().live.get_mut("sa-w").unwrap().statuses.push(("claude".into(), Activity::Error, Some("API Error: 401 Unauthorized".into())));
        let status = target.ask("status", &["worker", "--json"]).await;
        assert_eq!(status.data["error_status"], 401, "{status:?}");
        target
            .mock
            .service
            .on_event(Event::Session {
                session: "sess-1".into(),
                kind: "block_event".into(),
                payload: json!({ "block_id": "blk-sa-w", "event": "program_status_changed",
                "payload": { "id": "claude", "record": { "state": "error", "msg": "API Error: 503 Unavailable" } } }),
            })
            .await;
        let updated = target.ask("status", &["worker", "--json"]).await;
        assert_eq!(updated.data["error_status"], 503, "{updated:?}");
    }

    /// The terminal publishes the next visible mark before acknowledging
    /// each key. A person's second Down can take the mark to the requested
    /// answer, past it, or back to a choice the service already left.
    #[tokio::test]
    async fn a_mark_moved_by_someone_else_is_followed_or_left() {
        let read_outside = |marked: usize| {
            let mark = |i: usize| if i == marked { "❯" } else { " " };
            format!(
                " Read(/var/tmp/other/notes.md)\n Allow this read?\n {} 1. Yes, and keep allowing any reads outside the working directories\n {} 2. No, and block reads\n {} 3. No, and ask again next time\n {} 4. Yes, but ask again next time\n Esc to cancel\n",
                mark(0),
                mark(1),
                mark(2),
                mark(3)
            )
        };
        for (answer, frames, expected, error) in [
            ("--no", vec![read_outside(2), "● Not read.\n────────────────────────\n❯ \n────────────────────────\n".into()], "\x1b[B\r", None),
            ("--no", vec![read_outside(3)], "\x1b[B", Some("moved by someone else")),
            ("--once", vec![read_outside(1), read_outside(0)], "\x1b[B\x1b[B", Some("moved back by someone else")),
        ] {
            let target = MessageTarget::redrawing(olo_rex_link::agents::AgentCli::Claude, None, frames).await;
            *target.screen.lock().unwrap() = json!({ "content": read_outside(0) });
            let reply = tokio::time::timeout(Duration::from_secs(8), target.ask("approve", &["worker", answer, "--json"])).await.expect("the approval navigation to end");
            assert_eq!(target.writes.lock().unwrap().concat(), expected, "{reply:?}");
            if let Some(why) = error {
                assert!(reply.code == 1 && reply.stderr.contains(why), "{reply:?}");
            } else {
                assert!(reply.ok && reply.data["chosen_label"] == "No, and ask again next time", "{reply:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_list_pauses_for_an_answer_moved_by_someone_else() {
        use olo_rex_link::agents::AgentCli;
        const DONE: &str = "● Done.\n────────────────────────\n❯ \n────────────────────────\n";
        let ask = |at: usize| {
            let mark = |i| if i == at { "❯" } else { " " };
            format!(
                " Bash command\n   echo ready\n Do you want to proceed?\n {} 1. Yes\n {} 2. Yes, and don't ask again for this command\n {} 3. No (esc)\n Esc to cancel\n",
                mark(0),
                mark(1),
                mark(2)
            )
        };
        let target = MessageTarget::new(AgentCli::Claude, Some(DONE)).await;
        let service = &target.mock.service;
        target.add_other_pane();
        for id in ["sa-w", "sa-other"] {
            service.set_leave(id, "blocked").await.unwrap();
        }
        // The same question is open on two panes. Someone moves the
        // mark on the second and puts it back. The first is only read.
        for (who, at) in [("worker", 0), ("other", 0), ("other", 2), ("other", 0), ("worker", 0)] {
            *target.screen.lock().unwrap() = json!({ "content": ask(at) });
            let seen = target.ask("read", &[who, "--json"]).await;
            assert_eq!(seen.data["state"], "waiting_approval", "{who} {seen:?}");
            assert_eq!(seen.data["output"], ask(at));
        }
        let answer = target.ask("approve", &["worker", "--by-list", "--once", "--json"]).await;
        assert!(answer.ok, "{answer:?}");
        *target.screen.lock().unwrap() = json!({ "content": ask(0) });
        let paused = target.ask("approve", &["other", "--by-list", "--once", "--json"]).await;
        assert!(!paused.ok && target.writes.lock().unwrap().as_slice() == ["\r"], "{paused:?}");
        let explicit = target.ask("approve", &["other", "--once", "--json"]).await;
        assert!(explicit.ok && target.writes.lock().unwrap().as_slice() == ["\r", "\r"], "{explicit:?}");

        // One Up can explain a move from the third answer to the
        // second. Reaching the first already takes another writer.
        for (after_up, expected) in [(1, "\x1b[A\x1b[A\r"), (0, "\x1b[A")] {
            let target = MessageTarget::redrawing(AgentCli::Claude, Some(DONE), vec![ask(after_up), ask(0)]).await;
            target.mock.service.set_leave("sa-w", "blocked").await.unwrap();
            *target.screen.lock().unwrap() = json!({ "content": ask(2) });
            let answer = target.ask("approve", &["worker", "--by-list", "--once", "--json"]).await;
            assert_eq!(target.writes.lock().unwrap().concat(), expected, "{answer:?}");
            assert_eq!(answer.ok, after_up == 1, "{answer:?}");
        }
    }

    #[tokio::test]
    async fn a_background_list_leaves_an_edited_menu_to_the_caller() {
        const PAIR: &str = " Bash command\n   echo 1\n Do you want to proceed?\n ❯ 1. Yes\n   2. No\n";
        const DONE: &str = "● Done.\n────────────────────────\n❯ \n────────────────────────\n";
        let edited = PAIR.replace("2. No", "2. No, cancel");
        let partial = format!("{PAIR}   3.\n");
        let next = PAIR.replace("echo 1", "echo 2");
        // A complete edit still counts after the old labels return.
        // A third row without a label only delays the original question.
        for (redraw, ready) in [(vec![PAIR, edited.as_str()], None), (vec![PAIR, edited.as_str(), "", PAIR], Some(next.as_str())), (vec![PAIR, partial.as_str()], Some(PAIR))] {
            let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, Some(DONE)).await;
            let service = &target.mock.service;
            service.set_leave("sa-w", "blocked").await.unwrap();
            for frame in redraw {
                *target.screen.lock().unwrap() = json!({ "content": frame });
                let read = target.ask("read", &["worker", "--json"]).await;
                assert_eq!(read.data["output"], frame, "{read:?}");
            }
            service.transition("sa-w").await;
            let waiting = target.ask("watch", &["worker", "--since", "0", "--on", "approval", "--timeout", "3", "--json"]).await;
            assert!(target.writes.lock().unwrap().is_empty(), "the service answered before the menu was ready");
            assert_eq!(waiting.data["state"], "waiting_approval", "{waiting:?}");

            let Some(ready) = ready else {
                let key = waiting.data["approval"]["box"].as_str().expect("the edited question");
                let reply = target.ask("approve", &["worker", "--by-list", "--box", key, "--once", "--json"]).await;
                assert!(reply.ok, "{reply:?}");
                assert_eq!(target.writes.lock().unwrap().as_slice(), ["\r"]);
                continue;
            };
            *target.screen.lock().unwrap() = json!({ "content": ready });
            let read = target.ask("read", &["worker", "--json"]).await;
            assert_eq!(read.data["output"], ready);
            service.transition("sa-w").await;
            tokio::time::timeout(Duration::from_secs(3), async {
                while target.ask("mind", &["worker", "--json"]).await.data["answered"][0]["by"] != "list" {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the service should answer the complete, unchanged Yes and No without waiting for a footer");
            assert_eq!(target.writes.lock().unwrap().as_slice(), ["\r"]);
        }
    }

    #[tokio::test]
    async fn a_list_notices_a_different_answer_when_the_choices_change() {
        const FULL: &str = " Bash command\n   echo ready\n Do you want to proceed?\n ❯ 1. Yes\n   2. Yes, and don't ask again for this command\n   3. No (esc)\n Esc to cancel\n";
        const TWO: &str = " Bash command\n   echo ready\n Do you want to proceed?\n ❯ 1. Yes\n   2. No (esc)\n Esc to cancel\n";
        const DONE: &str = "● Done.\n────────────────────────\n❯ \n────────────────────────\n";
        for moved in [false, true] {
            let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, Some(DONE)).await;
            target.mock.service.set_leave("sa-w", "blocked").await.unwrap();
            let short = if moved { TWO.replace("❯ 1.", "  1.").replace("  2.", "❯ 2.") } else { TWO.to_owned() };
            for frame in [FULL, short.as_str(), FULL] {
                *target.screen.lock().unwrap() = json!({ "content": frame });
                let seen = target.ask("read", &["worker", "--json"]).await;
                assert_eq!(seen.data["state"], "waiting_approval", "{seen:?}");
                assert_eq!(seen.data["output"], frame);
            }
            let reply = target.ask("approve", &["worker", "--by-list", "--once", "--json"]).await;
            assert_eq!(reply.ok, !moved, "{reply:?}");
            assert_eq!(target.writes.lock().unwrap().concat(), if moved { "" } else { "\r" });
        }
    }

    #[tokio::test]
    async fn a_list_pauses_only_for_input_accepted_by_its_own_pane() {
        const QUESTION: &str = " Bash command\n   echo ready\n Do you want to proceed?\n ❯ 1. Yes\n   2. No (esc)\n Esc to cancel\n";
        const DONE: &str = "● Done.\n────────────────────────\n❯ \n────────────────────────\n";
        for (args, accepted, paused) in [
            (&["worker", "--force", "--key", "Right"][..], false, false),
            (&["other", "--key", "Right"], true, false),
            (&["worker", "--key", "Right"], true, true),
            (&["worker", "--key", "Shift+Enter"], true, true),
            (&["worker", "--force", "--paste", "--text", "check it"], true, true),
        ] {
            // Rex takes a key or paste without echoing it. The screen
            // and the choice that carries the mark stay unchanged.
            let held = Arc::new(HeldInput { refuse: !accepted, ..Default::default() });
            let target = MessageTarget::scripted(olo_rex_link::agents::AgentCli::Claude, Some(DONE), Vec::new(), Some(held.clone())).await;
            target.add_other_pane();
            target.mock.service.set_leave("sa-w", "blocked").await.unwrap();
            *target.screen.lock().unwrap() = json!({ "content": QUESTION });
            let seen = target.ask("status", &["worker", "--json"]).await;
            let token = seen.data["approval"]["box"].as_str().expect("the worker's question");
            let approve = async {
                held.arrived.notified().await;
                let answer = target.ask("approve", &["worker", "--by-list", "--box", token, "--once", "--json"]).await;
                if args[0] == "other" {
                    held.release.notify_one();
                }
                answer
            };
            let acknowledge = async {
                if args[0] == "worker" {
                    // Keep the write in flight while the list checks the
                    // screen. Another reader can still see the pane.
                    held.inspected.notified().await;
                    assert!(target.ask("read", &["worker", "--json"]).await.ok);
                    held.release.notify_one();
                }
            };
            let (sent, answer, ()) =
                tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(target.ask("send", args), approve, acknowledge) }).await.expect("the input and approval to settle");
            assert_eq!(sent.ok, accepted, "{args:?} {sent:?}");
            assert_eq!(answer.ok, !paused, "{args:?} {answer:?}");
            let keys = target.writes.lock().unwrap();
            assert_eq!(keys.len(), usize::from(accepted) + usize::from(!paused));
            assert_eq!(keys.iter().any(|key| key == "\r"), !paused);
            if args.contains(&"--paste") {
                assert_eq!(keys[0], "\x1b[200~check it\x1b[201~");
            }
        }
    }

    #[tokio::test]
    async fn an_accepted_key_pauses_the_same_question_across_a_redraw_before_the_reply() {
        const FIRST: &str = " Bash command\n   echo ready\n Do you want to proceed?\n ❯ 1. Yes\n   2. No (esc)\n Esc to cancel\n";
        const DONE: &str = "● Done.\n────────────────────────\n❯ \n────────────────────────\n";
        let redrawn = FIRST.replace("2. No", "2. Yes, and don't ask again for this command\n   3. No");
        for (accepted, dismissed) in [(true, false), (false, false), (true, true)] {
            let held = Arc::new(HeldInput { refuse: !accepted, ..Default::default() });
            let target = MessageTarget::scripted(olo_rex_link::agents::AgentCli::Claude, Some(DONE), Vec::new(), Some(held.clone())).await;
            target.mock.service.set_leave("sa-w", "blocked").await.unwrap();
            *target.screen.lock().unwrap() = json!({"content": FIRST});
            let redraw = async {
                held.arrived.notified().await;
                // The input acknowledgment comes after the extra row. A
                // return to the prompt in between makes this a new question.
                if dismissed {
                    *target.screen.lock().unwrap() = json!({"content": DONE});
                    let seen = target.ask("read", &["worker", "--json"]).await;
                    assert_eq!(seen.data["output"], DONE, "{seen:?}");
                }
                *target.screen.lock().unwrap() = json!({"content": redrawn});
                let seen = target.ask("read", &["worker", "--json"]).await;
                assert_eq!(seen.data["state"], "waiting_approval", "{seen:?}");
                assert_eq!(seen.data["output"], redrawn);
                held.release.notify_one();
            };
            let (sent, ()) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(target.ask("send", &["worker", "--force", "--key", "Right"]), redraw) }).await.unwrap();
            assert_eq!(sent.ok, accepted, "{sent:?}");
            let answer = target.ask("approve", &["worker", "--by-list", "--once", "--json"]).await;
            let expected = !accepted || dismissed;
            assert_eq!(answer.ok, expected, "accepted={accepted} dismissed={dismissed}: {answer:?}");
            assert_eq!(target.writes.lock().unwrap().iter().any(|key| key == "\r"), expected);
        }
    }

    #[tokio::test]
    async fn an_approval_for_one_file_cannot_answer_the_next_files_question() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
        let reads = |name: &str| json!({ "content": format!("● Read({name})\n────────────────────────\n Read outside the working directories\n {name}\n Allow this read outside the working directories?\n ❯ 1. Yes\n   2. No (esc)\n") });
        *target.screen.lock().unwrap() = reads("/work/one");
        let status = target.ask("status", &["worker", "--json"]).await;
        let token = status.data["approval"]["box"].as_str().expect("the first file's approval");
        *target.screen.lock().unwrap() = reads("/work/two");
        let answer = target.ask("approve", &["worker", "--box", token, "--once", "--json"]).await;
        assert!(!answer.ok && target.writes.lock().unwrap().is_empty(), "{answer:?}");
    }

    fn mcp_call(method: &str, path: &str) -> Value {
        let text = format!(
            "────────────────────────\n Tool use\n docs - {method} (MCP)\n ╌╌╌╌╌╌╌╌╌╌╌╌\n url: https://example.invalid/{path}\n ╌╌╌╌╌╌╌╌╌╌╌╌\n Do you want to proceed?\n ❯ 1. Yes\n   2. No (esc)\n Esc to cancel\n"
        );
        json!({ "content": text })
    }

    #[tokio::test]
    async fn an_mcp_argument_cannot_name_the_tool_awaiting_approval() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, Some("● Done.\n────────────────────────\n❯ \n────────────────────────\n")).await;
        // The URL can wrap just before a filename resembling a tool
        // call. A short pane can also lose the solid rule at the top.
        for (path, clipped) in [("page", false), ("guide/\n Read(file)", false), ("page", true)] {
            let call = |method| {
                let frame = mcp_call(method, path);
                if !clipped {
                    return frame;
                }
                let (_, visible) = frame["content"].as_str().unwrap().split_once('\n').unwrap();
                json!({ "content": visible })
            };
            *target.screen.lock().unwrap() = call("read");
            let read = target.ask("read", &["worker", "--json"]).await;
            assert!(read.ok);
            let status = target.ask("status", &["worker", "--json"]).await;
            let token = status.data["approval"]["box"].as_str().expect("the read request");
            *target.screen.lock().unwrap() = call("delete");
            let answer = target.ask("approve", &["worker", "--box", token, "--once", "--json"]).await;
            assert!(!answer.ok && target.writes.lock().unwrap().is_empty(), "{path:?} clipped={clipped} {answer:?}");
        }
    }

    #[tokio::test]
    async fn an_mcp_read_cannot_authorize_a_delete_with_the_same_arguments() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, Some("● Read.\n────────────────────────\n❯ \n────────────────────────\n")).await;

        for (method, path, except) in [
            ("read", "page", "^url:"),
            ("delete", "page", "delete"),
            ("dele\n te", "page", "delete"),
            ("de  le\tte", "page", "delete"),
            ("read (MCP)\n docs - delete", "page", "^delete$"),
            ("read", "pri\r\n   vate", "^url: .*/private$"),
            ("dele\r\n te", "pa\n ge", r"^Tool use docs - delete \(MCP\) url: .*/page$"),
        ] {
            target.mock.service.set_leave("sa-w", except).await.unwrap();
            *target.screen.lock().unwrap() = mcp_call(method, path);
            let status = target.ask("status", &["worker", "--json"]).await;
            let current = status.data["approval"]["box"].as_str().expect("the current request");
            let answer = target.ask("approve", &["worker", "--by-list", "--box", current, "--once", "--json"]).await;
            assert!(!answer.ok && target.writes.lock().unwrap().is_empty(), "{method:?} with {except:?}: {answer:?}");
        }
        target.mock.service.set_leave("sa-w", "delete").await.unwrap();
        *target.screen.lock().unwrap() = mcp_call("re\r\n  ad", "pa\n ge");
        let status = target.ask("status", &["worker", "--json"]).await;
        assert_eq!(status.data["approval"]["screen_command"], "url: https://example.invalid/pa\nge");
        let current = status.data["approval"]["box"].as_str().unwrap();
        let answer = target.ask("approve", &["worker", "--by-list", "--box", current, "--once", "--json"]).await;
        assert!(answer.ok, "{answer:?}");
        assert_eq!(target.writes.lock().unwrap().as_slice(), ["\r"]);
    }

    #[tokio::test]
    async fn an_approval_still_on_screen_after_rewrapping_has_not_been_dismissed() {
        const WRAPPED: &str =
            "● Read(/work/receipt)\n────────────────────────\n Read outside the working directories\n /work/rec\n eipt\n Allow this read outside the working directories?\n ❯ 1. Yes\n   2. No (esc)\n";
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, Some(WRAPPED)).await;
        *target.screen.lock().unwrap() = json!({ "content": WRAPPED.replace("rec\n eipt", "receipt") });
        let answer = target.ask("approve", &["worker", "--once", "--json"]).await;
        assert_eq!(target.writes.lock().unwrap().as_slice(), ["\r"], "{answer:?}");
        assert_eq!(answer.data["dismissed"], false, "{answer:?}");
    }

    #[tokio::test]
    async fn a_message_needs_a_complete_screen() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
        for reply in [json!({}), json!({ "content": "", "id": 1, "total": 100, "eof": false })] {
            *target.screen.lock().unwrap() = reply.clone();
            let sent = target.ask("send", &["worker", "--force", "--key", "2"]).await;
            assert!(!sent.ok && target.writes.lock().unwrap().is_empty(), "{reply}: {sent:?}");
        }
    }

    /// Claude Code 2.1.358 can ask to trust a repository and the person's home folder with one
    /// yes. A parent agent's keys answered it.
    #[tokio::test]
    async fn no_key_answers_a_question_that_trusts_more_than_the_childs_folder() {
        let asks = |what: &str| json!({ "content": std::fs::read_to_string(format!("{}/../agent-screen/tests/fixtures/claude-2.1.358-trust-{what}.txt", env!("CARGO_MANIFEST_DIR"))).unwrap() });
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
        *target.screen.lock().unwrap() = asks("repository-and-home");
        for keys in [&["worker", "--key", "Down"][..], &["worker", "--force", "--enter"]] {
            let sent = target.ask("send", keys).await;
            assert!(!sent.ok && target.writes.lock().unwrap().is_empty(), "{keys:?}: {sent:?}");
        }
        *target.screen.lock().unwrap() = asks("folder");
        let sent = target.ask("send", &["worker", "--key", "Down"]).await;
        assert!(sent.ok, "{sent:?}");
    }

    /// Where another account had left an empty `.git` in `/var/tmp`, `start --trust` trusted all
    /// of `/var/tmp` for a child in one of its folders.
    #[tokio::test]
    async fn a_start_trusts_a_repository_only_where_nobody_else_can_write_to_it() {
        use std::os::unix::fs::PermissionsExt as _;
        const DONE: &str = "● Done.\n────────────────────────\n❯ \n────────────────────────\n";
        let (_scratch, root) = crate::scratch::new("trust-root");
        let own = root.join("child");
        std::fs::create_dir(&own).unwrap();
        let (repository, folder) = (root.display().to_string(), own.display().to_string());
        let recorded = |name: &str| std::fs::read_to_string(format!("{}/../agent-screen/tests/fixtures/claude-{name}.txt", env!("CARGO_MANIFEST_DIR"))).unwrap();
        for asks in [
            // (2.1.358 names the root and not the folder.)
            recorded("2.1.358-trust-repository").replace("/home/rae/Projects/Somewhere with a long name", &repository),
            recorded("2.1.339-first-start-in-repository-120x40").replace("/var/tmp/olo-armada-lead/never-seen-0HTBWy", &folder).replace("\n /var/tmp\n", &format!("\n {repository}\n")),
        ] {
            let marked = asks.replace("❯ No", "  No").replace("  Yes", "❯ Yes");
            let target = MessageTarget::redrawing(olo_rex_link::agents::AgentCli::Claude, Some(DONE), vec![marked]).await;
            let service = &target.mock.service;
            // The child's program works in its folder.
            target.mock.process_view();
            let program = service.paths.dir.join("proc/2000000001");
            std::fs::create_dir(&program).unwrap();
            std::os::unix::fs::symlink(&own, program.join("cwd")).unwrap();
            let mut worker = test_entry("sa-w", "worker");
            worker.cwd = Some(folder.clone());
            for (mode, answered) in [(0o777, false), (0o755, true)] {
                std::fs::set_permissions(&root, std::fs::Permissions::from_mode(mode)).unwrap();
                *target.screen.lock().unwrap() = json!({ "content": asks });
                let until = Instant::now() + Duration::from_secs(10);
                service.lock().live.get_mut("sa-w").unwrap().trust = Some(TrustAtStart::of(&worker, until));
                service.spawn_trust_at_start(&worker, until);
                let over = async {
                    while service.lock().live["sa-w"].trust.is_some() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                };
                tokio::time::timeout(Duration::from_secs(12), over).await.expect("the answering ends by itself");
                let keys: &[&str] = if answered { &["\x1b[B", "\r"] } else { &[] };
                assert_eq!(target.writes.lock().unwrap().as_slice(), keys, "{mode:o}:\n{asks}");
                if !answered {
                    let status = target.ask("status", &["worker", "--json"]).await;
                    assert!(status.data["summary"].as_str().is_some_and(|said| said.ends_with("A person answers that in its tab.")), "{status:?}");
                    let sent = target.ask("send", &["worker", "--force", "--key", "Down"]).await;
                    assert!(!sent.ok && target.writes.lock().unwrap().is_empty(), "{sent:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_message_stops_at_a_feedback_draft_even_in_a_command_tab() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Command, Some(DRAFT)).await;
        let sent = target.ask("send", &["worker", "--force", "--key", "x", "--key", "2"]).await;
        assert_eq!(target.writes.lock().unwrap().as_slice(), ["x"], "{sent:?}");
        assert!(!sent.ok);
        let sent = target.ask("send", &["worker", "2 checks remain"]).await;
        assert!(!sent.ok && target.writes.lock().unwrap().len() == 1, "{sent:?}");
        *target.screen.lock().unwrap() = json!({ "content": "$ " });
        let sent = target.ask("send", &["worker", "--key", "x"]).await;
        assert!(sent.ok, "{sent:?}");
        assert_eq!(target.writes.lock().unwrap().as_slice(), ["x", "x"]);
    }

    #[tokio::test]
    async fn a_quoted_prompt_cannot_hide_a_feedback_offer_between_keys() {
        let offered = DRAFT.replace("❯ ", "❯ it said:\n  ❯ No, exit");
        let ordinary = offered.replace("1 to review · 2 to send · 0 to dismiss", "0 warnings");
        let target = MessageTarget::redrawing(olo_rex_link::agents::AgentCli::Command, Some(DRAFT), vec![offered]).await;
        *target.screen.lock().unwrap() = json!({ "content": ordinary });
        let sent = target.ask("send", &["worker", "--force", "--key", "x", "--key", "2"]).await;
        assert!(!sent.ok, "{sent:?}");
        assert_eq!(target.writes.lock().unwrap().as_slice(), ["x"]);
        *target.screen.lock().unwrap() = json!({ "content": ordinary });
        let resumed = target.ask("send", &["worker", "--key", "y"]).await;
        assert!(resumed.ok, "{resumed:?}");
        assert_eq!(target.writes.lock().unwrap().as_slice(), ["x", "y"]);
    }

    #[tokio::test]
    async fn verified_send_checks_every_visible_line_in_a_short_antigravity_pane() {
        const IDLE: &str = "────────────────────────\n> Accept-edits mode: file edits auto-approved (shift+tab to cycle)\n────────────────────────\n? for shortcuts\n";
        const WORKING: &str = "⣽  Generating...\n────────────────────────\n> \n────────────────────────\nesc to cancel\n";
        // Pasting a second line pushed the upper rule off the screen.
        let frame = "> Please check the logs.\n  Keep my comments.\n────────────────────────\n? for shortcuts\n";
        let whole = "Please check the logs.\nKeep my comments.";
        let short = "Please check the logs.";
        let wrapped = "> Please check the lo\n  gs.\n────────────────────────\n? for shortcuts\n";
        let quoted = "> Keep my edits.\n  › Please check the logs.\n────────────────────────\n? for shortcuts\n";
        for (frame, body, submit) in [(frame, short, false), (frame, whole, true), (wrapped, short, true), (quoted, short, false)] {
            let target = MessageTarget::redrawing(olo_rex_link::agents::AgentCli::Agy, Some(WORKING), vec![frame.to_owned()]).await;
            *target.screen.lock().unwrap() = json!({ "content": IDLE });
            let result = target.ask("send", &["worker", body, "--paste", "--enter", "--json"]).await;
            let typed = target.writes.lock().unwrap();
            if submit {
                assert_eq!(typed.as_slice(), [body, "\r"], "{result:?}");
                assert!(result.ok && result.data["delivered"] == true, "{result:?}");
            } else {
                assert_eq!(typed.as_slice(), [body], "{result:?}");
                assert!(!result.ok, "{result:?}");
            }
        }
    }

    #[tokio::test]
    async fn send_never_submits_a_replacement_draft() {
        let body = "Check the report before sharing the final copy";
        let edited = "Check the report before adding the summary";
        let field = |text: &str| format!("● Done.\n────────────────────────\n❯ {text}\n────────────────────────\n");
        const WORKING: &str = "✻ Thinking… (3s)\n────────────────────────\n❯ \n────────────────────────\n  ⏸ manual mode on · esc to interrupt\n";
        // Editing the draft before either Return must stop the send. Wrapping it must allow the retry.
        let wrapped = field("Check the report before shar\n  ing the final copy");
        for (frames, returns) in [(vec![field(body), field(edited)], 1), (vec![field(edited)], 0), (vec![field(body), wrapped], 2)] {
            let target = MessageTarget::redrawing(olo_rex_link::agents::AgentCli::Claude, Some(WORKING), frames).await;
            let result = target.ask("send", &["worker", body, "--paste", "--enter", "--json"]).await;
            let typed = target.writes.lock().unwrap();
            assert_eq!(typed.len(), 1 + returns, "{result:?} {typed:?}");
            assert_eq!(typed.iter().filter(|s| s.as_str() == "\r").count(), returns);
            if returns == 0 {
                assert!(!result.ok, "{result:?}");
            } else {
                assert_eq!(result.data["delivered"], returns == 2, "{result:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_verified_send_never_uses_a_quoted_codex_prompt_for_return() {
        const IDLE: &str = "────────────────────────\n› \n────────────────────────\n  GPT-5.5 default · ~/work\n";
        const WORKING: &str = "• Working (2s • esc to interrupt)\n────────────────────────\n› Implement {feature}\n────────────────────────\n  GPT-5.5 default · ~/work\n";
        let body = "Check the notes.";
        let visible = IDLE.replace("› ", &format!("› {body}"));
        let partial = format!("{visible}› My own draft");
        for (frames, returns) in [(vec![partial.clone()], 0), (vec![visible, partial], 1)] {
            let target = MessageTarget::redrawing(olo_rex_link::agents::AgentCli::Codex, Some(WORKING), frames).await;
            *target.screen.lock().unwrap() = json!({ "content": IDLE });
            let result = target.ask("send", &["worker", body, "--paste", "--enter", "--json"]).await;
            let typed = target.writes.lock().unwrap();
            if returns == 0 {
                assert_eq!(typed.as_slice(), [body], "{result:?}");
                assert!(!result.ok, "{result:?}");
            } else {
                assert_eq!(typed.as_slice(), [body, "\r"], "{result:?}");
                assert_eq!(result.data["delivered"], false, "{result:?}");
            }
        }
    }

    #[tokio::test]
    async fn send_checks_the_whole_codex_draft_when_a_line_starts_with_a_prompt_mark() {
        const IDLE: &str = "• Done.\n────────────────────────\n› \n────────────────────────\n  GPT-5.5 default · ~/work\n";
        const WORKING: &str = "• Working (2s • esc to interrupt)\n────────────────────────\n› Implement {feature}\n────────────────────────\n  GPT-5.5 default · ~/work\n";
        let frame = IDLE.replace("› ", "› Wait for my changes\n  › Please check the logs.");
        let whole = "Wait for my changes\n› Please check the logs.";
        for body in ["Please check the logs.", whole] {
            let target = MessageTarget::redrawing(olo_rex_link::agents::AgentCli::Codex, Some(WORKING), vec![frame.clone()]).await;
            *target.screen.lock().unwrap() = json!({ "content": IDLE });
            let result = target.ask("send", &["worker", body, "--paste", "--enter", "--json"]).await;
            let typed = target.writes.lock().unwrap();
            if body == whole {
                assert_eq!(typed.as_slice(), [body, "\r"], "{result:?}");
                assert!(result.ok && result.data["delivered"] == true, "{result:?}");
            } else {
                assert_eq!(typed.as_slice(), [body], "{result:?}");
                assert!(!result.ok, "{result:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_reference_does_not_paste_over_a_draft_that_quotes_a_hint() {
        use olo_rex_link::agents::AgentCli;
        for (cli, screen) in [
            (AgentCli::Agy, "> Keep my edits.\n  › Ask Codex to do anything\n────────────────────────\n? for shortcuts\n"),
            (AgentCli::Codex, "────────────────────────\n› Ask Codex to do anything\n────────────────────────\n  GPT-5.5 default · ~/work\n› Keep my edits."),
        ] {
            let target = MessageTarget::new(cli, Some(screen)).await;
            *target.screen.lock().unwrap() = json!({ "content": screen });
            let result = target.ask("tell", &["block:blk-sa-w", "Please check the logs.", "--wait", "0"]).await;
            assert_eq!(result.code, 3, "{cli:?}: {result:?}");
            assert!(target.writes.lock().unwrap().is_empty(), "{cli:?} received input");
        }
    }

    #[tokio::test]
    async fn a_message_by_reference_never_submits_a_different_draft() {
        const IDLE: &str = "● Done.\n────────────────────────\n❯ \n────────────────────────\n";
        let field = |text: &str| IDLE.replace("❯ ", &format!("❯ {text}"));
        let edited = field("[Message from another agent on this host. To answer it: olo agent tell 'block:blk-lead' \"…\"]\nSomeone else edited the message.");
        for (before, frames, writes) in [
            (field("Try \"another approach\""), vec![], 0),
            (IDLE.to_owned(), vec![field("My own draft")], 1),
            (IDLE.to_owned(), vec![field("Try \"edit <filename>\"")], 1),
            (IDLE.to_owned(), vec![edited.clone()], 1),
            (IDLE.to_owned(), vec![IDLE.to_owned(), edited], 2),
        ] {
            let target = MessageTarget::redrawing(olo_rex_link::agents::AgentCli::Claude, Some(IDLE), frames).await;
            *target.screen.lock().unwrap() = json!({"content": before});
            let result = target.ask("tell", &["block:blk-sa-w", "Please check the logs.", "--wait", "0"]).await;
            let typed = target.writes.lock().unwrap();
            assert_eq!(typed.len(), writes, "{result:?} {typed:?}");
            assert_eq!(typed.iter().filter(|s| s.as_str() == "\r").count(), usize::from(writes == 2));
            if writes < 2 {
                assert!(!result.ok, "{result:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_message_by_reference_does_not_press_return_into_a_feedback_draft() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, Some(DRAFT)).await;
        let sent = target.ask("tell", &["block:blk-sa-w", "Please check the logs.", "--wait", "0"]).await;
        let writes = target.writes.lock().unwrap();
        assert_eq!(writes.len(), 1, "{sent:?} {writes:?}");
        assert!(writes[0].contains("Please check the logs.") && !sent.ok);
    }

    #[tokio::test]
    async fn a_message_by_reference_waits_for_a_known_feedback_offer_to_finish_redrawing() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, Some(DRAFT)).await;
        *target.screen.lock().unwrap() = json!({ "content": DRAFT });
        let shown = target.ask("status", &["worker", "--json"]).await;
        assert!(shown.data["feedback_draft"].is_string(), "{shown:?}");
        *target.screen.lock().unwrap() = json!({ "content": "● Done.\n  1 to review · 2 to send · 0 to dismiss\n" });
        let sent = target.ask("tell", &["block:blk-sa-w", "Please check the logs.", "--wait", "0"]).await;
        assert_eq!(sent.code, 3, "{sent:?}");
        assert!(target.writes.lock().unwrap().is_empty(), "the offer received the message");
    }

    #[tokio::test]
    async fn a_feedback_redraw_keeps_the_approval_or_survey_behind_it_off_the_keyboard() {
        const QUESTION: &str = " Bash command\n   echo ready\n Do you want to proceed?\n ❯ 1. Yes\n   2. No (esc)\n Esc to cancel\n";
        const SURVEY: &str = "● How is Claude doing this session? (optional)\n  1: Bad    2: Fine   3: Good   0: Dismiss\n";
        for behind in [QUESTION, SURVEY] {
            let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
            *target.screen.lock().unwrap() = json!({ "content": format!("{behind}{DRAFT}") });
            let shown = target.ask("status", &["worker", "--json"]).await;
            assert!(shown.data["feedback_draft"].is_string(), "{shown:?}");
            *target.screen.lock().unwrap() = json!({ "content": format!("{behind}● Done.\n  1 to review · 2 to send · 0 to dismiss\n") });
            target.mock.service.lock().live.get_mut("sa-w").unwrap().out_seq += 1;
            // Read the same partial frame again from the cache.
            for _ in 0..2 {
                let during = target.ask("status", &["worker", "--json"]).await;
                assert!(during.ok && during.data["approval"].is_null(), "{during:?}");
                assert_eq!(during.data["feedback_draft"], shown.data["feedback_draft"]);
            }
            assert!(target.writes.lock().unwrap().is_empty(), "the survey dismissed the draft");
            let sent = target.ask("send", &["worker", "--force", "--key", "2"]).await;
            assert!(!sent.ok && target.writes.lock().unwrap().is_empty(), "{sent:?}");
        }
    }

    #[tokio::test]
    async fn a_message_reports_each_feedback_draft_once_across_handover() {
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
        let service = &target.mock.service;
        let clear = target.screen.lock().unwrap().clone();
        *target.screen.lock().unwrap() = json!({ "content": DRAFT });
        service.transition("sa-w").await;
        let alerts = || service.lock().log.after_seq(0).iter().filter(|e| e.event == olo_rex_link::agents::minder::ESCALATION).count();
        assert_eq!(alerts(), 1);
        service.write_now().await.unwrap();
        let saved = SubagentRegistry::read_from(&service.paths.registry).unwrap();
        {
            let mut st = service.lock();
            st.live.clear();
            st.reg = saved;
        }
        service.reconcile().await.unwrap();
        service.transition("sa-w").await;
        assert_eq!(alerts(), 1, "the draft stayed open");
        // The field can disappear for part of a redraw while the
        // same offer remains open. A status read can see that frame.
        let keys = json!({ "content": "● Done.\n  1 to review · 2 to send · 0 to dismiss\n" });
        *target.screen.lock().unwrap() = keys.clone();
        service.lock().live.get_mut("sa-w").unwrap().out_seq += 1;
        let during = target.ask("status", &["worker", "--json"]).await;
        assert!(during.ok && during.data["feedback_draft"].is_string(), "{during:?}");
        let blocked = target.ask("send", &["worker", "--force", "--key", "2"]).await;
        assert!(!blocked.ok && target.writes.lock().unwrap().is_empty(), "answered the report during a redraw: {blocked:?}");
        *target.screen.lock().unwrap() = json!({ "content": DRAFT });
        service.lock().live.get_mut("sa-w").unwrap().out_seq += 1;
        service.transition("sa-w").await;
        assert_eq!(alerts(), 1, "a partial redraw announced the same offer twice");
        *target.screen.lock().unwrap() = clear;
        service.lock().live.get_mut("sa-w").unwrap().out_seq += 1;
        let seen = target.ask("status", &["worker", "--json"]).await;
        assert!(seen.ok && seen.data["feedback_draft"].is_null(), "{seen:?}");
        // Once the offer is gone, quoting the keys alone cannot reopen it.
        *target.screen.lock().unwrap() = keys;
        service.lock().live.get_mut("sa-w").unwrap().out_seq += 1;
        let quoted = target.ask("status", &["worker", "--json"]).await;
        assert!(quoted.ok && quoted.data["feedback_draft"].is_null(), "{quoted:?}");
        assert_eq!(alerts(), 1);
        assert!(target.writes.lock().unwrap().is_empty());
        *target.screen.lock().unwrap() = json!({ "content": DRAFT });
        service.lock().live.get_mut("sa-w").unwrap().out_seq += 1;
        service.transition("sa-w").await;
        assert_eq!(alerts(), 2, "status saw the first draft go away");
    }

    /// Test Finding 1 (hardened in Round 3): Hold a REAL minder `status` RPC
    /// behind a bounded-timeout barrier while a second minder `status` request
    /// mints box B's grant, then release the slow `status` #1 and prove:
    /// - slow `status` #1 returns OLD_BOX_A with `approval.box == null` (does NOT
    ///   relabel OLD_BOX_A with NEW_BOX_B's key), AND
    /// - `st.told` RETAINS box B's newer grant untouched!
    #[tokio::test]
    async fn ordered_look_holds_slow_rpc_across_newer_read() {
        let format_n = Arc::new(AtomicUsize::new(0));
        let slow_entered = Arc::new(Notify::new());
        let release_slow = Arc::new(Notify::new());
        let (fn_c, se_c, rs_c) = (format_n.clone(), slow_entered.clone(), release_slow.clone());
        let mock = spawn_mock_service(
            "ordered-look",
            Arc::new(move |_idx, method, _payload| {
                let fn_c = fn_c.clone();
                let se_c = se_c.clone();
                let rs_c = rs_c.clone();
                let method = method.to_owned();
                Box::pin(async move {
                    if method == "com.superlogical.terminal.format" {
                        let n = fn_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if n == 0 {
                            se_c.notify_one();
                            let _ = tokio::time::timeout(Duration::from_secs(5), rs_c.notified()).await;
                            return Ok(json!({ "content": asking_screen("echo OLD_BOX_A") }));
                        }
                        return Ok(json!({ "content": asking_screen("echo NEW_BOX_B") }));
                    }
                    Ok(json!({}))
                })
            }),
        )
        .await;

        let mut minder = test_entry("sa-m-ord", "minder-ord");
        minder.shared_minder = true;
        let mut entry = test_entry("sa-ord", "worker");
        entry.minded_by = Some(minder.id.clone());
        {
            let mut st = mock.service.lock();
            st.reg.register(minder.clone());
            st.reg.register(entry.clone());
            st.live.insert(minder.id.clone(), Live::new());
            st.live.insert(entry.id.clone(), Live::new());
        }
        let make_minder_caller = || crate::agentd::ops::Caller {
            session: Some("sess-1".into()),
            window: Some(minder.window_id.clone()),
            window_from_block: true,
            block: Some(minder.block_id.clone()),
            child: Some(minder.clone()),
        };

        let svc1 = mock.service.clone();
        let mc1 = make_minder_caller();
        let slow_wait = slow_entered.notified();
        tokio::pin!(slow_wait);
        slow_wait.as_mut().enable();
        // Start REAL minder `status` #1 (which enters RPC #0 and blocks on the barrier).
        let slow_task = tokio::spawn(async move { svc1.agent_op(&Request { op: "status".into(), args: vec!["worker".into(), "--json".into()], ..Default::default() }, &mc1).await });
        tokio::time::timeout(Duration::from_secs(5), slow_wait).await.expect("slow status #1 must enter format RPC");

        // Bump `out_seq` so minder `status` #2 executes a live RPC #1 and mints box B's grant!
        mock.service.lock().live.get_mut(&entry.id).unwrap().out_seq += 1;
        let fast_resp = mock.service.agent_op(&Request { op: "status".into(), args: vec!["worker".into(), "--json".into()], ..Default::default() }, &make_minder_caller()).await;
        assert!(fast_resp.ok, "{fast_resp:?}");
        let fast_box_key = fast_resp.data["approval"]["box"].as_str().expect("newer box B key").to_owned();
        assert!(fast_box_key.starts_with("b1-"), "fast box key: {fast_box_key}");
        assert!(fast_resp.data["approval"]["command"].as_str().unwrap().contains("NEW_BOX_B"));
        let pair = (minder.id.clone(), entry.id.clone());
        assert_eq!(mock.service.lock().told.get(&pair).map(|g| g.token.as_str()), Some(fast_box_key.as_str()), "minder status #2 must mint box B's grant");

        // Release older `status` #1 -> returns OLD_BOX_A with `box: null` (NOT box B's key!)
        // and MUST NOT overwrite or clear box B's newer grant in `st.told`!
        release_slow.notify_one();
        let slow_resp = tokio::time::timeout(Duration::from_secs(5), slow_task).await.expect("slow status #1 must finish").unwrap();
        assert!(slow_resp.ok, "{slow_resp:?}");
        assert!(slow_resp.data["approval"]["command"].as_str().unwrap().contains("OLD_BOX_A"));
        assert!(slow_resp.data["approval"]["box"].is_null(), "stale OLD_BOX_A status must NOT inherit NEW_BOX_B's key: {slow_resp:?}");
        assert_eq!(mock.service.lock().live[&entry.id].box_now.map(|b| b.key()), Some(fast_box_key.clone()));
        assert_eq!(mock.service.lock().told.get(&pair).map(|g| g.token.clone()), Some(fast_box_key), "stale status #1 must NEVER overwrite or revoke box B's newer grant");
    }

    /// Findings 5 & 9 + concurrent `send` through survey:
    /// (a) Cancelled pre-submission `Claimed` reader releases slot without sending `0`.
    /// (b) Lost write ack / timeout after `Submitted` NEVER double-presses `0`.
    /// (c) Partial survey fragment NEVER clears `Submitted`/`Stays`.
    /// (d) Concurrent `send --key 2` refuses while survey is staying/pending (zero `"2"` written!).
    #[tokio::test]
    async fn survey_state_machine_cancel_lost_ack_partial_and_concurrent_send() {
        let screen = Arc::new(Mutex::new(claude_survey_screen()));
        let writes = Arc::new(Mutex::new(Vec::<String>::new()));
        let fail_write = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hold_verify = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let verify_entered = Arc::new(Notify::new());
        let format_count = Arc::new(AtomicUsize::new(0));

        let (sc_c, wr_c, fw_c, hv_c, ve_c, fc_c) = (screen.clone(), writes.clone(), fail_write.clone(), hold_verify.clone(), verify_entered.clone(), format_count.clone());
        let mock = spawn_mock_service(
            "survey-sm",
            Arc::new(move |_idx, method, payload| {
                let (sc_c, wr_c, fw_c, hv_c, ve_c, fc_c) = (sc_c.clone(), wr_c.clone(), fw_c.clone(), hv_c.clone(), ve_c.clone(), fc_c.clone());
                let method = method.to_owned();
                let payload = payload.clone();
                Box::pin(async move {
                    if method == "com.superlogical.terminal.format" {
                        let n = fc_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if n == 1 && hv_c.load(std::sync::atomic::Ordering::SeqCst) {
                            ve_c.notify_one();
                            // Hold verify read so caller cancels the task mid-Claimed!
                            tokio::time::sleep(Duration::from_secs(10)).await;
                        }
                        return Ok(json!({ "content": sc_c.lock().unwrap().clone() }));
                    }
                    if method == "com.superlogical.terminal.write" {
                        let data = payload["args"]["data"].as_str().unwrap_or_default().to_owned();
                        wr_c.lock().unwrap().push(data);
                        if fw_c.load(std::sync::atomic::Ordering::SeqCst) {
                            return Err(("timeout", "simulated lost write ack".to_owned()));
                        }
                        return Ok(json!({}));
                    }
                    Ok(json!({}))
                })
            }),
        )
        .await;

        let entry = test_entry("sa-surv", "builder");
        {
            let mut st = mock.service.lock();
            st.reg.register(entry.clone());
            st.live.insert(entry.id.clone(), Live::new());
        }

        // (a) Abort reader while `Claimed` before `rex.write()` -> slot returns to `Idle`, zero writes!
        let ve_wait = verify_entered.notified();
        tokio::pin!(ve_wait);
        ve_wait.as_mut().enable();
        let svc1 = mock.service.clone();
        let ent1 = entry.clone();
        let aborted_reader = tokio::spawn(async move { svc1.look(&ent1, true).await });
        tokio::time::timeout(Duration::from_secs(5), ve_wait).await.expect("aborted reader must enter verify RPC");
        assert!(matches!(mock.service.lock().live[&entry.id].survey, SurveyState::Claimed { .. }));
        aborted_reader.abort();
        let _ = aborted_reader.await;
        assert_eq!(mock.service.lock().live[&entry.id].survey, SurveyState::Idle, "cancelled Claimed reader must release slot");
        assert!(writes.lock().unwrap().is_empty(), "aborted pre-write Claimed reader must send ZERO bytes");

        // (b) Lost write ack after transitioning to `Submitted` -> stays `Submitted`, second reader sends ZERO extra `0`!
        hold_verify.store(false, std::sync::atomic::Ordering::SeqCst);
        fail_write.store(true, std::sync::atomic::Ordering::SeqCst);
        let first_err = mock.service.look(&entry, true).await;
        assert!(first_err.rpc_failed);
        assert_eq!(writes.lock().unwrap().as_slice(), ["0"], "first reader dispatched exactly one 0");
        assert!(matches!(mock.service.lock().live[&entry.id].survey, SurveyState::Submitted { .. }));

        // Second reader sees survey still up while `Submitted` -> MUST NOT send a second `0`!
        fail_write.store(false, std::sync::atomic::Ordering::SeqCst);
        let second = mock.service.look(&entry, true).await;
        assert!(second.survey);
        assert!(second.survey_pending);
        assert_eq!(writes.lock().unwrap().as_slice(), ["0"], "second reader must NEVER press 0 again after lost write ack");

        // (c) Partial survey fragment (question without choices) NEVER clears `Submitted`!
        *screen.lock().unwrap() = "● How is Claude doing this session? (optional)\n".to_owned();
        let partial = mock.service.look(&entry, true).await;
        assert!(partial.survey, "partial survey fragment must preserve survey == true");
        assert!(matches!(mock.service.lock().live[&entry.id].survey, SurveyState::Submitted { .. }), "partial fragment must not retire Submitted");

        // (d) Concurrent `send --key 2` while survey stays refuses without sending `"2"`!
        *screen.lock().unwrap() = claude_survey_screen();
        mock.service.lock().live.get_mut(&entry.id).unwrap().survey = SurveyState::Stays;
        let caller = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-lead".into()), window_from_block: true, block: Some("blk-lead".into()), child: None };
        let resp = mock.service.agent_op(&Request { op: "send".into(), args: vec!["builder".into(), "--key".into(), "2".into()], ..Default::default() }, &caller).await;
        assert!(!resp.ok, "send --key 2 must be refused while survey is on screen: {resp:?}");
        assert_eq!(writes.lock().unwrap().as_slice(), ["0"], "send --key 2 must NEVER write '2' into survey");
    }

    /// Finding 10/11: transient RPC failure with `pending_handoff == true` must NOT
    /// treat `Working("starting")` as cleared; it keeps `pending_handoff` and emits an
    /// escalation if retries exhaust.
    #[tokio::test]
    async fn failed_reread_keeps_pending_handoff_and_escalates_on_exhaustion() {
        let mock = spawn_mock_service(
            "failed-handoff",
            Arc::new(move |_idx, method, _payload| {
                let method = method.to_owned();
                Box::pin(async move {
                    if method == "com.superlogical.terminal.format" {
                        return Err(("timeout", "transient screen RPC failure".to_owned()));
                    }
                    Ok(json!({}))
                })
            }),
        )
        .await;

        let entry = test_entry("sa-fail", "flaky");
        {
            let mut st = mock.service.lock();
            st.reg.register(entry.clone());
            let mut live = Live::new();
            live.pending_handoff = true;
            // Drive right to retry exhaustion (5 prior failures) to verify escalation immediately.
            live.handoff_failures = 5;
            st.live.insert(entry.id.clone(), live);
        }

        mock.service.transition(&entry.id).await;
        let st = mock.service.lock();
        assert!(!st.live[&entry.id].pending_handoff, "pending_handoff clears once escalation is emitted");
        assert!(st.live[&entry.id].last_state.is_none(), "failed RPC must never set last_state = Working");
        let esc = st.log.find_since(0, |e| e.event == olo_rex_link::agents::minder::ESCALATION);
        assert!(esc.is_some(), "exhausted handoff retries must emit an escalation event");
    }

    /// Finding 14: Stationary screen causes ZERO polling RPCs during `approve`
    /// unmoved navigation verify wait (1.5 s) and survey dismissal wait (900 ms).
    #[tokio::test]
    async fn stationary_screen_sends_zero_polling_rpcs() {
        let format_calls = Arc::new(AtomicUsize::new(0));
        let writes = Arc::new(Mutex::new(Vec::<String>::new()));
        let screen = Arc::new(Mutex::new(asking_screen("cargo test")));
        let (fc_c, wr_c, sc_c) = (format_calls.clone(), writes.clone(), screen.clone());
        let mock = spawn_mock_service(
            "zero-poll",
            Arc::new(move |_idx, method, payload| {
                let (fc_c, wr_c, sc_c) = (fc_c.clone(), wr_c.clone(), sc_c.clone());
                let method = method.to_owned();
                let payload = payload.clone();
                Box::pin(async move {
                    if method == "com.superlogical.terminal.format" {
                        fc_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        return Ok(json!({ "content": sc_c.lock().unwrap().clone() }));
                    }
                    if method == "com.superlogical.terminal.write" {
                        wr_c.lock().unwrap().push(payload["args"]["data"].as_str().unwrap_or_default().to_owned());
                        return Ok(json!({}));
                    }
                    Ok(json!({}))
                })
            }),
        )
        .await;

        let entry = test_entry("sa-still", "still");
        {
            let mut st = mock.service.lock();
            st.reg.register(entry.clone());
            let mut live = Live::new();
            live.stream_connected = true;
            st.live.insert(entry.id.clone(), live);
        }

        // Run `approve --no` on a stationary screen (cursor stays on choice 0, zero PTY output arrives).
        // Must take 1 initial `look` + 1 between-arrows foreground recheck (Astra #16), write
        // `\x1b[B` x 2, do ZERO polling RPCs during the 1.5 s wait, and abort cleanly WITHOUT Escape!
        let caller = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-lead".into()), window_from_block: true, block: Some("blk-lead".into()), child: None };
        let resp = mock.service.approve(&json!({ "args": ["still", "--no", "--json"] }), &caller).await;
        assert!(!resp.ok);
        assert!(resp.stderr.contains("without pressing Enter or Escape"), "err: {}", resp.stderr);
        assert_eq!(format_calls.load(std::sync::atomic::Ordering::SeqCst), 2, "stationary 1.5s verify wait must send ZERO polling screen RPCs (1 initial + 1 between arrows)");
        assert_eq!(writes.lock().unwrap().as_slice(), ["\x1b[B", "\x1b[B"], "must send ZERO Escape and ZERO Enter on unmoved timeout");

        // Now test stationary survey dismissal wait (900 ms): 1 initial read + 1 verify read + 1 final check at expiry (3 total, NOT 6+ polls).
        format_calls.store(0, std::sync::atomic::Ordering::SeqCst);
        writes.lock().unwrap().clear();
        *screen.lock().unwrap() = claude_survey_screen();
        let looked = mock.service.look(&entry, true).await;
        assert!(looked.survey);
        assert_eq!(writes.lock().unwrap().as_slice(), ["0"]);
        assert!(format_calls.load(std::sync::atomic::Ordering::SeqCst) <= 3, "stationary survey wait made too many RPCs: {}", format_calls.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_failed_save_retries_the_last_answer_without_more_terminal_output() {
        let mock = spawn_mock_service("retry-last", Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) }))).await;
        let service = &mock.service;
        let gate = service.write_lock.clone().lock_owned().await;
        std::fs::create_dir(&service.paths.events).unwrap();
        let seq = service.record(service.event_of(&test_entry("sa-last", "last"), SubagentLiveState::Done, Some("finished".into()), "answer".into()));
        let (stop, receiver) = tokio::sync::oneshot::channel();
        let repair = async {
            // The writer queues first. Take its permit once the first
            // attempt fails, then restore storage without another event.
            drop(gate);
            let after = service.write_lock.lock().await;
            assert!(!service.paths.registry.exists());
            std::fs::remove_dir(&service.paths.events).unwrap();
            drop(after);
            while !service.paths.registry.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            stop.send(()).unwrap();
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(biased; service.clone().writer(receiver), repair);
        })
        .await
        .expect("retry the private write");
        assert_eq!(SubagentRegistry::read_from(&service.paths.registry).unwrap().event_seq, seq);
        assert_eq!(load_events(&service.paths, 0).last_state_of("sa-last").unwrap().summary.as_deref(), Some("finished"));
    }

    #[tokio::test]
    async fn an_unwritable_event_log_cannot_advance_the_saved_cursor() {
        let mock = spawn_mock_service("journal", Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) }))).await;
        let service = &mock.service;
        let paths = &service.paths;
        let child = test_entry("sa-journal", "journal");
        let first = service.record(service.event_of(&child, SubagentLiveState::Working, None, "first".into()));
        service.write_now().await.unwrap();
        // Replace the journal alone. The registry and its directory
        // still accept writes, as they would after a log file error.
        let saved = paths.events.with_extension("saved");
        std::fs::rename(&paths.events, &saved).unwrap();
        std::fs::create_dir(&paths.events).unwrap();
        let second = service.record(service.event_of(&child, SubagentLiveState::Done, Some("finished".into()), "second".into()));
        assert!(second > first);
        assert!(service.write_now().await.is_err(), "the service reported a save without the final answer");
        assert_eq!(SubagentRegistry::read_from(&paths.registry).unwrap().event_seq, first);
        std::fs::remove_dir(&paths.events).unwrap();
        std::fs::rename(saved, &paths.events).unwrap();
        service.write_now().await.unwrap();
        service.write_now().await.unwrap();
        let cursor = SubagentRegistry::read_from(&paths.registry).unwrap().event_seq;
        assert_eq!(cursor, second);
        let restored = load_events(paths, cursor).after_seq(0);
        assert_eq!(restored.iter().map(|e| e.seq).collect::<Vec<_>>(), [first, second]);
        assert_eq!(restored[1].summary.as_deref(), Some("finished"));

        // A previous writer stopped partway through the next line.
        // The next complete event still has to replay exactly once.
        let mut damaged = std::fs::OpenOptions::new().append(true).open(&paths.events).unwrap();
        std::io::Write::write_all(&mut damaged, b"{\"seq\":99}\n{\"summary\":\"\xc3").unwrap();
        drop(damaged);
        let recovered = load_events(paths, cursor);
        assert_eq!(recovered.after_seq(0).iter().map(|e| e.seq).collect::<Vec<_>>(), [first, second], "a torn UTF-8 character discarded earlier answers");
        let third = service.record(service.event_of(&child, SubagentLiveState::Working, None, "again".into()));
        service.write_now().await.unwrap();
        assert_eq!(load_events(paths, third).after_seq(0).iter().map(|e| e.seq).collect::<Vec<_>>(), [first, second, third]);

        // Hold the writer behind another save while more than an entire
        // ring arrives. The client must learn that it missed some events.
        let held = service.write_lock.clone().lock_owned().await;
        let blocked = service.write_now();
        tokio::pin!(blocked);
        tokio::select! {
            biased;
            _ = &mut blocked => panic!("the private save should still be queued"),
            _ = tokio::task::yield_now() => {}
        }
        let mut last = third;
        for i in 0..2005 {
            last = service.record(service.event_of(&child, SubagentLiveState::Working, Some(i.to_string()), format!("progress-{i}")));
        }
        drop(held);
        tokio::time::timeout(Duration::from_secs(5), blocked).await.expect("save the retained events").unwrap();
        service.write_now().await.unwrap();
        let on_disk = load_events(paths, SubagentRegistry::read_from(&paths.registry).unwrap().event_seq);
        let events = on_disk.after_seq(third);
        assert!(on_disk.has_gap(third));
        assert_eq!(events.len(), 2000);
        assert_eq!(events.last().unwrap().seq, last);
        assert!(events.windows(2).all(|pair| pair[0].seq + 1 == pair[1].seq));
        let lines = std::fs::read_to_string(&paths.events).unwrap();
        let seqs: Vec<_> = lines.lines().map(|l| serde_json::from_str::<SubagentEvent>(l).unwrap().seq).collect();
        assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]), "a retry duplicated a saved event");
    }

    /// Addendum Items 2 & 3:
    /// (a) `compact_events_if_needed` preserves all events including those present in memory,
    ///     leaves zero temp files behind, and `reap_stale_temps` removes abandoned temp files.
    /// (b) `begin_attached` propagates `save_to` failure (read-only dir), rolls back `reg` &
    ///     `live`, aborts tasks, and closes the created Rex tab.
    #[tokio::test]
    async fn compaction_reap_and_begin_attached_save_failure_rollback() {
        let closed_windows = Arc::new(Mutex::new(Vec::<String>::new()));
        let cw_c = closed_windows.clone();
        let mock = spawn_mock_service(
            "persist",
            Arc::new(move |_idx, method, payload| {
                let cw_c = cw_c.clone();
                let method = method.to_owned();
                let payload = payload.clone();
                Box::pin(async move {
                    if method == "session.close_window"
                        && let Some(w) = payload["window_id"].as_str()
                    {
                        cw_c.lock().unwrap().push(w.to_owned());
                    }
                    Ok(json!({ "session_id": "sess-1", "windows": [], "blocks": [] }))
                })
            }),
        )
        .await;

        // (a) Seed stale temp files + oversized events file and verify compaction + reaping.
        let stale_ev = mock.service.paths.dir.join("events.jsonl.tmp.99999.1");
        let stale_reg = mock.service.paths.dir.join("registry.json.tmp.99999.1");
        let stale_ms = mock.service.paths.dir.join("minder-state.json.tmp.99999.1");
        std::fs::write(&stale_ev, b"abandoned").unwrap();
        std::fs::write(&stale_reg, b"abandoned").unwrap();
        std::fs::write(&stale_ms, b"abandoned").unwrap();
        reap_stale_temps(&mock.service.paths.dir);
        assert!(!stale_ev.exists() && !stale_reg.exists() && !stale_ms.exists(), "reap_stale_temps must remove abandoned tmp files");

        let entry = test_entry("sa-ev", "ev");
        let mut ev1 = mock.service.event_of(&entry, SubagentLiveState::Idle, Some("first".into()), "k1".into());
        ev1.event = "idle".into();
        let s1 = mock.service.record(ev1);
        mock.service.journal_through(s1).await.unwrap();
        // Append `ev2` MID-COMPACTION (after initial snapshot + `sync_all()`, before catch-up + rename!)
        // so removing the catch-up loop would deterministically lose `s2`!
        let mut s2 = 0u64;
        mock.service
            .compact_events_with_hook(1, || {
                let mut ev2 = mock.service.event_of(&entry, SubagentLiveState::Done, Some("second".into()), "k2".into());
                ev2.event = "done".into();
                s2 = mock.service.record(ev2);
            })
            .expect("compaction succeeds");
        assert!(s2 > s1);
        let after = std::fs::read_to_string(&mock.service.paths.events).unwrap();
        let seqs: Vec<u64> = after.lines().filter_map(|l| serde_json::from_str::<SubagentEvent>(l).ok()).map(|e| e.seq).collect();
        assert_eq!(seqs, vec![s1, s2], "compacted events.jsonl must preserve mid-compaction appended event s2");
        let leftover_tmps: Vec<_> = std::fs::read_dir(&mock.service.paths.dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains(".tmp.")).collect();
        assert!(leftover_tmps.is_empty(), "no temp files left after compaction: {leftover_tmps:?}");

        // (b) Deterministic filesystem error (privilege-independent — works even as root!):
        //     place a directory at `registry.json` (the commit rename target, AFTER `minder-state.json`
        //     succeeds) AND subscribe a follower to verify ZERO leaked frames, ZERO disk entries,
        //     full memory rollback, and tab close!
        let mut follower_rx = mock.service.frames.subscribe();
        std::fs::create_dir(&mock.service.paths.registry).unwrap();
        let res = mock.service.begin_attached(entry.clone(), None, None, None, false, None, None).await;
        std::fs::remove_dir(&mock.service.paths.registry).unwrap();
        assert!(res.is_err(), "begin_attached must fail when registry rename fails");
        assert!(mock.service.lock().reg.entries.is_empty(), "failed begin_attached must roll back registry entry");
        assert!(mock.service.lock().live.is_empty(), "failed begin_attached must roll back live state");
        assert_eq!(closed_windows.lock().unwrap().as_slice(), [entry.window_id.as_str()], "failed begin_attached must close created tab");
        assert!(follower_rx.try_recv().is_err(), "rolled-back child must NEVER broadcast Frame::Agent to followers");

        // (c) Failure at the first save (`minder-state.json` is a directory) ALSO leaves `registry.json` untouched!
        closed_windows.lock().unwrap().clear();
        let ms_path = mock.service.paths.dir.join("minder-state.json");
        let _ = std::fs::remove_file(&ms_path);
        std::fs::create_dir(&ms_path).unwrap();
        let res2 = mock.service.begin_attached(entry.clone(), None, None, None, false, None, None).await;
        std::fs::remove_dir(&ms_path).unwrap();
        assert!(res2.is_err(), "begin_attached must fail when minder-state save fails");
        assert!(!mock.service.paths.registry.exists(), "failed minder-state save must NEVER publish child into registry.json");
        assert!(mock.service.lock().reg.entries.is_empty());
        assert_eq!(closed_windows.lock().unwrap().as_slice(), [entry.window_id.as_str()]);
        assert!(follower_rx.try_recv().is_err(), "rolled-back child must NEVER broadcast Frame::Agent to followers");
    }

    #[tokio::test]
    async fn a_window_stop_cannot_pick_an_agent_named_after_the_tab() {
        let closed = Arc::new(Mutex::new(Vec::new()));
        let seen = closed.clone();
        let mock = spawn_mock_service(
            "stop-window",
            Arc::new(move |_, method, payload| {
                if method == "session.close_window" {
                    seen.lock().unwrap().push(payload.clone());
                }
                Box::pin(async { Ok(json!({})) })
            }),
        )
        .await;
        let svc = &mock.service;
        let mut tab = test_entry("build", "Build");
        tab.tab = true;
        let mut agent = test_entry("helper", &tab.window_id);
        agent.cli_session_id = Some("fixture".into());
        agent.transcript_path = Some(mock.service.paths.dir.join("transcript").display().to_string());
        svc.lock().reg.register(agent.clone());
        let mut caller = crate::agentd::ops::Caller { session: Some(tab.session_id.clone()), window: None, window_from_block: false, block: None, child: None };
        let stop = |window: &str| Request { op: "stop".into(), session: tab.session_id.clone(), obj: Some(json!({ "exact_window": window, "force": true, "json": true })), ..Default::default() };
        let request = stop(&tab.window_id);
        // The tab is gone, but its ID still resolves to the other agent by name.
        let missing = svc.agent_op(&request, &caller).await;
        assert!(!missing.ok);
        assert_eq!(missing.data["reason"], "missing_record");
        svc.lock().reg.tabs.push(tab.clone());
        caller.session = Some("another".into());
        let denied = svc.agent_op(&request, &caller).await;
        assert!(!denied.ok && denied.data.get("reason").is_none());
        caller.session = Some(tab.session_id.clone());
        caller.child = Some(agent.clone());
        assert!(!svc.agent_op(&request, &caller).await.ok);
        caller.child = None;
        assert!(closed.lock().unwrap().is_empty());

        let reply = svc.agent_op(&request, &caller).await;
        assert!(reply.ok, "code {}: {}", reply.code, reply.stderr);
        assert_eq!(reply.data["id"], tab.id);
        assert_eq!(*closed.lock().unwrap(), [json!({ "session_id": tab.session_id, "window_id": tab.window_id })]);
        let reply = svc.agent_op(&stop(&agent.window_id), &caller).await;
        assert!(reply.ok, "{}", reply.stderr);
        assert_eq!(reply.data["id"], agent.id);
        assert_eq!(closed.lock().unwrap()[1]["window_id"], agent.window_id);
    }

    #[tokio::test]
    async fn a_run_cannot_close_over_a_new_job_a_question_or_a_replacement() {
        let prompt = "────────────────────\n>\n────────────────────\n? for shortcuts";
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Agy, None).await;
        let service = &target.mock.service;
        let caller = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-lead".into()), window_from_block: true, block: Some("block:blk-lead".into()), child: None };
        service.lock().live.get_mut("sa-w").unwrap().answers = Some(7);
        *target.screen.lock().unwrap() = json!({"content":prompt});
        let before = target.ask("status", &["sa-w", "--json"]).await;
        assert!(before.ok && before.data["answers"] == 7, "{before:?}");
        let run = json!({"id":"sa-w","window_id":"win-sa-w","block_id":"blk-sa-w","started_at":before.data["started_at"],"answers":7});
        let stop = Request { op: "stop".into(), session: "sess-1".into(), obj: Some(json!({"finish_run":run})), ..Default::default() };

        *target.screen.lock().unwrap() = json!({"content":format!("{prompt} · 1 task(s) · /tasks")});
        let job = service.agent_op(&stop, &caller).await;
        assert!(!job.ok && job.data["waiting_on"] == "own_run", "{job:?}");
        *target.screen.lock().unwrap() =
            json!({"content":"────────────────────\nWhich port should I check?\n> 1. Port A\n  2. Port B\n  ↑/↓ Navigate · enter Select\n────────────────────\n? for shortcuts · 1 task(s) · /tasks"});
        let question = service.agent_op(&stop, &caller).await;
        assert_eq!(question.code, 3, "{question:?}");
        assert_eq!(question.data["state"], "waiting_question");

        *target.screen.lock().unwrap() = json!({"content":prompt});
        service.lock().live.get_mut("sa-w").unwrap().answers = Some(8);
        assert!(!service.agent_op(&stop, &caller).await.ok);
        // The old ID now resolves by name to a live replacement.
        {
            let mut st = service.lock();
            st.reg.entries.clear();
            let new = test_entry("sa-next", "sa-w");
            st.live.insert(new.id.clone(), Live::new());
            st.reg.register(new);
        }
        let replacement = service.agent_op(&stop, &caller).await;
        assert!(!replacement.ok);
        assert!(service.lock().reg.entries[0].exited_at.is_none());
        assert!(target.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn window_inventory_must_prove_the_whole_window_gone_after_a_close_error() {
        let entry = test_entry("sa-close", "close");
        let view = |windows: Value| Ok(json!({ "session_id": entry.session_id, "windows": windows }));
        let sibling = json!({ "window_id": entry.window_id, "layers": [{ "blocks": [{ "block_id": "sibling" }] }] });
        let other = json!({ "window_id": "other", "layers": [{ "blocks": [{ "block_id": "other-block" }] }] });
        let no_sessions = || Ok(json!({ "sessions": [] }));
        // (One malformed or contradicting reference a case, the target
        // window absent: a reply accepted anyway would prove it gone.)
        let cases = [
            ("sibling remains", "denied", view(json!([sibling])), no_sessions(), false),
            ("a close acknowledged with no payload", NO_PAYLOAD_ACK, view(json!([sibling])), no_sessions(), false),
            ("active window absent from its list", "denied", Ok(json!({ "session_id": entry.session_id, "active_window_id": entry.window_id, "windows": [other.clone()] })), no_sessions(), false),
            ("active window id of the wrong shape", "denied", Ok(json!({ "session_id": entry.session_id, "active_window_id": 7, "windows": [other.clone()] })), no_sessions(), false),
            ("focus of the wrong shape", "denied", view(json!([{ "window_id": "other", "focused_block_id": true, "layers": [{ "blocks": [{ "block_id": "other-block" }] }] }])), no_sessions(), false),
            (
                "zoom of the wrong shape",
                "denied",
                view(json!([{ "window_id": "other", "zoomed_block_id": ["other-block"], "layers": [{ "blocks": [{ "block_id": "other-block" }] }] }])),
                no_sessions(),
                false,
            ),
            ("a layout that is not a node", "denied", view(json!([{ "window_id": "other", "layers": [{ "blocks": [{ "block_id": "other-block" }], "layout": "x" }] }])), no_sessions(), false),
            (
                "a node both a leaf and a split",
                "denied",
                view(
                    json!([{ "window_id": "other", "layers": [{ "blocks": [{ "block_id": "hybrid-root" }, { "block_id": "hybrid-a" }, { "block_id": "hybrid-b" }], "layout": { "block_id": "hybrid-root", "split": { "before": { "block_id": "hybrid-a" }, "after": { "block_id": "hybrid-b" } } } }] }]),
                ),
                no_sessions(),
                false,
            ),
            (
                "a block named twice in one layout",
                "denied",
                view(
                    json!([{ "window_id": "other", "layers": [{ "blocks": [{ "block_id": "other-block" }, { "block_id": "second" }], "layout": { "split": { "before": { "block_id": "other-block" }, "after": { "block_id": "other-block" } } } }] }]),
                ),
                no_sessions(),
                false,
            ),
            (
                "a split with a branch missing",
                "denied",
                view(json!([{ "window_id": "other", "layers": [{ "blocks": [{ "block_id": "other-block" }], "layout": { "split": { "before": { "block_id": "other-block" } } } }] }])),
                no_sessions(),
                false,
            ),
            (
                "a nested leaf its layer doesn't hold",
                "denied",
                view(
                    json!([{ "window_id": "other", "layers": [{ "blocks": [{ "block_id": "other-block" }], "layout": { "split": { "before": { "block_id": "other-block" }, "after": { "block_id": "ghost" } } } }] }]),
                ),
                no_sessions(),
                false,
            ),
            ("unscoped close error", "window_not_found", view(json!([sibling])), no_sessions(), false),
            ("wrong session", "denied", Ok(json!({ "session_id": "another", "windows": [] })), no_sessions(), false),
            ("empty session view with omitted windows", "denied", Ok(json!({ "session_id": entry.session_id })), no_sessions(), false),
            ("missing window id", "denied", view(json!([{}])), no_sessions(), false),
            ("empty window id", "denied", view(json!([{ "window_id": "", "layers": [] }])), no_sessions(), false),
            ("duplicate window id", "denied", view(json!([other, other])), no_sessions(), false),
            ("missing layers", "denied", view(json!([{ "window_id": "other" }])), no_sessions(), false),
            ("missing blocks", "denied", view(json!([{ "window_id": "other", "layers": [{}] }])), no_sessions(), false),
            ("duplicate block", "denied", view(json!([other, { "window_id": "another", "layers": [{ "blocks": [{ "block_id": "other-block" }] }] }])), no_sessions(), false),
            ("block error from view", "denied", Err(("block_not_found", "no such block".into())), no_sessions(), false),
            ("malformed session list", "denied", Err(("bad_request", "session view failed".into())), Ok(json!({ "sessions": [{}] })), false),
            ("session absent from the list", "denied", Err(("bad_request", "session view failed".into())), no_sessions(), true),
            ("explicitly absent session", "denied", Err(("session_not_found", "no such session".into())), no_sessions(), true),
            ("session_not_found for a listed session", "denied", Err(("session_not_found", "no such session".into())), Ok(json!({ "sessions": [{ "session_id": entry.session_id }] })), false),
            ("session_not_found, and the list fails", "denied", Err(("session_not_found", "no such session".into())), Err(("unavailable", "the server is busy".into())), false),
            ("whole window absent", "denied", view(json!([{ "window_id": "other", "layers": [] }])), no_sessions(), true),
            (
                "whole window absent, its layout's leaves nullable",
                "denied",
                view(
                    json!([{ "window_id": "other", "layers": [{ "blocks": [{ "block_id": "other-block" }, { "block_id": "second" }], "layout": { "split": { "before": { "block_id": "other-block", "split": Value::Null }, "after": { "block_id": "second", "split": Value::Null } } } }] }]),
                ),
                no_sessions(),
                true,
            ),
        ];
        let caller = crate::agentd::ops::Caller { session: Some(entry.session_id.clone()), window: Some("win-lead".into()), window_from_block: true, block: Some("blk-lead".into()), child: None };
        let mut bad = Vec::new();
        for (case, close_code, view, list, gone) in cases {
            let mock = spawn_mock_service(
                "close-proof",
                Arc::new(move |_, method, _| {
                    let reply = match method {
                        "session.close_window" => Err((close_code, "close refused".into())),
                        "session.view" => view.clone(),
                        "session.list" => list.clone(),
                        _ => Ok(json!({})),
                    };
                    Box::pin(async move { reply })
                }),
            )
            .await;
            let svc = &mock.service;
            svc.lock().reg.register(entry.clone());
            let request = Request { op: "stop".into(), args: vec![entry.window_id.clone(), "--force".into(), "--json".into()], ..Default::default() };
            let reply = svc.agent_op(&request, &caller).await;
            let stopped: Vec<&str> = reply.data["stopped"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
            let failed = reply.data["failed"].as_array().map_or(0, Vec::len);
            let want_stopped: &[&str] = if gone { &[entry.id.as_str()] } else { &[] };
            let said_stopped = stopped.as_slice() == want_stopped;
            if !said_stopped || failed != usize::from(!gone) || reply.ok != gone {
                bad.push(format!("{case}: Stop said stopped={stopped:?}, failed={failed}, ok={}: {}", reply.ok, reply.stderr.trim()));
            }
        }
        assert!(bad.is_empty(), "incorrect results: {bad:#?}");
    }

    #[tokio::test]
    async fn a_recovered_minder_uses_the_current_restricted_helper_only_for_an_unmodified_command() {
        use olo_rex_link::agents::{AgentCli, minder};
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};

        for case in ["legacy", "shared", "custom", "other-program", "disabled", "link", "hardlink", "linked-dir", "unverified", "role-only"] {
            let mock = spawn_mock_service(
                "mind-upgrade",
                Arc::new(move |_, method, _| {
                    let response = match method {
                        "session.list" => json!({"sessions":[{"session_id":"sess-1"}]}),
                        "session.view" if case == "unverified" => json!({"session_id":"sess-1"}),
                        "session.view" => json!({"session_id":"sess-1","windows":[
                            {"window_id":"win-lead","layers":[{"blocks":[{"block_id":"blk-lead"}]}]},
                            {"window_id":"win-sa-worker","layers":[{"blocks":[{"block_id":"blk-sa-worker"}]}]},
                            {"window_id":"win-sa-m","layers":[{"blocks":[{"block_id":"blk-sa-m"}]}]}
                        ]}),
                        _ => json!({}),
                    };
                    Box::pin(async move { Ok(response) })
                }),
            )
            .await;
            let service = &mock.service;
            let mut worker = test_entry("sa-worker", "worker");
            let mut minder = test_entry("sa-m", "minder");
            worker.cli = AgentCli::Command;
            minder.cli = AgentCli::Command;
            minder.role = Some("minder".into());
            let shared = case == "shared";
            if shared {
                minder.shared_minder = true;
                worker.minded_by = Some(minder.id.clone());
                worker.parent_window_id = minder.window_id.clone();
            } else if case != "role-only" {
                minder.minds = Some(worker.id.clone());
                minder.parent_window_id = worker.window_id.clone();
            }
            let dir = service.paths.dir.join("minders").join(if shared { &minder.id } else { &worker.id });
            if case == "linked-dir" {
                std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
                let other = service.paths.dir.join("private-directory");
                std::fs::create_dir(&other).unwrap();
                symlink(&other, &dir).unwrap();
            } else {
                std::fs::create_dir_all(&dir).unwrap();
            }
            let command = dir.join(minder::COMMAND);
            let old = service.paths.dir.join("previous build's bin").join(if case == "other-program" { "my-wrapper" } else { "olo-rex-link-older" });
            let old = old.to_str().unwrap();
            // The one-to-one script before 72a9f9dd3 used ordinary send.
            let mut original = if shared { minder::multi_script(old) } else { minder::script(old, &worker.id).replacen("agent mind-send", "agent send", 1) };
            if case == "custom" {
                original.push_str("# Local rule. Leave this file alone.\n");
            }
            if case == "link" {
                symlink(service.paths.dir.join("private-target"), &command).unwrap();
            }
            let mode = if case == "disabled" { 0o600 } else { 0o700 };
            std::fs::write(&command, &original).unwrap();
            std::fs::set_permissions(&command, std::fs::Permissions::from_mode(mode)).unwrap();
            if case == "hardlink" {
                std::fs::hard_link(&command, dir.join("other-copy")).unwrap();
            }
            let before = std::fs::symlink_metadata(&command).unwrap();
            let mut reg = SubagentRegistry::default();
            reg.register(worker.clone());
            reg.register(minder.clone());
            reg.save_to(&service.paths.registry).unwrap();
            service.lock().reg = SubagentRegistry::read_from(&service.paths.registry).unwrap();
            tokio::time::timeout(Duration::from_secs(3), service.reconcile()).await.expect("private minder handover").unwrap();

            let program = std::env::current_exe().unwrap();
            let helper = program.to_str().unwrap();
            let expected = match case {
                "legacy" => minder::script(helper, &worker.id),
                "shared" => minder::multi_script(helper),
                _ => {
                    assert_eq!(before.ino(), std::fs::symlink_metadata(&command).unwrap().ino(), "changed {case}");
                    original
                }
            };
            assert_eq!(std::fs::read_to_string(&command).unwrap(), expected, "{case}");
            assert_eq!(std::fs::metadata(&command).unwrap().mode() & 0o777, mode, "{case}");
            let st = service.lock();
            let kept = st.reg.entries.iter().find(|e| e.id == minder.id).unwrap();
            assert_eq!((&kept.minds, kept.shared_minder), (&minder.minds, minder.shared_minder), "{case}");
        }
    }

    /// What a service does at startup with a persisted live child whose
    /// session's view contradicts itself: the child stays live (the service
    /// says so to followers), and a Stop that cannot close its tab says it
    /// failed (Astra, BUG-1 9).
    #[tokio::test]
    async fn a_contradicting_view_at_startup_keeps_the_persisted_child_live() {
        let entry = test_entry("sa-start", "start");
        let mock = spawn_mock_service(
            "startup-view",
            Arc::new(move |_, method, _| {
                let reply = match method {
                    "session.list" => Ok(json!({ "sessions": [{ "session_id": "sess-1" }] })),
                    // (Another window and block, its focus naming one it
                    // doesn't hold: no proof of anything, and no anchor —
                    // accepted anyway, it would end the child at startup.)
                    "session.view" => Ok(json!({
                        "session_id": "sess-1",
                        "windows": [{ "window_id": "win-other", "focused_block_id": "blk-ghost", "layers": [{ "blocks": [{ "block_id": "blk-other" }] }] }]
                    })),
                    "session.close_window" => Err(("denied", "close refused".into())),
                    _ => Ok(json!({})),
                };
                Box::pin(async move { reply })
            }),
        )
        .await;
        let svc = &mock.service;
        // (Written down and read back as a starting service reads it, not
        // registered in memory.)
        let mut seeded = SubagentRegistry::default();
        seeded.register(entry.clone());
        std::fs::write(&svc.paths.registry, serde_json::to_vec(&seeded).unwrap()).unwrap();
        svc.lock().reg = SubagentRegistry::read_from(&svc.paths.registry).unwrap();
        svc.reconcile().await.unwrap();
        let reported = |svc: &Arc<super::Service>| match svc.snapshot().0 {
            olo_rex_link::agents::wire::Frame::Snapshot { agents, .. } => agents.into_iter().find(|a| a.entry.id == entry.id).map(|a| a.state),
            _ => None,
        };
        assert_eq!(reported(svc), Some(olo_rex_link::agents::SubagentLiveState::Working), "a contradicting view must keep the child live");
        // (Stop: the close is refused and the view still contradicts itself,
        // so the child is not ended, and Stop says it failed.)
        let caller = crate::agentd::ops::Caller { session: Some(entry.session_id.clone()), window: Some("win-lead".into()), window_from_block: true, block: Some("blk-lead".into()), child: None };
        let request = Request { op: "stop".into(), args: vec![entry.window_id.clone(), "--force".into(), "--json".into()], ..Default::default() };
        let reply = svc.agent_op(&request, &caller).await;
        assert!(!reply.ok, "Stop must not say it stopped a child it couldn't: {reply:?}");
        assert_eq!(reply.data["failed"][0]["id"], entry.id.as_str(), "Stop must say which child it couldn't: {reply:?}");
        assert_eq!(reported(svc), Some(olo_rex_link::agents::SubagentLiveState::Working), "the child is still live after a Stop that could not close it");
    }

    /// Addendum Item 1: `wait_fd_eof` on an inherited handover pipe whose write end stays open
    /// must time out with `Err` rather than proceeding while the predecessor is still running.
    #[tokio::test]
    async fn wait_pipe_eof_requires_actual_eof_and_errors_on_timeout() {
        use std::os::fd::FromRawFd as _;
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) }, 0);
        let read_end = unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[0]) };
        let write_end = unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[1]) };
        // With write_end still open, must time out with Err!
        let err = wait_fd_eof(read_end, Duration::from_millis(120)).await;
        assert!(err.is_err(), "open handover pipe must fail on timeout, not proceed: {err:?}");
        drop(write_end);
        // With write_end closed, must succeed immediately with Ok(())!
        let mut fds2 = [0i32; 2];
        assert_eq!(unsafe { libc::pipe2(fds2.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) }, 0);
        let read_end2 = unsafe { std::os::fd::OwnedFd::from_raw_fd(fds2[0]) };
        let write_end2 = unsafe { std::os::fd::OwnedFd::from_raw_fd(fds2[1]) };
        drop(write_end2);
        wait_fd_eof(read_end2, Duration::from_secs(2)).await.expect("closed handover pipe must return Ok(()) on EOF");
    }

    /// Round 2 regression suite covering Astra 1, 4, 6, 13, 15, 16, 17, 18, 19, 21, 26 + T1
    /// and Agy 1, 2, 3, 4, 5, 7, 9, 10, 11, 12 + Lead Addendum L1:
    /// - A1: `adopt` returns error (no `"Took over"`) on live/ended persistence failure and persists ended records durably.
    /// - A4 / N5 / A26: `process_cwd_matches_primary` fails closed on RPC/missing-PID/procfs errors; `norm_dir("/")` preserves root.
    /// - A6 / N7: `box_after` retains answered box across equal-count label truncation / `folded_lines` repaint.
    /// - A13 / N2 / N1 / N3: level-triggered `wait_retiring`, retiring minder `watch` returns `handover: true` without appending, `frozen` blocks mutations.
    /// - A15 / N4: failed `begin_attached` disarms guard atomically and never double-decrements `pending_minds`.
    /// - A16: `begin_attached` installs startup leave list BEFORE `watch_child` and cleans it on rollback; `set_leave` resets dedupe.
    /// - A17: failed confirmation on an ordinary first approval retries and records once recovered.
    /// - A18 / N10 / A21 / N9 / L1: concurrent survey blocks `send`, `--key 0` dismisses staying survey over approval, `send --verify` rejects `rpc_failed` and unsubmitted `Working` drafts.
    /// - A19 / N12: partial survey row never clears `Submitted`; short caller deadline never prematurely marks `Stays`.
    /// - N11: disconnected stream (`stream_connected == false`) recovers via 250 ms fallback.
    /// - T1: queued minder `approve` blocked on `answer_lock` cannot spend a future grant minted for box 2 while blocked.
    #[tokio::test]
    async fn round2_adopt_trust_box_pending_minds_freeze_and_handover_regressions() {
        // 1. A26: `norm_dir` and `TrustAtStart::owns_parts` preserve root directory `/`.
        assert_eq!(norm_dir("/"), Some("/".to_owned()));
        assert_eq!(norm_dir("///"), Some("/".to_owned()));
        assert_eq!(norm_dir("/var/tmp/"), Some("/var/tmp".to_owned()));
        let root_trust =
            olo_agent_screen::FolderTrustPrompt { folder: Some("/".into()), is_add_dir: false, selected_index: 1, trust_index: 1, selected_trust: true, whole: true, marked: true, question: "Trust /?".into(), choices: Vec::new(), repository: None, repository_said: None };
        assert!(TrustAtStart::owns_parts(Some("/"), &[], &root_trust));
        let root_add = olo_agent_screen::FolderTrustPrompt { is_add_dir: true, ..root_trust.clone() };
        assert!(TrustAtStart::owns_parts(Some("/var/tmp"), &["/".into()], &root_add));
        // Claude Code 2.1.358's questions. A repository named by its root alone has to hold the
        // child's folder. `--trust` never covers the person's home folder besides.
        let asks = |what: &str| {
            let screen = std::fs::read_to_string(format!("{}/../agent-screen/tests/fixtures/claude-2.1.358-trust-{what}.txt", env!("CARGO_MANIFEST_DIR"))).unwrap();
            olo_agent_screen::parse_folder_trust(&screen).unwrap()
        };
        let own = "/home/rae/.local/share/olo/otalk/.agent";
        assert!(TrustAtStart::owns_parts(Some(own), &[], &asks("folder")));
        assert!(TrustAtStart::owns_parts(Some("/home/rae/Projects/Somewhere with a long name/otalk"), &[], &asks("repository")));
        assert!(!TrustAtStart::owns_parts(Some(own), &[], &asks("repository")));
        assert!(!TrustAtStart::owns_parts(Some(own), &[], &asks("repository-and-home")));

        // 2. A6 / N7: 3-choice answered box with truncated session-choice label keeps the same answered box (no b2).
        let full_ap = asking("cargo test --all");
        let mut trunc_ap = full_ap.clone();
        trunc_ap.choices[1].label = "Yes, and don't ask".into();
        let mut live_box = Live::new();
        let b1 = live_box.box_after(Some(&full_ap), false, 1, 0xaaaa_bbbb).0.unwrap();
        live_box.box_now.as_mut().unwrap().answered = true;
        let repainted = live_box.box_after(Some(&trunc_ap), false, 1, 0xaaaa_bbbb).0.unwrap();
        assert_eq!(repainted.key, b1.key, "same-count truncated repaint of answered box must keep box #1");
        assert!(repainted.answered, "repainted answered box must remain answered");

        // 3. A1 + A4/N5 + A15/N4 + A16 + N1 + N3 + A13/N2 on mock service.
        let proc_mode = Arc::new(AtomicUsize::new(0)); // 0=err, 1=no pid, 2=dead pid, 3=self pid
        let pm_c = proc_mode.clone();
        let mock = spawn_mock_service(
            "r2-core",
            Arc::new(move |_idx, method, payload| {
                let pm_c = pm_c.clone();
                let method = method.to_owned();
                let payload = payload.clone();
                Box::pin(async move {
                    if method == "com.superlogical.terminal.process" {
                        return match pm_c.load(std::sync::atomic::Ordering::SeqCst) {
                            0 => Err(("timeout", "process RPC failed".into())),
                            1 => Ok(json!({})),
                            2 => Ok(json!({ "foreground": { "pid": 999_999_999 } })),
                            _ => Ok(json!({ "foreground": { "pid": std::process::id() } })),
                        };
                    }
                    if method == "session.view" {
                        return Ok(json!({
                            "session_id": "sess-1",
                            "windows": [
                                { "window_id": "win-sa-live-adopt", "layers": [{ "blocks": [{ "block_id": "blk-sa-live-adopt" }] }] },
                                { "window_id": "win-sa-w1", "layers": [{ "blocks": [{ "block_id": "blk-sa-w1" }] }] }
                            ]
                        }));
                    }
                    let _ = payload;
                    Ok(json!({}))
                })
            }),
        )
        .await;

        // A4 / N5: `process_cwd_matches_primary` fails closed on RPC error, missing PID, and dead PID
        //          (even when cached `live.pid` is set to our own PID!).
        let cwd_entry = test_entry("sa-cwd", "cwd");
        let self_cwd = mock.process_view();
        {
            let mut st = mock.service.lock();
            st.reg.register(cwd_entry.clone());
            let mut l = Live::new();
            l.pid = Some(std::process::id() as i32);
            st.live.insert(cwd_entry.id.clone(), l);
        }
        let dl = tokio::time::Instant::now() + Duration::from_secs(2);
        proc_mode.store(0, std::sync::atomic::Ordering::SeqCst);
        assert!(!mock.service.process_cwd_matches_primary(&cwd_entry, Some(&self_cwd), dl).await, "RPC error must fail closed");
        proc_mode.store(1, std::sync::atomic::Ordering::SeqCst);
        assert!(!mock.service.process_cwd_matches_primary(&cwd_entry, Some(&self_cwd), dl).await, "missing PID must fail closed");
        proc_mode.store(2, std::sync::atomic::Ordering::SeqCst);
        assert!(!mock.service.process_cwd_matches_primary(&cwd_entry, Some(&self_cwd), dl).await, "unreadable /proc/pid/cwd must fail closed");
        proc_mode.store(3, std::sync::atomic::Ordering::SeqCst);
        assert!(mock.service.process_cwd_matches_primary(&cwd_entry, Some(&self_cwd), dl).await, "matching live /proc/pid/cwd must pass");
        // A pathless prompt must not use a matching directory under a
        // reused foreground PID from another PID namespace. Older Rex
        // replies give only the PID and can still pass the first check.
        let root = mock.service.paths.dir.join("proc");
        let pid = std::process::id();
        let peer_ns = root.join(format!("{pid}/ns/pid"));
        std::fs::remove_file(&peer_ns).unwrap();
        std::fs::write(&peer_ns, "").unwrap();
        assert!(!mock.service.process_cwd_matches_primary(&cwd_entry, Some(&self_cwd), dl).await, "Rex runs in a different PID namespace");
        std::fs::remove_file(&peer_ns).unwrap();
        assert!(!mock.service.process_cwd_matches_primary(&cwd_entry, Some(&self_cwd), dl).await, "the peer namespace cannot be read");
        std::fs::hard_link(root.join("self/ns/pid"), &peer_ns).unwrap();
        std::fs::write(root.join("self/status"), format!("NStgid:\t{pid}\t{pid}\n")).unwrap();
        assert!(!mock.service.process_cwd_matches_primary(&cwd_entry, Some(&self_cwd), dl).await, "the sandbox sees its parent's procfs");

        // A1: `adopt` returns error (NO "Took over"!) when persistence fails, and writes durably on success.
        let live_adopt = test_entry("sa-live-adopt", "live-adopt");
        let mut ended_adopt = test_entry("sa-ended-adopt", "ended-adopt");
        ended_adopt.exited_at = Some(now_unix_ms() as i64);
        std::fs::create_dir(&mock.service.paths.registry).unwrap();
        let bad_live = mock.service.adopt(Some(&json!({ "agents": [live_adopt] }))).await;
        assert!(!bad_live.ok && !bad_live.stdout.contains("Took over"), "failed live adopt must not acknowledge: {bad_live:?}");
        let bad_ended = mock.service.adopt(Some(&json!({ "agents": [ended_adopt.clone()] }))).await;
        assert!(!bad_ended.ok && !bad_ended.stdout.contains("Took over"), "failed ended adopt must not acknowledge: {bad_ended:?}");
        assert!(!mock.service.lock().reg.entries.iter().any(|e| e.id == "sa-ended-adopt"), "failed ended adopt must roll back");
        std::fs::remove_dir(&mock.service.paths.registry).unwrap();
        let ok_ended = mock.service.adopt(Some(&json!({ "agents": [ended_adopt] }))).await;
        assert!(ok_ended.ok && ok_ended.stdout.contains("Took over 1"), "{ok_ended:?}");
        let reg_disk = SubagentRegistry::read_from(&mock.service.paths.registry).unwrap();
        assert!(reg_disk.entries.iter().any(|e| e.id == "sa-ended-adopt"), "ended adopt must be durably written before returning Ok");

        // A15 / N4 + A16: failed `begin_attached` never double-decrements `pending_minds` AND cleans up startup leave list.
        let mut minder = test_entry("sa-m1", "minder-1");
        minder.shared_minder = true;
        {
            let mut st = mock.service.lock();
            st.reg.register(minder.clone());
            st.live.insert(minder.id.clone(), Live::new());
            st.sessions.entry("sess-1".into()).or_default().windows.insert(minder.window_id.clone());
        }
        let mut g1 = crate::agentd::ops::PendingMindGuard::reserve_for_test(mock.service.clone(), &minder.id);
        let _g2 = crate::agentd::ops::PendingMindGuard::reserve_for_test(mock.service.clone(), &minder.id);
        assert_eq!(mock.service.lock().pending_minds.get(&minder.id).copied(), Some(2));
        let mut worker1 = test_entry("sa-w1", "w1");
        worker1.minded_by = Some(minder.id.clone());
        let _ = std::fs::remove_file(&mock.service.paths.registry);
        std::fs::create_dir(&mock.service.paths.registry).unwrap();
        let err = mock.service.begin_attached(worker1.clone(), Some("win-lead"), Some((&minder.id, &mut g1)), None, false, None, Some("\\bgit\\s+push\\b\n")).await;
        std::fs::remove_dir(&mock.service.paths.registry).unwrap();
        assert!(err.is_err());
        drop(g1);
        assert_eq!(mock.service.lock().pending_minds.get(&minder.id).copied(), Some(1), "failed begin_attached + guard drop must NOT double-decrement start #2's reservation");
        assert!(!mock.service.leave_file(&worker1.id).exists(), "failed begin_attached must remove startup leave file");

        // A16: successful `begin_attached` with `leave_text` installs leave list immediately.
        let ok_w = mock.service.begin_attached(worker1.clone(), Some("win-lead"), None, None, false, None, Some("\\bgit\\s+push\\b\n")).await.unwrap();
        assert_eq!(ok_w.2, Some(Ok(1)));
        assert!(mock.service.lock().leave.get(&worker1.id).and_then(|o| o.as_ref()).is_some());

        // N1: level-triggered `wait_retiring` returns immediately even when fired BEFORE awaiting!
        let _ = mock.service.retiring_tx.send(true);
        tokio::time::timeout(Duration::from_millis(100), mock.service.wait_retiring()).await.expect("level-triggered retiring watch must never lose wakeup");

        // N3: retiring minder `watch` with evicted `pending_rules_rev` returns `handover: true` and appends ZERO events!
        let seq_before = mock.service.lock().log.latest_seq();
        {
            let mut st = mock.service.lock();
            st.retiring = true;
            st.pending_rules_rev.insert((minder.id.clone(), worker1.id.clone()), (1, "/var/tmp/rules.md".into()));
        }
        let m_caller = crate::agentd::ops::Caller {
            session: Some("sess-1".into()),
            window: Some(minder.window_id.clone()),
            window_from_block: true,
            block: Some(minder.block_id.clone()),
            child: Some(minder.clone()),
        };
        let w_resp = mock
            .service
            .agent_op(&Request { op: "watch".into(), args: vec!["--all".into(), "--json".into()], caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()], ..Default::default() }, &m_caller)
            .await;
        assert!(!w_resp.ok && w_resp.code == 75 && w_resp.data["handover"] == true, "retiring minder watch must return handover:true: {w_resp:?}");
        assert_eq!(mock.service.lock().log.latest_seq(), seq_before, "retiring minder watch must not append to event log");

        // A13 / N2: `frozen = true` prevents background `record`, `record_beside`, and `exit` mutations!
        assert!(mock.service.lock().reg.entries.iter().any(|e| e.id == worker1.id && e.exited_at.is_none()), "worker1 must be live before freeze");
        mock.service.lock().frozen = true;
        let mut ev = mock.service.event_of(&worker1, SubagentLiveState::Done, Some("post-freeze".into()), "post".into());
        ev.event = "done".into();
        assert_eq!(mock.service.record(ev.clone()), seq_before);
        assert_eq!(mock.service.record_beside(ev), seq_before);
        mock.service.exit(&worker1, Some(0));
        assert!(mock.service.lock().reg.entries.iter().any(|e| e.id == worker1.id && e.exited_at.is_none()), "frozen service must not mutate reg on background exit");
    }

    /// Round 2 regression suite for A17, A18, A19, A21/N9, N10, N11, N12, T1, and Lead Addendum L1.
    #[tokio::test]
    async fn round2_confirm_retry_survey_send_verify_disconnected_and_queued_grant_regressions() {
        let rule = "─".repeat(60);
        let idle_screen = format!("● Done.\n{rule}\n❯ \n{rule}\n  ? for shortcuts\n");
        let working_with_draft = format!("✻ Thinking… (2s)\n{rule}\n❯ Run the full test suite now\n  line 2\n{rule}\n  ⏸ manual mode on · esc to interrupt\n");
        let working_cleared = format!("❯ Run the full test suite now\n✻ Thinking… (3s)\n{rule}\n❯ \n{rule}\n  ⏸ manual mode on · esc to interrupt\n");
        let screen = Arc::new(Mutex::new(asking_screen("cargo test -p confirm")));
        let fail_format = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writes = Arc::new(Mutex::new(Vec::<String>::new()));
        let on_write_screen = Arc::new(Mutex::new(Option::<String>::None));

        let (sc_c, ff_c, wr_c, ow_c) = (screen.clone(), fail_format.clone(), writes.clone(), on_write_screen.clone());
        let mock = spawn_mock_service(
            "r2-io",
            Arc::new(move |_idx, method, payload| {
                let (sc_c, ff_c, wr_c, ow_c) = (sc_c.clone(), ff_c.clone(), wr_c.clone(), ow_c.clone());
                let method = method.to_owned();
                let payload = payload.clone();
                Box::pin(async move {
                    if method == "com.superlogical.terminal.format" {
                        if ff_c.load(std::sync::atomic::Ordering::SeqCst) {
                            return Err(("timeout", "simulated transient format failure".into()));
                        }
                        return Ok(json!({ "content": sc_c.lock().unwrap().clone() }));
                    }
                    if method == "com.superlogical.terminal.write" {
                        let data = payload["args"]["data"].as_str().unwrap_or_default().to_owned();
                        wr_c.lock().unwrap().push(data);
                        if let Some(next) = ow_c.lock().unwrap().take() {
                            *sc_c.lock().unwrap() = next;
                        }
                        return Ok(json!({}));
                    }
                    Ok(json!({ "modes": [] }))
                })
            }),
        )
        .await;

        let entry = test_entry("sa-r2", "worker");
        let mut minder = test_entry("sa-m2", "minder-2");
        minder.shared_minder = true;
        let mut minded_entry = entry.clone();
        minded_entry.minded_by = Some(minder.id.clone());
        {
            let mut st = mock.service.lock();
            st.reg.register(minder.clone());
            st.reg.register(minded_entry.clone());
            st.live.insert(minder.id.clone(), Live::new());
            let mut l = Live::new();
            l.stream_connected = true;
            st.live.insert(entry.id.clone(), l);
        }
        let lead = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-lead".into()), window_from_block: true, block: Some("blk-lead".into()), child: None };
        let m_caller = crate::agentd::ops::Caller {
            session: Some("sess-1".into()),
            window: Some(minder.window_id.clone()),
            window_from_block: true,
            block: Some(minder.block_id.clone()),
            child: Some(minder.clone()),
        };

        // 1. A17: Failed confirmation RPC on an ordinary FIRST approval (`pending_handoff == false`)
        //    must keep `unconfirmed == true`, clear `confirm_in_flight`, arm retry, and confirm once recovered!
        mock.service.transition(&entry.id).await;
        fail_format.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(CONFIRM + Duration::from_millis(80)).await;
        {
            let st = mock.service.lock();
            assert!(st.live[&entry.id].unconfirmed, "failed confirmation must keep unconfirmed == true");
            assert!(st.live[&entry.id].confirm_in_flight.is_none(), "failed confirmation must clear confirm_in_flight");
            assert!(st.log.find_since(0, |e| e.state == SubagentLiveState::WaitingApproval).is_none());
        }
        fail_format.store(false, std::sync::atomic::Ordering::SeqCst);
        mock.service.transition(&entry.id).await;
        let rec_ok = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if mock.service.lock().log.find_since(0, |e| e.state == SubagentLiveState::WaitingApproval).is_some() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await;
        assert!(rec_ok.is_ok(), "recovered confirmation must record WaitingApproval");

        // 2. T1 (poll-driven, zero sleep!): Poll the queued minder `approve` future
        //    directly into `answer_lock` contention (proving it captured box 1's grant
        //    and is blocked on `answer_lock`) BEFORE minting box 2's grant via `minder status`!
        let b1 = mock.service.look(&minded_entry, true).await.boxed.unwrap();
        let pair = (minder.id.clone(), entry.id.clone());
        mock.service.lock().told.insert(pair.clone(), ToldGrant { token: b1.key.clone(), is_approval: true, rules_gen: 0, read_seq: 1 });
        let held_lock = mock.service.answer_lock(&entry.id).lock_owned().await;
        let svc_q = mock.service.clone();
        let mc_q = crate::agentd::ops::Caller {
            session: Some("sess-1".into()),
            window: Some(minder.window_id.clone()),
            window_from_block: true,
            block: Some(minder.block_id.clone()),
            child: Some(minder.clone()),
        };
        let mut queued_fut = Box::pin(async move { svc_q.approve(&json!({ "args": ["worker", "--once", "--json"] }), &mc_q).await });
        // Drive `queued_fut` synchronously until it blocks on `held_lock` (zero sleep!).
        {
            let waker = std::task::Waker::noop();
            let mut cx = std::task::Context::from_waker(waker);
            assert!(matches!(queued_fut.as_mut().poll(&mut cx), std::task::Poll::Pending), "queued minder approve must capture b1's grant and park on held answer_lock");
        }
        // Switch screen to box 2 and actually MINT box 2's grant via minder `status` BEFORE releasing `answer_lock`!
        *screen.lock().unwrap() = asking_screen("rm -rf /danger");
        mock.service.lock().live.get_mut(&entry.id).unwrap().out_seq += 1;
        let st_resp = mock.service.agent_op(&Request { op: "status".into(), args: vec!["worker".into(), "--json".into()], ..Default::default() }, &m_caller).await;
        assert!(st_resp.ok);
        let b2_key = st_resp.data["approval"]["box"].as_str().unwrap().to_owned();
        assert_ne!(b2_key, b1.key);
        assert_eq!(mock.service.lock().told.get(&pair).map(|g| g.token.as_str()), Some(b2_key.as_str()), "box 2's grant must be live in st.told before releasing lock");
        writes.lock().unwrap().clear();
        drop(held_lock);
        let q_res = tokio::time::timeout(Duration::from_secs(5), queued_fut).await.expect("queued minder approve must finish once lock drops");
        assert!(!q_res.ok, "queued minder approve bound to box 1 must fail on box 2 even though box 2 has a valid grant: {q_res:?}");
        assert!(writes.lock().unwrap().is_empty(), "queued minder approve must write ZERO keys into box 2: {:?}", writes.lock().unwrap());

        // 3. N10: Non-minder `send worker --key 0` dismisses a staying survey EVEN when an approval sits behind it!
        let survey_over_approval = format!("{}\n● How is Claude doing this session? (optional)\n  1: Bad    2: Fine   3: Good   0: Dismiss\n", asking_screen("cargo test"));
        *screen.lock().unwrap() = survey_over_approval;
        mock.service.lock().live.get_mut(&entry.id).unwrap().survey = SurveyState::Stays;
        writes.lock().unwrap().clear();
        let dismiss_resp = mock.service.agent_op(&Request { op: "send".into(), args: vec!["worker".into(), "--key".into(), "0".into(), "--json".into()], ..Default::default() }, &lead).await;
        assert!(dismiss_resp.ok, "send --key 0 must dismiss staying survey even over approval: {dismiss_resp:?}");
        assert_eq!(writes.lock().unwrap().as_slice(), ["0"]);

        // 4. A19 & N12: Half-drawn survey row (`"  1: Bad\n"` / `"  1:"`) NEVER clears `Submitted`;
        //    short caller deadline (80 ms < 900 ms) NEVER prematurely marks `Stays`!
        *screen.lock().unwrap() = claude_survey_screen();
        mock.service.lock().live.get_mut(&entry.id).unwrap().survey = SurveyState::Idle;
        writes.lock().unwrap().clear();
        let short_dl = tokio::time::Instant::now() + Duration::from_millis(80);
        let short_look = mock.service.look_until(&minded_entry, true, Some(short_dl)).await;
        assert!(short_look.rpc_failed, "short caller deadline must time out");
        assert!(matches!(mock.service.lock().live[&entry.id].survey, SurveyState::Submitted { .. }), "N12: short caller deadline must NOT prematurely mark Stays");
        assert_eq!(writes.lock().unwrap().as_slice(), ["0"]);
        // Partial non-positive survey line `"  1:"` must NOT retire `Submitted`!
        *screen.lock().unwrap() = "  1:\n".to_owned();
        let _ = mock.service.look(&minded_entry, true).await;
        assert!(matches!(mock.service.lock().live[&entry.id].survey, SurveyState::Submitted { .. }), "A19: half-drawn line must NOT retire Submitted");
        // Full survey redraw after partial line must NOT send a second `0`!
        *screen.lock().unwrap() = claude_survey_screen();
        let _ = mock.service.look(&minded_entry, true).await;
        assert_eq!(writes.lock().unwrap().as_slice(), ["0"], "A19: must never double-dismiss survey");
        // Positive `idle` prompt DOES retire `Submitted`!
        *screen.lock().unwrap() = idle_screen.clone();
        let _ = mock.service.look(&minded_entry, true).await;
        assert_eq!(mock.service.lock().live[&entry.id].survey, SurveyState::Idle);

        // 5. A21 / N9 + L1: `send --enter --verify` MUST NOT report `delivered: true` on `Working`
        //    while the draft is still sitting unsubmitted (`still_typed`), AND retries Enter to deliver!
        *screen.lock().unwrap() = idle_screen.clone();
        writes.lock().unwrap().clear();
        // First write (paste + Enter) lands on `working_with_draft` (still unsubmitted!),
        // then retry Enter clears to `working_cleared`!
        let step_ref = Arc::new(AtomicUsize::new(0));
        let sc2 = screen.clone();
        let wc2 = working_cleared.clone();
        let wd2 = working_with_draft.clone();
        let wr2 = writes.clone();
        let mock_send = spawn_mock_service(
            "r2-send-verify",
            Arc::new(move |_idx, method, payload| {
                let (sc2, wc2, wd2, wr2, step_ref) = (sc2.clone(), wc2.clone(), wd2.clone(), wr2.clone(), step_ref.clone());
                let method = method.to_owned();
                let payload = payload.clone();
                Box::pin(async move {
                    if method == "com.superlogical.terminal.format" {
                        return Ok(json!({ "content": sc2.lock().unwrap().clone() }));
                    }
                    if method == "com.superlogical.terminal.write" {
                        let data = payload["args"]["data"].as_str().unwrap_or_default().to_owned();
                        wr2.lock().unwrap().push(data.clone());
                        if data == "\r" {
                            let n = step_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            *sc2.lock().unwrap() = if n == 0 { wd2 } else { wc2 };
                        }
                        return Ok(json!({}));
                    }
                    Ok(json!({ "modes": [] }))
                })
            }),
        )
        .await;
        {
            let mut st = mock_send.service.lock();
            st.reg.register(entry.clone());
            let mut l = Live::new();
            l.stream_connected = false; // Also exercises N11 disconnected-stream fallback!
            st.live.insert(entry.id.clone(), l);
        }
        *screen.lock().unwrap() = idle_screen.clone();
        let send_resp = mock_send
            .service
            .agent_op(
                &Request { op: "send".into(), args: vec!["worker".into(), "Run the full test suite now\nline 2".into(), "--enter".into(), "--verify".into(), "--json".into()], ..Default::default() },
                &lead,
            )
            .await;
        assert!(send_resp.ok && send_resp.data["delivered"] == true, "retry Enter should deliver once draft clears: {send_resp:?}");
        let enter_count = writes.lock().unwrap().iter().filter(|w| w.as_str() == "\r").count();
        assert_eq!(enter_count, 2, "L1: Working + still_typed draft must NOT mark delivered on first Enter; must retry Enter once! writes={:?}", writes.lock().unwrap());

        // 6. N11: Disconnected stream (`stream_connected == false`, zero `out_seq` bumps) still completes
        //    `approve --no` navigation + dismissal via the 250 ms fallback!
        let ask_no_moved = asking_screen("cargo clippy").replace(" ❯ 1. Yes\n   2. Yes", "   1. Yes\n   2. Yes").replace("   3. No", " ❯ 3. No");
        let sc_n11 = Arc::new(Mutex::new(asking_screen("cargo clippy")));
        let mock_n11 = spawn_mock_service(
            "r2-n11",
            Arc::new({
                let sc_n11 = sc_n11.clone();
                let ask_no_moved = ask_no_moved.clone();
                let idle_screen = idle_screen.clone();
                move |_idx, method, payload| {
                    let (sc_n11, ask_no_moved, idle_screen) = (sc_n11.clone(), ask_no_moved.clone(), idle_screen.clone());
                    let method = method.to_owned();
                    let payload = payload.clone();
                    Box::pin(async move {
                        if method == "com.superlogical.terminal.format" {
                            return Ok(json!({ "content": sc_n11.lock().unwrap().clone() }));
                        }
                        if method == "com.superlogical.terminal.write" {
                            match payload["args"]["data"].as_str() {
                                Some("\x1b[B") => *sc_n11.lock().unwrap() = ask_no_moved,
                                Some("\r") => *sc_n11.lock().unwrap() = idle_screen,
                                _ => {}
                            }
                            return Ok(json!({}));
                        }
                        Ok(json!({}))
                    })
                }
            }),
        )
        .await;
        {
            let mut st = mock_n11.service.lock();
            st.reg.register(entry.clone());
            let mut l = Live::new();
            l.stream_connected = false;
            st.live.insert(entry.id.clone(), l);
        }
        let n11_resp = mock_n11.service.approve(&json!({ "args": ["worker", "--no", "--json"] }), &lead).await;
        assert!(n11_resp.ok && n11_resp.data["dismissal"] == "gone", "N11: disconnected stream must recover via fallback: {n11_resp:?}");

        // 7. A21 / N9: `send --enter --verify` when verification RPC fails (`rpc_failed = true`)
        //    MUST NEVER mark `delivered = true` via fallback `starting()`!
        let fmt_n = Arc::new(AtomicUsize::new(0));
        let mock_rpcfail = spawn_mock_service(
            "r2-send-rpcfail",
            Arc::new({
                let fmt_n = fmt_n.clone();
                let idle_screen = idle_screen.clone();
                move |_idx, method, _payload| {
                    let fmt_n = fmt_n.clone();
                    let idle_screen = idle_screen.clone();
                    let method = method.to_owned();
                    Box::pin(async move {
                        if method == "com.superlogical.terminal.format" {
                            let n = fmt_n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            if n <= 1 {
                                return Ok(json!({ "content": idle_screen }));
                            }
                            return Err(("timeout", "simulated verify RPC failure".into()));
                        }
                        Ok(json!({ "modes": [] }))
                    })
                }
            }),
        )
        .await;
        {
            let mut st = mock_rpcfail.service.lock();
            st.reg.register(entry.clone());
            let mut l = Live::new();
            l.stream_connected = true;
            st.live.insert(entry.id.clone(), l);
        }
        let fail_verify = mock_rpcfail
            .service
            .agent_op(&Request { op: "send".into(), args: vec!["worker".into(), "Ping verify".into(), "--enter".into(), "--verify".into(), "--json".into()], ..Default::default() }, &lead)
            .await;
        assert!(fail_verify.ok, "{fail_verify:?}");
        assert_eq!(fail_verify.data["delivered"], false, "A21/N9: failed verify RPC must NEVER report delivered=true: {fail_verify:?}");

        // 8. A18: Real concurrent interleaving — hold `bracketed_paste` (`modes`) behind a barrier while
        //    a survey appears and another reader claims it (`Claimed` -> `Stays`); `send` MUST NOT write into the survey!
        let modes_entered = Arc::new(Notify::new());
        let modes_release = Arc::new(Notify::new());
        let sc_a18 = Arc::new(Mutex::new(idle_screen.clone()));
        let wr_a18 = Arc::new(Mutex::new(Vec::<String>::new()));
        let mock_a18 = spawn_mock_service(
            "r2-a18",
            Arc::new({
                let (me, mr, sc, wr) = (modes_entered.clone(), modes_release.clone(), sc_a18.clone(), wr_a18.clone());
                move |_idx, method, payload| {
                    let (me, mr, sc, wr) = (me.clone(), mr.clone(), sc.clone(), wr.clone());
                    let method = method.to_owned();
                    let payload = payload.clone();
                    Box::pin(async move {
                        if method == "com.superlogical.terminal.modes" {
                            me.notify_one();
                            mr.notified().await;
                            return Ok(json!({ "modes": [] }));
                        }
                        if method == "com.superlogical.terminal.format" {
                            return Ok(json!({ "content": sc.lock().unwrap().clone() }));
                        }
                        if method == "com.superlogical.terminal.write" {
                            wr.lock().unwrap().push(payload["args"]["data"].as_str().unwrap_or_default().to_owned());
                            return Ok(json!({}));
                        }
                        Ok(json!({}))
                    })
                }
            }),
        )
        .await;
        {
            let mut st = mock_a18.service.lock();
            st.reg.register(entry.clone());
            let mut l = Live::new();
            l.stream_connected = true;
            st.live.insert(entry.id.clone(), l);
        }
        let me_wait = modes_entered.notified();
        tokio::pin!(me_wait);
        me_wait.as_mut().enable();
        let svc_a18 = mock_a18.service.clone();
        let lead_a18 = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-lead".into()), window_from_block: true, block: Some("blk-lead".into()), child: None };
        let send_task = tokio::spawn(async move {
            svc_a18.agent_op(&Request { op: "send".into(), args: vec!["worker".into(), "2 please continue".into(), "--enter".into(), "--json".into()], ..Default::default() }, &lead_a18).await
        });
        tokio::time::timeout(Duration::from_secs(5), me_wait).await.expect("A18 send must reach modes RPC");
        // Survey appears while `send`'s `modes` RPC is in flight and stays!
        *sc_a18.lock().unwrap() = claude_survey_screen();
        mock_a18.service.lock().live.get_mut(&entry.id).unwrap().survey = SurveyState::Stays;
        modes_release.notify_one();
        let a18_resp = tokio::time::timeout(Duration::from_secs(5), send_task).await.expect("A18 send task must complete").unwrap();
        assert!(!a18_resp.ok, "A18: send must refuse when survey appears during modes RPC: {a18_resp:?}");
        assert!(wr_a18.lock().unwrap().is_empty(), "A18: send must write ZERO bytes into the survey: {:?}", wr_a18.lock().unwrap());
    }

    /// A turn that spans a service's replacement still answers what it
    /// was given: the service that takes over tells its end as the end of
    /// the turn the one before wrote of. (It told it as answering nothing,
    /// so an `olo agent run` waiting across an upgrade said "unanswered"
    /// of an agent that had answered: ShiftUp's lead, BUG-49.)
    #[tokio::test]
    async fn a_turn_that_spans_a_handover_still_answers_what_it_was_given() {
        let rule = "─".repeat(60);
        let working = format!("✻ Thinking… (12s · esc to interrupt)\n{rule}\n❯ \n{rule}\n  esc to interrupt\n");
        let rested = format!("● The reading is in answer.md.\n{rule}\n❯ \n{rule}\n  ? for shortcuts\n");
        let screen = Arc::new(Mutex::new(working));
        let sc = screen.clone();
        let mock = spawn_mock_service(
            "turn-spans",
            Arc::new(move |_idx, method, _payload| {
                let (sc, method) = (sc.clone(), method.to_owned());
                Box::pin(async move {
                    match method.as_str() {
                        "session.list" => Ok(json!({ "sessions": [{ "session_id": "sess-1" }] })),
                        "session.view" => Ok(json!({ "session_id": "sess-1", "windows": [{ "window_id": "win-sa-w", "layers": [{ "blocks": [{ "block_id": "blk-sa-w" }] }] }] })),
                        "com.superlogical.terminal.format" => Ok(json!({ "content": sc.lock().unwrap().clone() })),
                        _ => Ok(json!({})),
                    }
                })
            }),
        )
        .await;
        let mut worker = test_entry("sa-w", "worker");
        worker.started_at = now_unix_ms() as i64 - 600_000;
        // (As the service before left it: at work on the turn that answers cursor 7.)
        {
            let mut st = mock.service.lock();
            st.reg.register(worker.clone());
        }
        let mut before = mock.service.event_of(&worker, SubagentLiveState::Working, Some("thinking".into()), "work".into());
        before.answers = Some(7);
        mock.service.record(before);

        mock.service.reconcile().await.unwrap();
        *screen.lock().unwrap() = rested;
        let until = tokio::time::Instant::now() + Duration::from_secs(20);
        let ended = loop {
            mock.service.lock().live.get_mut(&worker.id).unwrap().out_seq += 1;
            mock.service.transition(&worker.id).await;
            let last = mock.service.lock().log.last_state_of(&worker.id).cloned();
            match last {
                Some(ev) if matches!(ev.state, SubagentLiveState::Idle | SubagentLiveState::Done) => break ev,
                _ if tokio::time::Instant::now() >= until => panic!("its rest was never told: {last:?}"),
                _ => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        };
        assert_eq!(ended.answers, Some(7), "its end answers what its turn was given: {ended:?}");

        // What a service writes down for the one that takes over: each child's turn.
        mock.service.lock().live.get_mut(&worker.id).unwrap().answers = Some(9);
        mock.service.write_now().await.unwrap();
        let written: Value = serde_json::from_slice(&std::fs::read(&mock.service.paths.registry).unwrap()).unwrap();
        assert_eq!(written["turns"]["sa-w"], json!(9), "{}", written["turns"]);

        // Taken over from the registry's word (a child at work logs nothing until it
        // rests: nothing of it is in the log), and, from a service that wrote none,
        // by the cursor as it stood when the child was started.
        for (turns, expected) in [(Some(12u64), Some(12u64)), (None, Some(3))] {
            {
                let mut st = mock.service.lock();
                st.live.clear();
                st.sessions.clear();
                st.reg.entries.clear();
                st.reg.turns.clear();
                st.log = olo_rex_link::agents::SubagentEventLog::with_start_seq(0);
            }
            // (Three events of others, then the child started, then one more.)
            let other = test_entry("sa-o", "other");
            for i in 0..3 {
                mock.service.record(mock.service.event_of(&other, SubagentLiveState::Working, None, format!("w{i}")));
            }
            assert_eq!(mock.service.cursor(), 3);
            tokio::time::sleep(Duration::from_millis(5)).await;
            let mut started = test_entry("sa-w", "worker");
            started.started_at = now_unix_ms() as i64;
            tokio::time::sleep(Duration::from_millis(5)).await;
            mock.service.record(mock.service.event_of(&other, SubagentLiveState::Idle, None, "later".into()));
            {
                let mut st = mock.service.lock();
                st.reg.register(started.clone());
                if let Some(turn) = turns {
                    st.reg.turns.insert(started.id.clone(), turn);
                }
            }
            mock.service.reconcile().await.unwrap();
            assert_eq!(mock.service.lock().live.get(&started.id).and_then(|l| l.answers), expected, "written: {turns:?}");
        }
    }

    async fn codex_model_fixture(model: &str) -> (MockRex, NativeSubagent, Arc<Mutex<String>>, tokio::sync::watch::Receiver<String>) {
        let foot = Arc::new(Mutex::new(format!("{model} high")));
        let ft = foot.clone();
        let (rendered, shown) = tokio::sync::watch::channel(String::new());
        let mock = spawn_mock_service(
            "model-now",
            Arc::new(move |_idx, method, _payload| {
                let (ft, rendered, method) = (ft.clone(), rendered.clone(), method.to_owned());
                Box::pin(async move {
                    match method.as_str() {
                        "session.list" => Ok(json!({ "sessions": [{ "session_id": "sess-1" }] })),
                        "session.view" => Ok(json!({ "session_id": "sess-1", "windows": [{ "window_id": "win-sa-w", "layers": [{ "blocks": [{ "block_id": "blk-sa-w" }] }] }] })),
                        "com.superlogical.terminal.format" => {
                            let footer = ft.lock().unwrap().clone();
                            rendered.send_replace(footer.clone());
                            Ok(json!({ "content": format!("• Done.\n\n› Ask Codex to do anything\n\n  {footer} · ~/work · Context 91% left\n") }))
                        }
                        _ => Ok(json!({})),
                    }
                })
            }),
        )
        .await;
        let mut worker = test_entry("sa-w", "worker");
        worker.cli = olo_rex_link::agents::AgentCli::Codex;
        worker.model = model.to_owned();
        worker.effort = "high".to_owned();
        {
            let mut st = mock.service.lock();
            st.reg.register(worker.clone());
            st.live.insert(worker.id.clone(), Live::new());
        }
        (mock, worker, foot, shown)
    }

    #[tokio::test]
    async fn a_child_on_a_different_full_model_with_the_same_prefix_alerts_its_lead() {
        let lead = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-lead".into()), window_from_block: true, block: Some("block:blk-lead".into()), child: None };
        let status = Request { op: "status".into(), args: vec!["worker".into(), "--json".into()], ..Default::default() };
        for (started, displayed, changed) in [
            ("SoL", "gpt-6.2-sol", false),
            ("GPT-5.4-CODEX-MINI", "codex-mini", false),
            ("Codex-Mini", "gpt-5.4-codex-mini", false),
            ("gpt-5.4", "local-gpt-5.4", true),
            ("local-gpt-5.4", "gpt-5.4", true),
            ("GPT-5.4", "gpt-5.4", false),
            ("gpt-5.4", "gpt-5.4-codex", true),
            ("gpt-5.4-codex", "gpt-5.4", true),
        ] {
            let (mock, worker, foot, _shown) = codex_model_fixture(started).await;
            *foot.lock().unwrap() = format!("{displayed} high");
            let mut alerts = mock.service.told.subscribe();
            mock.service.transition(&worker.id).await;
            let told = mock.service.agent_op(&status, &lead).await;
            assert_eq!(told.data["model_now"], json!(displayed), "{told:?}");
            assert_eq!(told.data["model_changed"], json!(changed), "{started} to {displayed}");
            if changed {
                tokio::time::timeout(Duration::from_secs(2), alerts.recv()).await.expect("model notice").unwrap();
                let plain = mock.service.agent_op(&Request { op: "status".into(), args: vec!["worker".into()], ..Default::default() }, &lead).await;
                assert!(plain.stdout.contains(&format!("started with {started} (effort=high)")), "{plain:?}");
                let notices = mock.service.lock().log.after_seq(0).iter().filter(|e| e.event == olo_rex_link::agents::minder::ESCALATION).count();
                assert_eq!(notices, 1);
            }
        }
    }

    #[tokio::test]
    async fn claude_status_follows_the_banner_through_a_model_switch() {
        use olo_rex_link::agents::AgentCli;
        let target = MessageTarget::new(AgentCli::Claude, None).await;
        // Claude Code 2.1.358 updates the banner after confirmation, before its
        // next reply. The selected item in the menu is only a proposal.
        let header = |model: &str| format!("\n ▐▛███▛█   Claude Code v2.1.358\n▝▜██████▀  {model} · API Usage Billing\n ▝▝   ▝▝   ~/review\n");
        let before = header("Haiku 5.5");
        let after = header("Opus 5.6");
        let offer = "Switch model?\n  ❯ 1. Yes, switch to Opus 5.6\n    2. No, go back\n  enter to confirm · esc to cancel";
        let command = "❯ /model opus\n  ⎿  Set model to Opus 5.6 and saved as your default for new sessions";
        let footer = "────────────────────────\n❯ \n────────────────────────\n  private test";
        for (frame, expected) in [
            (json!({"content":format!("{before}\n● Done.\n{offer}")}), Some("Haiku 5.5")),
            (json!({"content":format!("{after}\n● Done.\n{command}\n{footer}")}), Some("Opus 5.6")),
            (json!({}), None),
            (json!({"content":format!("Claude Code v2.1.358\n           Haiku 5.5 · API Usage Billing\n ▐▛███▛█   ~/review\n{footer}")}), Some("Haiku 5.5")),
            (json!({"content":format!("● Here is the previous banner:\n{before}\n{command}\n{footer}")}), None),
        ] {
            *target.screen.lock().unwrap() = frame;
            target.mock.service.lock().live.get_mut("sa-w").unwrap().out_seq += 1;
            let status = target.ask("status", &["worker", "--json"]).await;
            assert!(status.ok, "{status:?}");
            assert_eq!(status.data["model_now"].as_str(), expected, "{status:?}");
            assert_eq!(status.data["model"], "sonnet");
            assert_eq!(status.data["effort"], "high");
            assert!(status.data["effort_now"].is_null());
            let plain = target.ask("status", &["worker"]).await;
            let first = plain.stdout.lines().next().unwrap();
            assert!(plain.ok && !first.contains("sonnet") && !first.contains("high"), "{plain:?}");
            assert_eq!(first.contains("claude ("), expected.is_some());
            assert!(expected.is_none_or(|name| first.contains(name)) && plain.stdout.contains("started with sonnet (effort=high)"), "{plain:?}");
        }
        assert!(target.writes.lock().unwrap().is_empty());
    }

    /// A Codex child that runs another model than it was started with is
    /// seen: `status` has what its own screen says it runs beside what it
    /// was started with, and its lead is told once, on its watch. One that
    /// runs what it was started with is told of nothing. (A builder
    /// started on one model was on another a day later and `status` still
    /// said the first: ShiftUp's lead, BUG-48.)
    #[tokio::test]
    async fn a_child_on_another_model_than_it_was_started_with_is_seen() {
        let (mock, worker, foot, mut shown) = codex_model_fixture("gpt-6.2-astra").await;
        let lead = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-lead".into()), window_from_block: true, block: Some("block:blk-lead".into()), child: None };
        let status = Request { op: "status".into(), args: vec!["worker".into(), "--json".into()], ..Default::default() };
        let told_of_models = |mock: &MockRex| {
            mock.service.lock().log.after_seq(0).iter().filter(|e| e.event == olo_rex_link::agents::minder::ESCALATION && e.summary.as_deref().is_some_and(|s| s.starts_with("Model changed"))).count()
        };

        // (As it was started.)
        mock.service.transition(&worker.id).await;
        let told = mock.service.agent_op(&status, &lead).await;
        assert_eq!((&told.data["model_now"], &told.data["effort_now"], &told.data["model_changed"]), (&json!("gpt-6.2-astra"), &json!("high"), &json!(false)), "{:?}", told.data);
        assert_eq!(told_of_models(&mock), 0);

        // (As Codex draws its foot while it starts: its name in capitals, no
        // effort named yet. No change, and nothing told.)
        *foot.lock().unwrap() = "GPT-6.2-Astra default".to_owned();
        mock.service.lock().live.get_mut(&worker.id).unwrap().out_seq += 1;
        mock.service.transition(&worker.id).await;
        let told = mock.service.agent_op(&status, &lead).await;
        assert_eq!(told.data["model_changed"], json!(false), "{:?}", told.data);
        assert_eq!(told_of_models(&mock), 0);

        // An effort change alone counts. This one disappears before the
        // second read, with no output event to report the reversion.
        let mut alerts = mock.service.told.subscribe();
        *foot.lock().unwrap() = "gpt-6.2-astra xhigh".to_owned();
        mock.service.lock().live.get_mut(&worker.id).unwrap().out_seq += 1;
        let told = mock.service.agent_op(&status, &lead).await;
        assert_eq!((&told.data["effort_now"], &told.data["model_changed"]), (&json!("xhigh"), &json!(true)));
        mock.service.transition(&worker.id).await;
        *foot.lock().unwrap() = "gpt-6.2-astra high".to_owned();
        tokio::time::timeout(Duration::from_secs(2), shown.wait_for(|s| s == "gpt-6.2-astra high")).await.expect("reread the footer").unwrap();

        // This time the new model and effort stay on screen.
        *foot.lock().unwrap() = "gpt-6.2-sol max".to_owned();
        mock.service.lock().live.get_mut(&worker.id).unwrap().out_seq += 1;
        mock.service.transition(&worker.id).await;
        assert_eq!(told_of_models(&mock), 0, "one frame is not yet a change to tell");
        // The tab stays quiet. Its lead should still receive the change.
        tokio::time::timeout(Duration::from_secs(2), alerts.recv()).await.expect("model change while quiet").unwrap();
        let told = mock.service.agent_op(&status, &lead).await;
        assert_eq!(
            (&told.data["model"], &told.data["model_now"], &told.data["effort_now"], &told.data["model_changed"]),
            (&json!("gpt-6.2-astra"), &json!("gpt-6.2-sol"), &json!("max"), &json!(true)),
            "{:?}",
            told.data
        );
        let said = mock.service.lock().log.after_seq(0).iter().find(|e| e.event == olo_rex_link::agents::minder::ESCALATION).and_then(|e| e.summary.clone()).unwrap_or_default();
        assert!(said.contains("now runs gpt-6.2-sol at max") && said.contains("started as gpt-6.2-astra at high"), "{said}");
        let plain = mock.service.agent_op(&Request { op: "status".into(), args: vec!["worker".into()], ..Default::default() }, &lead).await;
        assert!(plain.stdout.lines().next().is_some_and(|s| s.contains("gpt-6.2-sol") && s.contains("max")), "{plain:?}");
        // (Told once: the same foot again says nothing more.)
        mock.service.lock().live.get_mut(&worker.id).unwrap().out_seq += 1;
        mock.service.transition(&worker.id).await;
        assert_eq!(told_of_models(&mock), 1);
    }

    /// Codex 0.180 shows a normal input field after a capacity notice.
    /// The /model menus take Return until the field reappears.
    #[tokio::test]
    async fn a_message_cannot_choose_a_model_or_reasoning_level_for_codex() {
        use olo_rex_link::agents::AgentCli;
        let notice = "› Check the task.\n■ Selected model is at capacity. Please try a different model.";
        for picker in [
            "  Select Model and Effort\n  1. First\n› 2. Second (current)\n  3. Third\n↓\n  enter select · esc back",
            "  Select Reasoning Level for a\n  long model name\n› 1. Low (default)\n  2. Medium\n  3. High\n  enter session · esc back",
            "  Advanced Reasoning\n  ⚠ Consumes usage limits faster\n› 1. Max\n  2. Ultra\n  enter session · esc back",
        ] {
            let target = MessageTarget::new(AgentCli::Codex, None).await;
            let menu = format!("{notice}\n\n{picker}\n");
            let ready = format!("{menu}────────────────────────\n› Ask Codex to do anything\n────────────────────────\n  gpt-5.4 default · ~/review");
            assert!(olo_agent_screen::at_prompt(olo_agent_screen::Agent::Codex, &ready));
            assert!(olo_agent_screen::parse_question(olo_agent_screen::Agent::Codex, &ready).is_none());
            *target.screen.lock().unwrap() = json!({"content": menu});
            let status = target.ask("status", &["worker", "--json"]).await;
            let sent = target.ask("send", &["worker", "--text", "2 tasks left", "--paste", "--enter", "--json"]).await;
            let writes = target.writes.lock().unwrap();
            assert!(!sent.ok && writes.is_empty(), "{sent:?} {writes:?}");
            assert_eq!(status.data["state"], "waiting_question", "{:?}", status.data);
        }
    }

    /// A message is never typed into Codex's menu over a slow response:
    /// its Return would choose the answer the mark stands on ("Retry with a
    /// faster model": an agent's model changed by a message). The child is
    /// told as standing on it, with what Return would choose, and `send`
    /// with text refuses and writes nothing. (ShiftUp's lead, BUG-47.)
    #[tokio::test]
    async fn a_message_is_not_typed_into_codexs_wait_menu() {
        let menu = "\
• Working (4m 02s • esc to interrupt)

  Giving this request a little extra thought. If you'd rather not wait, retry with a faster model.

› 1. Retry with a faster model
  2. Dismiss and keep waiting
  3. Learn more

  No action is required. Codex will keep waiting, and this menu will close when the response is ready.
";
        let writes = Arc::new(Mutex::new(Vec::<String>::new()));
        let wr = writes.clone();
        let mock = spawn_mock_service(
            "wait-menu",
            Arc::new(move |_idx, method, payload| {
                let wr = wr.clone();
                let (method, payload) = (method.to_owned(), payload.clone());
                Box::pin(async move {
                    match method.as_str() {
                        "session.list" => Ok(json!({ "sessions": [{ "session_id": "sess-1" }] })),
                        "session.view" => Ok(json!({ "session_id": "sess-1", "windows": [{ "window_id": "win-sa-w", "layers": [{ "blocks": [{ "block_id": "blk-sa-w" }] }] }] })),
                        "com.superlogical.terminal.modes" => Ok(json!({ "modes": [{ "name": "bracketed_paste", "set": true }] })),
                        "com.superlogical.terminal.format" => Ok(json!({ "content": menu })),
                        "com.superlogical.terminal.write" => {
                            wr.lock().unwrap().push(payload["args"]["data"].as_str().unwrap_or_default().to_owned());
                            Ok(json!({}))
                        }
                        _ => Ok(json!({})),
                    }
                })
            }),
        )
        .await;
        let mut worker = test_entry("sa-w", "worker");
        worker.cli = olo_rex_link::agents::AgentCli::Codex;
        {
            let mut st = mock.service.lock();
            st.reg.register(worker.clone());
            st.live.insert(worker.id.clone(), Live::new());
        }
        let lead = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-lead".into()), window_from_block: true, block: Some("block:blk-lead".into()), child: None };
        let ask = |op: &str, args: &[&str]| Request { op: op.into(), args: args.iter().map(|a| (*a).to_owned()).collect(), ..Default::default() };

        let told = mock.service.agent_op(&ask("status", &["worker", "--json"]), &lead).await;
        assert_eq!(told.data["state"], json!("waiting_question"), "{:?}", told.data);
        assert!(told.data["summary"].as_str().is_some_and(|s| s.contains("Return would choose \"Retry with a faster model\"")), "{:?}", told.data["summary"]);

        let sent = mock.service.agent_op(&ask("send", &["worker", "--text", "Rebase onto main first.", "--paste", "--enter", "--json"]), &lead).await;
        assert!(!sent.ok && sent.stderr.contains("refusing to type text"), "{sent:?}");
        assert_eq!(*writes.lock().unwrap(), Vec::<String>::new(), "nothing reaches its terminal");
    }

    /// A Codex that asks questions while it works folds them under its
    /// queue ("? 2 questions", "shift+← to answer") and works on. Its
    /// status line still stood over them, so the child was `working` and
    /// nobody was told: two questions of a builder's stood ten minutes
    /// (the ShiftUp lead, 2026-12-02, CODEX-QUEUED-Q). The child stands
    /// on a question, said with the key that opens them; text is not
    /// typed at it (its field there is the main one: an "answer" typed
    /// would be a message queued); the key is, and the question it opens
    /// is then the one said, in its own words.
    #[tokio::test]
    async fn codexs_questions_asked_while_it_works_are_told() {
        // (Its thirty seconds counting down beside the count, a second a look.)
        let folded = |looks: usize| {
            format!(
                "• Working (4m 02s • esc to interrupt)\n\n• Queued follow-up inputs\n  ? 2 questions · {}s\n    shift+← to answer\n\n› Ask Codex to do anything\n\n  gpt-6.2-sol max · 62% left\n",
                20usize.saturating_sub(looks).max(1)
            )
        };
        const OPEN: &str = "• Working (4m 03s • esc to interrupt)\n\n• Queued follow-up inputs\n\n  1 of 2\n\n  Rebase onto main first?\n\n  › 1. Yes\n    2. Other\n\n  enter submit   ctrl+] skip   shift+→ main prompt   shift+← next question\n";
        let writes = Arc::new(Mutex::new(Vec::<String>::new()));
        let wr = writes.clone();
        let looks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mock = spawn_mock_service(
            "queued-questions",
            Arc::new(move |_idx, method, payload| {
                let (wr, looks) = (wr.clone(), looks.clone());
                let (method, payload) = (method.to_owned(), payload.clone());
                Box::pin(async move {
                    match method.as_str() {
                        "session.list" => Ok(json!({ "sessions": [{ "session_id": "sess-1" }] })),
                        "session.view" => Ok(json!({ "session_id": "sess-1", "windows": [{ "window_id": "win-sa-w", "layers": [{ "blocks": [{ "block_id": "blk-sa-w" }] }] }] })),
                        "com.superlogical.terminal.modes" => Ok(json!({ "modes": [{ "name": "bracketed_paste", "set": true }] })),
                        // (Codex opens them at Shift+Left, as a terminal sends it.)
                        "com.superlogical.terminal.format" if wr.lock().unwrap().iter().any(|w| w.contains("\x1b[1;2D")) => Ok(json!({ "content": OPEN })),
                        "com.superlogical.terminal.format" => Ok(json!({ "content": folded(looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst)) })),
                        "com.superlogical.terminal.write" => {
                            wr.lock().unwrap().push(payload["args"]["data"].as_str().unwrap_or_default().to_owned());
                            Ok(json!({}))
                        }
                        _ => Ok(json!({})),
                    }
                })
            }),
        )
        .await;
        let mut worker = test_entry("sa-w", "worker");
        worker.cli = olo_rex_link::agents::AgentCli::Codex;
        {
            let mut st = mock.service.lock();
            st.reg.register(worker.clone());
            st.live.insert(worker.id.clone(), Live::new());
        }
        let lead = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-lead".into()), window_from_block: true, block: Some("block:blk-lead".into()), child: None };
        let ask = |op: &str, args: &[&str]| Request { op: op.into(), args: args.iter().map(|a| (*a).to_owned()).collect(), ..Default::default() };

        // Told on the watch; and once, not again as its seconds count down.
        let watch = |since: u64, secs: &str| ask("watch", &["worker", "--since", &since.to_string(), "--on", "question", "--timeout", secs, "--json"]);
        mock.service.transition(&worker.id).await;
        let told = mock.service.agent_op(&watch(0, "5"), &lead).await;
        assert!(told.ok && told.data["summary"].as_str().is_some_and(|s| s.starts_with("2 questions wait") && s.contains("Shift+Left opens them")), "{told:?}");
        mock.service.lock().live.get_mut(&worker.id).unwrap().out_seq += 1;
        mock.service.transition(&worker.id).await;
        let again = mock.service.agent_op(&watch(told.data["cursor"].as_u64().expect("the event's cursor"), "1"), &lead).await;
        assert!(!again.ok && again.code == 124, "{again:?}");

        let told = mock.service.agent_op(&ask("status", &["worker", "--json"]), &lead).await;
        assert_eq!(told.data["state"], json!("waiting_question"), "{:?}", told.data);
        assert!(told.data["summary"].as_str().is_some_and(|s| s.starts_with("2 questions wait")), "{:?}", told.data["summary"]);

        let typed = mock.service.agent_op(&ask("send", &["worker", "--text", "Yes, rebase.", "--paste", "--enter", "--json"]), &lead).await;
        assert!(!typed.ok && typed.stderr.contains("refusing to type text"), "{typed:?}");
        assert_eq!(*writes.lock().unwrap(), Vec::<String>::new(), "nothing reaches its terminal");

        let opened = mock.service.agent_op(&ask("send", &["worker", "--key", "Shift+Left", "--json"]), &lead).await;
        assert!(opened.ok, "{opened:?}");
        assert!(writes.lock().unwrap().iter().any(|w| w.contains("\x1b[1;2D")), "{:?} {opened:?}", writes.lock().unwrap());
        // (Codex draws the first of them: its terminal wrote.)
        mock.service.lock().live.get_mut(&worker.id).unwrap().out_seq += 1;
        let told = mock.service.agent_op(&ask("status", &["worker", "--json"]), &lead).await;
        assert_eq!(
            (told.data["state"].as_str(), told.data["summary"].as_str()),
            (Some("waiting_question"), Some("Rebase onto main first? [one of 2 questions Codex asks while it works]")),
            "{:?}",
            told.data
        );
    }

    /// A service that starts over children still running keeps each one
    /// whose session the server still lists, whatever one request says: a
    /// view, or an attach, answered "no such session" for a listed session
    /// proves nothing, and ended every running child of it (their leads
    /// could no longer watch or answer them). A session the list no longer
    /// holds is gone, and its child with it. (Astra, BUG-17.)
    #[tokio::test]
    async fn a_running_child_outlives_an_error_that_proves_nothing() {
        // What the server answers: (the sessions it lists, its view of sess-1 refused, its attach refused).
        let says = Arc::new(Mutex::new((true, false, false)));
        let sy = says.clone();
        let mock = spawn_mock_service(
            "keeps-child",
            Arc::new(move |_idx, method, _payload| {
                let (listed, view_refused, attach_refused) = *sy.lock().unwrap();
                let method = method.to_owned();
                Box::pin(async move {
                    let missing = || Err(("session_not_found", "no such session".to_owned()));
                    match method.as_str() {
                        "session.list" if listed => Ok(json!({ "sessions": [{ "session_id": "sess-1" }] })),
                        "session.list" => Ok(json!({ "sessions": [] })),
                        "session.view" if view_refused || !listed => missing(),
                        "session.view" => Ok(json!({ "session_id": "sess-1", "windows": [{ "window_id": "win-sa-w", "layers": [{ "blocks": [{ "block_id": "blk-sa-w" }] }] }] })),
                        "session.attach" if attach_refused || !listed => missing(),
                        "com.superlogical.terminal.format" => Ok(json!({ "content": "● Working…\n" })),
                        _ => Ok(json!({})),
                    }
                })
            }),
        )
        .await;
        let worker = test_entry("sa-w", "worker");
        let running = |mock: &MockRex| mock.service.lock().reg.entries.iter().any(|e| e.id == "sa-w" && e.exited_at.is_none());
        for (what, now) in [("its view refused", (true, true, false)), ("its attach refused", (true, false, true))] {
            *says.lock().unwrap() = now;
            {
                let mut st = mock.service.lock();
                st.reg.entries.clear();
                st.live.clear();
                st.sessions.clear();
                st.reg.register(worker.clone());
            }
            mock.service.reconcile().await.unwrap();
            assert!(running(&mock), "a listed session, {what}: its child still runs");
            // (And its watcher, which meets the same answer, ends it no more than the start did.)
            tokio::time::sleep(Duration::from_millis(700)).await;
            assert!(running(&mock), "a listed session, {what}: its watcher leaves it running");
        }
        *says.lock().unwrap() = (false, false, false);
        {
            let mut st = mock.service.lock();
            st.reg.entries.clear();
            st.live.clear();
            st.sessions.clear();
            st.reg.register(worker.clone());
        }
        mock.service.reconcile().await.unwrap();
        assert!(!running(&mock), "a session the list no longer holds: its child has ended");
    }

    /// A new tab's reply that names a window and no pane of it: the tab is
    /// closed again only where this request certainly made it. A reply
    /// naming the lead's own tab (or any the session had) closes nothing and
    /// says so: it had the lead's tab closed under it. (Astra, BUG-14.)
    #[tokio::test]
    async fn a_reply_naming_a_tab_that_was_there_closes_nothing() {
        let named = Arc::new(Mutex::new(json!({})));
        let closed = Arc::new(Mutex::new(Vec::<String>::new()));
        let (nm, cl) = (named.clone(), closed.clone());
        let mock = spawn_mock_service(
            "partial-reply",
            Arc::new(move |_idx, method, payload| {
                let (nm, cl) = (nm.clone(), cl.clone());
                let (method, payload) = (method.to_owned(), payload.clone());
                Box::pin(async move {
                    match method.as_str() {
                        "session.list" => Ok(json!({ "sessions": [{ "session_id": "sess-1" }] })),
                        "session.view" => Ok(json!({ "session_id": "sess-1", "windows": [
                            { "window_id": "win-lead", "layers": [{ "blocks": [{ "block_id": "block:blk-lead" }] }] },
                            { "window_id": "win-other", "layers": [{ "blocks": [{ "block_id": "blk-other" }] }] },
                        ] })),
                        // Missing window and pane IDs are supplied by each case.
                        "session.new_window" => Ok(nm.lock().unwrap().clone()),
                        "session.close_window" => {
                            cl.lock().unwrap().push(payload["window_id"].as_str().unwrap_or_default().to_owned());
                            Ok(json!({}))
                        }
                        _ => Ok(json!({})),
                    }
                })
            }),
        )
        .await;
        let lead = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-lead".into()), window_from_block: true, block: Some("block:blk-lead".into()), child: None };
        let run = |name: &str| Request { op: "start".into(), args: ["--command", "--name", name, "--json", "--", "true"].iter().map(|a| (*a).to_owned()).collect(), ..Default::default() };

        for reply in [json!({"window_id":"", "block_ids":["block:worker"]}), json!({"window_id":"", "block_ids":[]}), json!({"window_id":"  ", "block_ids":["block:worker"]})] {
            *named.lock().unwrap() = reply;
            let answer = mock.service.agent_op(&run("probe"), &lead).await;
            assert!(!answer.ok && mock.service.lock().reg.entries.is_empty(), "registered an unnamed tab: {answer:?}");
            assert!(closed.lock().unwrap().is_empty(), "tried to close an unnamed tab");
        }
        for (there, panes) in [("win-lead", json!([])), ("win-other", json!([])), ("win-lead", json!([""])), ("win-other", json!(["  "]))] {
            *named.lock().unwrap() = json!({"window_id": there, "block_ids": panes});
            let answer = mock.service.agent_op(&run("probe"), &lead).await;
            assert!(!answer.ok && answer.stderr.contains(there) && answer.stderr.contains("nothing was closed"), "{answer:?}");
            assert_eq!(*closed.lock().unwrap(), Vec::<String>::new(), "a tab that was there before ({there}) is never closed");
        }
        // (One this request made, which the session didn't have: closed again.)
        *named.lock().unwrap() = json!({"window_id": "win-new", "block_ids":[]});
        let answer = mock.service.agent_op(&run("probe"), &lead).await;
        assert!(!answer.ok && answer.stderr.contains("closed again"), "{answer:?}");
        assert_eq!(*closed.lock().unwrap(), vec!["win-new".to_owned()]);
        assert!(mock.service.lock().reg.entries.is_empty(), "nothing was started");
    }

    #[tokio::test]
    async fn a_lost_creation_reply_can_only_recover_the_same_tab_on_the_same_connection() {
        for (revision, fault) in [(26, DROP_REPLY), (26, "slow"), (26, "late refusal"), (26, "late refusal then silence"), (26, "both"), (25, DROP_REPLY), (26, CLOSE_WITHOUT_REPLY), (26, "refused")] {
            let creates = Arc::new(Mutex::new(Vec::<Value>::new()));
            let seen = creates.clone();
            let continued = Arc::new(Notify::new());
            let refused = Arc::new(Notify::new());
            let late_refusal = matches!(fault, "late refusal" | "late refusal then silence");
            let closes = Arc::new(AtomicUsize::new(0));
            let closed = closes.clone();
            let mock = spawn_mock_revision(
                "lost-window",
                Some(revision),
                Arc::new(move |_, method, payload| {
                    let mut wait = None;
                    let mut signal = None;
                    let result = match method {
                        "session.new_window" => {
                            let mut requests = seen.lock().unwrap();
                            let key = payload["idempotency_key"].as_str().filter(|k| !k.is_empty());
                            let earlier = key.and_then(|k| requests.iter().position(|p| p["idempotency_key"] == k));
                            requests.push(payload.clone());
                            // Rex opened the tab but its response did not arrive.
                            // A request without its original key opens another.
                            if late_refusal && requests.len() == 1 {
                                wait = Some(continued.clone());
                                signal = Some(refused.clone());
                                Err(("busy", "private window refusal".into()))
                            } else if late_refusal && requests.len() == 2 {
                                continued.notify_one();
                                wait = Some(refused.clone());
                                if fault == "late refusal" {
                                    Ok(json!({"window_id":"win-0","block_ids":["block:worker-0"],"revision":8}))
                                } else {
                                    Err((DROP_REPLY, String::new()))
                                }
                            } else if fault == "slow" && requests.len() == 1 {
                                wait = Some(continued.clone());
                                Ok(json!({"window_id":"win-0","block_ids":["block:worker-0"],"revision":8}))
                            } else if fault == "slow" && requests.len() == 2 {
                                continued.notify_one();
                                Err(("busy", "the first request is still completing".into()))
                            } else if fault == "both" {
                                Err((DROP_REPLY, String::new()))
                            } else if requests.len() == 1 {
                                Err((fault, "private window refusal".into()))
                            } else {
                                let n = earlier.unwrap_or(requests.len() - 1);
                                Ok(json!({"window_id":format!("win-{n}"),"block_ids":[format!("block:worker-{n}")],"revision":8}))
                            }
                        }
                        "session.close_window" => {
                            closed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            Ok(json!({}))
                        }
                        "session.view" => Ok(json!({"session_id":"sess-1","windows":[
                            {"window_id":"win-lead","layers":[{"blocks":[{"block_id":"block:lead"}]}]},
                            {"window_id":"unrelated","label":"worker","layers":[{"blocks":[{"block_id":"block:other"}]}]}
                        ]})),
                        _ => Ok(json!({})),
                    };
                    Box::pin(async move {
                        if let Some(continued) = wait {
                            tokio::time::timeout(Duration::from_secs(2), continued.notified()).await.expect("the other keyed request");
                        }
                        if let Some(signal) = signal {
                            signal.notify_one();
                        }
                        result
                    })
                }),
            )
            .await;
            let service = &mock.service;
            let lead = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-lead".into()), window_from_block: true, block: Some("block:lead".into()), child: None };
            let start = |name: &str| Request { op: "start".into(), args: ["--command", "--name", name, "--", "private-worker"].map(str::to_owned).to_vec(), ..Default::default() };
            let result = tokio::time::timeout(Duration::from_secs(4), service.agent_op(&start("worker"), &lead)).await.expect("bounded tab creation");
            if revision == 26 && matches!(fault, DROP_REPLY | "slow" | "late refusal") {
                assert!(result.ok && result.data["window_id"] == "win-0" && result.data["block_id"] == "block:worker-0", "{result:?}");
                let saved = SubagentRegistry::read_from(&service.paths.registry).unwrap();
                assert_eq!(saved.entries.len(), 1);
                assert_eq!(saved.entries[0].id, result.data["id"]);
                let another = service.agent_op(&start("second"), &lead).await;
                assert!(another.ok && another.data["window_id"] == "win-2", "{another:?}");
                let sent = creates.lock().unwrap();
                assert_eq!(sent.len(), 3);
                assert_eq!(sent[0], sent[1]);
                assert_ne!(sent[2]["idempotency_key"], sent[0]["idempotency_key"]);
            } else {
                assert!(!result.ok && service.lock().reg.entries.is_empty(), "{result:?}");
                let sent = creates.lock().unwrap();
                assert_eq!(sent.len(), if fault == "both" || late_refusal { 2 } else { 1 }, "an uncertain or refused launch was replayed");
                if fault == "both" || late_refusal {
                    assert_eq!(sent[0], sent[1]);
                    assert_ne!(result.code, 75, "an ambiguous start must not invite an automatic retry");
                    assert!(!result.stderr.contains("private window refusal"), "an unanswered start was reported as a refusal: {result:?}");
                }
                if revision < 26 {
                    assert!(sent[0].get("idempotency_key").is_none());
                }
            }
            assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0, "a creation failure closed another tab");
        }
    }

    #[tokio::test]
    async fn two_missing_replies_need_the_creating_client_and_the_next_session_revision() {
        for fault in [
            "none",
            "unsent",
            "expired repeat",
            "expired timeout",
            "another creator",
            "moved",
            "no event",
            "new owner",
            "other attachment",
            "lost revision",
            "disconnect",
            "overlap",
            "abandoned",
            "earlier timeout",
            "server timeout",
        ] {
            let expired = matches!(fault, "expired repeat" | "expired timeout");
            let queued = Arc::new(Notify::new());
            let competing = expired || matches!(fault, "overlap" | "abandoned" | "earlier timeout" | "server timeout");
            let opened = Arc::new(Notify::new());
            let sent = Arc::new(Mutex::new(Vec::<Value>::new()));
            let closes = Arc::new(AtomicUsize::new(0));
            let mut mock = spawn_mock_revision(
                "creation-events",
                Some(26),
                Arc::new({
                    let (opened, sent, closes) = (opened.clone(), sent.clone(), closes.clone());
                    let queued = queued.clone();
                    move |_, method, payload| {
                        let mut wait = None;
                        let result = match method {
                            "session.attach" => Ok(json!({ "client_id": if fault == "other attachment" { "client:other" } else { "client:service" } })),
                            "session.new_window" => {
                                let mut requests = sent.lock().unwrap();
                                if expired && requests.is_empty() {
                                    requests.push(payload.clone());
                                    wait = Some(queued.clone());
                                    let code = if fault == "expired repeat" { "bad_request" } else { "timeout" };
                                    Err((code, "first request refused".into()))
                                } else {
                                    if requests.iter().all(|old| old["idempotency_key"] != payload["idempotency_key"]) {
                                        opened.notify_one();
                                    }
                                    requests.push(payload.clone());
                                    if fault == "server timeout" && requests.len() == 1 { Err(("timeout", "the first tab is still opening".into())) } else { Err((DROP_REPLY, String::new())) }
                                }
                            }
                            "session.close_window" => {
                                closes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                Ok(json!({}))
                            }
                            "session.view" => {
                                let mut view = json!({"session_id":"sess-1","revision":7,"windows":[
                                    {"window_id":"win-lead","layers":[{"blocks":[{"block_id":"block:lead"}]}]},
                                    {"window_id":"unrelated","label":"worker","layers":[{"blocks":[{"block_id":"block:other"}]}]}
                                ]});
                                let requests = sent.lock().unwrap();
                                if requests.first().is_some_and(|first| !competing || requests.iter().any(|r| r["idempotency_key"] != first["idempotency_key"])) {
                                    view["revision"] = json!(if fault == "moved" { 9 } else { 8 });
                                    let owner = if fault == "new owner" { "client:other" } else { "client:service" };
                                    view["windows"].as_array_mut().unwrap().push(json!({
                                        "window_id":"win-new","label":"worker","layers":[{"blocks":[
                                            {"block_id":"block:new","flavor":"com.superlogical.terminal.shell","owner":owner}
                                        ]}]
                                    }));
                                }
                                Ok(view)
                            }
                            _ => Ok(json!({})),
                        };
                        Box::pin(async move {
                            if let Some(queued) = wait {
                                tokio::time::timeout(Duration::from_secs(2), queued.notified()).await.expect("the queued creation repeat");
                            }
                            result
                        })
                    }
                }),
            )
            .await;
            if expired {
                Arc::get_mut(&mut Arc::get_mut(&mut mock.service).unwrap().rex).unwrap().expire_next_repeat(queued);
            }
            let service = &mock.service;
            let lead = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-lead".into()), window_from_block: true, block: Some("block:lead".into()), child: None };
            let start = |name: &str| Request { op: "start".into(), args: ["--command", "--name", name, "--title", "worker", "--", "private-worker"].map(str::to_owned).to_vec(), ..Default::default() };
            let events = async {
                opened.notified().await;
                let event = |kind: &str, payload| Event::Session { session: "sess-1".into(), kind: kind.into(), payload };
                let owner = if fault == "another creator" { "client:other" } else { "client:service" };
                if fault != "no event" {
                    service.on_event(event("block_owner_changed", json!({"reason":"create","block_id":"block:new","owner":owner}))).await;
                }
                service.on_event(event("window_created", json!({"window_id":"win-new","label":"worker"}))).await;
                if fault != "lost revision" {
                    service.on_event(event("session_view_changed", json!({"revision":8}))).await;
                }
                if fault == "disconnect" {
                    service.on_event(event("client_disconnected", json!({"client_id":"client:service"}))).await;
                }
            };
            let (reply, ()) = tokio::time::timeout(Duration::from_secs(4), async {
                // The first task's creation can arrive while the second task
                // waits. They use the same command, title, owner and session.
                let first = start("first");
                let earlier = if fault == "unsent" {
                    // The command fits a service request but exceeds Rex's 1 MiB limit.
                    // It cannot account for the next window on this connection.
                    let mut large = start("large");
                    large.args.extend(std::iter::repeat_n("x".repeat(64 * 1024), 16));
                    let refused = service.agent_op(&large, &lead).await;
                    assert!(!refused.ok && refused.code != 75 && sent.lock().unwrap().is_empty(), "{refused:?}");
                    None
                } else if expired {
                    // Only the original reached Rex. A refusal rules out an
                    // earlier tab. A server timeout still leaves it possible.
                    let reply = service.agent_op(&first, &lead).await;
                    assert!(!reply.ok && reply.code != 75 && sent.lock().unwrap().len() == 1, "{reply:?}");
                    assert_eq!(reply.stderr.contains("first request refused"), fault == "expired repeat", "{reply:?}");
                    None
                } else if fault == "server timeout" {
                    let reply = service.agent_op(&first, &lead).await;
                    assert!(!reply.ok && reply.code != 75, "{reply:?}");
                    opened.notified().await;
                    None
                } else if competing {
                    let mut task = Box::pin(service.agent_op(&first, &lead));
                    tokio::select! {
                        _ = opened.notified() => {}
                        response = &mut task => panic!("the first launch never reached Rex: {response:?}"),
                    }
                    match fault {
                        "overlap" => Some(task),
                        "earlier timeout" => {
                            assert!(!task.await.ok);
                            None
                        }
                        _ => None, // Drop the pending call after Rex received it.
                    }
                } else {
                    None
                };
                let next = start("worker");
                let requests = async {
                    let pending = service.agent_op(&next, &lead);
                    if let Some(first) = earlier {
                        let (a, b) = tokio::join!(first, pending);
                        assert!(!a.ok && a.code != 75, "{a:?}");
                        b
                    } else {
                        pending.await
                    }
                };
                tokio::join!(requests, events)
            })
            .await
            .expect("bounded tab recovery");
            let requests = sent.lock().unwrap();
            let mut batches = HashMap::<&str, Vec<&Value>>::new();
            for request in requests.iter() {
                batches.entry(request["idempotency_key"].as_str().unwrap()).or_default().push(request);
            }
            assert_eq!(batches.len(), if competing { 2 } else { 1 });
            for batch in batches.values() {
                if (expired || matches!(fault, "abandoned" | "server timeout")) && batch[0] == &requests[0] && batch.len() == 1 {
                    continue;
                }
                assert_eq!(batch.len(), 2, "{fault}: recovery may only read the inventory");
                assert_eq!(batch[0], batch[1]);
            }
            assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
            if matches!(fault, "none" | "unsent" | "expired repeat") {
                assert!(reply.ok && reply.data["window_id"] == "win-new" && reply.data["block_id"] == "block:new", "{reply:?}");
                let saved = SubagentRegistry::read_from(&service.paths.registry).unwrap();
                assert_eq!(saved.entries.len(), 1);
                assert_eq!(saved.entries[0].id, reply.data["id"]);
                assert_eq!(saved.entries[0].created_rev, 8);
            } else {
                assert!(!reply.ok && reply.code != 75 && service.lock().reg.entries.is_empty(), "{fault}: {reply:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_start_open_at_shutdown_survives_the_last_registry_save() {
        for (gate, registered) in [("session.attach", false), ("session.disown_block", false), ("com.superlogical.terminal.size", false), ("session.attach", true)] {
            let reached = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let created = Arc::new(AtomicUsize::new(0));
            let mock = spawn_mock_service(
                "drain-start",
                Arc::new({
                    let (reached, release, created) = (reached.clone(), release.clone(), created.clone());
                    move |_, method, _| {
                        let (reached, release) = (reached.clone(), release.clone());
                        let stopping = method == gate;
                        let result = if method == "session.new_window" {
                            created.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            json!({"window_id":"win-created","block_ids":["block:worker"],"revision":8})
                        } else {
                            json!({})
                        };
                        Box::pin(async move {
                            if stopping {
                                reached.notify_one();
                                tokio::time::timeout(Duration::from_secs(5), release.notified()).await.expect("resume the private start");
                            }
                            Ok(result)
                        })
                    }
                }),
            )
            .await;
            let service = &mock.service;
            let mut sess = Sess { fresh: true, ..Sess::default() };
            sess.windows.insert("win-lead".into());
            sess.blocks.insert("block:lead".into(), "win-lead".into());
            service.lock().sessions.insert("sess-1".into(), sess);
            let lead = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-lead".into()), window_from_block: true, block: Some("block:lead".into()), child: None };
            let request = Request { op: "start".into(), args: ["--command", "--name", "worker", "--desktop", "inherit", "--", "private-worker"].map(str::to_owned).to_vec(), ..Default::default() };
            let run = service.agent_op(&request, &lead);
            tokio::pin!(run);
            tokio::select! {
                result = &mut run => panic!("start ended before {gate}: {result:?}"),
                _ = reached.notified() => {},
                _ = tokio::time::sleep(Duration::from_secs(3)) => panic!("start never reached {gate}"),
            }
            let saved = || SubagentRegistry::read_from(&service.paths.registry).unwrap().entries;
            service.write_now().await.unwrap();
            assert!(saved().is_empty(), "an ordinary save published an uncommitted start");
            {
                let mut st = service.lock();
                st.retiring = true;
                st.ending = true;
            }
            if gate == "com.superlogical.terminal.size" {
                release.notify_one();
                let result = tokio::time::timeout(Duration::from_secs(3), run).await.expect("the admitted start must finish");
                assert!(saved().is_empty() && !result.ok && created.load(std::sync::atomic::Ordering::SeqCst) == 0, "{result:?}");
                continue;
            }
            let id = service.lock().reserved_ids.iter().next().cloned().unwrap();
            let mut known = test_entry("sa-known", "already registered");
            known.window_id = "win-created".into();
            known.block_id = "block:worker".into();
            known.desktop_policy = olo_rex_link::agents::DesktopPolicy::Inherit;
            let approval = service.leave_file(&id);
            std::fs::create_dir_all(approval.parent().unwrap()).unwrap();
            if registered {
                service.lock().reg.register(known.clone());
            } else {
                std::fs::write(&approval, "^one pattern\n").unwrap();
            }
            let busy = (gate == "session.disown_block").then(|| service.leave_lock(&id).try_lock_owned().unwrap());
            // The drain expired while this RPC was still waiting. Save what
            // the next service can recover before letting the RPC finish.
            service.lock().frozen = true;
            service.final_save().await.unwrap();
            let recovered = saved();
            if busy.is_some() {
                // Even a writer that finishes after the final save must
                // leave the recovered tab without approval authority.
                std::fs::write(&approval, "^updated pattern\n").unwrap();
            }
            release.notify_one();
            let result = tokio::time::timeout(Duration::from_secs(3), run).await.expect("the admitted start must finish");
            assert!(!result.ok, "an interrupted activation reported success");
            if registered {
                assert_eq!(recovered, vec![known], "an unfinished start replaced an existing record");
            } else {
                assert_eq!(recovered.len(), 1, "{gate} left a running tab without a registry record");
                let worker = &recovered[0];
                assert_eq!(worker.name.as_deref(), Some("worker"));
                assert_eq!((&*worker.window_id, &*worker.block_id, &*worker.parent_window_id), ("win-created", "block:worker", "win-lead"));
                assert_eq!(worker.desktop_policy, olo_rex_link::agents::DesktopPolicy::None);
                assert_eq!(worker.id == id, busy.is_none());
                assert!(!worker.is_minder() && worker.minded_by.is_none() && service.leave_of(&worker.id).is_none());
            }
            let _ = service.write_now().await;
            assert_eq!(saved(), recovered, "a late reply or save changed the final registry");
        }
    }

    /// What a lead is told of a child that stands on a box: the whole box.
    /// Codex's box for a command that leaves its sandbox, its reason wrapped
    /// in a pane narrower than it, is an approval with its command, and
    /// `status`'s tail has every row of it (its last 8 rows had cut the
    /// command off). A box that can't be read whole (its other answers not
    /// drawn) says what it asks, with the same rows: it was "dialog
    /// redrawing" for as long as it stood, and whoever was told of it
    /// couldn't see what to answer. (ShiftUp's lead, BUG-45.)
    #[tokio::test]
    async fn a_box_is_told_whole_and_an_unread_one_says_what_it_asks() {
        let read = "\
• Ran scripts/standup.sh
  └ saved /var/tmp/boards/b10.json

  Would you like to run the following command?

  Environment: local

  Reason: The sandbox blocked access to the Rex socket. May I open the requested live
  standup pane using the board script?

  $ python3 -I /home/sam/work/scripts/agent_board.py open --now 'Recording
  decisions for the 30 packets' --next 'Verify both files against the batch brief'

› 1. Yes, proceed (y)
  2. Yes, and don't ask again for commands that start with `python3 -I /home/sam/work/
     scripts/agent_board.py open` (p)
  3. No, and tell Codex what to do differently (esc)

  Press enter to confirm or esc to cancel
";
        // (The same box as it is being drawn: its first answer only.)
        let unread = read.split("  2. Yes, and").next().unwrap().to_owned() + "\n  Press enter to confirm or esc to cancel\n";
        let screen = Arc::new(Mutex::new(read.to_owned()));
        let sc = screen.clone();
        let mock = spawn_mock_service(
            "box-told",
            Arc::new(move |_idx, method, _payload| {
                let (sc, method) = (sc.clone(), method.to_owned());
                Box::pin(async move {
                    match method.as_str() {
                        "session.list" => Ok(json!({ "sessions": [{ "session_id": "sess-1" }] })),
                        "session.view" => Ok(json!({ "session_id": "sess-1", "windows": [{ "window_id": "win-sa-w", "layers": [{ "blocks": [{ "block_id": "blk-sa-w" }] }] }] })),
                        "com.superlogical.terminal.format" => Ok(json!({ "content": sc.lock().unwrap().clone() })),
                        _ => Ok(json!({})),
                    }
                })
            }),
        )
        .await;
        let mut worker = test_entry("sa-w", "worker");
        worker.cli = olo_rex_link::agents::AgentCli::Codex;
        {
            let mut st = mock.service.lock();
            st.reg.register(worker.clone());
            st.live.insert(worker.id.clone(), Live::new());
        }
        let lead = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-lead".into()), window_from_block: true, block: Some("block:blk-lead".into()), child: None };
        let status = Request { op: "status".into(), args: vec!["worker".into(), "--json".into()], ..Default::default() };
        let rows = |data: &Value| data["tail"].as_array().map(|t| t.iter().filter_map(|l| l.as_str()).map(|l| l.trim().to_owned()).collect::<Vec<_>>()).unwrap_or_default();

        let told = mock.service.agent_op(&status, &lead).await;
        assert!(told.ok, "{told:?}");
        assert_eq!(told.data["state"], json!("waiting_approval"), "{:?}", told.data);
        assert!(told.data["approval"]["command"].as_str().is_some_and(|c| c.starts_with("python3 -I /home/sam/work/scripts/agent_board.py open")), "its command: {:?}", told.data["approval"]);
        let tail = rows(&told.data);
        for row in [
            "Would you like to run the following command?",
            "$ python3 -I /home/sam/work/scripts/agent_board.py open --now 'Recording",
            "› 1. Yes, proceed (y)",
            "3. No, and tell Codex what to do differently (esc)",
        ] {
            assert!(tail.iter().any(|l| l == row), "the tail has the box's row {row:?}: {tail:?}");
        }

        *screen.lock().unwrap() = unread;
        mock.service.lock().live.get_mut(&worker.id).unwrap().out_seq += 1;
        let told = mock.service.agent_op(&status, &lead).await;
        assert!(told.ok, "{told:?}");
        assert_eq!((&told.data["state"], &told.data["approval"]), (&json!("waiting_question"), &Value::Null), "{:?}", told.data);
        assert_eq!(told.data["summary"], json!("a box Olo can't read: Would you like to run the following command?"), "what it asks, not that it is being drawn");
        let tail = rows(&told.data);
        for row in ["Would you like to run the following command?", "$ python3 -I /home/sam/work/scripts/agent_board.py open --now 'Recording", "› 1. Yes, proceed (y)"] {
            assert!(tail.iter().any(|l| l == row), "the tail has the unread box's row {row:?}: {tail:?}");
        }
    }

    /// `olo agent tell REFERENCE`: a message reaches another agent by the
    /// reference Copy Reference gives — typed into its pane as a paste, then
    /// Return, with who wrote it and how to answer — and the answer says it
    /// was delivered; an agent standing on a question has nothing typed
    /// into it (the words would answer the question); and a reference to no
    /// pane of this host says so. (A reference named an agent exactly and
    /// gave no way to write to it: Ben, 2026-12-01.)
    #[tokio::test]
    async fn a_message_is_told_to_an_agent_by_its_reference() {
        let rule = "─".repeat(60);
        let idle = format!("● Done.\n{rule}\n❯ \n{rule}\n  ? for shortcuts\n");
        let screen = Arc::new(Mutex::new(idle.clone()));
        let writes = Arc::new(Mutex::new(Vec::<String>::new()));
        let program = Arc::new(AtomicUsize::new(0));
        let (sc, wr, change) = (screen.clone(), writes.clone(), program.clone());
        let mock = spawn_mock_service(
            "tell",
            Arc::new(move |_idx, method, payload| {
                let (sc, wr, change) = (sc.clone(), wr.clone(), change.clone());
                let (method, payload) = (method.to_owned(), payload.clone());
                Box::pin(async move {
                    match method.as_str() {
                        "session.list" => Ok(json!({ "sessions": [{ "session_id": "sess-1" }] })),
                        "session.view" => Ok(json!({ "session_id": "sess-1", "windows": [
                            { "window_id": "win-sa-w", "layers": [{ "blocks": [{ "block_id": "blk-sa-w" }] }] },
                            { "window_id": "win-lead", "layers": [{ "blocks": [{ "block_id": "blk-lead" }] }] }
                        ] })),
                        "com.superlogical.terminal.process" if payload["block_id"] == "blk-lead" => Ok(json!({"child":{"pid":250,"name":"codex"}})),
                        "com.superlogical.terminal.process" => {
                            let state = change.load(std::sync::atomic::Ordering::SeqCst);
                            let replaced = state == 1 && !wr.lock().unwrap().is_empty();
                            let shell = json!({"pid": 250, "name":"bash"});
                            let foreground = if state == 2 { shell.clone() } else { json!({ "pid": if replaced { 301 } else { 300 }, "name": "claude" }) };
                            Ok(json!({ "child": shell, "foreground": foreground }))
                        }
                        "com.superlogical.terminal.modes" => Ok(json!({ "modes": [{ "name": "bracketed_paste", "set": true }] })),
                        "com.superlogical.terminal.format" => Ok(json!({ "content": sc.lock().unwrap().clone() })),
                        "com.superlogical.terminal.write" => {
                            assert_eq!(payload["session_id"], "sess-1");
                            assert_eq!(payload["block_id"], "blk-sa-w");
                            wr.lock().unwrap().push(payload["args"]["data"].as_str().unwrap_or_default().to_owned());
                            Ok(json!({}))
                        }
                        _ => Ok(json!({})),
                    }
                })
            }),
        )
        .await;
        let worker = test_entry("sa-w", "worker");
        {
            let mut st = mock.service.lock();
            st.reg.register(worker.clone());
            st.live.insert(worker.id.clone(), Live::new());
        }
        // (Another agent's pane on the host: no child of the worker's, nor its parent.)
        let other =
            crate::agentd::ops::Caller { session: Some("another-session".into()), window: Some("win-other".into()), window_from_block: true, block: Some("block:blk-other".into()), child: None };
        let tell = |args: &[&str]| Request { op: "tell".into(), args: args.iter().map(|a| (*a).to_owned()).collect(), ..Default::default() };
        let reference = "block:blk-sa-w";
        // A copied reference names the desktop's host, even if a pane
        // with the same block ID happens to exist on the sending server.
        let qualified = "rex-agent://dev-box/block:blk-sa-w?name=worker";
        let refused = mock.service.agent_op(&tell(&[qualified, "Wrong server"]), &other).await;
        assert_eq!(refused.code, 69);
        assert!(writes.lock().unwrap().is_empty());

        let told = mock.service.agent_op(&tell(&[reference, "The permit fix is in.", "--json"]), &other).await;
        assert!(told.ok, "{told:?}");
        assert_eq!(told.data["delivered"], json!(true), "it is seen to have left its field: {told:?}");
        let typed = writes.lock().unwrap().clone();
        assert_eq!(typed.len(), 2, "a paste, then Return: {typed:?}");
        assert!(
            typed[0].starts_with("\x1b[200~[Message from another agent on this host. To answer it: olo agent tell 'block:blk-other' ") && typed[0].ends_with("The permit fix is in.\x1b[201~"),
            "{:?}",
            typed[0]
        );
        assert_eq!(typed[1], "\r");

        let routed = |session: &str| Request {
            op: "tell-routed".into(),
            obj: Some(json!({
                "message": {"target": qualified, "text": "First line\nSecond line", "wait": 0, "json": true},
                "session": session, "window": "win-sa-w", "block": "blk-sa-w", "pid": 300,
                "from": "rex-agent://id%3Aorigin/block:blk-sa-w?name=One%20agent",
            })),
            ..Default::default()
        };
        writes.lock().unwrap().clear();
        let gone = mock.service.agent_op(&routed("old-session"), &other).await;
        assert!(!gone.ok);
        assert!(writes.lock().unwrap().is_empty(), "a moved pane didn't receive the message");
        let remote = mock.service.agent_op(&routed("sess-1"), &other).await;
        assert!(remote.ok, "{remote:?}");
        assert_eq!(remote.data["to"]["host"], "dev-box");
        assert_eq!(remote.data["to"]["session"], "sess-1");
        let typed = writes.lock().unwrap().clone();
        assert_eq!(typed.len(), 2);
        assert!(typed[0].contains("olo agent tell 'rex-agent://id%3Aorigin/block:blk-sa-w?name=One%20agent'"));
        assert!(typed[0].ends_with("First line\nSecond line\x1b[201~"));
        assert_eq!(typed[1], "\r");
        writes.lock().unwrap().clear();
        program.store(2, std::sync::atomic::Ordering::SeqCst);
        let shell = mock.service.agent_op(&routed("sess-1"), &other).await;
        assert!(!shell.ok);
        assert!(writes.lock().unwrap().is_empty(), "the record still named an agent, but its shell owned the terminal");
        program.store(1, std::sync::atomic::Ordering::SeqCst);
        let replaced = mock.service.agent_op(&routed("sess-1"), &other).await;
        assert!(!replaced.ok);
        assert_eq!(writes.lock().unwrap().len(), 1, "no Return for the replacement agent");
        program.store(0, std::sync::atomic::Ordering::SeqCst);

        // (A sender whose commands run in Codex's one server for all its
        // windows names that server's pane, whichever window started it,
        // not its own: it is given no address to answer rather than another
        // agent's, or a closed pane's. Asked here by a stand-in for that
        // server, a program called `codex` run as `codex app-server`.)
        writes.lock().unwrap().clear();
        let (_fixture, dir) = crate::scratch::new("tell-shared");
        std::fs::write(dir.join("codex"), "#!/bin/sh\nread _\n").unwrap();
        std::fs::set_permissions(dir.join("codex"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        struct Ended(std::process::Child);
        impl Drop for Ended {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let server = Ended(
            std::process::Command::new(dir.join("codex"))
                .env_clear()
                .env("REX_BLOCK", "blk-lead")
                .env("CODEX_THREAD_ID", "own-thread")
                .args(["app-server", "--listen", "unix://"])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        );
        // (Its name is its own once it has started: a moment.)
        let named = std::time::Instant::now() + Duration::from_secs(10);
        while std::fs::read_to_string(format!("/proc/{}/comm", server.0.id())).map(|c| c.trim() != "codex").unwrap_or(true) && std::time::Instant::now() < named {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let through = Request { peer: Some(server.0.id() as i32), ..tell(&[reference, "From a Codex window."]) };
        let told = mock.service.agent_op(&through, &other).await;
        assert!(told.ok, "{told:?}");
        let typed = writes.lock().unwrap().clone();
        assert!(typed[0].contains("[Message from a Codex agent on this host") && !typed[0].contains("blk-other") && typed[0].ends_with("From a Codex window.\x1b[201~"), "{:?}", typed[0]);

        // The shared server inherited a person's pane. A Codex child
        // without a known thread could be the one issuing the command.
        let origin = Request { op: "tell-origin".into(), session: "sess-1".into(), block: "blk-lead".into(), obj: Some(json!({"pid":server.0.id()})), ..Default::default() };
        let own = mock.service.agent_op(&origin, &other).await;
        assert!(own.ok && own.data["reply"] == false && own.data["desktop"].is_null(), "{own:?}");
        let mut pending = test_entry("sa-pending", "pending");
        pending.cli = olo_rex_link::agents::AgentCli::Codex;
        {
            let mut st = mock.service.lock();
            st.live.insert(pending.id.clone(), Live::new());
            st.reg.register(pending);
        }
        let unknown = mock.service.agent_op(&origin, &other).await;
        assert!(!unknown.ok && unknown.code == 69, "{unknown:?}");
        mock.service.lock().reg.entries.last_mut().unwrap().cli_session_id = Some("different-thread".into());
        mock.service.lock().reg.entries.last_mut().unwrap().session_confidence = Some("daemon".into());
        assert_eq!(mock.service.agent_op(&origin, &other).await.code, 69, "a folder match cannot identify the child that used the shared server");
        mock.service.lock().reg.entries.last_mut().unwrap().session_confidence = Some("argv".into());
        let own = mock.service.agent_op(&origin, &other).await;
        assert!(own.ok && own.data["reply"] == false && own.data["desktop"].is_null(), "{own:?}");
        mock.service.lock().reserved_ids.insert("sa-new".into());
        assert_eq!(mock.service.agent_op(&origin, &other).await.code, 69);
        mock.service.lock().reserved_ids.clear();
        let adopting = mock.service.adopt_lock.lock().await;
        assert_eq!(mock.service.agent_op(&origin, &other).await.code, 69);
        drop(adopting);
        {
            let mut st = mock.service.lock();
            let child = st.reg.entries.last_mut().unwrap();
            child.block_id = "blk-lead".into();
            child.window_id = "win-lead".into();
        }
        assert_eq!(mock.service.agent_op(&origin, &other).await.code, 69, "an unrelated inherited pane cannot identify the sender");
        mock.service.lock().reg.entries.last_mut().unwrap().cli_session_id = Some("own-thread".into());
        let verified = mock.service.agent_op(&origin, &other).await;
        assert!(verified.ok && verified.data["desktop"] == "none" && verified.data["reply"] == false, "{verified:?}");
        drop(server);

        // (On a question: nothing typed, and said.)
        writes.lock().unwrap().clear();
        *screen.lock().unwrap() = asking_screen("rm -rf build");
        let held = mock.service.agent_op(&routed("sess-1"), &other).await;
        assert!(!held.ok && held.code == 3 && held.stderr.contains("is asking a question"), "{held:?}");
        assert!(writes.lock().unwrap().is_empty(), "nothing typed into a question: {:?}", writes.lock().unwrap());

        // (No such pane here.)
        let none = mock.service.agent_op(&tell(&["block:blk-gone", "Hello"]), &other).await;
        assert!(!none.ok && none.code == 1 && none.stderr.contains("no pane"), "{none:?}");
        assert!(writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_bare_reference_requires_one_live_pane_in_one_window() {
        use crate::agentd::ops::Caller;
        use std::sync::atomic::Ordering::SeqCst;
        let mut wrong = Vec::new();
        for (case, registered, expected) in [
            ("unique", false, 2),
            ("two sessions", false, 0),
            ("two sessions", true, 0),
            ("two spellings", false, 0),
            ("incomplete", false, 0),
            ("new window", true, 0),
            ("moved after paste", false, 1),
            ("feedback redraw", false, 0),
        ] {
            let formats = AtomicUsize::new(0);
            let writes = Arc::new(AtomicUsize::new(0));
            let seen = writes.clone();
            let mock = spawn_mock_service(
                "tell-local",
                Arc::new(move |_, method, payload| {
                    let typed = seen.load(SeqCst);
                    let sid = payload["session_id"].as_str().unwrap_or_default();
                    let answer = match method {
                        "session.list" => json!({"sessions":[{"session_id":"sess-1"},{"session_id":"sess-2"}]}),
                        "session.view" if sid == "sess-2" && case == "incomplete" => json!({"session_id":sid}),
                        "session.view" => {
                            let block = match (sid, case) {
                                ("sess-2", "two spellings") => "block:blk-sa-w",
                                ("sess-2", other) if other != "two sessions" => "unused",
                                _ => "blk-sa-w",
                            };
                            let moved = case == "new window" || (case == "moved after paste" && typed > 0);
                            let window = if moved { "new" } else { "win-sa-w" };
                            json!({"session_id":sid,"windows":[{"window_id":window,"layers":[{"blocks":[{"block_id":block}]}]}]})
                        }
                        "com.superlogical.terminal.process" => json!({"foreground":{"pid":300,"name":"claude"}}),
                        "com.superlogical.terminal.modes" => json!({"modes":[{"name":"bracketed_paste","set":true}]}),
                        "com.superlogical.terminal.format" if case == "feedback redraw" => {
                            // A shell-launched agent has no child record. The
                            // first read by tell is what identifies the offer.
                            let first = formats.fetch_add(1, SeqCst) == 0;
                            json!({"content": if first || typed > 0 { DRAFT } else { "● Done.\n  1 to review · 2 to send · 0 to dismiss\n" }})
                        }
                        "com.superlogical.terminal.format" => json!({"content":"● Done.\n────────────────────────\n❯ \n────────────────────────\n"}),
                        "com.superlogical.terminal.write" => {
                            seen.fetch_add(1, SeqCst);
                            json!({})
                        }
                        _ => json!({}),
                    };
                    Box::pin(async move { Ok(answer) })
                }),
            )
            .await;
            if registered {
                mock.service.lock().reg.register(test_entry("sa-w", "worker"));
            }
            let from = Caller { session: Some("sess-1".into()), window: Some("parent".into()), window_from_block: true, block: Some("block:other".into()), child: None };
            let wait = if case == "feedback redraw" { "1" } else { "0" };
            let req = Request { op: "tell".into(), args: vec!["block:blk-sa-w".into(), "Review the note.".into(), "--wait".into(), wait.into()], ..Default::default() };
            let result = mock.service.agent_op(&req, &from).await;
            if writes.load(SeqCst) != expected || result.ok != (expected == 2) {
                wrong.push((case, registered, writes.load(SeqCst), result.code));
            }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    #[tokio::test]
    async fn a_routed_message_stays_in_its_window_and_never_replays_an_uncertain_write() {
        use crate::agentd::ops::Caller;
        let mut wrong = Vec::new();
        for (case, code, count) in [
            ("same pid, different program", 69, 0),
            ("move during wait", 69, 0),
            ("move before Return", 1, 1),
            ("move before retry", 1, 2),
            ("lost paste", 75, 1),
            ("lost Return", 75, 2),
            ("lost retry", 75, 3),
            ("refused", 1, 1),
            ("sender gone", 0, 0),
        ] {
            let writes = Arc::new(Mutex::new(Vec::<String>::new()));
            let reads = Arc::new(AtomicUsize::new(0));
            let waiting = Arc::new(Notify::new());
            let saw_question = waiting.clone();
            let sent = writes.clone();
            let mock = spawn_mock_service(
                "routed-message",
                Arc::new(move |_, method, payload| {
                    let (sent, reads, method, payload) = (sent.clone(), reads.clone(), method.to_owned(), payload.clone());
                    let saw_question = saw_question.clone();
                    Box::pin(async move {
                        use std::sync::atomic::Ordering::SeqCst;
                        let mut writes = sent.lock().unwrap();
                        match method.as_str() {
                            "session.view" => {
                                let moved = match case {
                                    "move during wait" => reads.load(SeqCst) > 0,
                                    "move before Return" => !writes.is_empty(),
                                    "move before retry" => writes.len() >= 2,
                                    _ => false,
                                };
                                Ok(json!({"session_id":"sess-1","windows":[{"window_id":if moved {"other"} else {"original"},"layers":[{"blocks":[{"block_id":"target"}]}]}]}))
                            }
                            "com.superlogical.terminal.process" => Ok(json!({"child":{"pid":300,"name":"claude"}})),
                            "com.superlogical.terminal.format" => {
                                if reads.fetch_add(1, SeqCst) == 0 && matches!(case, "move during wait" | "sender gone") {
                                    saw_question.notify_one();
                                    return Ok(json!({"content":asking_screen("publish")}));
                                }
                                let field = if case.ends_with("retry") && writes.len() == 2 { writes[0].as_str() } else { "" };
                                let rule = "─".repeat(60);
                                Ok(json!({"content":format!("● Done.\n{rule}\n❯ {field}\n{rule}\n  ? for shortcuts\n")}))
                            }
                            "com.superlogical.terminal.write" => {
                                writes.push(payload["args"]["data"].as_str().unwrap().to_owned());
                                match (case, writes.len()) {
                                    ("lost paste", 1) | ("lost Return", 2) | ("lost retry", 3) => Err((CLOSE_WITHOUT_REPLY, "gone".into())),
                                    ("refused", _) => Err(("denied", "write refused".into())),
                                    _ => Ok(json!({})),
                                }
                            }
                            _ => Ok(json!({})),
                        }
                    })
                }),
            )
            .await;
            let helper = Caller { session: None, window: None, window_from_block: false, block: None, child: None };
            let mut req = Request {
                op: "tell-routed".into(),
                obj: Some(json!({
                    "message":{"target":"rex-agent://dev-box/block:target","text":"Check this change","wait":2,"json":true},
                    "session":"sess-1","window":"original","block":"target","pid":300,"from":"rex-agent://origin/block:sender"
                })),
                ..Default::default()
            };
            if case == "same pid, different program" {
                req.obj.as_mut().unwrap()["program"] = json!("codex");
            }
            if case == "sender gone" {
                let (mut sender, receiver) = UnixStream::pair().unwrap();
                let serving = tokio::spawn(mock.service.clone().serve_one(receiver));
                sender.write_all((serde_json::to_string(&req).unwrap() + "\n").as_bytes()).await.unwrap();
                tokio::time::timeout(Duration::from_secs(5), waiting.notified()).await.expect("delivery waiting on a question");
                drop(sender);
                tokio::time::timeout(Duration::from_secs(5), serving).await.expect("sender disconnected").unwrap();
                if !writes.lock().unwrap().is_empty() {
                    wrong.push("typed after the sender had gone".into());
                }
                continue;
            }
            let result = mock.service.agent_op(&req, &helper).await;
            let sent = writes.lock().unwrap().len();
            if result.ok || result.code != code || sent != count {
                wrong.push(format!("{case}: {} writes, code {}, {}", sent, result.code, result.stderr.trim()));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[tokio::test]
    async fn a_bridge_sender_cannot_claim_another_pane_or_drop_its_child_policy() {
        use crate::agentd::maker::Ran;
        use crate::agentd::ops::Caller;
        let command = Ran::new(true, &[("REX_BLOCK", "block:blk-sa-source"), ("CODEX_THREAD_ID", "fixture")]);
        let pid = command.shell.id();
        let mock = spawn_mock_service(
            "message-origin",
            Arc::new(move |_, method, _| {
                let method = method.to_owned();
                Box::pin(async move {
                    match method.as_str() {
                        "com.superlogical.terminal.process" => Ok(json!({"child":{"pid":pid,"name":"claude"}})),
                        _ => Err(("unexpected", method)),
                    }
                })
            }),
        )
        .await;
        let child = test_entry("sa-source", "restricted");
        {
            let mut state = mock.service.lock();
            state.reg.register(child.clone());
            let mut live = Live::new();
            live.pid = Some(pid as i32);
            state.live.insert(child.id.clone(), live);
        }
        let helper = Caller { session: None, window: None, window_from_block: false, block: None, child: None };
        let mut origin = Request { op: "tell-origin".into(), session: child.session_id.clone(), block: child.block_id.clone(), obj: Some(json!({"pid":command.command})), ..Default::default() };
        let policy = mock.service.agent_op(&origin, &helper).await;
        assert!(policy.ok, "{policy:?}");
        assert_eq!(policy.data["desktop"], "none");
        origin.block = "block:somebody-else".into();
        assert!(!mock.service.agent_op(&origin, &helper).await.ok);
        origin.block = child.block_id;
        mock.service.lock().reg.entries[0].shared_minder = true;
        assert!(!mock.service.agent_op(&origin, &helper).await.ok);
    }

    #[tokio::test]
    async fn agent_messages_stay_on_one_desktop_and_never_retry_a_lost_delivery() {
        use crate::agentd::client::bridge;
        let mode = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (state, sent) = (mode.clone(), calls.clone());
        let mock = spawn_mock_service(
            "agent-bridge",
            Arc::new(move |_, method, payload| {
                let mode = state.load(std::sync::atomic::Ordering::SeqCst);
                let (sent, method, payload) = (sent.clone(), method.to_owned(), payload.clone());
                Box::pin(async move {
                    match method.as_str() {
                        "client.list" => Ok(json!({"clients":[
                            {"client_id":"client:gone","connection_state":"lost","info":{"kind":"app","name":"Olo Rex"},"session_ids":["source"]},
                            {"client_id":"client:other","connection_state":"connected","info":{"kind":"app","name":"Olo Rex","label":"Studio"},"session_ids":[if mode == 1 { "source" } else { "other" }]},
                            {"client_id":"client:desktop","connection_state":"connected","info":{"kind":"app","name":"Olo Rex","label":"client:gone"},"session_ids":["source"]},
                        ]})),
                        "client.perform" => {
                            sent.lock().unwrap().push(payload.clone());
                            if mode == 3 {
                                Err(("not_supported", "unknown action".into()))
                            } else if mode == 2 {
                                Err(("timeout", "the answer was lost".into()))
                            } else if payload["action"] == "olo.wait" {
                                Ok(json!({"result":{"ok":true,"stdout":"delivered\n","data":{"delivered":true}}}))
                            } else {
                                Ok(json!({"result":{"pending":"wait-here"}}))
                            }
                        }
                        _ => Err(("unexpected", method)),
                    }
                })
            }),
        )
        .await;
        let req = Request { op: "tell".into(), block: "block:sender".into(), session: "source".into(), ..Default::default() };
        let args = json!({"target":"rex-agent://lab%20west/block:target","text":"One message","wait":0,"json":true});
        let send = |wanted: Option<&'static str>| bridge::call(&mock.service.rex, &req, "olo.tell", args.clone(), wanted);
        let answer = send(None).await;
        assert!(answer.ok && answer.data["delivered"] == true, "{answer:?}");
        let made = std::mem::take(&mut *calls.lock().unwrap());
        assert_eq!(made.len(), 2);
        assert!(made.iter().all(|p| p["client_id"] == "client:desktop" && p["session_id"] == "source" && p["block_id"] == "block:sender"));
        assert_eq!(made[0]["args"], args);
        assert_eq!(made[1]["action"], "olo.wait");
        assert_eq!(made[1]["args"], json!({"id":"wait-here"}));
        assert_eq!(send(Some("client:gone")).await.code, 69, "a label cannot claim a disconnected desktop's ID");
        assert_eq!(send(Some("client:other")).await.code, 69, "the requested desktop has a different session");
        assert!(calls.lock().unwrap().is_empty());
        mode.store(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(send(None).await.code, 69);
        assert!(calls.lock().unwrap().is_empty(), "no message went to an ambiguous desktop");
        for wanted in ["client:other", "Studio"] {
            assert!(send(Some(wanted)).await.ok);
            let chosen = std::mem::take(&mut *calls.lock().unwrap());
            assert_eq!(chosen.len(), 2);
            assert!(chosen.iter().all(|call| call["client_id"] == "client:other"), "the message and its wait use the selected desktop");
        }
        mode.store(3, std::sync::atomic::Ordering::SeqCst);
        let old = send(None).await;
        assert_eq!(old.code, 69, "an unsupported action was explicitly refused");
        assert!(old.stderr.to_lowercase().contains("update"));
        assert_eq!(std::mem::take(&mut *calls.lock().unwrap()).len(), 1);
        mode.store(2, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(send(None).await.code, 75);
        assert_eq!(calls.lock().unwrap().len(), 1, "an uncertain delivery was sent once");
    }

    /// Round 3 regression suite covering A1/A5/A6, A2, A4/N1, A9/A16, A10/N8,
    /// A15, A22/A24/N4, A26, A29, A30/N5.
    #[tokio::test]
    async fn round3_review_regression_suite() {
        let rule = "─".repeat(60);
        let idle_screen = format!("● Done.\n{rule}\n❯ \n{rule}\n  ? for shortcuts\n");
        let working_with_draft = format!("✻ Thinking… (2s)\n{rule}\n❯ Check build\n{rule}\n  ⏸ manual mode on · esc to interrupt\n");
        let working_cleared = format!("❯ Check build\n✻ Thinking… (3s)\n{rule}\n❯ \n{rule}\n  ⏸ manual mode on · esc to interrupt\n");
        let screen = Arc::new(Mutex::new(idle_screen.clone()));
        let writes = Arc::new(Mutex::new(Vec::<String>::new()));
        let session_view_err = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let close_err = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let proc_child_only = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let enter_step = Arc::new(AtomicUsize::new(0));
        let switch_to_approval_on_format = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fail_first_format = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let (sc_c, wr_c, sv_c, cl_c, pc_c, es_c, sw_c, ff_c) =
            (screen.clone(), writes.clone(), session_view_err.clone(), close_err.clone(), proc_child_only.clone(), enter_step.clone(), switch_to_approval_on_format.clone(), fail_first_format.clone());
        let wd_c = working_with_draft.clone();
        let wc_c = working_cleared.clone();
        let mock = spawn_mock_service(
            "r3-all",
            Arc::new(move |_idx, method, payload| {
                let (sc_c, wr_c, sv_c, cl_c, pc_c, es_c, sw_c, ff_c, wd_c, wc_c) =
                    (sc_c.clone(), wr_c.clone(), sv_c.clone(), cl_c.clone(), pc_c.clone(), es_c.clone(), sw_c.clone(), ff_c.clone(), wd_c.clone(), wc_c.clone());
                let method = method.to_owned();
                let payload = payload.clone();
                Box::pin(async move {
                    if method == "session.list" {
                        if sv_c.load(std::sync::atomic::Ordering::SeqCst) {
                            return Err(("timeout", "transient session.list error".into()));
                        }
                        return Ok(json!({ "sessions": [{ "session_id": "sess-1" }] }));
                    }
                    if method == "session.view" {
                        if sv_c.load(std::sync::atomic::Ordering::SeqCst) {
                            return Err(("timeout", "transient session.view error".into()));
                        }
                        return Ok(json!({
                            "session_id": "sess-1",
                            "windows": [
                                { "window_id": "win-sa-rec", "layers": [{ "blocks": [{ "block_id": "blk-sa-rec" }] }] },
                                { "window_id": "win-sa-live", "layers": [{ "blocks": [{ "block_id": "blk-sa-live" }] }] },
                                { "window_id": "win-sa-q3", "layers": [{ "blocks": [{ "block_id": "blk-sa-q3" }] }] }
                            ]
                        }));
                    }
                    if method == "session.close_window" {
                        if cl_c.load(std::sync::atomic::Ordering::SeqCst) {
                            return Err(("timeout", "close_window refused".into()));
                        }
                        return Ok(json!({}));
                    }
                    if method == "com.superlogical.terminal.process" {
                        if pc_c.load(std::sync::atomic::Ordering::SeqCst) {
                            // Only outer shell `child.pid`, NO `foreground.pid`!
                            return Ok(json!({ "child": { "pid": std::process::id() } }));
                        }
                        return Ok(json!({ "foreground": { "pid": std::process::id() } }));
                    }
                    if method == "com.superlogical.terminal.format" {
                        if ff_c.swap(false, std::sync::atomic::Ordering::SeqCst) {
                            return Err(("timeout", "first quiet transition RPC failed".into()));
                        }
                        let cur = sc_c.lock().unwrap().clone();
                        if sw_c.swap(false, std::sync::atomic::Ordering::SeqCst) {
                            *sc_c.lock().unwrap() = asking_screen("rm -rf /appeared-during-inspect");
                        }
                        return Ok(json!({ "content": cur }));
                    }
                    if method == "com.superlogical.terminal.write" {
                        let data = payload["args"]["data"].as_str().unwrap_or_default().to_owned();
                        wr_c.lock().unwrap().push(data.clone());
                        if data == "\r" && es_c.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                            let n = es_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            *sc_c.lock().unwrap() = if n == 1 { wd_c } else { wc_c };
                        }
                        return Ok(json!({}));
                    }
                    Ok(json!({ "modes": [] }))
                })
            }),
        )
        .await;

        // 1. A1 / A5 / A6: Malformed adopt rejected (exit 2, no "Took over"); unknown tab presence
        //    on temporary Rex error fails adopt without stamping live child exited; reconcile on
        //    session.list failure returns Err leaving live records intact!
        let bad_null = mock.service.adopt(Some(&Value::Null)).await;
        assert!(!bad_null.ok && bad_null.code == 2 && !bad_null.stdout.contains("Took over"), "A1: null adopt must fail: {bad_null:?}");
        let bad_enum = mock.service.adopt(Some(&json!({ "agents": [{ "id": "sa-x", "cli": "unknown-future-cli" }] }))).await;
        assert!(!bad_enum.ok && bad_enum.code == 2 && !bad_enum.stdout.contains("Took over"), "A1: unknown CLI enum must fail: {bad_enum:?}");

        let live_child = test_entry("sa-live", "live-c");
        session_view_err.store(true, std::sync::atomic::Ordering::SeqCst);
        let unk_adopt = mock.service.adopt(Some(&json!({ "agents": [live_child.clone()] }))).await;
        assert!(!unk_adopt.ok && !unk_adopt.stdout.contains("Took over"), "A6: temporary Rex error must fail adopt without stamping exited: {unk_adopt:?}");
        assert!(mock.service.lock().reg.entries.is_empty());

        // Reconcile on transient session.list error MUST return Err and leave live record untouched!
        mock.service.lock().reg.register(live_child.clone());
        let rec_err = mock.service.reconcile().await;
        assert!(rec_err.is_err(), "A6: reconcile must fail cleanly on session.list error instead of marking live children exited");
        assert!(mock.service.lock().reg.entries.iter().any(|e| e.id == live_child.id && e.exited_at.is_none()));
        session_view_err.store(false, std::sync::atomic::Ordering::SeqCst);

        // A5: Conflicting duplicate ID (different window_id) MUST fail instead of silently skipping!
        let mut conflict = live_child.clone();
        conflict.window_id = "win-different".into();
        let conf_resp = mock.service.adopt(Some(&json!({ "agents": [conflict] }))).await;
        assert!(!conf_resp.ok && !conf_resp.stdout.contains("Took over"), "A5: conflicting duplicate ID must error: {conf_resp:?}");

        // 2. A10: `process_cwd_matches_primary` fails closed when ONLY `child.pid` is returned (no `foreground.pid`).
        let self_cwd = mock.process_view();
        let dl = tokio::time::Instant::now() + Duration::from_secs(2);
        proc_child_only.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!mock.service.process_cwd_matches_primary(&live_child, Some(&self_cwd), dl).await, "A10: child.pid without foreground.pid must fail closed");
        proc_child_only.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(mock.service.process_cwd_matches_primary(&live_child, Some(&self_cwd), dl).await, "A10: verified foreground.pid must pass");

        // 3. A9 / Astra #1 / Astra #3 / Neon #2 / A16:
        //    - Unrelated `write_now()` excludes provisional uncommitted entries.
        //    - Competing `write_now()` queued behind `write_now_committing` MUST NOT
        //      erase the committed entry when reopening the final registry (Astra #1)!
        //    - Follower `snapshot()` excludes provisional entries (Astra #3).
        //    - `adopt` rejects unsafe path IDs (`../escape`, `/abs`) with exit 2 and
        //      rejects batch-internal conflicting ended records (Astra #3 / Addl #1).
        //    - Rollback when `session.close_window` fails & tab stays `Present` retains
        //      an unminded recovery record (`minded_by == None`, `parent_window_id == fallback`),
        //      tracked in `unsaved_recovery_ids` so duplicate `adopt` fails while unwritable!
        let rec_entry = test_entry("sa-rec", "rec");
        {
            let mut st = mock.service.lock();
            st.provisional_ids.insert("sa-prov".into());
            st.reg.register(test_entry("sa-prov", "prov"));
        }
        if let Frame::Snapshot { agents, .. } = mock.service.snapshot().0 {
            assert!(!agents.iter().any(|a| a.entry.id == "sa-prov"), "Astra #3: follower snapshot must exclude provisional entries");
        }
        mock.service.write_now().await.unwrap();
        let disk_reg = SubagentRegistry::read_from(&mock.service.paths.registry).unwrap();
        assert!(!disk_reg.entries.iter().any(|e| e.id == "sa-prov"), "A9: unrelated write_now must exclude provisional uncommitted entries");
        // Astra #1: Queue a competing `write_now()` behind `write_now_committing(&["sa-prov"])`
        // and verify `sa-prov` survives in the reopened final registry on disk!
        let (r_commit, r_compete) = tokio::join!(mock.service.write_now_committing(&["sa-prov"]), mock.service.write_now());
        r_commit.unwrap();
        r_compete.unwrap();
        let disk_after_compete = SubagentRegistry::read_from(&mock.service.paths.registry).unwrap();
        assert!(disk_after_compete.entries.iter().any(|e| e.id == "sa-prov"), "Astra #1: competing write_now must NEVER erase committed sa-prov");
        mock.service.lock().reg.entries.retain(|e| e.id != "sa-prov");

        // Astra Addl #1 & #3: unsafe child IDs and batch-internal conflicts rejected.
        let mut bad_id = test_entry("../escape", "esc");
        bad_id.exited_at = Some(1);
        let bad_resp = mock.service.adopt(Some(&json!({ "agents": [bad_id] }))).await;
        assert_eq!(bad_resp.code, 2, "Astra Addl #1: path-traversal adopt ID must exit 2: {bad_resp:?}");
        let mut b1 = test_entry("sa-bdup", "b1");
        b1.exited_at = Some(1);
        b1.window_id = "win-b1".into();
        let mut b2 = b1.clone();
        b2.window_id = "win-b2".into();
        let bconf = mock.service.adopt(Some(&json!({ "agents": [b1, b2] }))).await;
        assert!(!bconf.ok && !bconf.stdout.contains("Took over"), "Astra #3/Neon #6: batch-internal conflicting ended IDs must fail: {bconf:?}");

        let mut rec_minded = rec_entry.clone();
        rec_minded.minded_by = Some("sa-m-rec".into());
        close_err.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = std::fs::remove_file(&mock.service.paths.registry);
        std::fs::create_dir(&mock.service.paths.registry).unwrap();
        let rec_res = mock.service.begin_attached(rec_minded.clone(), Some("win-fallback"), None, None, false, None, None).await;
        assert!(rec_res.is_err());
        // While registry is STILL unwritable, a duplicate `adopt` for `sa-rec` MUST fail (Astra #13)!
        let dup_while_unwritable = mock.service.adopt(Some(&json!({ "agents": [rec_entry.clone()] }))).await;
        assert!(!dup_while_unwritable.ok && !dup_while_unwritable.stdout.contains("Took over"), "Astra #13: duplicate adopt must not ack unsaved recovery record: {dup_while_unwritable:?}");
        std::fs::remove_dir(&mock.service.paths.registry).unwrap();
        close_err.store(false, std::sync::atomic::Ordering::SeqCst);
        {
            let st = mock.service.lock();
            let saved_rec = st.reg.entries.iter().find(|e| e.id == rec_entry.id && e.exited_at.is_none()).expect("A16: failed rollback close must retain owned recovery record");
            assert_eq!(saved_rec.minded_by, None, "Neon #2: recovery record must clear minded_by");
            assert_eq!(saved_rec.parent_window_id, "win-fallback", "Neon #2: recovery record must reset parent_window_id to fallback_parent");
            assert!(st.live.get(&rec_entry.id).is_some_and(|l| l.committed), "A16: recovery record must be committed in memory");
        }

        // 4. A2 / Astra #14: Startup leave list failure neutralizes any pre-existing
        //    empty file on disk so even after a restart (`st.leave.clear()`) `leave_of` is None!
        let leave_fail_entry = test_entry("sa-lfail", "lfail");
        let lf = mock.service.leave_file(&leave_fail_entry.id);
        std::fs::create_dir_all(lf.parent().unwrap()).unwrap();
        std::fs::write(&lf, b"").unwrap(); // Pre-existing empty file!
        // Passing an invalid regex causes startup list installation to fail, neutralize disk file, and cache disabled `None`.
        let (_, _, lres) = mock.service.begin_attached(leave_fail_entry.clone(), None, None, None, false, None, Some("[invalid-regex")).await.unwrap();
        assert!(matches!(lres, Some(Err(_))));
        assert!(!lf.exists(), "Astra #14: failed startup list must durably neutralize old empty file on disk");
        assert!(mock.service.leave_of(&leave_fail_entry.id).is_none(), "A2: failed startup list must cache explicit disabled None");
        mock.service.lock().leave.clear();
        assert!(mock.service.leave_of(&leave_fail_entry.id).is_none(), "Astra #14: disabled list must survive restart (cleared cache)");

        // 5. A4 / N1: Minder `send` steering an `Idle` worker when an approval appears during `inspect()`
        //    MUST reject with ZERO keys written!
        let mut minder = test_entry("sa-m3", "minder-3");
        minder.shared_minder = true;
        let mut worker = test_entry("sa-w3", "w3");
        worker.minded_by = Some(minder.id.clone());
        {
            let mut st = mock.service.lock();
            st.reg.register(minder.clone());
            st.reg.register(worker.clone());
            st.live.insert(minder.id.clone(), Live::new());
            let mut l = Live::new();
            l.stream_connected = true;
            st.live.insert(worker.id.clone(), l);
        }
        let m_caller = crate::agentd::ops::Caller {
            session: Some("sess-1".into()),
            window: Some(minder.window_id.clone()),
            window_from_block: true,
            block: Some(minder.block_id.clone()),
            child: Some(minder.clone()),
        };
        let lead = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-lead".into()), window_from_block: true, block: Some("blk-lead".into()), child: None };
        *screen.lock().unwrap() = idle_screen.clone();
        writes.lock().unwrap().clear();
        switch_to_approval_on_format.store(true, std::sync::atomic::Ordering::SeqCst);
        let m_send = mock.service.agent_op(&Request { op: "send".into(), args: vec!["w3".into(), "Keep going".into(), "--enter".into(), "--json".into()], ..Default::default() }, &m_caller).await;
        assert!(!m_send.ok, "A4/N1: minder send must reject when approval appears during inspect: {m_send:?}");
        assert!(writes.lock().unwrap().is_empty(), "A4/N1: minder send must write ZERO bytes into newly appeared approval: {:?}", writes.lock().unwrap());

        // 6. A15: `approve` MUST reject when a staying survey covers the foreground (ZERO keys written!).
        let survey_over_approval = format!("{}\n● How is Claude doing this session? (optional)\n  1: Bad    2: Fine   3: Good   0: Dismiss\n", asking_screen("cargo test"));
        *screen.lock().unwrap() = survey_over_approval;
        mock.service.lock().live.get_mut(&worker.id).unwrap().survey = SurveyState::Stays;
        writes.lock().unwrap().clear();
        let ap_surv = mock.service.approve(&json!({ "args": ["w3", "--once", "--json"] }), &lead).await;
        assert!(!ap_surv.ok, "A15: approve must refuse while staying survey covers foreground: {ap_surv:?}");
        assert!(writes.lock().unwrap().is_empty(), "A15: approve must write ZERO keys into survey overlay: {:?}", writes.lock().unwrap());
        mock.service.lock().live.get_mut(&worker.id).unwrap().survey = SurveyState::Idle;

        // 7. A26: Partial survey row `1:` sitting over an IDLE Claude chat field MUST preserve `Submitted`!
        *screen.lock().unwrap() = claude_survey_screen();
        writes.lock().unwrap().clear();
        let _ = mock.service.look_until(&worker, true, Some(tokio::time::Instant::now() + Duration::from_millis(80))).await;
        assert!(matches!(mock.service.lock().live[&worker.id].survey, SurveyState::Submitted { .. }));
        *screen.lock().unwrap() = format!("  1:\n{rule}\n❯ \n{rule}\n  ? for shortcuts\n");
        let _ = mock.service.look(&worker, true).await;
        assert!(matches!(mock.service.lock().live[&worker.id].survey, SurveyState::Submitted { .. }), "A26: partial `1:` over idle chat box must preserve Submitted");
        *screen.lock().unwrap() = idle_screen.clone();
        let _ = mock.service.look(&worker, true).await;
        assert_eq!(mock.service.lock().live[&worker.id].survey, SurveyState::Idle);

        // 8. N4 / A24:
        //    - Continuous spinner output ticks every 100 ms MUST NOT starve the 800 ms retry Enter in `send --enter --verify`!
        //    - `send --verify` WITHOUT `--enter` MUST send ZERO `\r`!
        *screen.lock().unwrap() = idle_screen.clone();
        writes.lock().unwrap().clear();
        let no_enter = mock.service.agent_op(&Request { op: "send".into(), args: vec!["w3".into(), "just stage this".into(), "--verify".into(), "--json".into()], ..Default::default() }, &lead).await;
        assert!(no_enter.ok, "{no_enter:?}");
        assert!(!writes.lock().unwrap().iter().any(|w| w == "\r"), "A24: send --verify without --enter must NEVER write Return: {:?}", writes.lock().unwrap());

        *screen.lock().unwrap() = idle_screen.clone();
        writes.lock().unwrap().clear();
        enter_step.store(1, std::sync::atomic::Ordering::SeqCst);
        let svc_tick = mock.service.clone();
        let wid_tick = worker.id.clone();
        let tick_task = tokio::spawn(async move {
            for _ in 0..25 {
                tokio::time::sleep(Duration::from_millis(80)).await;
                let notify = {
                    let mut st = svc_tick.lock();
                    if let Some(l) = st.live.get_mut(&wid_tick) {
                        l.out_seq += 1;
                        Some(l.output_notify.clone())
                    } else {
                        None
                    }
                };
                if let Some(n) = notify {
                    n.notify_waiters();
                }
            }
        });
        let n4_resp = mock
            .service
            .agent_op(&Request { op: "send".into(), args: vec!["w3".into(), "Check build".into(), "--enter".into(), "--verify".into(), "--json".into()], ..Default::default() }, &lead)
            .await;
        tick_task.abort();
        enter_step.store(0, std::sync::atomic::Ordering::SeqCst);
        assert!(n4_resp.ok && n4_resp.data["delivered"] == true, "N4: continuous spinner output must NOT starve 800ms retry Enter: {n4_resp:?}");
        assert_eq!(writes.lock().unwrap().iter().filter(|w| w.as_str() == "\r").count(), 2, "N4: must fire retry Enter once under continuous output");

        // 9. A30 / N5 / Neon #9 / Astra #18:
        //    - Start REAL `watch_child` on a quiet standing prompt whose FIRST format RPC fails:
        //      verify the scheduled 250 ms retry wakes `watch_child` and records `WaitingApproval`
        //      in `st.log` without any manual second `transition()` call!
        //    - Blinking redraw while `pending_handoff == true` and `confirm_in_flight.is_some()`
        //      does NOT cancel confirmation!
        let quiet = test_entry("sa-q3", "q3");
        {
            let mut st = mock.service.lock();
            st.reg.register(quiet.clone());
            st.live.insert(quiet.id.clone(), Live::new());
        }
        *screen.lock().unwrap() = asking_screen("cargo check");
        fail_first_format.store(true, std::sync::atomic::Ordering::SeqCst);
        mock.service.watch_child(&quiet);
        mock.service.poke(&quiet.id);
        let wait_ok = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if mock.service.lock().log.last_recorded_of(&quiet.id).is_some_and(|(s, _)| s == SubagentLiveState::WaitingApproval) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await;
        assert!(wait_ok.is_ok(), "A30 / Astra #18: real watch_child scheduled retry must recover quiet prompt after first RPC failure");

        let quiet_blink = test_entry("sa-q3b", "q3b");
        {
            let mut st = mock.service.lock();
            st.reg.register(quiet_blink.clone());
            let mut l = Live::new();
            l.pending_handoff = true;
            st.live.insert(quiet_blink.id.clone(), l);
        }
        mock.service.transition(&quiet_blink.id).await;
        let gen_after_first = mock.service.lock().live[&quiet_blink.id].check_gen;
        let cif = mock.service.lock().live[&quiet_blink.id].confirm_in_flight;
        assert_eq!(cif, Some(gen_after_first));
        // Simulate a 150 ms blink calling `transition()` while confirmation is already in flight:
        mock.service.transition(&quiet_blink.id).await;
        assert_eq!(mock.service.lock().live[&quiet_blink.id].check_gen, gen_after_first, "N5: blink during pending_handoff must NOT cancel active confirm_in_flight");
    }

    /// Regression for the `watch --all --since CURSOR` standing-approval race:
    /// A follower of escalations has its cursor past every one received, its
    /// own or not: fallen behind later with all of its own still in the log,
    /// it is told them and no gap; with the log moved past some, a gap
    /// (Neon and Astra, round 2: one left behind by others' said a gap that
    /// wasn't).
    #[test]
    fn a_followers_cursor_goes_past_every_escalation() {
        use olo_rex_link::agents::wire::Told;
        let entry = |name: &str, parent: &str| {
            let mut e = test_entry(&format!("sa-{name}"), name);
            e.parent_window_id = parent.into();
            e
        };
        let escalation = |name: &str, parent: &str, seq: u64| SubagentEvent {
            seq,
            timestamp_ms: 1,
            host_key: HOST.into(),
            session_id: "sess-1".into(),
            parent_window_id: parent.into(),
            ancestor_windows: Vec::new(),
            id: format!("sa-{name}"),
            name: Some(name.into()),
            window_id: entry(name, parent).window_id,
            block_id: String::new(),
            resume_id: None,
            cli_session_id: None,
            event: olo_rex_link::agents::minder::ESCALATION.into(),
            state: SubagentLiveState::WaitingQuestion,
            summary: Some(format!("{name} needs a word")),
            last_message: None,
            approval: None,
            error: None,
            tail: Vec::new(),
            dedupe_key: String::new(),
            answers: None,
            minding: None,
        };
        let scope = FollowScope::Subtree { session: "sess-1".into(), window: "win-lead".into(), child: None, block: None };
        let mut log = SubagentEventLog::default();
        let mut wrong = Vec::new();
        // Others' escalations, received one by one: no line, and the cursor past each.
        let mut last = 0;
        for _ in 0..2100 {
            let seq = log.push_beside(escalation("theirs", "win-sibling", 0));
            let mut ev = escalation("theirs", "win-sibling", seq);
            ev.seq = seq;
            let (said, now) = told_after(Ok(Told::Escalation { event: Box::new(ev) }), last, |e| scope.sees_event(e), &log);
            if !said.is_empty() {
                wrong.push(format!("another's escalation told: {said:?}"));
                break;
            }
            last = now;
        }
        if last != log.latest_seq() {
            wrong.push(format!("the cursor left behind at {last}, the log at {}", log.latest_seq()));
        }
        // Its own, then fallen behind with them still in the log: told them, no gap.
        for i in 0..3 {
            log.push_beside(escalation(&format!("ours{i}"), "win-lead", 0));
        }
        let (said, after) = told_after(Err(broadcast::error::RecvError::Lagged(3)), last, |e| scope.sees_event(e), &log);
        let names: Vec<String> = said.iter().map(|t| serde_json::to_value(t).unwrap()).map(|v| v["event"]["name"].as_str().unwrap_or("gap").to_owned()).collect();
        if names != ["ours0", "ours1", "ours2"] {
            wrong.push(format!("fallen behind with its own in the log: {names:?}"));
        }
        // The log moved past some of its own: said so, its cursor given.
        for _ in 0..2100 {
            log.push_beside(escalation("ours-lost", "win-lead", 0));
        }
        let (said, _) = told_after(Err(broadcast::error::RecvError::Lagged(2100)), after, |e| scope.sees_event(e), &log);
        if !said.first().is_some_and(|t| matches!(t, Told::Gap { after: a } if *a == after)) {
            wrong.push(format!("the log moved past its own, no gap said: {:?}", said.first()));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[tokio::test]
    async fn a_list_cannot_claim_a_pane_from_a_stale_session_view() {
        let mut wrong = Vec::new();
        for race in ["first invalidated", "overlap", "first request newest", "legacy overlap", "destroyed", "moved before list", "moved before stop"] {
            let waiting = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let closes = Arc::new(AtomicUsize::new(0));
            let (entered, resume, closed) = (waiting.clone(), release.clone(), closes.clone());
            let mock = spawn_mock_service(
                "delayed-list",
                Arc::new(move |i, method, _| {
                    let (entered, resume, closed, method) = (entered.clone(), resume.clone(), closed.clone(), method.to_owned());
                    Box::pin(async move {
                        if method == "session.close_window" {
                            closed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                        if method != "session.view" {
                            return Ok(json!({"content":"ready"}));
                        }
                        if i == 0 && !race.starts_with("moved") {
                            entered.notify_one();
                            tokio::time::timeout(Duration::from_secs(5), resume.notified()).await.expect("release the first view");
                        }
                        if i != 0 && race == "destroyed" {
                            return Err(("session_not_found", "session closed".into()));
                        }
                        let newest = (i == 0) == (race == "first request newest");
                        let (left, right) = if newest { ("other", "lead") } else { ("lead", "other") };
                        let mut view = json!({"session_id":"sess-1", "active_window_id":"left", "windows":[
                            {"window_id":"left","layers":[{"blocks":[{"block_id":left}]}]},
                            {"window_id":"right","layers":[{"blocks":[{"block_id":right}]}]},
                            {"window_id":"win-sa-left","layers":[{"blocks":[{"block_id":"blk-sa-left"}]}]},
                            {"window_id":"win-sa-right","layers":[{"blocks":[{"block_id":"blk-sa-right"}]}]}
                        ]});
                        if race != "legacy overlap" {
                            view["revision"] = json!(if newest { 2 } else { 1 });
                        }
                        Ok(view)
                    })
                }),
            )
            .await;
            let service = &mock.service;
            for side in ["left", "right"] {
                let mut worker = test_entry(&format!("sa-{side}"), &format!("worker-{side}"));
                worker.parent_window_id = side.to_owned();
                worker.cli = olo_rex_link::agents::AgentCli::Command;
                let mut st = service.lock();
                st.live.insert(worker.id.clone(), Live::new());
                st.reg.register(worker);
            }
            let mut req = Request { session: "sess-1".into(), block: "lead".into(), op: "list".into(), args: vec!["--json".into(), "--fast".into()], ..Default::default() };
            let invalidate = || Event::Session { session: "sess-1".into(), kind: "session_view_changed".into(), payload: json!({}) };
            let caller = if race.starts_with("moved") {
                let caller = service.caller(&req, None).await;
                service.on_event(invalidate()).await;
                caller
            } else {
                let change = async {
                    tokio::time::timeout(Duration::from_secs(5), waiting.notified()).await.expect("first session.view");
                    match race {
                        "destroyed" => service.on_event(Event::Server { kind: "session_destroyed".into(), payload: json!({"session_id":"sess-1"}) }).await,
                        "overlap" | "first request newest" | "legacy overlap" => service.refresh("sess-1").await.unwrap(),
                        _ => service.on_event(invalidate()).await,
                    }
                    release.notify_one();
                };
                tokio::join!(service.caller(&req, None), change).0
            };
            if race == "moved before stop" {
                req.op = "stop".into();
                req.args = ["left", "--tree", "--force", "--json"].map(str::to_owned).to_vec();
            }
            let reply = service.agent_op(&req, &caller).await;
            let correct = match race {
                "destroyed" => !reply.ok,
                "moved before stop" => !reply.ok && closes.load(std::sync::atomic::Ordering::SeqCst) == 0,
                _ => reply.ok && reply.data["parent_certain"] == true && reply.data["parent_window_id"] == "right" && reply.data["subagents"][0]["id"] == "sa-right",
            };
            if !correct {
                wrong.push(format!("{race}: ok={}, parent={}, child={}, error={}", reply.ok, reply.data["parent_window_id"], reply.data["subagents"][0]["id"], reply.stderr.trim()));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A pane's window is known by a fresh reading of its session alone:
    /// where the session has changed and can't be read again, a follower
    /// naming the pane is told nothing; and one whose pane has moved since
    /// it began is told nothing more of the window it was in (Astra, round
    /// 3: the old map was taken as read, and a pane moved kept its old
    /// window's following).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_follower_is_scoped_by_a_fresh_reading_of_its_pane() {
        // (Where `session.view` says the lead's pane is, or no answer at all.)
        let lead_in: Arc<std::sync::Mutex<Option<&'static str>>> = Arc::new(std::sync::Mutex::new(None));
        let said = lead_in.clone();
        let mock = spawn_mock_service(
            "follow-fresh",
            Arc::new(move |_idx, method, _payload| {
                let (method, at) = (method.to_owned(), *said.lock().unwrap());
                Box::pin(async move {
                    if method != "session.view" {
                        return Ok(json!({ "modes": [] }));
                    }
                    let Some(at) = at else { return Err(("unavailable", "the server is busy".to_owned())) };
                    let blocks = |w: &str| if w == at { json!([{ "block_id": "blk-lead" }, { "block_id": format!("blk-{w}") }]) } else { json!([{ "block_id": format!("blk-{w}") }]) };
                    Ok(json!({ "session_id": "sess-1", "active_window_id": "win-lead", "windows": [
                        { "window_id": "win-lead", "layers": [{ "blocks": blocks("win-lead") }] },
                        { "window_id": "win-sibling", "layers": [{ "blocks": blocks("win-sibling") }] },
                    ] }))
                })
            }),
        )
        .await;
        {
            let mut st = mock.service.lock();
            st.sessions.insert(
                "sess-1".into(),
                Sess {
                    windows: HashSet::from(["win-lead".into(), "win-sibling".into()]),
                    blocks: HashMap::from([("blk-lead".into(), "win-lead".into()), ("blk-sibling".into(), "win-sibling".into())]),
                    active: Some("win-lead".into()),
                    fresh: false,
                    attached: true,
                    ..Sess::default()
                },
            );
            let ours = test_entry("sa-ours", "ours");
            let mut theirs = test_entry("sa-theirs", "theirs");
            theirs.parent_window_id = "win-sibling".into();
            theirs.parent_block_id = Some("blk-sibling".into());
            for e in [ours, theirs] {
                st.live.insert(e.id.clone(), Live::new());
                st.reg.entries.push(e);
            }
        }
        let open = |req: Request| {
            let service = mock.service.clone();
            async move {
                use tokio::io::AsyncWriteExt as _;
                let (ours, theirs) = tokio::net::UnixStream::pair().unwrap();
                tokio::spawn(service.serve_one(theirs));
                let (read, mut write) = ours.into_split();
                write.write_all(format!("{}\n", serde_json::to_string(&req).unwrap()).as_bytes()).await.unwrap();
                (tokio::io::BufReader::new(read), write)
            }
        };
        async fn line(r: &mut tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>) -> (Option<usize>, String) {
            use tokio::io::AsyncBufReadExt as _;
            let mut l = String::new();
            let n = tokio::time::timeout(Duration::from_secs(5), r.read_line(&mut l)).await.ok().and_then(Result::ok);
            (n, l)
        }
        let follow = || Request { op: "follow".into(), block: "blk-lead".into(), session: "sess-1".into(), ..Default::default() };
        let mut wrong = Vec::new();
        // Changed, and not to be read again: refused, nothing told.
        let (mut r, _w) = open(follow()).await;
        let (_, first) = line(&mut r).await;
        let refused: Value = serde_json::from_str(first.trim()).unwrap_or_default();
        if refused["code"] != 75 {
            wrong.push(format!("a pane known by an old map alone, told: {first}"));
        }
        // Read fresh: its own window's. Then moved to the sibling's window.
        *lead_in.lock().unwrap() = Some("win-lead");
        let (mut r, _w) = open(follow()).await;
        let (_, snap) = line(&mut r).await;
        if !snap.contains("\"sa-ours\"") || snap.contains("sa-theirs") {
            wrong.push(format!("the lead's snapshot: {snap}"));
        }
        *lead_in.lock().unwrap() = Some("win-sibling");
        if let Some(sess) = mock.service.lock().sessions.get_mut("sess-1") {
            sess.fresh = false;
        }
        mock.service.tell("sa-ours", SubagentLiveState::WaitingQuestion, Some("our question?".into()));
        let (_, after) = line(&mut r).await;
        if after.contains("our question?") {
            wrong.push(format!("a pane moved away was told its old window's question: {after}"));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A follower is told what its own pane or child may see (Astra and Neon,
    /// round 2): a pane named and not found is told nothing; a lead's pane its
    /// own subtree, in its snapshot and its updates, never a sibling's agent
    /// or its question; a child's following ends with the child; and what a
    /// follower or a watch sends that is no part of the protocol is let go,
    /// never gathered.
    #[tokio::test]
    async fn a_follower_is_told_what_its_pane_may_see() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mock = spawn_mock_service("follow-scope", Arc::new(move |_idx, _method, _payload| Box::pin(async move { Ok(json!({ "modes": [] })) }))).await;
        {
            let mut st = mock.service.lock();
            st.sessions.insert(
                "sess-1".into(),
                Sess {
                    windows: HashSet::from(["win-lead".into(), "win-sibling".into()]),
                    blocks: HashMap::from([("blk-lead".into(), "win-lead".into()), ("blk-sibling".into(), "win-sibling".into())]),
                    active: Some("win-lead".into()),
                    fresh: true,
                    attached: true,
                    ..Sess::default()
                },
            );
            let mut ours = test_entry("sa-ours", "ours");
            ours.cli = olo_rex_link::agents::AgentCli::Codex;
            let mut theirs = test_entry("sa-theirs", "theirs");
            theirs.parent_window_id = "win-sibling".into();
            theirs.parent_block_id = Some("blk-sibling".into());
            for e in [ours, theirs] {
                st.live.insert(e.id.clone(), Live::new());
                st.reg.entries.push(e);
            }
        }
        let mut wrong = Vec::new();
        let open = |req: Request| {
            let service = mock.service.clone();
            async move {
                let (ours, theirs) = tokio::net::UnixStream::pair().unwrap();
                tokio::spawn(service.serve_one(theirs));
                let (read, mut write) = ours.into_split();
                write.write_all(format!("{}\n", serde_json::to_string(&req).unwrap()).as_bytes()).await.unwrap();
                (tokio::io::BufReader::new(read), write)
            }
        };
        async fn line(r: &mut tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>) -> (Option<usize>, String) {
            use tokio::io::AsyncBufReadExt as _;
            let mut l = String::new();
            let n = tokio::time::timeout(Duration::from_secs(5), r.read_line(&mut l)).await.ok().and_then(Result::ok);
            (n, l)
        }
        // A pane named and not found: refused, nothing told.
        let (mut r, _w) =
            open(Request { op: "follow".into(), block: "blk-nowhere".into(), session: "sess-1".into(), caps: vec![olo_rex_link::agents::wire::CAP_ESCALATION.into()], ..Default::default() }).await;
        let (_, first) = line(&mut r).await;
        let refused: Value = serde_json::from_str(first.trim()).unwrap_or_default();
        if refused["ok"] != false || refused["code"] != 75 {
            wrong.push(format!("a pane not found, told: {first}"));
        }
        // A new desktop can distinguish a quiet turn in its host feed.
        // An older desktop reads the same entry without the optional field.
        #[derive(serde::Deserialize)]
        struct OlderView {
            #[serde(flatten)]
            entry: NativeSubagent,
            state: SubagentLiveState,
            #[serde(default)]
            summary: Option<String>,
        }
        let working = || mock.service.tell_locked(&mut mock.service.lock(), "sa-ours", SubagentLiveState::Working, None, true);
        working();
        let tabs = vec![olo_rex_link::agents::wire::CAP_TABS.to_owned()];
        for caps in [vec![], tabs.clone()] {
            let desktop = !caps.is_empty();
            let (mut read, _write) = open(Request { op: "follow".into(), caps, ..Default::default() }).await;
            let (_, snap) = line(&mut read).await;
            let snapshot: Value = serde_json::from_str(&snap).unwrap();
            let ours = snapshot["agents"].as_array().unwrap().iter().find(|a| a["id"] == "sa-ours").unwrap();
            assert_eq!(ours.get("codex_turn"), desktop.then_some(&Value::Bool(true)));
            let old: OlderView = serde_json::from_value(ours.clone()).unwrap();
            assert_eq!(old.entry.id, "sa-ours");
            assert_eq!(old.state, SubagentLiveState::Working);
            assert!(old.summary.is_none());
        }
        // Even if it asks for tabs, a pane only sees the usual state.
        let (mut r, mut w) = open(Request { op: "follow".into(), block: "blk-lead".into(), session: "sess-1".into(), caps: tabs, ..Default::default() }).await;
        let (_, snap) = line(&mut r).await;
        assert!(!snap.contains("codex_turn"), "{snap}");
        if !snap.contains("\"sa-ours\"") || snap.contains("sa-theirs") {
            wrong.push(format!("the lead's snapshot: {snap}"));
        }
        mock.service.tell("sa-theirs", SubagentLiveState::WaitingQuestion, Some("their secret question?".into()));
        mock.service.tell("sa-ours", SubagentLiveState::WaitingQuestion, Some("our question?".into()));
        let (_, update) = line(&mut r).await;
        if !update.contains("our question?") || update.contains("their secret question") {
            wrong.push(format!("the lead's first update after a sibling's: {update}"));
        }
        working();
        let (_, update) = line(&mut r).await;
        assert!(update.contains("sa-ours") && !update.contains("codex_turn"), "{update}");
        // (What it sends, no part of the protocol: let go, the following goes on.)
        w.write_all(&vec![b'x'; 64 * 1024]).await.unwrap();
        mock.service.tell("sa-ours", SubagentLiveState::Idle, Some("at prompt".into()));
        let (_, more) = line(&mut r).await;
        if !more.contains("\"sa-ours\"") {
            wrong.push(format!("the following, after what its follower sent: {more}"));
        }
        // Fill the follower's 64 slots without yielding. Its next update
        // must follow the replacement snapshot, even with old frames queued.
        for i in 0..80 {
            mock.service.tell("sa-ours", SubagentLiveState::WaitingQuestion, Some(format!("question {i}")));
        }
        let (_, snapshot) = line(&mut r).await;
        assert!(snapshot.contains("\"agents\"") && snapshot.contains("question 79"), "{snapshot}");
        mock.service.tell("sa-ours", SubagentLiveState::Idle, Some("answered".into()));
        let (_, next) = line(&mut r).await;
        assert!(next.contains("answered"), "after a replacement snapshot: {next}");
        // A watch whose asker sends a line with no end before its answer: let go at once.
        let began = Instant::now();
        let (mut r, mut w) = open(Request {
            op: "watch".into(),
            args: vec!["ours".into(), "--on".into(), "exited".into(), "--timeout".into(), "5".into(), "--json".into()],
            block: "blk-lead".into(),
            session: "sess-1".into(),
            ..Default::default()
        })
        .await;
        let (_, taken) = line(&mut r).await;
        w.write_all(&vec![b'y'; 64 * 1024]).await.unwrap();
        let mut rest = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(8), r.read_to_end(&mut rest)).await;
        if taken != "\n" || began.elapsed() >= Duration::from_secs(3) {
            wrong.push(format!("a watch sent a line with no end kept on for {:?} ({taken:?})", began.elapsed()));
        }
        // A child's following: its own subtree, and over once the child is.
        let (mut r, _w) = open(Request { op: "follow".into(), block: "blk-sa-ours".into(), session: "sess-1".into(), ..Default::default() }).await;
        let (_, snap) = line(&mut r).await;
        if snap.contains("sa-theirs") || !snap.contains("\"agents\":[]") {
            wrong.push(format!("the child's snapshot: {snap}"));
        }
        mock.service.lock().reg.entries.iter_mut().filter(|e| e.id == "sa-ours").for_each(|e| e.exited_at = Some(1));
        mock.service.said(Frame::Gone { id: "sa-else".into() });
        let (n, after) = line(&mut r).await;
        if n != Some(0) {
            wrong.push(format!("an exited child's following went on: {n:?} {after}"));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Ben, 2026-12-02: "often when an agent in rex launches a shell or
    /// another subagent it seems like sometimes it forgets to put it under
    /// itself and so i end up with a tab for it at the top level".
    ///
    /// A tab a child's command makes with `rex` (the server's words of
    /// it: who connected, read as it did; the pane it made; the tab) is
    /// placed under the child's tab, and a desktop that asked for tabs is
    /// told it (one of before isn't: it would take it for a child). A
    /// helper started from inside that tab stands under it, and under the
    /// child when the tab closes: never at the top level. And whose a tab
    /// is where no child's process made it: the pane its maker's
    /// environment names, where an agent ran the maker from that pane;
    /// nobody's for a person's own shell there; nobody's by a pane the
    /// maker doesn't run in (a server's for many windows, Codex's), and
    /// then its Codex child's where its conversation says whose.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_tab_an_agents_command_makes_is_placed_under_it() {
        use super::super::maker::{Kin, Ran};
        use std::sync::atomic::Ordering::SeqCst;
        // (The session's tabs as `session.view` has them, and the pane's
        // own program as the server says it.)
        let windows: Arc<std::sync::Mutex<Vec<&'static str>>> = Arc::new(std::sync::Mutex::new(vec!["lead", "sa-ours"]));
        let pane_pid = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let (shown, pid) = (windows.clone(), pane_pid.clone());
        let mock = spawn_mock_service(
            "tab-made",
            Arc::new(move |_idx, method, _payload| {
                let (method, shown, pid) = (method.to_owned(), shown.lock().unwrap().clone(), pid.load(SeqCst));
                Box::pin(async move {
                    match method.as_str() {
                        "session.view" => {
                            let windows: Vec<Value> = shown.iter().map(|w| json!({ "window_id": format!("win-{w}"), "layers": [{ "blocks": [{ "block_id": format!("blk-{w}") }] }] })).collect();
                            Ok(json!({ "session_id": "sess-1", "active_window_id": "win-lead", "windows": windows }))
                        }
                        "com.superlogical.terminal.process" => Ok(json!({ "child": { "pid": pid, "name": "sh" } })),
                        _ => Ok(json!({ "modes": [] })),
                    }
                })
            }),
        )
        .await;
        {
            let mut st = mock.service.lock();
            st.sessions.insert(
                "sess-1".into(),
                Sess {
                    windows: HashSet::from(["win-lead".into(), "win-sa-ours".into()]),
                    blocks: HashMap::from([("blk-lead".into(), "win-lead".into()), ("blk-sa-ours".into(), "win-sa-ours".into())]),
                    active: Some("win-lead".into()),
                    fresh: false,
                    attached: true,
                    ..Sess::default()
                },
            );
            let ours = test_entry("sa-ours", "ours");
            let mut live = Live::new();
            live.pid = Some(2_000_000_001);
            st.live.insert(ours.id.clone(), live);
            st.reg.entries.push(ours);
        }
        let open = |caps: Vec<String>| {
            let service = mock.service.clone();
            async move {
                use tokio::io::AsyncWriteExt as _;
                let (ours, theirs) = tokio::net::UnixStream::pair().unwrap();
                tokio::spawn(service.serve_one(theirs));
                let (read, mut write) = ours.into_split();
                let req = Request { op: "follow".into(), caps, ..Default::default() };
                write.write_all(format!("{}\n", serde_json::to_string(&req).unwrap()).as_bytes()).await.unwrap();
                (tokio::io::BufReader::new(read), write)
            }
        };
        async fn frame(r: &mut tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>) -> Option<Frame> {
            use tokio::io::AsyncBufReadExt as _;
            let mut l = String::new();
            tokio::time::timeout(Duration::from_secs(5), r.read_line(&mut l)).await.ok()?.ok()?;
            serde_json::from_str(l.trim()).ok()
        }
        let (mut desktop, _w1) = open(vec![olo_rex_link::agents::wire::CAP_TABS.to_owned()]).await;
        let (mut before, _w2) = open(Vec::new()).await;
        assert!(matches!(frame(&mut desktop).await, Some(Frame::Snapshot { agents, .. }) if agents.len() == 1));
        assert!(matches!(frame(&mut before).await, Some(Frame::Snapshot { .. })));

        // A command of the child's (the child's program is of its family)
        // runs `rex run`: the server says who connected, the pane it made,
        // then the tab.
        let said = |kind: &str, payload: Value| Event::Session { session: "sess-1".into(), kind: kind.into(), payload };
        let maker = Maker { chain: vec![Kin { pid: 2_000_000_002, began: 1 }, Kin { pid: 2_000_000_001, began: 1 }], block: None, codex_thread: None };
        mock.service.on_event(Event::Made { session: "sess-1".into(), client: "client:9".into(), maker }).await;
        mock.service.on_event(said("block_owner_changed", json!({ "block_id": "blk-made", "owner": "client:9", "reason": "create" }))).await;
        windows.lock().unwrap().push("made");
        mock.service.on_event(said("window_created", json!({ "window_id": "win-made", "label": "b8-verify" }))).await;
        mock.service.on_event(said("client_disconnected", json!({ "client_id": "client:9" }))).await;
        let Some(Frame::Agent { agent: tab }) = frame(&mut desktop).await else { panic!("the desktop is told the tab") };
        assert!(tab.entry.tab && tab.entry.id.starts_with("tab-"), "{:?}", tab.entry);
        assert_eq!(
            (tab.entry.window_id.as_str(), tab.entry.block_id.as_str(), tab.entry.parent_window_id.as_str(), tab.entry.parent_block_id.as_deref(), tab.entry.title.as_str()),
            ("win-made", "blk-made", "win-sa-ours", Some("blk-sa-ours"), "b8-verify")
        );
        // (A place in the tree, and no child: nothing an agent lists, watches or stops.)
        assert!(mock.service.lock().reg.entries.iter().all(|e| e.window_id != "win-made"));

        // A helper started from inside that tab (`olo agent start` there:
        // its parent is the tab it was asked from). Then the tab closes.
        {
            let mut st = mock.service.lock();
            let mut helper = test_entry("sa-helper", "helper");
            helper.parent_window_id = "win-made".into();
            helper.parent_block_id = Some("blk-made".into());
            st.live.insert(helper.id.clone(), Live::new());
            st.reg.entries.push(helper);
        }
        windows.lock().unwrap().retain(|w| *w != "made");
        mock.service.on_event(said("window_closed", json!({ "window_id": "win-made" }))).await;
        let Some(Frame::Agent { agent: moved }) = frame(&mut desktop).await else { panic!("the desktop is told where the helper stands") };
        assert_eq!((moved.entry.id.as_str(), moved.entry.parent_window_id.as_str(), moved.entry.parent_block_id.as_deref()), ("sa-helper", "win-sa-ours", Some("blk-sa-ours")), "under the child");
        assert!(matches!(frame(&mut desktop).await, Some(Frame::Gone { id }) if id == tab.entry.id));
        assert!(mock.service.lock().reg.tabs.is_empty());
        // A desktop of before: the helper's move, and never the tab.
        let Some(Frame::Agent { agent: first }) = frame(&mut before).await else { panic!("a desktop of before is told the helper's move") };
        assert_eq!((first.entry.id.as_str(), first.entry.tab), ("sa-helper", false));

        // Whose a tab is where no child's process made it. An agent's
        // command, run from the agent's pane (the pane's own program is
        // of its family, and an agent's):
        let from = |ran: &Ran| Arc::new(ran.maker());
        let whose = |maker: Arc<Maker>| {
            let service = mock.service.clone();
            async move { service.parent_of_maker("sess-1", &maker).await.map(|(window, block, _)| (window, block)) }
        };
        let agent = Ran::new(true, &[("REX_BLOCK", "blk-lead")]);
        pane_pid.store(agent.shell.id() as i32, SeqCst);
        assert_eq!(whose(from(&agent)).await, Some(("win-lead".to_owned(), Some("blk-lead".to_owned()))));
        // A person's own shell in that pane: the tab is theirs.
        let shell = Ran::new(false, &[("REX_BLOCK", "blk-lead")]);
        pane_pid.store(shell.shell.id() as i32, SeqCst);
        assert_eq!(whose(from(&shell)).await, None);
        // A pane the maker doesn't run in (the pane's program is none of its family): nobody's by that…
        let codex = Ran::new(true, &[("REX_BLOCK", "blk-lead"), ("CODEX_THREAD_ID", "thread-7")]);
        pane_pid.store(shell.shell.id() as i32, SeqCst);
        assert_eq!(whose(from(&codex)).await, None);
        // …and its Codex child's, where the maker's conversation is that child's.
        {
            let mut st = mock.service.lock();
            let ours = st.reg.entries.iter_mut().find(|e| e.id == "sa-ours").unwrap();
            ours.cli = olo_rex_link::agents::AgentCli::Codex;
            ours.cli_session_id = Some("thread-7".into());
        }
        assert_eq!(whose(from(&codex)).await, Some(("win-sa-ours".to_owned(), Some("blk-sa-ours".to_owned()))));
    }

    /// A follower that asks for escalations is told only its own
    /// subtree's (round 1: a lead's pane, or a child, was told a sibling
    /// lead's words), and one that falls behind is caught up from the log,
    /// in order, with a word where the log has moved past some of them.
    #[tokio::test]
    async fn follow_escalations_keep_to_their_subtree_and_are_caught_up() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
        let mock = spawn_mock_service("follow-esc", Arc::new(move |_idx, _method, _payload| Box::pin(async move { Ok(json!({ "modes": [] })) }))).await;
        {
            let mut st = mock.service.lock();
            st.sessions.insert(
                "sess-1".into(),
                Sess {
                    windows: HashSet::from(["win-lead".into()]),
                    blocks: HashMap::from([("blk-lead".into(), "win-lead".into())]),
                    active: Some("win-lead".into()),
                    fresh: true,
                    attached: true,
                    ..Sess::default()
                },
            );
        }
        let escalation = |name: &str, parent: &str| {
            let mut e = test_entry(&format!("sa-{name}"), name);
            e.parent_window_id = parent.into();
            let mut ev = mock.service.event_of(&e, SubagentLiveState::WaitingQuestion, Some(format!("{name} needs a word")), String::new());
            ev.event = olo_rex_link::agents::minder::ESCALATION.to_owned();
            ev
        };
        // A follower in the lead's pane (its block named), asking for escalations.
        let (ours, theirs) = tokio::net::UnixStream::pair().unwrap();
        let serving = tokio::spawn(mock.service.clone().serve_one(theirs));
        let (read, mut write) = ours.into_split();
        let mut lines = tokio::io::BufReader::new(read).lines();
        let req = Request { op: "follow".into(), block: "blk-lead".into(), session: "sess-1".into(), caps: vec![olo_rex_link::agents::wire::CAP_ESCALATION.into()], ..Default::default() };
        write.write_all(format!("{}\n", serde_json::to_string(&req).unwrap()).as_bytes()).await.unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), lines.next_line()).await.unwrap().unwrap().unwrap();
        assert!(first.contains("\"snapshot\""), "{first}");
        async fn next(lines: &mut tokio::io::Lines<tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>>) -> Value {
            serde_json::from_str::<Value>(&tokio::time::timeout(Duration::from_secs(5), lines.next_line()).await.expect("a line").unwrap().unwrap()).unwrap()
        }
        // One of a sibling lead's, then one of its own: told its own alone.
        mock.service.record_beside(escalation("other", "win-sibling"));
        mock.service.record_beside(escalation("ours", "win-lead"));
        let told = next(&mut lines).await;
        assert_eq!((&told["t"], &told["event"]["name"]), (&json!("escalation"), &json!("ours")), "{told}");
        // Five at once, the channel holding two: caught up from the log, in order.
        for i in 0..5 {
            mock.service.record_beside(escalation(&format!("burst{i}"), "win-lead"));
        }
        for i in 0..5 {
            let told = next(&mut lines).await;
            assert_eq!(told["event"]["name"], json!(format!("burst{i}")), "{told}");
        }
        // Behind past the log's ring: said, with the cursor to watch on from, then what is left.
        let before = mock.service.lock().log.latest_seq();
        for i in 0..3 {
            mock.service.record_beside(escalation(&format!("lost{i}"), "win-lead"));
        }
        for _ in 0..2100 {
            mock.service.record_beside(escalation("noise", "win-sibling"));
        }
        mock.service.record_beside(escalation("after", "win-lead"));
        let gap = next(&mut lines).await;
        assert_eq!((&gap["t"], &gap["after"]), (&json!("gap"), &json!(before)), "{gap}");
        let after = next(&mut lines).await;
        assert_eq!(after["event"]["name"], json!("after"), "{after}");
        serving.abort();
    }

    /// A watch is told the prompt that stands, its asker of this build or
    /// of the build before (no `caps`, no `standing_after`: a pane's watch
    /// of before was caught up, and round 2 took a gate on such askers
    /// away). And a turn's one wait (`send --wait`, `run`:
    /// `Request::watcher`) is told it under its own label, never the
    /// tab's, so a `watch --follow` in the same tab is told it all the
    /// same (Neon 8, Astra 17).
    #[tokio::test]
    async fn a_watch_is_answered_as_its_asker_understands_and_a_turn_wait_keeps_its_own() {
        let mock = spawn_mock_service(
            "watch-caps",
            Arc::new(move |_idx, method, _payload| {
                let method = method.to_owned();
                Box::pin(async move {
                    if method == "com.superlogical.terminal.format" {
                        return Ok(json!({ "content": asking_screen("cargo publish") }));
                    }
                    Ok(json!({ "modes": [] }))
                })
            }),
        )
        .await;
        let mut child = test_entry("sa-cap", "publisher");
        child.block_id = "blk-cap".into();
        child.window_id = "win-cap".into();
        {
            let mut st = mock.service.lock();
            st.sessions.insert(
                "sess-1".into(),
                Sess {
                    windows: HashSet::from(["win-lead".into(), "win-cap".into()]),
                    blocks: HashMap::from([("blk-lead".into(), "win-lead".into()), ("blk-cap".into(), "win-cap".into())]),
                    active: Some("win-lead".into()),
                    fresh: true,
                    attached: true,
                    ..Sess::default()
                },
            );
            st.reg.register(child.clone());
            st.live.insert(child.id.clone(), Live::new());
        }
        let looked = mock.service.look(&child, false).await;
        let mut ev = mock.service.event_of(&child, SubagentLiveState::WaitingApproval, Some("cargo publish".into()), "ap:standing".into());
        ev.approval = looked.cls.approval.as_ref().map(|ap| Service::approval_json_of(ap, &[], looked.boxed.as_ref()));
        let asked_at = mock.service.record(ev);
        let later = mock.service.record(mock.service.event_of(&test_entry("sa-other", "other"), SubagentLiveState::Working, Some("busy".into()), "w".into()));
        assert!(later > asked_at);
        let lead = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-lead".into()), window_from_block: true, block: Some("blk-lead".into()), child: None };
        // (A watch that is to be answered gets ten seconds, and is answered at once; one that is
        // to time out, one.)
        let watch_within = |caps: Vec<String>, watcher: Option<&str>, secs: &str| Request {
            op: "watch".into(),
            args: vec!["publisher".into(), "--since".into(), later.to_string(), "--on".into(), "approval".into(), "--timeout".into(), secs.into(), "--json".into()],
            caps,
            watcher: watcher.map(str::to_owned),
            ..Default::default()
        };
        let watch = |caps: Vec<String>, watcher: Option<&str>| watch_within(caps, watcher, "1");
        let answered = |caps: Vec<String>, watcher: Option<&str>| watch_within(caps, watcher, "10");
        let seen = |key: &str| mock.service.lock().watcher_seen.get(&(key.to_owned(), child.id.clone())).copied();
        let standing = || vec![olo_rex_link::agents::wire::CAP_STANDING.to_owned()];

        // An asker of the build before (no caps, no `standing_after`), from a pane:
        // told the prompt that stands, as that build told it (round 2: a gate on
        // such askers took it from them).
        let old = mock.service.agent_op(&answered(Vec::new(), None), &lead).await;
        assert!(old.ok && old.data["standing"] == true, "the build before's pane watch, caught up as it was: {old:?}");
        assert_eq!(seen("win:win-lead"), Some(asked_at));
        // (The tab's watermark put back, for what follows.)
        mock.service.lock().watcher_seen.remove(&("win:win-lead".to_owned(), child.id.clone()));
        // A turn's wait: told it, under its own label.
        let turn = mock.service.agent_op(&answered(standing(), Some("turn-77-1f")), &lead).await;
        assert!(turn.ok && turn.data["standing"] == true, "{turn:?}");
        assert_eq!(seen("watcher:turn-77-1f"), Some(asked_at));
        assert_eq!(seen("win:win-lead"), None, "the tab's own watermark is not the wait's to move");
        // The tab's follow beside it: told it all the same, once.
        let follow = mock.service.agent_op(&answered(standing(), None), &lead).await;
        assert!(follow.ok && follow.data["standing"] == true, "{follow:?}");
        assert_eq!(seen("win:win-lead"), Some(asked_at));
        let again = mock.service.agent_op(&watch(standing(), None), &lead).await;
        assert_eq!(again.code, 124, "told once: {again:?}");
        // (A label that isn't one is no label: the tab's, as before.)
        let bad = mock.service.agent_op(&watch(standing(), Some("no spaces allowed")), &lead).await;
        assert_eq!(bad.code, 124, "{bad:?}");
    }

    #[tokio::test]
    async fn a_watch_buffered_on_the_host_is_replayed_if_the_desktop_never_confirms_it() {
        use olo_rex_link::agents::wire::{WATCH_RECEIVED, WATCH_RELAY, WatchDelivery};
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _};
        let target = MessageTarget::new(olo_rex_link::agents::AgentCli::Claude, None).await;
        let service = &target.mock.service;
        *target.screen.lock().unwrap() = json!({"content":asking_screen("check the project")});
        let child = service.lock().reg.entries[0].clone();
        let looked = service.look(&child, false).await;
        let mut event = service.event_of(&child, SubagentLiveState::WaitingApproval, Some("check the project".into()), "ap:standing".into());
        event.approval = looked.cls.approval.as_ref().map(|ap| Service::approval_json_of(ap, &[], looked.boxed.as_ref()));
        service.record(event);
        let later = service.record(service.event_of(&test_entry("sa-other", "other"), SubagentLiveState::Working, None, "w".into())).to_string();
        let args = ["worker", "--since", &later, "--on", "approval", "--watcher", "private-desktop", "--timeout", "1", "--json"];
        let request = Request { proto: PROTO, op: "watch".into(), session: "sess-1".into(), block: "block:blk-lead".into(), args: args.map(str::to_owned).to_vec(), ..Default::default() };
        for (unwritable, confirm) in [(true, false), (false, false), (false, true)] {
            if unwritable {
                std::fs::create_dir(&service.paths.events).unwrap();
            }
            let (proxy, host) = tokio::net::UnixStream::pair().unwrap();
            let (pipe, mut desktop) = tokio::net::UnixStream::pair().unwrap();
            desktop.write_all(format!("{WATCH_RELAY} {}\n", serde_json::to_string(&request).unwrap()).as_bytes()).await.unwrap();
            let serving = tokio::spawn(service.clone().serve_one(host));
            let forwarding = tokio::task::spawn_blocking(move || {
                let (proxy, pipe) = (proxy.into_std().unwrap(), pipe.into_std().unwrap());
                proxy.set_nonblocking(false).unwrap();
                pipe.set_nonblocking(false).unwrap();
                crate::agentd::client::forward_watch_on(proxy, pipe);
            });
            tokio::time::timeout(Duration::from_secs(8), async {
                let finished = async move {
                    forwarding.await.unwrap();
                    serving.await.unwrap();
                };
                tokio::pin!(finished);
                if !confirm {
                    // The pipe accepts the whole line, but the desktop is gone.
                    // Leave the bytes buffered until the proxy and service finish.
                    desktop.shutdown().await.unwrap();
                    finished.as_mut().await;
                }
                let mut reader = tokio::io::BufReader::new(desktop.take(64 * 1024));
                let mut response = String::new();
                reader.read_line(&mut response).await.unwrap();
                assert_eq!(response, format!("{WATCH_RELAY}\n"));
                response.clear();
                reader.read_line(&mut response).await.unwrap();
                let delivery: WatchDelivery = serde_json::from_str(&response).unwrap();
                let data = &delivery.answer.data;
                if unwritable {
                    assert!(!delivery.held && !delivery.answer.ok && delivery.answer.code == 1, "{delivery:?}");
                    std::fs::remove_dir(&service.paths.events).unwrap();
                    return;
                }
                assert!(delivery.held && delivery.answer.ok && data["id"] == "sa-w" && data["standing"] == true, "{delivery:?}");
                assert!(data.get("receipt").is_none());
                assert!(load_events(&service.paths, 0).last_state_of("sa-w").is_some(), "the reply preceded its journal record");
                if confirm {
                    reader.get_mut().get_mut().write_all(WATCH_RECEIVED).await.unwrap();
                    finished.await;
                }
            })
            .await
            .expect("private watch proxy and service");
        }
        let after = target.ask("watch", &args).await;
        assert_eq!(after.code, 124, "the same approval was delivered after confirmation: {after:?}");
    }

    /// when a tab-minder or lead starts multiple children back-to-back (or bumps its
    /// cursor from `status`) and child A enters `waiting_approval` at or before `since`,
    /// `watch --all --since` must immediately catch A's standing approval without
    /// rewinding the cursor, must not spin-loop if A is left waiting, must catch child B
    /// next, and must catch a newer approval box on A later.
    #[tokio::test]
    async fn watch_since_catches_standing_approval_without_spin_loop() {
        let rule = "─".repeat(60);
        let working = format!("✻ Thinking… (2s)\n{rule}\n❯ \n{rule}\n  esc to interrupt\n");
        let screens: Arc<Mutex<HashMap<String, String>>> =
            Arc::new(Mutex::new(HashMap::from([("blk-a".into(), asking_screen("rex whoami --json")), ("blk-b".into(), asking_screen("ls crates/pool"))])));
        let sc = screens.clone();
        let mock = spawn_mock_service(
            "watch-standing",
            Arc::new(move |_idx, method, payload| {
                let sc = sc.clone();
                let method = method.to_owned();
                let payload = payload.clone();
                Box::pin(async move {
                    if method == "com.superlogical.terminal.format" {
                        let blk = payload["block_id"].as_str().unwrap_or_default();
                        let text = sc.lock().unwrap().get(blk).cloned().unwrap_or_default();
                        return Ok(json!({ "content": text }));
                    }
                    Ok(json!({ "modes": [] }))
                })
            }),
        )
        .await;

        let mut minder = test_entry("sa-tabm", "minder");
        minder.window_id = "win-tabm".into();
        minder.block_id = "blk-tabm".into();
        minder.role = Some("tab-minder".into());

        let mut child_a = test_entry("sa-ca", "child-a");
        child_a.window_id = "win-ca".into();
        child_a.block_id = "blk-a".into();
        child_a.parent_window_id = "win-tabm".into();

        let mut child_b = test_entry("sa-cb", "child-b");
        child_b.window_id = "win-cb".into();
        child_b.block_id = "blk-b".into();
        child_b.parent_window_id = "win-tabm".into();

        {
            let mut st = mock.service.lock();
            st.sessions.insert(
                "sess-1".into(),
                Sess {
                    windows: HashSet::from(["win-lead".into(), "win-tabm".into(), "win-ca".into(), "win-cb".into()]),
                    blocks: HashMap::from([("blk-tabm".into(), "win-tabm".into()), ("blk-a".into(), "win-ca".into()), ("blk-b".into(), "win-cb".into())]),
                    active: Some("win-tabm".into()),
                    fresh: true,
                    attached: true,
                    ..Sess::default()
                },
            );
            st.reg.register(minder.clone());
            st.reg.register(child_a.clone());
            st.reg.register(child_b.clone());
            st.live.insert(child_a.id.clone(), Live::new());
            st.live.insert(child_b.id.clone(), Live::new());
        }

        // Prime live box keys and record both standing approvals BEFORE the watcher's cursor.
        let la = mock.service.look(&child_a, false).await;
        let lb = mock.service.look(&child_b, false).await;
        let box_a = la.boxed.as_ref().expect("child_a box").key.clone();
        let box_b = lb.boxed.as_ref().expect("child_b box").key.clone();

        let mut ev_a = mock.service.event_of(&child_a, SubagentLiveState::WaitingApproval, Some("rex whoami --json".into()), format!("ap:{box_a}"));
        ev_a.approval = la.cls.approval.as_ref().map(|ap| Service::approval_json_with_box(ap, &[], Some(&box_a)));
        let seq_a = mock.service.record(ev_a);

        let mut ev_b = mock.service.event_of(&child_b, SubagentLiveState::WaitingApproval, Some("ls crates/pool".into()), format!("ap:{box_b}"));
        ev_b.approval = lb.cls.approval.as_ref().map(|ap| Service::approval_json_with_box(ap, &[], Some(&box_b)));
        let seq_b = mock.service.record(ev_b);

        // Advance the log past BOTH approvals (simulating another event or a status cursor bump).
        let other = mock.service.event_of(&minder, SubagentLiveState::Working, Some("watching".into()), "work".into());
        let later_cursor = mock.service.record(other);
        assert!(later_cursor > seq_b && seq_b > seq_a);

        let caller =
            crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-tabm".into()), window_from_block: true, block: Some("blk-tabm".into()), child: Some(minder.clone()) };

        // 1. First watch --all --since later_cursor catches child_a immediately, cursor stays >= later_cursor!
        let r1 = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    // (What is expected to come has twenty seconds to: it comes at once, and one second was missed on a loaded machine, 2026-12-01. What must not come keeps its one.)
                    args: vec!["--all".into(), "--since".into(), later_cursor.to_string(), "--on".into(), "approval,question".into(), "--timeout".into(), "20".into(), "--json".into()],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &caller,
            )
            .await;
        assert!(r1.ok, "expected standing approval for child_a: {r1:?}");
        assert_eq!(r1.data["id"], "sa-ca");
        assert_eq!(r1.data["event"], "waiting_approval");
        assert_eq!(r1.data["standing"], true);
        assert_eq!(r1.data["cursor"], later_cursor, "returned cursor must never rewind below since");

        // 2. Second watch --all --since later_cursor skips already-delivered child_a and catches child_b!
        let r2 = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec!["--all".into(), "--since".into(), later_cursor.to_string(), "--on".into(), "approval,question".into(), "--timeout".into(), "20".into(), "--json".into()],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &caller,
            )
            .await;
        assert!(r2.ok, "expected standing approval for child_b: {r2:?}");
        assert_eq!(r2.data["id"], "sa-cb");
        assert_eq!(r2.data["standing"], true);
        assert_eq!(r2.data["cursor"], later_cursor);

        // 3. Third watch with both still waiting on the SAME boxes must NOT spin-loop (times out cleanly)!
        let r3 = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec!["--all".into(), "--since".into(), later_cursor.to_string(), "--on".into(), "approval,question".into(), "--timeout".into(), "1".into(), "--json".into()],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &caller,
            )
            .await;
        assert!(!r3.ok && r3.code == 124, "already-seen standing boxes must not spin-loop: {r3:?}");

        // 4. Child A clears box_a, then raises a brand-new box_a2 at seq_a2, and cursor jumps past it:
        //    watch --all --since must catch box_a2 immediately!
        screens.lock().unwrap().insert("blk-a".into(), working.clone());
        let _ = mock.service.look(&child_a, true).await;
        screens.lock().unwrap().insert("blk-a".into(), asking_screen("cargo test -p olo-rex"));
        let la2 = mock.service.look(&child_a, true).await;
        let box_a2 = la2.boxed.as_ref().expect("child_a second box").key.clone();
        assert_ne!(box_a2, box_a);
        let mut ev_a2 = mock.service.event_of(&child_a, SubagentLiveState::WaitingApproval, Some("cargo test -p olo-rex".into()), format!("ap:{box_a2}"));
        ev_a2.approval = la2.cls.approval.as_ref().map(|ap| Service::approval_json_with_box(ap, &[], Some(&box_a2)));
        let _seq_a2 = mock.service.record(ev_a2);
        let jump_cursor = mock.service.record(mock.service.event_of(&minder, SubagentLiveState::Working, Some("bump".into()), "work2".into()));

        let r4 = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec!["--all".into(), "--since".into(), jump_cursor.to_string(), "--on".into(), "approval,question".into(), "--timeout".into(), "10".into(), "--json".into()],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &caller,
            )
            .await;
        assert!(r4.ok && r4.data["id"] == "sa-ca" && r4.data["standing"] == true && r4.data["cursor"] == jump_cursor, "newer standing box_a2 must be caught: {r4:?}");
    }

    /// Round 1 review regressions (Astra #1, #2, #4, #5, #6, #8, #9, #11, #12 & Neon #1–#7):
    /// handover box-key rotation with real `box:b{n}-{hash}` dedupe keys, busy-sibling
    /// non-starvation, cursorless->cursor transition, answered/working child clearing
    /// `watcher_seen`, `window_from_block == false` + `--watcher` + `--no-standing`,
    /// ring-eviction (`had_gap`) catch-up, `WaitingQuestion` + `of_the_turn_given` turn
    /// filtering, and `Service::exit` pruning of `watcher_seen`.
    #[tokio::test]
    async fn watch_standing_round2_handover_question_starvation_cursorless_and_cleanup() {
        let rule = "─".repeat(60);
        let working = format!("✻ Thinking… (2s)\n{rule}\n❯ \n{rule}\n  esc to interrupt\n");
        let idle = format!("● Done.\n{rule}\n❯ \n{rule}\n  ? for shortcuts\n");
        let screens: Arc<Mutex<HashMap<String, String>>> =
            Arc::new(Mutex::new(HashMap::from([("blk-a".into(), asking_screen("cargo test -p handover...")), ("blk-b".into(), working.clone()), ("blk-q".into(), idle.clone())])));
        let rpc_counts: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
        let sc = screens.clone();
        let rc = rpc_counts.clone();
        let mock = spawn_mock_service(
            "watch-r2",
            Arc::new(move |_idx, method, payload| {
                let sc = sc.clone();
                let rc = rc.clone();
                let method = method.to_owned();
                let payload = payload.clone();
                Box::pin(async move {
                    if method == "com.superlogical.terminal.format" {
                        let blk = payload["block_id"].as_str().unwrap_or_default().to_owned();
                        *rc.lock().unwrap().entry(blk.clone()).or_insert(0) += 1;
                        let text = sc.lock().unwrap().get(&blk).cloned().unwrap_or_default();
                        return Ok(json!({ "content": text }));
                    }
                    Ok(json!({ "modes": [] }))
                })
            }),
        )
        .await;

        let mut minder = test_entry("sa-tm", "minder");
        minder.window_id = "win-tm".into();
        minder.block_id = "blk-tm".into();
        minder.role = Some("tab-minder".into());

        // Live Claude transcript with pending Bash tool_use so handover refresh re-inspects the
        // live transcript rather than blindly copying an unverified pre-handover payload (Astra R3 #1).
        let a_tx_path = mock.service.paths.dir.join("a-transcript.jsonl");
        std::fs::write(
            &a_tx_path,
            concat!(
                "{\"type\":\"user\",\"timestamp\":\"2026-11-28T05:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"run tests\"}}\n",
                "{\"type\":\"assistant\",\"timestamp\":\"2026-11-28T05:00:01Z\",\"message\":{\"role\":\"assistant\",\"stop_reason\":\"tool_use\",\"content\":[{\"type\":\"tool_use\",\"id\":\"tu-a\",\"name\":\"Bash\",\"input\":{\"command\":\"cargo test -p handover -- --full-transcript-cmd\"}}]}}\n"
            ),
        )
        .unwrap();
        let mut child_a = test_entry("sa-a", "child-a");
        child_a.window_id = "win-a".into();
        child_a.block_id = "blk-a".into();
        child_a.parent_window_id = "win-tm".into();
        child_a.transcript_path = Some(a_tx_path.display().to_string());

        let mut child_b = test_entry("sa-b", "child-b");
        child_b.window_id = "win-b".into();
        child_b.block_id = "blk-b".into();
        child_b.parent_window_id = "win-tm".into();

        // Transcript-only WaitingQuestion child (real Claude user + assistant tool_use with stop_reason, Astra R2 #23).
        let tx_path = mock.service.paths.dir.join("q-transcript.jsonl");
        let old_ts = "2026-11-28T05:00:00Z";
        std::fs::write(
            &tx_path,
            format!(
                concat!(
                    "{{\"type\":\"user\",\"timestamp\":\"{ts}\",\"message\":{{\"role\":\"user\",\"content\":\"check port\"}}}}\n",
                    "{{\"type\":\"assistant\",\"timestamp\":\"{ts}\",\"message\":{{\"role\":\"assistant\",\"stop_reason\":\"tool_use\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"tu1\",\"name\":\"AskUserQuestion\",\"input\":{{\"questions\":[{{\"question\":\"Which port?\"}}]}}}}]}}}}\n"
                ),
                ts = old_ts
            ),
        )
        .unwrap();
        let mut child_q = test_entry("sa-q", "child-q");
        child_q.cli = olo_rex_link::agents::AgentCli::Claude;
        child_q.window_id = "win-q".into();
        child_q.block_id = "blk-q".into();
        child_q.parent_window_id = "win-tm".into();
        child_q.transcript_path = Some(tx_path.display().to_string());

        {
            let mut st = mock.service.lock();
            st.sessions.insert(
                "sess-1".into(),
                Sess {
                    windows: HashSet::from(["win-lead".into(), "win-tm".into(), "win-a".into(), "win-b".into(), "win-q".into()]),
                    blocks: HashMap::from([("blk-tm".into(), "win-tm".into()), ("blk-a".into(), "win-a".into()), ("blk-b".into(), "win-b".into()), ("blk-q".into(), "win-q".into())]),
                    active: Some("win-lead".into()),
                    fresh: true,
                    attached: true,
                    ..Sess::default()
                },
            );
            st.reg.register(minder.clone());
            st.reg.register(child_a.clone());
            st.reg.register(child_b.clone());
            st.reg.register(child_q.clone());
            st.live.insert(child_a.id.clone(), Live::new());
            st.live.insert(child_b.id.clone(), Live::new());
            st.live.insert(child_q.id.clone(), Live::new());
        }

        // 1. Handover box-key rotation (Astra #1 / Neon #1): record child_a with an OLD-gen
        //    box key (`b1-g0-oldinc-...`) but real generation-independent dedupe key `box:b1-{hash}`.
        let la = mock.service.look(&child_a, false).await;
        let lb_live = la.boxed.as_ref().expect("live box for child_a");
        let content_key = format!("box:b{}-{:08x}", lb_live.number, lb_live.hash as u32);
        let old_box_key = format!("b{}-g0-oldinc00-{:08x}", lb_live.number, lb_live.hash as u32);
        assert_ne!(old_box_key, lb_live.key);
        let mut ev_a = mock.service.event_of(&child_a, SubagentLiveState::WaitingApproval, Some("cargo test -p handover".into()), content_key);
        let mut ap_json = la.cls.approval.as_ref().map(|ap| Service::approval_json_with_box(ap, &[], Some(&old_box_key))).unwrap();
        // Inject a stale pre-handover command to prove cross-generation refresh ignores it and
        // re-inspects the live transcript to recover the real full command (Astra R3 #1):
        ap_json["command"] = json!("cargo test -p handover -- --stale-pre-handover");
        ap_json["command_from"] = json!("transcript");
        ap_json["arguments"] = json!({ "command": "cargo test -p handover -- --stale-pre-handover" });
        ev_a.approval = Some(ap_json);
        let seq_a = mock.service.record(ev_a);
        // Simulate restart where `live.latest_event` is empty so single-pass ring fallback runs too!
        mock.service.lock().live.get_mut(&child_a.id).unwrap().latest_event = None;

        // 2. Sibling B records a queued Done event AFTER `since_floor` (Astra #6 starvation check).
        let bump = mock.service.record(mock.service.event_of(&minder, SubagentLiveState::Working, Some("bump".into()), "b1".into()));
        let mut ev_b_done = mock.service.event_of(&child_b, SubagentLiveState::Done, Some("b done".into()), "done:1".into());
        ev_b_done.event = "done".into();
        let seq_b_done = mock.service.record(ev_b_done);
        assert!(seq_b_done > bump && bump > seq_a);

        let caller = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-tm".into()), window_from_block: true, block: Some("blk-tm".into()), child: Some(minder.clone()) };

        // `--no-standing` (used by cursorless `--follow`, Astra #12) skips standing child_a and returns B's queued event!
        let follow_caller = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-lead".into()), window_from_block: false, block: None, child: None };
        let r_no_stand = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec![
                        "--all".into(),
                        "--parent".into(),
                        "win-tm".into(),
                        "--since".into(),
                        bump.to_string(),
                        "--no-standing".into(),
                        "--on".into(),
                        "approval,done".into(),
                        "--timeout".into(),
                        "1".into(),
                        "--json".into(),
                    ],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &follow_caller,
            )
            .await;
        assert!(r_no_stand.ok && r_no_stand.data["id"] == "sa-b", "--no-standing must not emit pre-cursor standing approval: {r_no_stand:?}");
        // Verify unverified `window_from_block == false` did NOT pollute `win:win-lead`!
        assert!(!mock.service.lock().watcher_seen.keys().any(|(w, _)| w == "win:win-lead"));

        // Normal watch from tab-minder MUST catch older standing child_a BEFORE newer queued child_b (Astra #6)
        // AND refresh `approval.box` to the current live generation's box key (Astra #1 / Neon #1)!
        let r_stand = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec!["--all".into(), "--since".into(), bump.to_string(), "--on".into(), "approval,done".into(), "--timeout".into(), "20".into(), "--json".into()],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &caller,
            )
            .await;
        assert!(r_stand.ok && r_stand.data["id"] == "sa-a" && r_stand.data["standing"] == true, "older standing approval must beat busy sibling and survive handover key rotation: {r_stand:?}");
        assert_eq!(r_stand.data["cursor"], bump);
        assert_eq!(r_stand.data["approval"]["box"], lb_live.key, "handover standing delivery must refresh approval.box to live box key");
        assert_eq!(r_stand.data["approval"]["command"], "cargo test -p handover -- --full-transcript-cmd", "box refresh must preserve transcript-recovered command");
        assert_eq!(r_stand.data["approval"]["command_from"], "transcript", "box refresh must preserve command_from");
        assert_eq!(r_stand.data["approval"]["arguments"]["command"], "cargo test -p handover -- --full-transcript-cmd", "box refresh must preserve arguments");

        // Next watch from `bump` now delivers sibling B's queued event cleanly!
        let r_sib = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec!["--all".into(), "--since".into(), bump.to_string(), "--on".into(), "approval,done".into(), "--timeout".into(), "20".into(), "--json".into()],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &caller,
            )
            .await;
        assert!(r_sib.ok && r_sib.data["id"] == "sa-b" && r_sib.data["cursor"] == seq_b_done, "queued sibling event must remain intact after standing delivery: {r_sib:?}");

        // 3. Cursorless watch -> cursor watch transition (Astra #11 / Neon #3): a fresh watcher
        //    running WITHOUT `--since` receives child_a once and continuing with `--since <cur>`
        //    must NOT duplicate it!
        let w2_caller = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: None, window_from_block: false, block: None, child: None };
        let r_curless = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec!["sa-a".into(), "--watcher".into(), "det-1".into(), "--on".into(), "approval".into(), "--timeout".into(), "10".into(), "--json".into()],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &w2_caller,
            )
            .await;
        assert!(r_curless.ok && r_curless.data["id"] == "sa-a", "cursorless watch must catch standing approval: {r_curless:?}");
        let cur_after = r_curless.data["cursor"].as_u64().unwrap();
        let r_cur_next = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec![
                        "sa-a".into(),
                        "--watcher".into(),
                        "det-1".into(),
                        "--since".into(),
                        cur_after.to_string(),
                        "--on".into(),
                        "approval".into(),
                        "--timeout".into(),
                        "1".into(),
                        "--json".into(),
                    ],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &w2_caller,
            )
            .await;
        assert!(!r_cur_next.ok && r_cur_next.code == 124, "continuing after cursorless watch must not duplicate standing approval: {r_cur_next:?}");

        // 4. Transcript-only WaitingQuestion + `of_the_turn_given` filter (Astra R1 #4 / R2 #23 / Neon R1 #2):
        //    First verify the SAME real Claude transcript fixture IS delivered for a current turn (no newer expects),
        //    then set `live.expects` to a NEWER send turn and verify a fresh watcher ignores & clears it!
        let q_info = mock.service.inspect(std::slice::from_ref(&child_q)).await;
        let q_turn_ms = q_info.get(&child_q.id).and_then(|v| v["turn_started_ms"].as_u64());
        assert!(q_turn_ms.is_some(), "real Claude user+assistant fixture must report turn_started_ms: {q_info:?}");
        assert_eq!(q_info.get(&child_q.id).and_then(|v| v["transcript_state"].as_str()), Some("waiting"), "fixture must parse as waiting: {q_info:?}");
        let q_key = transcript_question_key(q_info.get(&child_q.id), q_turn_ms);
        let mut ev_q = mock.service.event_of(&child_q, SubagentLiveState::WaitingQuestion, Some("Which port?".into()), q_key);
        ev_q.event = "waiting_question".into();
        let seq_q = mock.service.record(ev_q);
        {
            let mut st = mock.service.lock();
            let ev_q_stored = st.log.last_state_of(&child_q.id).cloned();
            st.live.get_mut(&child_q.id).unwrap().latest_event = ev_q_stored;
        }
        let q_bump = mock.service.record(mock.service.event_of(&minder, SubagentLiveState::Working, Some("qb".into()), "qb".into()));
        assert!(q_bump > seq_q);
        let r_q_live = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec![
                        "sa-q".into(),
                        "--watcher".into(),
                        "det-q-live".into(),
                        "--since".into(),
                        q_bump.to_string(),
                        "--on".into(),
                        "question".into(),
                        "--timeout".into(),
                        "1".into(),
                        "--json".into(),
                    ],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &w2_caller,
            )
            .await;
        assert!(r_q_live.ok && r_q_live.data["id"] == "sa-q" && r_q_live.data["standing"] == true, "current-turn transcript question must be delivered: {r_q_live:?}");
        {
            let mut st = mock.service.lock();
            let lq = st.live.get_mut(&child_q.id).unwrap();
            let newer = q_turn_ms.unwrap() + 60_000;
            lq.expects = Some(olo_rex_link::agents::state::Expected { cursor: seq_q, given_ms: newer, until_ms: newer + 60_000, transcript_len: Some(0), turn_from_ms: newer, seq: 1 });
        }
        let r_q_stale = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec!["sa-q".into(), "--since".into(), q_bump.to_string(), "--on".into(), "question".into(), "--timeout".into(), "1".into(), "--json".into()],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &caller,
            )
            .await;
        assert!(!r_q_stale.ok && r_q_stale.code == 124, "stale pre-send transcript question must not fire after newer expects: {r_q_stale:?}");
        assert_eq!(
            mock.service.lock().watcher_seen.get(&("child:sa-tm".to_owned(), "sa-q".to_owned())).copied(),
            Some(seq_q),
            "positively cleared pre-send question must advance watcher_seen to avoid repeat inspect()"
        );

        // 5. Answered/Working child advances `watcher_seen` on first check so subsequent wakes do 0 RPCs (Neon #2):
        screens.lock().unwrap().insert("blk-a".into(), working.clone());
        let r_cleared = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec![
                        "sa-a".into(),
                        "--watcher".into(),
                        "det-2".into(),
                        "--since".into(),
                        q_bump.to_string(),
                        "--on".into(),
                        "approval".into(),
                        "--timeout".into(),
                        "1".into(),
                        "--json".into(),
                    ],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &w2_caller,
            )
            .await;
        assert!(!r_cleared.ok && r_cleared.code == 124);
        assert_eq!(mock.service.lock().watcher_seen.get(&("watcher:det-2".to_owned(), "sa-a".to_owned())).copied(), Some(seq_a));
        let rpcs_before = rpc_counts.lock().unwrap().get("blk-a").copied().unwrap_or(0);
        let _ = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec![
                        "sa-a".into(),
                        "--watcher".into(),
                        "det-2".into(),
                        "--since".into(),
                        q_bump.to_string(),
                        "--on".into(),
                        "approval".into(),
                        "--timeout".into(),
                        "1".into(),
                        "--json".into(),
                    ],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &w2_caller,
            )
            .await;
        assert_eq!(rpc_counts.lock().unwrap().get("blk-a").copied().unwrap_or(0), rpcs_before, "already-cleared working child must trigger zero follow-up RPCs");

        // 6. Ring eviction (`had_gap`) with unread live approval newer than `since` (Astra #2):
        screens.lock().unwrap().insert("blk-a".into(), asking_screen("cargo check --evict"));
        let la_ev = mock.service.look(&child_a, true).await;
        let box_ev = la_ev.boxed.as_ref().expect("evict box");
        let mut ev_evict = mock.service.event_of(&child_a, SubagentLiveState::WaitingApproval, Some("cargo check --evict".into()), format!("box:b{}-{:08x}", box_ev.number, box_ev.hash as u32));
        ev_evict.approval = la_ev.cls.approval.as_ref().map(|ap| Service::approval_json_with_box(ap, &[], Some(&box_ev.key)));
        let before_evict = mock.service.cursor();
        let seq_evict = mock.service.record(ev_evict);
        {
            let mut st = mock.service.lock();
            let ev_stored = st.log.last_state_of(&child_a.id).cloned();
            st.live.get_mut(&child_a.id).unwrap().latest_event = ev_stored;
            let outsider = test_entry("sa-other", "outsider");
            for i in 0..2050u32 {
                let mut e = SubagentEvent {
                    seq: 0,
                    timestamp_ms: 0,
                    host_key: HOST.into(),
                    session_id: "sess-other".into(),
                    parent_window_id: "win-other".into(),
                    ancestor_windows: Vec::new(),
                    id: outsider.id.clone(),
                    name: outsider.name.clone(),
                    window_id: outsider.window_id.clone(),
                    block_id: outsider.block_id.clone(),
                    resume_id: None,
                    cli_session_id: None,
                    event: "done".into(),
                    state: SubagentLiveState::Done,
                    summary: None,
                    last_message: None,
                    approval: None,
                    error: None,
                    tail: Vec::new(),
                    dedupe_key: format!("flood:{i}"),
                    answers: None,
                    minding: None,
                };
                let s = st.log.push(e.clone());
                e.seq = s;
                st.reg.event_seq = s;
            }
            assert!(st.log.has_gap(before_evict));
        }
        let r_gap = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    // (A delivery expected: answered as soon as it is there, so a budget past a
                    // loaded host's probe costs nothing; one second failed in a whole-suite run.)
                    args: vec!["--all".into(), "--since".into(), before_evict.to_string(), "--on".into(), "approval".into(), "--timeout".into(), "10".into(), "--json".into()],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &caller,
            )
            .await;
        assert!(r_gap.ok && r_gap.data["id"] == "sa-a" && r_gap.data["gap"] == true && r_gap.data["cursor"] == seq_evict, "ring-evicted live approval must still be caught with gap=true: {r_gap:?}");

        // 7. Service::exit prunes watcher_seen for both exited child and exited child watcher (Neon #7):
        assert!(mock.service.lock().watcher_seen.keys().any(|(_, a)| a == "sa-a"));
        mock.service.exit(&child_a, Some(0));
        assert!(!mock.service.lock().watcher_seen.keys().any(|(_, a)| a == "sa-a"));
        assert!(mock.service.lock().watcher_seen.keys().any(|(w, _)| w == "child:sa-tm"));
        mock.service.exit(&minder, Some(0));
        assert!(!mock.service.lock().watcher_seen.keys().any(|(w, _)| w == "child:sa-tm"));
    }

    /// Round 2 review regressions (Astra R2 #1–#24 & Neon R2 #1–#9):
    /// - Neon #1: `self.changed` enabled before `look_ordered().await` never drops sibling wakeups
    /// - Astra #1 / Neon #4: cancelling watch while `write_now()` holds `write_lock` rolls back `watcher_seen`
    /// - Astra #3: duplicate `record_confirmed` populates `live.latest_event` so ring rollover keeps prompt
    /// - Astra #4: unread queued approval with predecessor box key refreshes `approval.box` in-place
    /// - Astra #5: `adopted_box` preserves box #2 number & dedupe across handover
    /// - Astra #6: hung first child does not starve healthy second child
    /// - Astra #7 & #8: unreadable/unknown transcript does not clear question; question B does not validate A
    /// - Astra #9 / Neon #3: concurrent `read_seq` bump retries within 250ms instead of stalling until timeout
    /// - Astra #10: queued prompt reassigned to a service minder during await is not delivered to ordinary watcher
    /// - Astra #11: cursorless watch on unrecorded prompt records & binds exact watermark
    /// - Astra #12/#14/#15 / Neon #6: `Request::standing_after` excludes pre-start prompts while catching post-start evicted prompts
    /// - Astra #13 / Neon #8: `--since 0` catches ring-evicted prompt at seq 1
    /// - Astra #16 / Neon #7: unverified focus-derived `scope_parent` without `--parent` never writes `parent:*`
    /// - Astra #20: child `--watcher` uses `child:<id>:<label>` (pruned on exit) + detached cap
    /// - Astra #21: persistent RPC error uses exponential backoff (no 250ms spin)
    #[tokio::test]
    async fn watch_standing_round3_regressions() {
        let rule = "─".repeat(60);
        let working = format!("✻ Thinking… (2s)\n{rule}\n❯ \n{rule}\n  esc to interrupt\n");
        let idle = format!("● Done.\n{rule}\n❯ \n{rule}\n  ? for shortcuts\n");
        let screens: Arc<Mutex<HashMap<String, String>>> =
            Arc::new(Mutex::new(HashMap::from([("blk-a".into(), asking_screen("cargo test --box-a")), ("blk-b".into(), asking_screen("cargo test --box-b")), ("blk-q".into(), idle.clone())])));
        let blocked = Arc::new(Mutex::new(HashMap::<String, Option<Arc<Notify>>>::new()));
        let fail_blocks: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let rpc_counts: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
        type ReadHook = Arc<Mutex<Option<(String, Arc<Notify>)>>>;
        let notify_on_read: ReadHook = Arc::new(Mutex::new(None));
        let sc = screens.clone();
        let db = blocked.clone();
        let fb = fail_blocks.clone();
        let rc = rpc_counts.clone();
        let nr = notify_on_read.clone();
        let mock = spawn_mock_service(
            "watch-r3",
            Arc::new(move |_idx, method, payload| {
                let sc = sc.clone();
                let db = db.clone();
                let fb = fb.clone();
                let rc = rc.clone();
                let nr = nr.clone();
                let method = method.to_owned();
                let payload = payload.clone();
                Box::pin(async move {
                    if method == "com.superlogical.terminal.format" {
                        let blk = payload["block_id"].as_str().unwrap_or_default().to_owned();
                        *rc.lock().unwrap().entry(blk.clone()).or_insert(0) += 1;
                        if let Some((target, n)) = nr.lock().unwrap().clone()
                            && target == blk
                        {
                            n.notify_one();
                        }
                        let gate = db.lock().unwrap().get(&blk).cloned();
                        if let Some(release) = gate {
                            let Some(release) = release else { return Err((DROP_REPLY, String::new())) };
                            tokio::time::timeout(Duration::from_secs(8), release.notified()).await.expect("release the screen read");
                        }
                        if fb.lock().unwrap().contains(&blk) {
                            return Err(("RPC_ERROR", "simulated rpc failure".into()));
                        }
                        let text = sc.lock().unwrap().get(&blk).cloned().unwrap_or_default();
                        return Ok(json!({ "content": text }));
                    }
                    Ok(json!({ "modes": [] }))
                })
            }),
        )
        .await;

        let mut tm = test_entry("sa-tm", "tab-minder");
        tm.window_id = "win-tm".into();
        tm.block_id = "blk-tm".into();
        tm.role = Some("tab-minder".into());

        let mut ca = test_entry("sa-a", "child-a");
        ca.window_id = "win-a".into();
        ca.block_id = "blk-a".into();
        ca.parent_window_id = "win-tm".into();

        let mut cb = test_entry("sa-b", "child-b");
        cb.window_id = "win-b".into();
        cb.block_id = "blk-b".into();
        cb.parent_window_id = "win-tm".into();

        let tx_path = mock.service.paths.dir.join("r3-q.jsonl");
        let write_q = |question: &str| {
            std::fs::write(
                &tx_path,
                format!(
                    concat!(
                        "{{\"type\":\"user\",\"timestamp\":\"2026-11-28T05:10:00Z\",\"message\":{{\"role\":\"user\",\"content\":\"ask\"}}}}\n",
                        "{{\"type\":\"assistant\",\"timestamp\":\"2026-11-28T05:10:01Z\",\"message\":{{\"role\":\"assistant\",\"stop_reason\":\"tool_use\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"tu-q\",\"name\":\"AskUserQuestion\",\"input\":{{\"questions\":[{{\"question\":\"{q}\"}}]}}}}]}}}}\n"
                    ),
                    q = question
                ),
            )
            .unwrap();
        };
        write_q("Question Alpha?");
        let mut cq = test_entry("sa-q", "child-q");
        cq.cli = olo_rex_link::agents::AgentCli::Claude;
        cq.window_id = "win-q".into();
        cq.block_id = "blk-q".into();
        cq.parent_window_id = "win-tm".into();
        cq.transcript_path = Some(tx_path.display().to_string());

        {
            let mut st = mock.service.lock();
            st.sessions.insert(
                "sess-1".into(),
                Sess {
                    windows: HashSet::from(["win-lead".into(), "win-tm".into(), "win-a".into(), "win-b".into(), "win-q".into()]),
                    blocks: HashMap::from([("blk-tm".into(), "win-tm".into()), ("blk-a".into(), "win-a".into()), ("blk-b".into(), "win-b".into()), ("blk-q".into(), "win-q".into())]),
                    active: Some("win-tm".into()),
                    fresh: true,
                    attached: true,
                    ..Sess::default()
                },
            );
            st.reg.register(tm.clone());
            st.reg.register(ca.clone());
            st.reg.register(cb.clone());
            st.reg.register(cq.clone());
            st.live.insert(ca.id.clone(), Live::new());
            st.live.insert(cb.id.clone(), Live::new());
            st.live.insert(cq.id.clone(), Live::new());
        }

        let tm_caller = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-tm".into()), window_from_block: true, block: Some("blk-tm".into()), child: Some(tm.clone()) };
        let det_caller = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: None, window_from_block: false, block: None, child: None };

        // 1. Astra #5: adopted_box preserves box #2 identity across handover while minting a fresh generation key.
        {
            let mut adopted_live = Live::new();
            let sample_cls = classify_screen_rich(ca.cli, Activity::Idle, &asking_screen("cargo test --box-a"), true);
            let h = olo_rex_link::agents::state::box_hash(sample_cls.approval.as_ref().unwrap()) as u32;
            adopted_live.boxes = 2;
            adopted_live.adopted_box = Some(AdoptedBox::logged(2, h, 0));
            let (b_adopted, _) = adopted_live.box_after(sample_cls.approval.as_ref(), false, 2, 0xabcdef01);
            let b_adopted = b_adopted.expect("adopted box");
            assert_eq!(b_adopted.number, 2, "adopted standing box #2 must keep number 2 across handover");
            assert!(b_adopted.key.starts_with("b2-g2-abcdef01-"), "adopted box must mint fresh generation key: {}", b_adopted.key);
        }

        // 2. Astra #11: cursorless watch on an UNRECORDED standing prompt records it & sets exact watermark -> no duplicate on next `--since`.
        let r_curless = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec!["sa-a".into(), "--watcher".into(), "curless-1".into(), "--on".into(), "approval".into(), "--timeout".into(), "10".into(), "--json".into()],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &det_caller,
            )
            .await;
        assert!(r_curless.ok && r_curless.data["id"] == "sa-a", "cursorless watch must catch unrecorded approval: {r_curless:?}");
        let cur_c1 = r_curless.data["cursor"].as_u64().unwrap();
        let r_cur_dup = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec![
                        "sa-a".into(),
                        "--watcher".into(),
                        "curless-1".into(),
                        "--since".into(),
                        cur_c1.to_string(),
                        "--on".into(),
                        "approval".into(),
                        "--timeout".into(),
                        "1".into(),
                        "--json".into(),
                    ],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &det_caller,
            )
            .await;
        assert!(!r_cur_dup.ok && r_cur_dup.code == 124, "continuing after cursorless watch of unrecorded prompt must not duplicate: {r_cur_dup:?}");

        // 3. Astra #16 / Neon #7: unverified focus-derived scope_parent (no --parent, window_from_block=false) never writes `parent:win-tm`.
        let focus_caller = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-tm".into()), window_from_block: false, block: None, child: None };
        let r_focus = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec!["--all".into(), "--since".into(), "0".into(), "--on".into(), "approval".into(), "--timeout".into(), "5".into(), "--json".into()],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &focus_caller,
            )
            .await;
        assert!(r_focus.ok, "focus caller still gets queued approval: {r_focus:?}");
        assert!(!mock.service.lock().watcher_seen.keys().any(|(w, _)| w == "parent:win-tm"), "focus-derived scope_parent without --parent must not write watcher_seen");

        // Poll the watch itself until it yields with the save pending.
        // A second task can miss the whole interval under load.
        async fn at_save(service: &Service, watcher: &str, mut watch: std::pin::Pin<&mut impl std::future::Future<Output = Response>>) {
            let key = (format!("watcher:{watcher}"), "sa-a".to_owned());
            tokio::time::timeout(
                Duration::from_secs(8),
                std::future::poll_fn(|cx| {
                    if let std::task::Poll::Ready(reply) = watch.as_mut().poll(cx) {
                        panic!("the watch ended before its save: {reply:?}");
                    }
                    if service.lock().watcher_seen.contains_key(&key) { std::task::Poll::Ready(()) } else { std::task::Poll::Pending }
                }),
            )
            .await
            .expect("the watch to reach its save");
        }

        // 4. Astra #1 / Neon #4: cancelling watch while `write_now().await` holds `write_lock` rolls back `watcher_seen`.
        let bump_1 = mock.service.record(mock.service.event_of(&tm, SubagentLiveState::Working, Some("b1".into()), "r3-b1".into()));
        let held_wl = mock.service.write_lock.clone().lock_owned().await;
        let svc_c = mock.service.clone();
        let det_c = det_caller.clone();
        let mut handle = Box::pin(async move {
            svc_c
                .agent_op(
                    &Request {
                        op: "watch".into(),
                        args: vec![
                            "sa-a".into(),
                            "--watcher".into(),
                            "rollback-1".into(),
                            "--since".into(),
                            bump_1.to_string(),
                            "--on".into(),
                            "approval".into(),
                            "--timeout".into(),
                            "5".into(),
                            "--json".into(),
                        ],
                        caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                        ..Default::default()
                    },
                    &det_c,
                )
                .await
        });
        at_save(&mock.service, "rollback-1", handle.as_mut()).await;
        drop(handle);
        drop(held_wl);
        assert!(!mock.service.lock().watcher_seen.contains_key(&("watcher:rollback-1".into(), "sa-a".into())), "aborting watch during write_now() must roll back watcher_seen");
        // Next watch from same watcher MUST still receive the standing prompt!
        let r_after_rb = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec![
                        "sa-a".into(),
                        "--watcher".into(),
                        "rollback-1".into(),
                        "--since".into(),
                        bump_1.to_string(),
                        "--on".into(),
                        "approval".into(),
                        "--timeout".into(),
                        "2".into(),
                        "--json".into(),
                    ],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &det_caller,
            )
            .await;
        assert!(r_after_rb.ok && r_after_rb.data["id"] == "sa-a" && r_after_rb.data["standing"] == true, "prompt must remain deliverable after rollback: {r_after_rb:?}");

        // 5. Astra R2 #4 & R3 #1: unread queued approval with stale predecessor box key refreshes
        //    `approval.box` AND rebuilds from live screen + live transcript instead of blindly
        //    carrying an unverified pre-handover command across generations.
        let lb_b = mock.service.look(&cb, false).await;
        let box_b = lb_b.boxed.as_ref().expect("box_b");
        let old_b_key = format!("b{}-g0-oldinc99-{:08x}", box_b.number, box_b.hash as u32);
        let mut ev_b = mock.service.event_of(&cb, SubagentLiveState::WaitingApproval, Some("cargo test --box-b".into()), format!("box:b{}-{:08x}", box_b.number, box_b.hash as u32));
        let mut ap_b = Service::approval_json_with_box(lb_b.cls.approval.as_ref().unwrap(), &[], Some(&old_b_key));
        ap_b["command"] = json!("cargo test --box-b --stale-pre-handover");
        ap_b["command_from"] = json!("transcript");
        ev_b.approval = Some(ap_b);
        let pre_b = mock.service.cursor();
        let seq_b = mock.service.record(ev_b);
        {
            let mut st = mock.service.lock();
            let ev_b_stored = st.log.last_state_of(&cb.id).cloned();
            st.live.get_mut(&cb.id).unwrap().latest_event = ev_b_stored;
        }
        let r_queued_ref = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec![
                        "sa-b".into(),
                        "--watcher".into(),
                        "qref-1".into(),
                        "--since".into(),
                        pre_b.to_string(),
                        "--on".into(),
                        "approval".into(),
                        "--timeout".into(),
                        "2".into(),
                        "--json".into(),
                    ],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &det_caller,
            )
            .await;
        assert!(r_queued_ref.ok && r_queued_ref.data["cursor"] == seq_b, "queued approval must deliver: {r_queued_ref:?}");
        assert_eq!(r_queued_ref.data["approval"]["box"], box_b.key, "queued stale-generation approval must refresh box key in-place");
        assert_eq!(r_queued_ref.data["approval"]["command"], "cargo test --box-b", "stale-gen refresh must not trust unverified pre-handover command (Astra R3 #1)");
        assert_eq!(r_queued_ref.data["approval"]["command_from"], "screen");

        // 6. The first child never answers. The second must still reach the watcher.
        let bump_2 = mock.service.record(mock.service.event_of(&tm, SubagentLiveState::Working, Some("b2".into()), "r3-b2".into()));
        blocked.lock().unwrap().insert("blk-a".into(), None);
        let r_no_starve = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec!["--all".into(), "--since".into(), bump_2.to_string(), "--on".into(), "approval".into(), "--timeout".into(), "5".into(), "--json".into()],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &tm_caller,
            )
            .await;
        blocked.lock().unwrap().remove("blk-a");
        assert!(r_no_starve.ok && r_no_starve.data["id"] == "sa-b", "healthy child B must be delivered even when older child A hangs: {r_no_starve:?}");

        // 7. Neon #1: `self.changed` wakeup firing DURING slow `look_ordered().await` wakes watch immediately!
        screens.lock().unwrap().insert("blk-a".into(), working.clone());
        let read_started = Arc::new(Notify::new());
        *notify_on_read.lock().unwrap() = Some(("blk-a".into(), read_started.clone()));
        let release = Arc::new(Notify::new());
        blocked.lock().unwrap().insert("blk-a".into(), Some(release.clone()));
        // Clear backoff on sa-a so it gets probed:
        {
            let mut st = mock.service.lock();
            let la = st.live.get_mut("sa-a").unwrap();
            la.standing_fails = 0;
            la.standing_retry_after = None;
        }
        let svc_n1 = mock.service.clone();
        let det_n1 = det_caller.clone();
        let w_n1 = tokio::spawn(async move {
            svc_n1
                .agent_op(
                    &Request {
                        op: "watch".into(),
                        args: vec![
                            "sa-a".into(),
                            "sa-b".into(),
                            "--watcher".into(),
                            "neon1".into(),
                            "--since".into(),
                            bump_2.to_string(),
                            "--on".into(),
                            "approval,done".into(),
                            "--timeout".into(),
                            "4".into(),
                            "--json".into(),
                        ],
                        caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                        ..Default::default()
                    },
                    &det_n1,
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(6), read_started.notified()).await.expect("the watch to read the first child");
        // Record sibling B's Done event WHILE watch is awaiting `look_ordered(&ca)`!
        let mut ev_b_done = mock.service.event_of(&cb, SubagentLiveState::Done, Some("b done mid-probe".into()), "r3-done-mid".into());
        ev_b_done.event = "done".into();
        let seq_b_mid = mock.service.record(ev_b_done);
        *notify_on_read.lock().unwrap() = None;
        blocked.lock().unwrap().remove("blk-a");
        release.notify_one();
        let r_n1 = tokio::time::timeout(Duration::from_secs(6), w_n1).await.expect("the sibling's event").unwrap();
        assert!(r_n1.ok && r_n1.data["id"] == "sa-b" && r_n1.data["cursor"] == seq_b_mid, "sibling wakeup during look_ordered().await must not be lost (Neon #1): {r_n1:?}");

        // 8. Astra #7 & #8: transient missing transcript does NOT clear `tx:q:` question, and question B does NOT validate A!
        let qi1 = mock.service.inspect(std::slice::from_ref(&cq)).await;
        let q_tms = qi1.get(&cq.id).and_then(|v| v["turn_started_ms"].as_u64());
        let qk_a = transcript_question_key(qi1.get(&cq.id), q_tms);
        let mut ev_qa = mock.service.event_of(&cq, SubagentLiveState::WaitingQuestion, Some("Question Alpha?".into()), qk_a);
        ev_qa.event = "waiting_question".into();
        let _seq_qa = mock.service.record(ev_qa);
        {
            let mut st = mock.service.lock();
            let ev_stored = st.log.last_state_of(&cq.id).cloned();
            st.live.get_mut(&cq.id).unwrap().latest_event = ev_stored;
        }
        let qb = mock.service.record(mock.service.event_of(&tm, SubagentLiveState::Working, Some("qb".into()), "r3-qb".into()));
        // Temporarily hide transcript file -> inspect returns unknown; must NOT clear watcher_seen!
        let hidden = mock.service.paths.dir.join("r3-q.hidden");
        std::fs::rename(&tx_path, &hidden).unwrap();
        let r_q_miss = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec!["sa-q".into(), "--watcher".into(), "q7-1".into(), "--since".into(), qb.to_string(), "--on".into(), "question".into(), "--timeout".into(), "1".into(), "--json".into()],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &det_caller,
            )
            .await;
        assert!(!r_q_miss.ok && r_q_miss.code == 124);
        assert!(!mock.service.lock().watcher_seen.contains_key(&("watcher:q7-1".into(), "sa-q".into())), "transient missing transcript must NOT clear watcher_seen (Astra #7)");
        assert!(
            mock.service.lock().live.get("sa-q").unwrap().standing_fails >= 2,
            "missing transcript must accumulate standing_fails backoff instead of resetting in look_until (Astra R3 #10 / Neon R3 #1)"
        );
        // Restore transcript -> same question Alpha IS now delivered!
        std::fs::rename(&hidden, &tx_path).unwrap();
        {
            let mut st = mock.service.lock();
            let lq = st.live.get_mut("sa-q").unwrap();
            lq.standing_fails = 0;
            lq.standing_retry_after = None;
        }
        let r_q_ok = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec!["sa-q".into(), "--watcher".into(), "q7-1".into(), "--since".into(), qb.to_string(), "--on".into(), "question".into(), "--timeout".into(), "10".into(), "--json".into()],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &det_caller,
            )
            .await;
        assert!(r_q_ok.ok && r_q_ok.data["id"] == "sa-q" && r_q_ok.data["summary"] == "Question Alpha?", "restored transcript must deliver Alpha: {r_q_ok:?}");
        // Replace transcript with DIFFERENT Question Beta -> fresh watcher must NOT receive saved Alpha text (Astra #8)!
        write_q("Question Beta?");
        let r_q_beta = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec!["sa-q".into(), "--watcher".into(), "q8-1".into(), "--since".into(), qb.to_string(), "--on".into(), "question".into(), "--timeout".into(), "1".into(), "--json".into()],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &det_caller,
            )
            .await;
        assert!(!r_q_beta.ok && r_q_beta.code == 124, "Question Beta in transcript must NOT validate saved Alpha event (Astra #8): {r_q_beta:?}");

        // 9. Astra #3 + #13 / Neon #8 + #12/#14/#15: duplicate record_confirmed populates live.latest_event,
        //    survives 2050-event ring rollover, is caught even with `--since 0`, AND `standing_after`
        //    excludes pre-start prompts while catching post-start ring-evicted prompts!
        screens.lock().unwrap().insert("blk-a".into(), asking_screen("cargo test --evict-r3"));
        let la_r3 = mock.service.look(&ca, true).await;
        let box_r3 = la_r3.boxed.as_ref().expect("box_r3");
        let dedupe_r3 = format!("box:b{}-{:08x}", box_r3.number, box_r3.hash as u32);
        let mut ev_r3 = mock.service.event_of(&ca, SubagentLiveState::WaitingApproval, Some("cargo test --evict-r3".into()), dedupe_r3);
        ev_r3.approval = Some(Service::approval_json_with_box(la_r3.cls.approval.as_ref().unwrap(), &[], Some(&box_r3.key)));
        let pre_r3 = mock.service.cursor();
        let seq_r3 = mock.service.record(ev_r3.clone());
        // Simulate handover clearing `live.latest_event`, then duplicate `record_confirmed` repopulating it (Astra #3):
        let (cg, eg) = {
            let mut st = mock.service.lock();
            let la = st.live.get_mut("sa-a").unwrap();
            la.latest_event = None;
            (la.check_gen, la.event_gen)
        };
        assert_eq!(mock.service.record_confirmed("sa-a", cg, eg, &la_r3.cls, Some(box_r3), ev_r3), Some(seq_r3));
        assert_eq!(mock.service.lock().live.get("sa-a").unwrap().latest_event.as_ref().map(|e| e.seq), Some(seq_r3), "duplicate record_confirmed must populate live.latest_event (Astra #3)");
        // Flood ring with 2050 unrelated events so seq_r3 is evicted:
        {
            let mut st = mock.service.lock();
            let outsider = test_entry("sa-out", "outsider");
            for i in 0..2050u32 {
                let e = SubagentEvent {
                    seq: 0,
                    timestamp_ms: 0,
                    host_key: HOST.into(),
                    session_id: "sess-o".into(),
                    parent_window_id: "win-o".into(),
                    ancestor_windows: Vec::new(),
                    id: outsider.id.clone(),
                    name: outsider.name.clone(),
                    window_id: outsider.window_id.clone(),
                    block_id: outsider.block_id.clone(),
                    resume_id: None,
                    cli_session_id: None,
                    event: "done".into(),
                    state: SubagentLiveState::Done,
                    summary: None,
                    last_message: None,
                    approval: None,
                    error: None,
                    tail: Vec::new(),
                    dedupe_key: format!("r3-flood:{i}"),
                    answers: None,
                    minding: None,
                };
                let s = st.log.push(e);
                st.reg.event_seq = s;
            }
            assert!(st.log.oldest_seq() > seq_r3);
        }
        // `--since 0` MUST still catch ring-evicted seq_r3 (Astra #13 / Neon #8)!
        let r_since0 = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec!["sa-a".into(), "--watcher".into(), "since0".into(), "--since".into(), "0".into(), "--on".into(), "approval".into(), "--timeout".into(), "5".into(), "--json".into()],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &det_caller,
            )
            .await;
        assert!(r_since0.ok && r_since0.data["id"] == "sa-a" && r_since0.data["cursor"] == seq_r3, "--since 0 must catch ring-evicted live approval: {r_since0:?}");
        // `standing_after: Some(seq_r3)` excludes seq_r3 (send --wait / follow_watch pre-start, Astra #12/#14):
        let r_excl = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec![
                        "sa-a".into(),
                        "--watcher".into(),
                        "sa-excl".into(),
                        "--since".into(),
                        seq_r3.to_string(),
                        "--on".into(),
                        "approval".into(),
                        "--timeout".into(),
                        "1".into(),
                        "--json".into(),
                    ],
                    standing_after: Some(seq_r3),
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &det_caller,
            )
            .await;
        assert!(!r_excl.ok && r_excl.code == 124, "standing_after == seq_r3 must exclude pre-start prompt: {r_excl:?}");
        // `standing_after: Some(pre_r3)` STILL catches post-start ring-evicted seq_r3 (Astra #14)!
        let r_post = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec![
                        "sa-a".into(),
                        "--watcher".into(),
                        "sa-post".into(),
                        "--since".into(),
                        pre_r3.to_string(),
                        "--on".into(),
                        "approval".into(),
                        "--timeout".into(),
                        "1".into(),
                        "--json".into(),
                    ],
                    standing_after: Some(pre_r3),
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &det_caller,
            )
            .await;
        assert!(r_post.ok && r_post.data["id"] == "sa-a" && r_post.data["cursor"] == seq_r3, "standing_after < seq_r3 must still catch post-start ring-evicted prompt (Astra #14): {r_post:?}");

        // 10. Astra #20: child caller with `--watcher` keys under `child:<id>:<label>` (pruned on exit) & detached cap enforced!
        let r_child_w = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec![
                        "sa-a".into(),
                        "--watcher".into(),
                        "lbl1".into(),
                        "--since".into(),
                        pre_r3.to_string(),
                        "--on".into(),
                        "approval".into(),
                        "--timeout".into(),
                        "1".into(),
                        "--json".into(),
                    ],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &tm_caller,
            )
            .await;
        assert!(r_child_w.ok);
        assert!(mock.service.lock().watcher_seen.contains_key(&("child:sa-tm:lbl1".into(), "sa-a".into())));
        {
            let mut st = mock.service.lock();
            for i in 0..(MAX_DETACHED_WATCHER_SEEN + 20) {
                record_watcher_seen_locked(&mut st, format!("watcher:cap-{i}"), "sa-a".into(), (i as u64) + 1);
            }
            let detached = st.watcher_seen.keys().filter(|(w, _)| !w.starts_with("child:")).count();
            assert!(detached <= MAX_DETACHED_WATCHER_SEEN, "detached watcher_seen must stay bounded at {MAX_DETACHED_WATCHER_SEEN}, got {detached}");
        }
        mock.service.exit(&tm, Some(0));
        assert!(!mock.service.lock().watcher_seen.keys().any(|(w, _)| watcher_owner_child(w) == Some("sa-tm")), "exiting child must prune child:ID:label entries");

        // 11. Astra #21: persistent RPC error backs off exponentially instead of spinning 4x/sec!
        fail_blocks.lock().unwrap().insert("blk-a".into());
        let before_fail_rpcs = rpc_counts.lock().unwrap().get("blk-a").copied().unwrap_or(0);
        let r_fail = mock
            .service
            .agent_op(
                &Request {
                    op: "watch".into(),
                    args: vec![
                        "sa-a".into(),
                        "--watcher".into(),
                        "backoff-1".into(),
                        "--since".into(),
                        pre_r3.to_string(),
                        "--on".into(),
                        "approval".into(),
                        "--timeout".into(),
                        "2".into(),
                        "--json".into(),
                    ],
                    caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                    ..Default::default()
                },
                &det_caller,
            )
            .await;
        assert!(!r_fail.ok && r_fail.code == 124);
        let fail_rpcs = rpc_counts.lock().unwrap().get("blk-a").copied().unwrap_or(0) - before_fail_rpcs;
        assert!(fail_rpcs <= 4, "persistent RPC error must back off exponentially (<= 4 reads in 2s, got {fail_rpcs})");
        assert!(mock.service.lock().live.get("sa-a").unwrap().standing_fails >= 2);
        fail_blocks.lock().unwrap().remove("blk-a");
        {
            let mut st = mock.service.lock();
            let la = st.live.get_mut("sa-a").unwrap();
            la.standing_fails = 0;
            la.standing_retry_after = None;
        }

        // 12. Round 3 polish regressions:
        //  - Astra #18 / Neon #6: labelled `child:<id>:<label>` keys are also bounded at MAX_DETACHED_WATCHER_SEEN
        //  - Astra #21: empty `--parent ""` is rejected
        //  - Astra #3: `write_now()` timeout returns `since_floor` cursor (not `self.cursor()`)
        //  - Astra #13 / Neon #3: `republish_standing_question` emits `tx:q:` and `box:b{n}-{hash32}` dedupe keys
        //  - Astra #2 / Neon #5: `status` mints `tx:q:` and service-minder `send` rejects a stale `tx:q:` grant
        {
            let mut st = mock.service.lock();
            for i in 0..(MAX_DETACHED_WATCHER_SEEN + 20) {
                record_watcher_seen_locked(&mut st, format!("child:sa-b:lbl-{i}"), "sa-a".into(), (i as u64) + 1);
            }
            let capped = st.watcher_seen.keys().filter(|(w, _)| is_capped_watcher_key(w)).count();
            assert!(capped <= MAX_DETACHED_WATCHER_SEEN, "labelled child:ID:label keys must stay bounded at {MAX_DETACHED_WATCHER_SEEN}, got {capped}");
        }
        let r_empty_p = mock
            .service
            .agent_op(
                &Request { op: "watch".into(), args: vec!["--parent".into(), "".into(), "--json".into()], caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()], ..Default::default() },
                &det_caller,
            )
            .await;
        assert!(!r_empty_p.ok && r_empty_p.code == 2, "empty --parent must be rejected (Astra R3 #21): {r_empty_p:?}");

        let floor_w = mock.service.cursor();
        {
            let held_w2 = mock.service.write_lock.clone().lock_owned().await;
            let svc_w = mock.service.clone();
            let det_w = det_caller.clone();
            let mut h_wto = Box::pin(async move {
                svc_w
                    .agent_op(
                        &Request {
                            op: "watch".into(),
                            args: vec![
                                "sa-a".into(),
                                "--watcher".into(),
                                "wto-1".into(),
                                "--since".into(),
                                floor_w.to_string(),
                                "--on".into(),
                                "approval".into(),
                                "--timeout".into(),
                                "1".into(),
                                "--json".into(),
                            ],
                            caps: vec![olo_rex_link::agents::wire::CAP_STANDING.into()],
                            ..Default::default()
                        },
                        &det_w,
                    )
                    .await
            });
            at_save(&mock.service, "wto-1", h_wto.as_mut()).await;
            // Record a newer event WHILE watch is blocked inside `write_now()`:
            let seq_newer = mock.service.record(mock.service.event_of(&cb, SubagentLiveState::Working, Some("newer".into()), "r3-newer".into()));
            assert!(seq_newer > floor_w);
            let r_wto = h_wto.await;
            drop(held_w2);
            assert!(!r_wto.ok && r_wto.code == 124, "blocked write_now must time out cleanly: {r_wto:?}");
            assert_eq!(r_wto.data["cursor"], floor_w, "write_now timeout must return since_floor so newer events are not skipped (Astra R3 #3)");
        }

        // Republish standing approval & transcript question (`mind --off`, Astra R3 #13 / Neon R3 #3):
        mock.service.republish_standing_question(&cb).await;
        let rep_b = mock.service.lock().log.last_state_of("sa-b").cloned().expect("republished sa-b");
        assert!(rep_b.dedupe_key.starts_with("box:b"), "republished approval must use box:b{{n}}-{{hash32}} dedupe key: {}", rep_b.dedupe_key);
        mock.service.republish_standing_question(&cq).await;
        let rep_q = mock.service.lock().log.last_state_of("sa-q").cloned().expect("republished sa-q");
        assert!(rep_q.dedupe_key.starts_with("tx:q:"), "republished transcript question must use tx:q: dedupe key: {}", rep_q.dedupe_key);

        // Service-minder exact `tx:q:` gate (Astra R3 #2 / Neon R3 #5):
        let mut sm = test_entry("sa-sm", "svc-minder");
        sm.window_id = "win-sm".into();
        sm.block_id = "blk-sm".into();
        sm.minds = Some("sa-q".into());
        {
            let mut st = mock.service.lock();
            st.reg.register(sm.clone());
            let mut cq_m = cq.clone();
            cq_m.minded_by = Some(sm.id.clone());
            st.reg.register(cq_m);
            st.told.insert((sm.id.clone(), cq.id.clone()), ToldGrant { token: "tx:q:stale-question-token".into(), rules_gen: 0, is_approval: false, read_seq: 0 });
        }
        let sm_caller = crate::agentd::ops::Caller { session: Some("sess-1".into()), window: Some("win-sm".into()), window_from_block: true, block: Some("blk-sm".into()), child: Some(sm.clone()) };
        let r_stale_send = mock.service.agent_op(&Request { op: "send".into(), args: vec!["sa-q".into(), "answer".into(), "--json".into()], ..Default::default() }, &sm_caller).await;
        assert!(!r_stale_send.ok && r_stale_send.stderr.contains("isn't what you were last told"), "mismatched tx:q: grant must be rejected: {r_stale_send:?}");
        let r_sm_status = mock.service.agent_op(&Request { op: "status".into(), args: vec!["sa-q".into(), "--json".into()], ..Default::default() }, &sm_caller).await;
        assert!(r_sm_status.ok, "minder status must succeed: {r_sm_status:?}");
        let minted_tok = mock.service.lock().told.get(&(sm.id.clone(), cq.id.clone())).map(|g| g.token.clone());
        assert_eq!(minted_tok.as_deref(), Some(rep_q.dedupe_key.as_str()), "status must mint exact transcript_question_key for service minder");
    }

    /// `NEST-NAMES` (1a0567al): Rex's default `"Window <last8>"` placeholder
    /// label must be treated as unlabelled (not shown as a placed tab's title
    /// or allowed to overwrite one via `window_label_changed`), while explicit
    /// labels stay and unlabelled commands unwrap transparent wrappers
    /// (`setsid`, `env`, `timeout`, `bash -c`).
    #[tokio::test]
    async fn placed_tab_ignores_default_window_placeholder_and_unwraps_wrappers() {
        assert_eq!(explicit_label("Window 62dda353", "window:01a23456-7890-1234-5678-000062dda353"), None);
        assert_eq!(explicit_label("  ", "window:01a23456-7890-1234-5678-000062dda353"), None);
        assert_eq!(explicit_label("my-check", "window:01a23456-7890-1234-5678-000062dda353"), Some("my-check"));
        // Different 8-char suffix isn't this window's placeholder.
        assert_eq!(explicit_label("Window deadbeef", "window:01a23456-7890-1234-5678-000062dda353"), Some("Window deadbeef"));

        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        assert_eq!(command_title_from_argv(&s(&["/usr/bin/setsid", "--wait", "bash", "-c", "trap '' HUP; cd /tmp && just dev"])).as_deref(), Some("just dev"));
        assert_eq!(command_title_from_argv(&s(&["env", "FOO=1", "timeout", "300", "cargo", "test", "-p", "olo-rex"])).as_deref(), Some("cargo test -p olo-rex"));
        assert_eq!(command_title_from_argv(&s(&["/usr/bin/setsid", "--wait", "/var/tmp/shiftup/builder8/run-checks.sh"])).as_deref(), Some("run-checks.sh"));
        assert_eq!(command_title_from_argv(&s(&["/usr/bin/python3", "-I", "/var/tmp/shiftup/scripts/dev_target.py", "run"])).as_deref(), Some("python3 dev_target.py run"));
        assert_eq!(command_title_from_argv(&s(&["bash"])).as_deref(), Some("bash"));

        // Verify `window_label_changed` with Rex's placeholder never overwrites
        // an existing placed tab title, while an explicit rename does.
        let handler: MockHandler = Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) }));
        let mock = spawn_mock_service("nest-names", handler).await;
        let win_id = "window:01a23456-7890-1234-5678-000062dda353";
        let mut tab = test_entry("tab-1", "just dev");
        tab.tab = true;
        tab.title = "just dev".into();
        tab.window_id = win_id.into();
        mock.service.lock().reg.tabs.push(tab);

        mock.service.on_event(Event::Session { session: "sess-1".into(), kind: "window_label_changed".into(), payload: json!({"window_id": win_id, "label": "Window 62dda353"}) }).await;
        assert_eq!(mock.service.lock().reg.tabs[0].title, "just dev", "placeholder label must not overwrite command title");

        mock.service.on_event(Event::Session { session: "sess-1".into(), kind: "window_label_changed".into(), payload: json!({"window_id": win_id, "label": "bdd-lane"}) }).await;
        assert_eq!(mock.service.lock().reg.tabs[0].title, "bdd-lane", "explicit label rename must update placed tab title");
    }

    /// `NEST-GAP` (1a0567ak): the ready pipe wakes the incumbent immediately
    /// when the successor attaches to Rex before freeze, and returns `false`
    /// cleanly on EOF/timeout (backwards compatibility with older binaries).
    #[tokio::test]
    async fn handover_ready_pipe_signals_immediately_and_handles_close() {
        use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) }, 0);
        let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let w_fd = w.as_raw_fd();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let b = b'R';
            unsafe { libc::write(w_fd, (&raw const b).cast(), 1) };
            drop(w);
        });
        assert!(wait_handover_ready(r, Duration::from_secs(2)).await, "ready byte must report attached=true");
        writer.await.unwrap();

        // Closing without writing (early crash / exit) returns false promptly.
        let mut fds2 = [0i32; 2];
        assert_eq!(unsafe { libc::pipe2(fds2.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) }, 0);
        let (r2, w2) = unsafe { (OwnedFd::from_raw_fd(fds2[0]), OwnedFd::from_raw_fd(fds2[1])) };
        drop(w2);
        assert!(!wait_handover_ready(r2, Duration::from_secs(2)).await, "EOF without ready byte must return false");
    }

    #[tokio::test]
    async fn a_predecessor_keeps_the_pipe_for_an_older_or_forwarded_service() {
        use std::process::Stdio;
        use tokio::io::AsyncReadExt as _;
        for command in ["read -r -t 5 || printf received", "exec 3<&0; (read -r -t 5 <&3 || printf received) & exit 1"] {
            // Neither helper knows the optional readiness byte. In the
            // second case its launcher exits while the reader survives.
            let (ready, old) = std::os::unix::net::UnixStream::pair().unwrap();
            ready.set_nonblocking(true).unwrap();
            drop(old);
            let mut child = tokio::process::Command::new("/bin/bash").args(["--norc", "-c", command]).env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
            let input = child.stdin.take().unwrap();
            assert!(!successor_ready(ready.into(), &input, &mut child, Duration::from_millis(300)).await.unwrap());
            drop(input);
            let mut bytes = [0; 8];
            let mut out = child.stdout.take().unwrap();
            tokio::time::timeout(Duration::from_secs(3), out.read_exact(&mut bytes)).await.expect("the recipient to see EOF").unwrap();
            assert_eq!(&bytes, b"received");
            tokio::time::timeout(Duration::from_secs(3), child.wait()).await.expect("the private helper to exit").unwrap();
        }
    }

    /// `REX-POLL` (1a0567ag): steady-state `Working` children use the slower
    /// debounce cadence (`WORKING_QUIET`/`WORKING_AT_MOST`) to avoid hammering
    /// `terminal.format` on every spinner tick, while non-working or pending
    /// states keep the fast `QUIET`/`AT_MOST` cadence.
    #[tokio::test]
    async fn working_steady_uses_slower_debounce_only_when_settled() {
        let handler: MockHandler = Arc::new(|_, _, _| Box::pin(async { Ok(json!({})) }));
        let mock = spawn_mock_service("rex-poll-cadence", handler).await;
        let entry = test_entry("sa-work", "worker");
        {
            let mut st = mock.service.lock();
            st.reg.register(entry.clone());
            let mut live = Live::new();
            live.committed = true;
            live.last_state = Some(SubagentLiveState::Working);
            live.seen_working = true;
            st.live.insert(entry.id.clone(), live);
        }
        assert_eq!(mock.service.transition_cadence(&entry.id), (WORKING_QUIET, WORKING_AT_MOST));

        // Any pending handoff, approval box, or non-Working state reverts to fast cadence.
        mock.service.lock().live.get_mut(&entry.id).unwrap().pending_handoff = true;
        assert_eq!(mock.service.transition_cadence(&entry.id), (QUIET, AT_MOST));
        mock.service.lock().live.get_mut(&entry.id).unwrap().pending_handoff = false;
        mock.service.lock().live.get_mut(&entry.id).unwrap().last_state = Some(SubagentLiveState::Idle);
        assert_eq!(mock.service.transition_cadence(&entry.id), (QUIET, AT_MOST));
    }
}
